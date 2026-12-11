//! `argus serve` stops on SIGTERM and SIGINT: it closes every WebSocket with 1001, leaves within a
//! bound and exits 0, or exits 1 with a fixed reason when something outlives the bound.

use std::{
  fs::{self, File},
  net::TcpStream,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  thread,
  time::{Duration, Instant},
};

use serde_json::Value;
use tungstenite::{Message, protocol::frame::coding::CloseCode};

struct Serve {
  child: Child,
  log: PathBuf,
  ws_port: u16,
  http_port: u16,
  _dir: tempfile::TempDir,
}

impl Drop for Serve {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn logs(path: &Path) -> Vec<Value> {
  fs::read_to_string(path)
    .unwrap_or_default()
    .lines()
    .filter_map(|line| serde_json::from_str(line).ok())
    .collect()
}

impl Serve {
  fn start(settings: &str, vars: &[(&str, &str)]) -> Self {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(data.join("snapshots")).unwrap();
    let config = dir.path().join("argus.toml");
    fs::write(
      &config,
      format!(
        "data_dir = {:?}\n[serve]\nlisten = \"127.0.0.1:0\"\nws_listen = \"127.0.0.1:0\"\nmetrics_listen = \"127.0.0.1:0\"\n{settings}\n",
        data.to_str().unwrap()
      ),
    )
    .unwrap();
    let log = dir.path().join("serve.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_argus"));
    command
      .args(["--config", config.to_str().unwrap(), "serve"])
      .stdout(Stdio::from(File::create(&log).unwrap()))
      .stderr(Stdio::null());
    for (key, value) in vars {
      command.env(key, value);
    }
    let child = command.spawn().unwrap();
    let started = Instant::now();
    let (http_port, ws_port) = loop {
      let ports = logs(&log).iter().find_map(|line| {
        let fields = &line["fields"];
        (fields["message"] == "Argus serve listening").then(|| {
          (
            fields["port"].as_u64().unwrap() as u16,
            fields["ws_port"].as_u64().unwrap() as u16,
          )
        })
      });
      if let Some(ports) = ports {
        break ports;
      }
      assert!(
        started.elapsed() < Duration::from_secs(20),
        "serve did not start"
      );
      thread::sleep(Duration::from_millis(20));
    };
    Self {
      child,
      log,
      ws_port,
      http_port,
      _dir: dir,
    }
  }

  fn signal(&self, signal: i32) {
    assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
  }

  fn wait(&mut self, within: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
      if let Some(status) = self.child.try_wait().unwrap() {
        return status;
      }
      assert!(
        started.elapsed() < within,
        "serve did not exit within {within:?}: {}",
        fs::read_to_string(&self.log).unwrap_or_default()
      );
      thread::sleep(Duration::from_millis(10));
    }
  }

  fn phase(&self, name: &str) -> Option<Value> {
    logs(&self.log)
      .into_iter()
      .find(|line| line["fields"]["phase"] == name)
      .map(|line| line["fields"].clone())
  }
}

type Client = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

fn connect(port: u16) -> Client {
  let (socket, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/")).unwrap();
  match socket.get_ref() {
    tungstenite::stream::MaybeTlsStream::Plain(stream) => {
      stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    }
    _ => unreachable!(),
  }
  socket
}

#[test]
fn sigterm_and_sigint_close_every_websocket_with_1001_and_exit_zero() {
  for signal in [libc::SIGTERM, libc::SIGINT] {
    let mut serve = Serve::start("", &[]);
    let mut clients: Vec<_> = (0..3).map(|_| connect(serve.ws_port)).collect();
    let signalled = Instant::now();
    serve.signal(signal);
    for client in &mut clients {
      match client.read().expect("a close frame, not a reset") {
        Message::Close(Some(frame)) => {
          assert_eq!(frame.code, CloseCode::Away, "signal {signal}");
          assert_eq!(frame.reason, "server shutting down");
        }
        other => panic!("signal {signal}: expected a close, got {other:?}"),
      }
    }
    let status = serve.wait(Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "signal {signal}");
    assert!(signalled.elapsed() < Duration::from_secs(20));
    assert!(serve.phase("shutdown_started").is_some());
    let finished = serve.phase("shutdown_finished").expect("fixed finish log");
    assert_eq!(finished["active"], 0);
    // The listeners are gone.
    assert!(TcpStream::connect(("127.0.0.1", serve.http_port)).is_err());
    assert!(TcpStream::connect(("127.0.0.1", serve.ws_port)).is_err());
  }
}

#[test]
fn an_idle_serve_exits_quickly_on_sigterm() {
  let mut serve = Serve::start("", &[]);
  let signalled = Instant::now();
  serve.signal(libc::SIGTERM);
  assert_eq!(serve.wait(Duration::from_secs(10)).code(), Some(0));
  assert!(signalled.elapsed() < Duration::from_secs(5));
}

#[test]
#[cfg(debug_assertions)]
fn something_that_outlives_the_bound_exits_one_with_a_fixed_reason() {
  let mut serve = Serve::start("shutdown_seconds = 1", &[("ARGUS_TEST_SERVE_STUCK", "1")]);
  let signalled = Instant::now();
  serve.signal(libc::SIGTERM);
  let status = serve.wait(Duration::from_secs(20));
  assert_eq!(status.code(), Some(1));
  assert!(signalled.elapsed() >= Duration::from_secs(1));
  assert!(
    signalled.elapsed() < Duration::from_secs(10),
    "the bound is enforced"
  );
  let timeout = serve.phase("shutdown_timeout").expect("fixed reason");
  assert_eq!(timeout["reason"], "bound_exceeded");
  assert_eq!(timeout["active"], 1);
}

#[test]
#[cfg(debug_assertions)]
fn a_signal_right_after_the_readiness_line_is_handled_gracefully() {
  // The test holds serve between its readiness line and the first poll of any signal future, so a
  // signal that arrives there is only caught when the handlers were registered before the
  // listeners were advertised.
  for signal in [libc::SIGTERM, libc::SIGINT] {
    let mut serve = Serve::start("", &[("ARGUS_TEST_SERVE_STARTUP_DELAY_MS", "1500")]);
    serve.signal(signal);
    let status = serve.wait(Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "signal {signal}: {status:?}");
    assert!(serve.phase("shutdown_started").is_some(), "signal {signal}");
    assert!(
      serve.phase("shutdown_finished").is_some(),
      "signal {signal}"
    );
  }
}
