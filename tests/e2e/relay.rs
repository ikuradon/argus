use std::{
  collections::BTreeSet,
  fs,
  io::{self, Write},
  net::{SocketAddr, TcpListener, TcpStream},
  path::{Path, PathBuf},
  process::{Command, Output, Stdio},
  time::Duration,
};

use argus_nostr::{Event, EventId};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, client};

use super::wait;

const IMAGE: &str = "argus-e2e-strfry:4cd3cf6";
pub type Socket = WebSocket<TcpStream>;

fn docker() -> Command {
  let mut command = Command::new("timeout");
  command.args(["--kill-after=2s", "30s", "docker"]);
  command
}

fn checked(output: Output) -> String {
  assert!(
    output.status.success(),
    "docker exited {:?}: {}",
    output.status.code(),
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).unwrap()
}

pub fn dial(addr: SocketAddr) -> anyhow::Result<Socket> {
  let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
  tcp.set_nodelay(true)?;
  tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
  tcp.set_write_timeout(Some(Duration::from_secs(2)))?;
  client(format!("ws://{addr}"), tcp)
    .map(|(socket, _)| socket)
    .map_err(|error| anyhow::anyhow!("{error}"))
}

pub fn send(socket: &mut Socket, frame: Value) {
  socket.send(Message::text(frame.to_string())).unwrap();
}

pub fn recv(socket: &mut Socket) -> Value {
  loop {
    match socket.read().unwrap() {
      Message::Text(frame) => {
        let frame: Value = serde_json::from_str(&frame).unwrap();
        if frame[0] != "AUTH" {
          return frame;
        }
      }
      Message::Close(frame) => panic!("unexpected relay close {frame:?}"),
      _ => {}
    }
  }
}

/// strfry's event, tag-count and WebSocket message limits. The default config of the image has
/// smaller ones.
#[derive(Clone, Copy)]
pub struct RelaySizes {
  pub max_event_bytes: usize,
  pub max_tags: usize,
  pub max_payload_bytes: usize,
}

pub struct Relay {
  name: String,
  pub probe: PathBuf,
  pub addr: SocketAddr,
}

#[derive(Debug)]
pub struct LmdbSample {
  pub bytes: u64,
  pub unavailable: u64,
  pub oldest_reader: Option<u64>,
  pub latest: u64,
}

pub struct ReaderGate<'a>(&'a Path);

impl ReaderGate<'_> {
  pub fn active(&self) -> u64 {
    wait("strfry NEG cursor has an active LMDB reader", || {
      fs::read_to_string(self.0.join("reader"))
        .ok()
        .map(|s| s.trim().parse().unwrap())
    })
  }
}

impl Drop for ReaderGate<'_> {
  fn drop(&mut self) {
    fs::write(self.0.join("release"), []).unwrap();
  }
}

impl Relay {
  pub fn with_req_limit(
    root: &Path,
    slot: &str,
    count_limit: usize,
    neg_limit: usize,
    req_limit: usize,
    sizes: Option<RelaySizes>,
  ) -> Self {
    let (event_size, payload_size) = sizes.map_or_else(Default::default, |sizes| {
      (
        format!(
          "maxEventSize = {}\n    maxNumTags = {}",
          sizes.max_event_bytes, sizes.max_tags
        ),
        format!("maxWebsocketPayloadSize = {}", sizes.max_payload_bytes),
      )
    });
    let name = format!(
      "argus-e2e-{}-{slot}",
      root.file_name().unwrap().to_string_lossy()
    );
    let config = root.join(format!("{slot}.conf"));
    fs::write(
      &config,
      format!(
        r#"db = "/tmp/argus-db/"
dbParams {{
    mapsize = 1073741824
}}
events {{
    rejectEventsNewerThanSeconds = 86400
    {event_size}
}}
relay {{
    bind = "0.0.0.0"
    nofiles = 4096
    autoPingSeconds = 0
    {payload_size}
    auth {{
        enabled = false
    }}
    maxFilterLimit = {req_limit}
    maxFilterLimitCount = {count_limit}
    numThreads {{
        ingester = 1
        reqWorker = 1
        reqMonitor = 1
        negentropy = 1
    }}
    negentropy {{
        enabled = true
        maxSyncEvents = {neg_limit}
    }}
}}
"#
      ),
    )
    .unwrap();
    let probe = root.join(format!("{slot}-lmdb"));
    fs::create_dir(&probe).unwrap();
    for attempt in 0..5 {
      let mut relay = Self {
        name: format!("{name}-{attempt}"),
        probe: probe.clone(),
        addr: "127.0.0.1:0".parse().unwrap(),
      };
      let result = relay.launch(&config, "127.0.0.1::7777");
      if !result.status.success() && bind_conflict(&result) {
        relay.remove_failed();
        continue;
      }
      checked(result);
      relay.resolve_address();
      return relay;
    }
    panic!("Docker dynamic port bind failed five times for {name}");
  }

  fn launch(&self, config: &Path, publish: &str) -> Output {
    let run = std::env::var("ARGUS_E2E_RUN_ID").unwrap_or_else(|_| self.name.clone());
    docker()
      .args([
        "run",
        "--detach",
        "--name",
        &self.name,
        "--label",
        "org.argus.fixture=s2b",
        "--label",
        &format!("org.argus.e2e.run={run}"),
        "--log-driver",
        "none",
        "--publish",
        publish,
        "--mount",
      ])
      .arg(format!(
        "type=bind,src={},dst=/app/strfry.conf,readonly",
        config.display()
      ))
      .arg("--mount")
      .arg(format!(
        "type=bind,src={},dst=/fixture",
        self.probe.display()
      ))
      .args([
        "--entrypoint",
        "/bin/sh",
        IMAGE,
        "-ec",
        "mkdir /tmp/argus-db; LD_PRELOAD=/usr/local/lib/argus-lmdb.so exec /app/strfry relay",
      ])
      .output()
      .unwrap()
  }

  /// Docker can leave a Created container on bind failure.
  fn remove_failed(mut self) {
    self.remove_and_verify();
    self.name.clear();
  }

  fn remove_and_verify(&self) {
    let _ = docker().args(["rm", "-f", &self.name]).output().unwrap();
    let output = checked(
      docker()
        .args(["ps", "-aq", "--filter", &format!("name=^/{}$", self.name)])
        .output()
        .unwrap(),
    );
    assert!(
      output.trim().is_empty(),
      "container {} survived cleanup",
      self.name
    );
  }

  pub fn verify_bind_failure_cleanup(&self, root: &Path) {
    let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let probe = root.join("failed-side-lmdb");
    fs::create_dir(&probe).unwrap();
    let peer = Self {
      name: format!("{}-failed-side", self.name),
      probe,
      addr: self.addr,
    };
    let config = root.join("relay-a.conf");
    let failed = peer.launch(&config, &format!("{}:7777", occupied.local_addr().unwrap()));
    assert!(
      bind_conflict(&failed),
      "expected Docker bind error: {failed:?}"
    );
    peer.remove_failed();
    self.socket();
  }

  fn resolve_address(&mut self) {
    let binding = checked(
      docker()
        .args(["port", &self.name, "7777/tcp"])
        .output()
        .unwrap(),
    );
    self.addr = binding.trim().parse().unwrap();
    wait("strfry WebSocket handshake", || dial(self.addr).ok());
  }

  pub fn socket(&self) -> Socket {
    let socket = dial(self.addr).unwrap();
    socket
      .get_ref()
      .set_read_timeout(Some(Duration::from_secs(5)))
      .unwrap();
    socket
  }

  pub fn hold_neg_reader(&self) -> ReaderGate<'_> {
    fs::write(self.probe.join("armed"), []).unwrap();
    ReaderGate(&self.probe)
  }

  pub fn pause(&self) -> Paused<'_> {
    checked(docker().args(["pause", &self.name]).output().unwrap());
    let paused = Paused(self);
    let state = checked(
      docker()
        .args(["inspect", "--format", "{{.State.Paused}}", &self.name])
        .output()
        .unwrap(),
    );
    assert_eq!(state.trim(), "true");
    paused
  }

  pub fn publish(socket: &mut Socket, event: &Event) {
    send(socket, json!(["EVENT", event]));
    let ack = recv(socket);
    assert_eq!(ack[0], "OK");
    assert_eq!(ack[1], json!(event.id));
    assert_eq!(ack[2], true, "{ack}");
  }

  pub fn delete(&self, ids: &[EventId]) {
    self.strfry(&["delete", "--filter", &json!({"ids": ids}).to_string()]);
  }

  /// The CLI reads the full set, independently of WebSocket REQ/COUNT limits.
  pub fn ids(&self, kinds: &[u16]) -> BTreeSet<EventId> {
    self
      .strfry(&["scan", &json!({"kinds": kinds}).to_string()])
      .lines()
      .map(|line| serde_json::from_str::<Event>(line).unwrap().id)
      .collect()
  }

  pub fn import(&self, events: &[Event], verify: bool) {
    let lines = events
      .iter()
      .map(|event| serde_json::to_string(event).unwrap());
    self.import_lines(lines, verify);
  }

  /// Import one event as written, so a test can store one that does not decode as an `Event`.
  pub fn import_raw(&self, event: &Value, verify: bool) {
    self.import_lines([event.to_string()], verify);
  }

  fn import_lines(&self, lines: impl IntoIterator<Item = String>, verify: bool) {
    let mut cmd = docker();
    cmd.args(["exec", "-i", &self.name, "/app/strfry", "import"]);
    if !verify {
      cmd.arg("--no-verify");
    }
    let mut cmd = cmd
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .unwrap();
    let write = (|| {
      let mut input = cmd.stdin.take().unwrap();
      for line in lines {
        input.write_all(line.as_bytes())?;
        input.write_all(b"\n")?;
      }
      Ok::<_, anyhow::Error>(())
    })();
    checked(cmd.wait_with_output().unwrap());
    write.unwrap();
  }

  fn strfry(&self, args: &[&str]) -> String {
    checked(
      docker()
        .args(["exec", &self.name, "/app/strfry"])
        .args(args)
        .output()
        .unwrap(),
    )
  }

  pub fn lmdb(&self) -> LmdbSample {
    // mdb_stat prints the reader table before opening its own read transaction.
    let output = checked(
      docker()
        .args([
          "exec",
          &self.name,
          "/bin/sh",
          "-ec",
          "stat -c %s /tmp/argus-db/data.mdb; mdb_stat -e -r -ff /tmp/argus-db",
        ])
        .output()
        .unwrap(),
    );
    let mut lines = output.lines();
    let bytes = lines.next().unwrap().parse().unwrap();
    let mut latest = None;
    let mut oldest_reader = None;
    let mut free = Vec::new();
    let mut total_free = None;
    for line in lines {
      let parts: Vec<_> = line.split_whitespace().collect();
      match parts.as_slice() {
        [pid, _thread, txn] if pid.parse::<u64>().is_ok() => {
          if let Ok(txn) = txn.parse::<u64>() {
            oldest_reader = Some(oldest_reader.map_or(txn, |prev: u64| prev.min(txn)));
          }
        }
        ["Last", "transaction", "ID:", txn] => latest = Some(txn.parse::<u64>().unwrap()),
        ["Free", "pages:", pages] => total_free = Some(pages.parse::<u64>().unwrap()),
        ["Transaction", id, pages, "pages,", ..] => {
          let id = id.trim_end_matches(',').parse::<u64>().unwrap();
          let pages = pages.parse::<u64>().unwrap();
          free.push((id, pages));
        }
        _ => {}
      }
    }
    assert_eq!(
      total_free.unwrap(),
      free.iter().map(|(_, count)| count).sum::<u64>(),
      "mdb_stat freelist:\n{output}"
    );
    // LMDB never reuses a transaction's newly freed pages while a reader
    // could still see them. With no reader, the latest committed txn is
    // the initial cutoff for the next write transaction.
    let latest = latest.unwrap();
    let cutoff = oldest_reader.map_or(latest, |reader| reader.min(latest));
    let unavailable = free
      .iter()
      .filter(|(txn, _)| *txn >= cutoff)
      .map(|(_, pages)| pages)
      .sum();
    LmdbSample {
      bytes,
      unavailable,
      oldest_reader,
      latest,
    }
  }
}

fn bind_conflict(output: &Output) -> bool {
  let message = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
  output.status.code() == Some(125)
    && (message.contains("port is already allocated")
      || message.contains("bind") && message.contains("address already in use"))
}

impl Drop for Relay {
  fn drop(&mut self) {
    if self.name.is_empty() {
      return;
    }
    if std::thread::panicking() {
      let _ = docker().args(["rm", "-f", &self.name]).output();
    } else {
      self.remove_and_verify();
    }
  }
}

pub struct Paused<'a>(&'a Relay);

impl Drop for Paused<'_> {
  fn drop(&mut self) {
    let output = docker().args(["unpause", &self.0.name]).output();
    if !std::thread::panicking() {
      checked(output.unwrap());
    }
  }
}

pub fn idle(error: &tungstenite::Error) -> bool {
  matches!(
      error,
      tungstenite::Error::Io(error)
          if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
  )
}
