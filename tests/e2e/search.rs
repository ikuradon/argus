use std::{
  collections::{BTreeMap, HashSet},
  fs,
  io::Write,
  net::{SocketAddr, TcpStream},
  path::{Path, PathBuf},
  process::Command,
  sync::{Mutex, mpsc},
  thread,
  time::{Duration, Instant},
};

use super::*;
use tungstenite::protocol::{
  frame::Frame as WsFrame,
  frame::coding::{CloseCode, Data, OpCode},
};

#[path = "limits_capacity.rs"]
mod limits_capacity;

const C10_LIVE_LIMIT_SECONDS: f64 = 0.5;

struct Serve {
  name: String,
  addr: SocketAddr,
  ws_addr: SocketAddr,
  metrics: SocketAddr,
}

impl Drop for Serve {
  fn drop(&mut self) {
    if thread::panicking() {
      let output = Command::new("docker")
        .args(["logs", &self.name])
        .output()
        .unwrap();
      eprintln!(
        "serve stdout\n{}\nserve stderr\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
      );
    }
    if let Ok(status) = Command::new("docker")
      .args(["rm", "-f", &self.name])
      .output()
      && !status.status.success()
      && !String::from_utf8_lossy(&status.stderr).contains("No such container")
    {
      eprintln!(
        "could not remove serve fixture: {}",
        String::from_utf8_lossy(&status.stderr)
      );
    }
  }
}

impl Serve {
  fn start(root: &Path, snapshots: &Path, alias: &str, limits: &str) -> Self {
    Self::start_on(root, snapshots, alias, limits, None)
  }

  /// Start on the given `(http, ws, metrics)` ports, e.g. those of a serve that was just stopped.
  fn start_on(
    root: &Path,
    snapshots: &Path,
    alias: &str,
    limits: &str,
    ports: Option<(u16, u16, u16)>,
  ) -> Self {
    let (http_port, ws_port, metrics_port) = ports.unwrap_or((0, 0, 0));
    let identifier = tempfile::Builder::new()
      .prefix("serve-")
      .tempdir_in(root)
      .unwrap();
    let config = identifier.path().join("serve.toml");
    fs::write(
      &config,
      format!(
        r#"data_dir = "/view"
[serve]
listen = "127.0.0.1:{http_port}"
ws_listen = "127.0.0.1:{ws_port}"
metrics_listen = "127.0.0.1:{metrics_port}"
{limits}
"#
      ),
    )
    .unwrap();
    fs::set_permissions(&config, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let binary = std::env::var_os("ARGUS_S3_SERVE_BINARY").map_or_else(
      || PathBuf::from(env!("CARGO_BIN_EXE_argus")),
      |path| fs::canonicalize(path).unwrap(),
    );
    let name = format!(
      "argus-s3-{}",
      identifier.path().file_name().unwrap().to_str().unwrap()
    );
    let run = std::env::var("ARGUS_E2E_RUN_ID")
      .unwrap_or_else(|_| format!("manual-{}", std::process::id()));
    let glibc = Path::new("/usr/lib/x86_64-linux-gnu");
    assert!(glibc.join("ld-linux-x86-64.so.2").is_file());
    let bind =
      |path: &Path, target: &str| format!("type=bind,src={},dst={target},readonly", path.display());
    let output = Command::new("docker")
      .args([
        "run",
        "-d",
        "--rm",
        "--name",
        &name,
        "--label",
        &format!("org.argus.e2e.run={run}"),
        "--read-only",
        "--network",
        "host",
        "--cpus",
        "4",
        "--memory",
        "8g",
        "--memory-swap",
        "8g",
        "--ulimit",
        "nofile=16384:16384",
        "--user",
        "65534:65534",
        "--mount",
        &bind(snapshots, "/view/snapshots"),
        "--mount",
        &bind(&binary, "/usr/local/bin/argus"),
        "--mount",
        &bind(&config, "/serve.toml"),
        "--mount",
        &bind(glibc, "/hostlib"),
        "--entrypoint",
        "/hostlib/ld-linux-x86-64.so.2",
        "argus-e2e-strfry:4cd3cf6",
        "--library-path",
        "/hostlib",
        "/usr/local/bin/argus",
        "--config",
        "/serve.toml",
        alias,
      ])
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "{}: {}",
      output.status,
      String::from_utf8_lossy(&output.stderr)
    );
    let mut server = Self {
      name,
      addr: ([127, 0, 0, 1], 0).into(),
      ws_addr: ([127, 0, 0, 1], 0).into(),
      metrics: ([127, 0, 0, 1], 0).into(),
    };
    let (public, ws_port, metrics) = wait("serve readiness log", || {
      let output = Command::new("docker")
        .args(["logs", &server.name])
        .output()
        .unwrap();
      assert!(
        output.status.success(),
        "serve exited before ready: {}",
        String::from_utf8_lossy(&output.stderr)
      );
      String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
          let value: Value = serde_json::from_str(line).ok()?;
          let fields = &value["fields"];
          (fields["message"] == "Argus serve listening").then(|| {
            (
              fields["port"].as_u64().unwrap() as u16,
              fields["ws_port"].as_u64().unwrap() as u16,
              fields["metrics_port"].as_u64().unwrap() as u16,
            )
          })
        })
    });
    server.addr.set_port(public);
    server.ws_addr.set_port(ws_port);
    server.metrics.set_port(metrics);
    let details = Command::new("docker")
      .args(["inspect", &server.name])
      .output()
      .unwrap();
    let details: Value = serde_json::from_slice(&details.stdout).unwrap();
    let container = &details[0];
    assert_eq!(container["Config"]["User"], "65534:65534");
    assert_ne!(container["HostConfig"]["PidMode"], "host");
    assert_ne!(container["HostConfig"]["IpcMode"], "host");
    assert_eq!(container["HostConfig"]["ReadonlyRootfs"], true);
    let mounts = container["Mounts"].as_array().unwrap();
    assert_eq!(
      mounts
        .iter()
        .find(|mount| mount["Destination"] == "/view/snapshots")
        .unwrap()["RW"],
      false
    );
    server
  }

  fn metrics(&self) -> String {
    curl(self.metrics, "/metrics", &[]).1
  }

  fn ports(&self) -> (u16, u16, u16) {
    (self.addr.port(), self.ws_addr.port(), self.metrics.port())
  }

  /// Send SIGTERM like `docker stop` does and return the container's exit code.
  fn terminate(&self) -> i32 {
    use std::process::Stdio;
    // Wait first: the container is removed as soon as it exits.
    let waiter = Command::new("docker")
      .args(["wait", &self.name])
      .stdout(Stdio::piped())
      .spawn()
      .unwrap();
    let kill = Command::new("docker")
      .args(["kill", "--signal", "TERM", &self.name])
      .output()
      .unwrap();
    assert!(
      kill.status.success(),
      "{}",
      String::from_utf8_lossy(&kill.stderr)
    );
    let output = waiter.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout)
      .trim()
      .parse()
      .unwrap_or_else(|_| panic!("no exit code from docker wait: {output:?}"))
  }

  fn registered(&self, expected: u64) {
    wait("registered subscriptions", || {
      self
        .metrics()
        .lines()
        .any(|line| line == format!("argus_serve_registered_subscriptions {expected}"))
        .then_some(())
    });
  }

  fn search(&self, q: &str, limit: usize, cursor: Option<&Value>) -> (u16, Value) {
    let mut input = json!({"q":q,"limit":limit});
    if let Some(cursor) = cursor {
      input["cursor"] = cursor.clone();
    }
    let (code, body) = curl(
      self.addr,
      "/api/search",
      &[
        "-H",
        "Content-Type: application/json",
        "-d",
        &input.to_string(),
      ],
    );
    (
      code,
      serde_json::from_str(&body).unwrap_or_else(|_| panic!("invalid response: {code}, {body}")),
    )
  }

  fn ready(&self) {
    wait("first searchable reader", || {
      (self.search("kind:1", 1, None).0 == 200).then_some(())
    });
  }
}

fn curl(addr: SocketAddr, path: &str, args: &[&str]) -> (u16, String) {
  let output = Command::new("curl")
    .args([
      "--silent",
      "--show-error",
      "--noproxy",
      "*",
      "--max-time",
      "15",
      "-w",
      "\n%{http_code}",
    ])
    .args(args)
    .arg(format!("http://{addr}{path}"))
    .output()
    .unwrap();
  assert!(
    output.status.success(),
    "{}: {}",
    output.status,
    String::from_utf8_lossy(&output.stderr)
  );
  let payload = String::from_utf8(output.stdout).unwrap();
  let (body, status) = payload.rsplit_once('\n').unwrap();
  (status.parse().unwrap(), body.into())
}

fn post(signer: &Signer, now: u64, n: usize, tags: Vec<Vec<String>>) -> Event {
  let mut event = signer.event(1, now, n, tags);
  event.content = Sensitive::new(format!("sample synthetic {n}"));
  signer.sign(&mut event);
  event
}

fn initial(socket: &mut relay::Socket, subid: &str, filters: &[Value]) -> Vec<EventId> {
  let mut request = vec![json!("REQ"), json!(subid)];
  request.extend_from_slice(filters);
  send(socket, Value::Array(request));
  let mut result = Vec::new();
  loop {
    let frame = recv(socket);
    assert_eq!(frame[1], subid, "{frame}");
    if frame[0] == "EOSE" {
      break;
    }
    assert_eq!(frame[0], "EVENT", "{frame}");
    result.push(serde_json::from_value(frame[2]["id"].clone()).unwrap());
  }
  result
}

#[test]
fn s3_lifetime_simple_pool_replays_req_and_receives_a_new_publication() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    &env.data.join("snapshots"),
    "serve",
    "ws_max_lifetime=3\nrequests_per_minute=6000\nrequest_burst=1000",
  );
  serve.ready();
  let signer = Signer::new(7);
  let mut first = post(&signer, env.now, 1, vec![]);
  first.content = Sensitive::new("lifetime before reconnect".into());
  signer.sign(&mut first);
  let mut second = post(&signer, env.now, 2, vec![]);
  second.content = Sensitive::new("lifetime after reconnect".into());
  signer.sign(&mut second);
  let pending = env.spool(&[env.sourced(&first, "local-spool", env.now)]);
  wait("lifetime initial event published", || {
    (!pending.exists()
      && serve.search("lifetime", 1, None).1["hits"][0]["event"]["id"] == json!(first.id))
    .then_some(())
  });

  observe_simple_pool_replay(
    &serve,
    &first,
    &second,
    None,
    || {},
    || {
      env.spool(&[env.sourced(&second, "local-spool", env.now)]);
    },
  );
}

fn observe_simple_pool_replay(
  serve: &Serve,
  first: &Event,
  second: &Event,
  gap: Option<&Event>,
  initial: impl FnOnce(),
  replayed: impl FnOnce(),
) {
  observe_simple_pool(serve, first, second, gap, None, initial, replayed)
}

fn observe_simple_pool(
  serve: &Serve,
  first: &Event,
  second: &Event,
  gap: Option<&Event>,
  mode: Option<&str>,
  initial: impl FnOnce(),
  replayed: impl FnOnce(),
) {
  use std::io::{BufRead, BufReader};
  use std::process::Stdio;

  let dependencies = std::env::var_os("ARGUS_E2E_NOSTR_CLIENT")
    .expect("run through just e2e so the pinned SimplePool is installed");
  let client =
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/e2e/nostr-client/lifetime.mjs");
  let mut command = Command::new("node");
  command
    .arg(client)
    .arg(dependencies)
    .arg(format!("ws://{}", serve.ws_addr))
    .arg(json!(first.id).as_str().unwrap())
    .arg(json!(second.id).as_str().unwrap());
  if let Some(gap) = gap {
    command.args(["o1", json!(gap.id).as_str().unwrap()]);
  } else if let Some(mode) = mode {
    command.arg(mode);
  }
  let mut node = command.stdout(Stdio::piped()).spawn().unwrap();
  let stdout = node.stdout.take().unwrap();
  let (send_state, receive_state) = mpsc::channel();
  let read = thread::spawn(move || {
    for line in BufReader::new(stdout).lines() {
      if send_state.send(line.unwrap()).is_err() {
        break;
      }
    }
  });
  let observe = |state| {
    receive_state
      .recv_timeout(Duration::from_secs(22))
      .map_err(|_| format!("SimplePool did not reach {state}"))
      .and_then(|actual| {
        if actual == state {
          Ok(())
        } else {
          Err(format!("SimplePool reported {actual}, expected {state}"))
        }
      })
  };
  let result = observe("initial")
    .and_then(|()| {
      initial();
      observe("replayed")
    })
    .and_then(|()| {
      replayed();
      observe("delivered")
    });
  if result.is_err() {
    let _ = node.kill();
  }
  let status = node.wait().unwrap();
  read.join().unwrap();
  result.unwrap();
  assert!(status.success());
}

#[test]
fn s3r_serve_restart_closes_with_1001_and_simple_pool_resubscribes_on_the_new_serve() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let limits = "requests_per_minute=6000\nrequest_burst=1000";
  let serve = Serve::start(env.root(), &env.data.join("snapshots"), "serve", limits);
  serve.ready();
  let signer = Signer::new(7);
  let mut first = post(&signer, env.now, 1, vec![]);
  first.content = Sensitive::new("lifetime before restart".into());
  signer.sign(&mut first);
  let mut second = post(&signer, env.now, 2, vec![]);
  second.content = Sensitive::new("lifetime after restart".into());
  signer.sign(&mut second);
  let pending = env.spool(&[env.sourced(&first, "local-spool", env.now)]);
  wait("restart initial event published", || {
    (!pending.exists()
      && serve.search("lifetime", 1, None).1["hits"][0]["event"]["id"] == json!(first.id))
    .then_some(())
  });

  let ports = serve.ports();
  let restarted = Mutex::new(None);
  observe_simple_pool(
    &serve,
    &first,
    &second,
    None,
    Some("restart"),
    || {
      let started = Instant::now();
      assert_eq!(serve.terminate(), 0, "serve exits 0 on SIGTERM");
      assert!(started.elapsed() < Duration::from_secs(25));
      let next = Serve::start_on(
        env.root(),
        &env.data.join("snapshots"),
        "serve",
        limits,
        Some(ports),
      );
      assert_eq!(next.ports(), ports);
      *restarted.lock().unwrap() = Some(next);
    },
    || {
      env.spool(&[env.sourced(&second, "local-spool", env.now)]);
    },
  );
  drop(restarted);
}

#[test]
fn s3_o1_simple_pool_replays_and_the_gap_is_searchable() {
  use argus_index::{CommitPayload, Fields};
  use argus_rules::IndexedEvent;
  use std::os::unix::fs::PermissionsExt;
  use tantivy::{Document, Index, TantivyDocument, merge_policy::NoMergePolicy};

  let root = tempfile::tempdir_in(std::env::var_os("ARGUS_E2E_RUN_DIR").unwrap()).unwrap();
  let snapshots = root.path().join("snapshots");
  fs::create_dir(&snapshots).unwrap();
  let signer = Signer::new(7);
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap()
    .as_secs();
  let event = |n, suffix| {
    let mut event = post(&signer, now, n, vec![]);
    event.content = Sensitive::new(format!("lifetime {suffix}"));
    signer.sign(&mut event);
    event
  };
  let first = event(1, "first");
  let gap = event(2, "gapissue");
  let second = event(3, "second");
  let fields = Fields::default();
  let publish = |batch: u64, events: &[(&Event, bool)]| {
    let path = snapshots.join(batch.to_string());
    fs::create_dir(&path).unwrap();
    let index = Index::create_in_dir(&path, fields.schema.clone()).unwrap();
    fields.register(&index).unwrap();
    let mut writer = index
      .writer_with_num_threads::<TantivyDocument>(1, 15_000_000)
      .unwrap();
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for (i, (event, broken)) in events.iter().enumerate() {
      let seq = (i + 1) as u64;
      let full = fields
        .document(
          &IndexedEvent {
            event: (*event).clone(),
            sources: [Sensitive::new("fixture".to_string())].into(),
            judge_version: 1,
            annotations: Default::default(),
          },
          seq,
          seq,
        )
        .unwrap()
        .into_tantivy_document();
      let mut doc = TantivyDocument::default();
      for (field, value) in full.field_values() {
        if !broken || field != fields.raw {
          doc.add_field_value(field, value);
        }
      }
      writer.add_document(doc).unwrap();
    }
    let payload = CommitPayload {
      batch,
      max_seq: events.len() as u64,
      store_id: Some("simple-pool-o1-fixture".to_string()),
      ..CommitPayload::default()
    };
    let mut commit = writer.prepare_commit().unwrap();
    commit.set_payload(&serde_json::to_string(&payload).unwrap());
    commit.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    for file in ["meta.json", ".managed.json"] {
      fs::set_permissions(path.join(file), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let pending = snapshots.join("CURRENT.next");
    fs::write(&pending, format!("{batch}\n")).unwrap();
    fs::rename(pending, snapshots.join("CURRENT")).unwrap();
  };
  publish(1, &[(&first, false)]);
  let serve = Serve::start(root.path(), &snapshots, "serve", "live_park_max=1");
  serve.ready();
  observe_simple_pool_replay(
    &serve,
    &first,
    &second,
    Some(&gap),
    || publish(2, &[(&first, false), (&gap, true)]),
    || {
      publish(3, &[(&first, false), (&gap, false), (&second, false)]);
      wait("gap available using HTTP search", || {
        let (status, found) = serve.search("gapissue", 20, None);
        (status == 200 && found["hits"][0]["event"]["id"] == json!(gap.id)).then_some(())
      });
    },
  );
}

#[test]
fn s3_read_only_wire_and_cursor_use_real_ingest_and_serve_processes() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let snapshots = env.data.join("snapshots");
  let serve = Serve::start(
    env.root(),
    &snapshots,
    "pythia",
    "requests_per_minute = 6000\nrequest_burst = 1000",
  );
  serve.ready();
  let signer = Signer::new(7);
  let protected = post(
    &signer,
    env.now - 30,
    300,
    vec![
      vec!["-".into()],
      vec!["t".into(), "raw".into(), "something".into()],
    ],
  );
  let mut targets = vec![protected.clone()];
  targets.extend((0..205).map(|n| post(&signer, env.now - 30, n, vec![])));
  let mut disallowed: Vec<_> = [4, 5, 1059, 65535]
    .into_iter()
    .map(|kind| {
      let mut event = post(&signer, env.now - 30, kind.into(), vec![]);
      event.kind = kind;
      signer.sign(&mut event);
      event
    })
    .collect();
  let expired = post(
    &signer,
    env.now - 30,
    999,
    vec![vec!["expiration".into(), (env.now - 1).to_string()]],
  );
  disallowed.push(expired);
  let records: Vec<_> = targets
    .iter()
    .chain(&disallowed)
    .map(|event| env.sourced(event, "local-spool", env.now))
    .collect();
  let pending = env.spool(&records);
  wait("wire fixture index committed", || {
    (!pending.exists()).then_some(())
  });
  let expected: Vec<_> = ids(&targets).into_iter().collect();
  let mut socket = dial(serve.ws_addr).unwrap();
  wait("second searchable reader adopted", || {
    let result = serve.search("kind:1", 100, None);
    (result.0 == 200 && result.1["hits"].as_array()?.len() == 100).then_some(())
  });
  let (status, info) = curl(
    serve.addr,
    "/",
    &["-H", "Accept: text/html, application/nostr+json;q=0.5"],
  );
  assert_eq!(status, 200);
  let info: Value = serde_json::from_str(&info).unwrap();
  assert_eq!(info["supported_nips"], json!([1, 11, 45, 50]));
  assert_eq!(info["limitation"]["max_limit"], 100);
  assert_eq!(info["limitation"]["max_message_length"], 524288);
  // Without NIP-11 in Accept the same URL is the embedded WebUI (or its stub), never NIP-11 JSON.
  let (status, page) = curl(
    serve.addr,
    "/",
    &["-H", "Accept: application/nostr+json;q=0, */*"],
  );
  assert_eq!(status, 200);
  assert!(page.contains("<html"), "{page}");
  assert!(serde_json::from_str::<Value>(&page).is_err());
  assert_eq!(curl(serve.addr, "/assets/missing.js", &[]).0, 404);
  assert_eq!(curl(serve.addr, "/index.html", &[]).0, 404);
  assert_eq!(curl(serve.addr, "/", &["-X", "OPTIONS"]).0, 204);
  assert_eq!(curl(serve.addr, "/", &["-H", "Upgrade: websocket"]).0, 400);
  assert_eq!(curl(serve.addr, "/metrics", &[]).0, 404);

  let fixtures: Value = serde_json::from_str(include_str!("../nip50/wire.json")).unwrap();
  for check in fixtures.as_array().unwrap() {
    if let Some(raw) = check["raw"].as_str() {
      socket.send(Message::Text(raw.into())).unwrap();
    } else {
      send(&mut socket, check["input"].clone());
    }
    assert_eq!(recv(&mut socket), check["response"]);
    if let Some(completion) = check.get("completion") {
      assert_eq!(&recv(&mut socket), completion);
    }
  }
  send(&mut socket, json!(["EVENT", protected]));
  assert_eq!(
    recv(&mut socket),
    json!(["OK", protected.id, false, "blocked: read-only"])
  );
  send(&mut socket, json!(["AUTH", protected]));
  send(&mut socket, json!(["COUNT", "sentinel", {}]));
  assert_eq!(
    recv(&mut socket),
    json!(["CLOSED", "sentinel", "unsupported: COUNT"])
  );

  let got = initial(
    &mut socket,
    "limit",
    &[json!({"search":"kind:1 live:true"})],
  );
  assert_eq!(got, expected[..20]);
  for limit in [0, 1, 99, 100, 101] {
    assert_eq!(
      initial(
        &mut socket,
        "limit",
        &[json!({"search":"kind:1 live:true","limit":limit})]
      ),
      expected[..limit.min(100)]
    );
  }
  assert_eq!(
    initial(
      &mut socket,
      "tag",
      &[
        json!({"search":"sample live:true","#t":["raw"],"since":protected.created_at,"until":protected.created_at})
      ]
    ),
    [protected.id]
  );
  assert_eq!(
    initial(
      &mut socket,
      "tag",
      &[json!({"search":"sample live:true","#t":[]})]
    ),
    []
  );
  assert_eq!(
    initial(
      &mut socket,
      "filter-order",
      &[
        json!({"search":"kind:1 live:true","ids":[expected[2]],"limit":1}),
        json!({"search":"kind:1 live:true","limit":3}),
        json!({"search":"kind:1 live:true","limit":0}),
      ]
    ),
    [expected[2], expected[0], expected[1]]
  );
  assert_eq!(
    initial(
      &mut socket,
      "kinds",
      &[json!({"search":"sample live:true","kinds":[4,5,1059,65535]})]
    ),
    []
  );
  for q in ["kind:4 OR kind:5 OR kind:1059", "kind:65535"] {
    let (status, page) = serve.search(q, 20, None);
    assert_eq!(status, 200);
    assert_eq!(page["hits"], json!([]));
  }
  let mut actual = Vec::new();
  let mut token = Value::Null;
  for limit in [20, 100, 99] {
    let (status, page) = serve.search("kind:1", limit, (!token.is_null()).then_some(&token));
    assert_eq!(status, 200, "{page}");
    actual.extend(
      page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| serde_json::from_value::<EventId>(hit["event"]["id"].clone()).unwrap()),
    );
    token = page["next_cursor"].clone();
  }
  assert!(token.is_null());
  assert_eq!(actual, expected[..200]);
  let (status, page) = serve.search("kind:1", 1, None);
  assert_eq!(status, 200);
  let token = &page["next_cursor"];
  let wrong = serve.search("sample", 10, Some(token));
  assert_eq!(
    (wrong.0, wrong.1["code"].as_str()),
    (400, Some("invalid_cursor"))
  );
  let delete = signer.event(
    5,
    env.now,
    905,
    expected[1..200]
      .iter()
      .map(|id| vec!["e".into(), id.to_hex()])
      .collect(),
  );
  let pending = env.spool(&[env.sourced(&delete, "local-spool", env.now)]);
  wait("delete committed", || (!pending.exists()).then_some(()));
  wait("deletion adopted", || {
    let (status, page) = serve.search("kind:1", 10, None);
    (status == 200 && page["hits"].as_array()?.len() == 7).then_some(())
  });
  let (status, page) = serve.search("kind:1", 100, Some(token));
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"], json!([]));
  assert_eq!(page["next_cursor"], Value::Null);
  let copy_root = tempfile::Builder::new()
    .prefix("copied-")
    .tempdir_in(env.root())
    .unwrap();
  let copy = copy_root.path().join("snapshots");
  assert!(
    Command::new("cp")
      .arg("-a")
      .arg(snapshots)
      .arg(&copy)
      .status()
      .unwrap()
      .success()
  );
  ingest.kill();
  let copied = Serve::start(env.root(), &copy, "serve", "");
  copied.ready();
  assert_eq!(
    copied.search("kind:1", 1, None).1["hits"][0]["event"]["id"],
    json!(expected[0])
  );
  let expired = copied.search("kind:1", 1, Some(token));
  assert_eq!(
    (expired.0, expired.1["code"].as_str()),
    (409, Some("cursor_expired"))
  );
}

#[test]
fn s3_nip11_boundaries_backed_by_wire_and_http_ingress() {
  let env = Fixture::new(1, 500, 500);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    &env.data.join("snapshots"),
    "serve",
    "requests_per_minute = 6000\nrequest_burst = 1000",
  );
  serve.ready();
  let (_, doc) = curl(
    serve.addr,
    "/",
    &["-i", "-H", "Accept: application/nostr+json"],
  );
  assert!(doc.contains("\r\nvary: Accept\r\n"));
  assert!(doc.contains("\r\naccess-control-allow-origin: *\r\n"));
  assert!(doc.contains("\r\naccess-control-allow-headers: Accept, Content-Type\r\n"));
  assert!(doc.contains("\r\naccess-control-allow-methods: GET, OPTIONS\r\n"));
  let (_, body) = doc.split_once("\r\n\r\n").unwrap();
  let info: Value = serde_json::from_str(body).unwrap();
  let limits = &info["limitation"];
  let mut socket = dial(serve.ws_addr).unwrap();
  let sid_max = limits["max_subid_length"].as_u64().unwrap() as usize;
  assert!(
    initial(
      &mut socket,
      &"猫".repeat(sid_max),
      &[json!({"search":"kind:1 live:true","limit":0})]
    )
    .is_empty()
  );
  send(
    &mut socket,
    json!(["REQ","猫".repeat(sid_max+1),{"search":"kind:1 live:true"}]),
  );
  assert_eq!(recv(&mut socket)[0], "NOTICE");
  send(&mut socket, json!(["CLOSE", "猫".repeat(sid_max)]));
  let filter = json!({"search":"kind:1 live:true","limit":0});
  let max = limits["max_filters"].as_u64().unwrap() as usize;
  assert!(initial(&mut socket, "filters", &vec![filter.clone(); max]).is_empty());
  let mut request = vec![json!("REQ"), json!("filters")];
  request.extend(vec![filter.clone(); max + 1]);
  send(&mut socket, json!(request));
  assert_eq!(
    recv(&mut socket),
    json!(["CLOSED", "filters", "invalid: filter limit"])
  );
  let max = limits["max_subscriptions"].as_u64().unwrap() as usize;
  for number in 0..max {
    assert!(
      initial(
        &mut socket,
        &format!("sub-{number}"),
        std::slice::from_ref(&filter)
      )
      .is_empty()
    );
  }
  send(&mut socket, json!(["REQ", "too-many", filter]));
  assert_eq!(
    recv(&mut socket),
    json!(["CLOSED", "too-many", "error: connection subscription limit"])
  );
  send(&mut socket, json!(["CLOSE", "sub-0"]));
  assert!(initial(&mut socket, "replacement", std::slice::from_ref(&filter)).is_empty());
  let bytes = limits["max_message_length"].as_u64().unwrap() as usize;
  for size in [bytes - 1, bytes, bytes + 1] {
    let mut control = dial(serve.ws_addr).unwrap();
    let mut frame = br#"["COUNT","fragment",{}]"#.to_vec();
    frame.resize(size, b' ');
    let split = frame.split_off(size / 2);
    control
      .send(Message::Frame(WsFrame::message(
        frame,
        OpCode::Data(Data::Text),
        false,
      )))
      .unwrap();
    control
      .send(Message::Frame(WsFrame::message(
        split,
        OpCode::Data(Data::Continue),
        true,
      )))
      .unwrap();
    if size > bytes {
      let Message::Close(Some(frame)) = control.read().unwrap() else {
        panic!("oversize frame was not closed")
      };
      assert_eq!(frame.code, CloseCode::Size);
    } else {
      assert_eq!(
        recv(&mut control),
        json!(["CLOSED", "fragment", "unsupported: COUNT"])
      );
    }
  }
  assert_eq!(
    curl(
      serve.addr,
      "/api/search",
      &[
        "-H",
        "Content-Type: application/json",
        "-d",
        &" ".repeat(16385)
      ]
    )
    .0,
    413
  );
  assert_eq!(
    curl(
      serve.addr,
      "/api/search",
      &[
        "-H",
        "Content-Type: application/json; charset=ascii",
        "-d",
        "{}"
      ]
    )
    .0,
    415
  );
  assert_eq!(
    curl(
      serve.addr,
      "/api/query/parse",
      &[
        "-H",
        "Content-Type: application/json; charset=UTF-8",
        "-d",
        r#"{"q":"from:_@example.invalid since:2026-12-14"}"#
      ]
    )
    .0,
    200
  );
  let mut slow = TcpStream::connect(serve.addr).unwrap();
  slow.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
  slow.write_all(b"POST /api/search HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n").unwrap();
  use std::io::{BufRead, BufReader};
  let mut header = String::new();
  BufReader::new(slow).read_line(&mut header).unwrap();
  assert!(header.starts_with("HTTP/1.1 408"), "{header:?}");

  let mut fragmented = dial(serve.ws_addr).unwrap();
  fragmented
    .get_ref()
    .set_read_timeout(Some(Duration::from_secs(8)))
    .unwrap();
  fragmented
    .send(Message::Frame(WsFrame::message(
      br#"["REQ","fragmented","#.to_vec(),
      OpCode::Data(Data::Text),
      false,
    )))
    .unwrap();
  fragmented.send(Message::Ping(vec![42].into())).unwrap();
  assert_eq!(fragmented.read().unwrap(), Message::Pong(vec![42].into()));
  let Message::Close(Some(close)) = fragmented.read().unwrap() else {
    panic!("unfinished message survived the assembly deadline")
  };
  assert_eq!(close.code, CloseCode::Policy);

  let marker = "秘密_s3_検証_7a42";
  let mut secret = dial(serve.ws_addr).unwrap();
  send(
    &mut secret,
    json!(["REQ",marker,{"search":format!("{marker} OR")}]),
  );
  assert_eq!(
    recv(&mut secret),
    json!(["CLOSED", marker, "invalid: query syntax"])
  );
  let request = json!({"q":format!("from:{marker}@example.invalid")});
  assert_eq!(
    curl(
      serve.addr,
      "/api/query/parse",
      &[
        "-H",
        "Content-Type: application/json",
        "-d",
        &request.to_string()
      ]
    )
    .0,
    400
  );
  let output = Command::new("docker")
    .args(["logs", &serve.name])
    .output()
    .unwrap();
  assert!(output.status.success());
  for bytes in [&output.stdout, &output.stderr] {
    let logs = std::str::from_utf8(bytes).unwrap();
    assert!(!logs.contains(marker));
    assert!(!logs.contains("example.invalid"));
    assert!(!logs.contains("\\u79d8"));
  }
  let metrics = serve.metrics();
  assert!(!metrics.contains(marker));
  assert!(!metrics.contains("example.invalid"));
}

#[test]
fn s3_polling_delivers_live_while_spool_commits() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("batch_events = 250\nspool_batch_events = 100");
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(env.root(), &env.data.join("snapshots"), "serve", "");
  serve.ready();
  let signer = Signer::new(7);
  let expected: Vec<_> = (0..32)
    .map(|n| post(&signer, env.now - DAY, n, vec![]))
    .collect();
  let id_order = expected
    .iter()
    .enumerate()
    .map(|(i, event)| (event.id, i))
    .collect::<BTreeMap<_, _>>();
  let mut sub = dial(serve.ws_addr).unwrap();
  sub
    .get_ref()
    .set_read_timeout(Some(Duration::from_secs(10)))
    .unwrap();
  assert!(
    initial(
      &mut sub,
      "live",
      &[
        json!({"search":"sample live:true","limit":0}),
        json!({"search":"sample synthetic live:true","limit":0})
      ]
    )
    .is_empty()
  );
  serve.registered(1);
  ingest.send(json!({"op":"hold_writer"}));
  let pending = env.write_spool(|writer| {
    for n in 0..200_000 {
      let event = signer.event(1, env.now - DAY, 1000 + n, vec![]);
      serde_json::to_writer(&mut *writer, &env.sourced(&event, "local-spool", env.now)).unwrap();
      writeln!(writer).unwrap();
    }
  });
  let (advance, ready) = mpsc::sync_channel(0);
  let sent = Mutex::new(Vec::new());
  let received = Mutex::new(Vec::new());
  let base = env.current_generation().unwrap();
  let total_bytes = fs::metadata(&pending).unwrap().len();
  let published = Mutex::new(vec![None; expected.len()]);
  thread::scope(|scope| {
    let receive = scope.spawn(|| {
      for _ in 0..expected.len() {
        let frame = recv(&mut sub);
        let at = Instant::now();
        assert_eq!(frame[0], "EVENT", "{frame}");
        assert_eq!(frame[1], "live");
        let id = serde_json::from_value::<EventId>(frame[2]["id"].clone()).unwrap();
        assert!(id_order.contains_key(&id));
        received.lock().unwrap().push((id, at));
      }
    });
    let observe = scope.spawn(|| {
      let source = Sensitive::new("local-spool".into());
      let mut batch = base + 1;
      let mut observations = vec![None; expected.len()];
      let mut remaining = expected.len();
      while remaining != 0 {
        let snapshot = wait("C23 publication", || {
          (env.current_generation()? >= batch).then(|| env.generation(batch).unwrap())
        });
        let at = Instant::now();
        let offset = snapshot
          .payload
          .spool
          .get(&source)
          .map_or(0, |cursor| cursor.offset);
        for (index, event) in expected.iter().enumerate() {
          if observations[index].is_none() && snapshot.document(event.id).is_some() {
            assert!(offset < total_bytes);
            observations[index] = Some((batch, at, offset));
            remaining -= 1;
          }
        }
        if batch == base + 1 {
          assert!(
            observations[0].is_some(),
            "pending live event lost priority at first commit"
          );
        }
        batch += 1;
      }
      let first = observations[0].unwrap();
      assert!(
        observations
          .iter()
          .flatten()
          .any(|sample| sample.0 > first.0 && sample.2 > first.2)
      );
      *published.lock().unwrap() = observations;
    });
    let (env, expected, sends) = (&env, &expected, &sent);
    let send = scope.spawn(move || {
      let mut writer = env.a.relay.socket();
      for (i, event) in expected.iter().enumerate() {
        let at = Instant::now();
        Relay::publish(&mut writer, event);
        sends.lock().unwrap().push((at, Instant::now()));
        if i == 0 {
          ready.recv_timeout(Duration::from_secs(60)).unwrap();
        }
        thread::sleep(Duration::from_millis(10));
      }
    });
    ingest.logged(0, "live_input_pending", |event| event["source"] == A);
    ingest.send(json!({"op":"release_writer"}));
    wait(
      "first live admission published before continuing the burst",
      || {
        (env.current_generation()? > base).then(|| {
          env
            .generation(base + 1)
            .unwrap()
            .document(expected[0].id)
            .unwrap()
        })
      },
    );
    advance.send(()).unwrap();
    send.join().unwrap();
    receive.join().unwrap();
    observe.join().unwrap();
  });
  let sent = sent.into_inner().unwrap();
  let received = received.into_inner().unwrap();
  assert_eq!(
    received.iter().map(|(id, _)| *id).collect::<HashSet<_>>(),
    id_order.keys().copied().collect::<HashSet<_>>()
  );
  let mut end_to_end = Vec::new();
  let mut after_ack = Vec::new();
  for (id, received_at) in received {
    let (send, ack) = sent[id_order[&id]];
    end_to_end.push((received_at - send).as_secs_f64());
    after_ack.push(if received_at >= ack {
      (received_at - ack).as_secs_f64()
    } else {
      -(ack - received_at).as_secs_f64()
    });
  }
  let percentile = |values: &mut [f64]| {
    values.sort_by(f64::total_cmp);
    values[(values.len() * 95).div_ceil(100) - 1]
  };
  let sent_p95 = percentile(&mut end_to_end);
  let ack_p95 = percentile(&mut after_ack);
  let mut publish_latencies = Vec::new();
  for ((sent, _), seen) in sent.iter().zip(published.into_inner().unwrap()) {
    publish_latencies.push((seen.unwrap().1 - *sent).as_secs_f64());
  }
  let publish_p95 = percentile(&mut publish_latencies);
  assert!(
    pending.exists(),
    "backfill must still be pending after delivery"
  );
  let snapshot = env.snapshot().unwrap();
  let progress = snapshot.payload.spool[&Sensitive::new("local-spool".into())].offset;
  assert!(progress > 0 && snapshot.payload.batch > base);
  println!(
    "S3 C23 sent p95={sent_p95:.3}s ack p95={ack_p95:.3}s published p95={publish_p95:.3}s spool_offset={progress} generation={}",
    snapshot.payload.batch
  );
  assert!(sent_p95 <= 5.0);
  send(&mut sub, json!(["CLOSE", "live"]));
  serve.registered(0);
}

#[test]
fn s3_thousand_registered_subscriptions_receive_the_entire_burst() {
  if std::env::var_os("ARGUS_S3_FANOUT").is_none() {
    return;
  }
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    &env.data.join("snapshots"),
    "serve",
    // Model the measurement clients sharing loopback, with the same IP
    // byte allowance as the isolated fanout configuration.
    "requests_per_minute = 600000\nrequest_burst = 10000\n\
         ws_connections = 500\nws_connections_per_ip = 500\nhttp_connections = 12\n\
         subscription_memory_per_ip = 67108864",
  );
  serve.ready();
  let signer = Signer::new(7);
  let sample = || {
    let scrape = serve.metrics();
    let value = |name| {
      let key = format!("argus_serve_live_publication_{name} ");
      scrape
        .lines()
        .find_map(|line| line.strip_prefix(&key))
        .unwrap()
    };
    (
      value("batch").parse::<u64>().unwrap(),
      value("seq").parse::<u64>().unwrap(),
      value("state").parse::<u8>().unwrap(),
      value("samples").parse::<u64>().unwrap(),
      value("seconds").parse::<f64>().unwrap(),
    )
  };
  let mut measurements = Vec::new();
  for (round, (unique, burst)) in [(false, 10), (true, 10), (false, 100), (true, 100)]
    .into_iter()
    .enumerate()
  {
    let mut sockets = Vec::new();
    for session in 0..500 {
      let mut socket = dial(serve.ws_addr).unwrap();
      for version in 0..2 {
        let query = if unique {
          format!("sample -absent{}", session * 2 + version)
        } else {
          "sample".into()
        };
        assert!(
          initial(
            &mut socket,
            &version.to_string(),
            &[json!({"search":format!("{query} live:true"),"limit":0})]
          )
          .is_empty()
        );
      }
      sockets.push(socket);
    }
    serve.registered(1000);
    let (_, _, _, before, _) = sample();
    let events: Vec<_> = (0..burst)
      .map(|offset| post(&signer, env.now, 1_000_000 + round * 100 + offset, vec![]))
      .collect();
    let expected: HashSet<_> = events.iter().map(|event| event.id).collect();
    let base = env.snapshot().unwrap().payload;
    let path = env.spool(
      &events
        .iter()
        .map(|event| env.sourced(event, "local-spool", env.now))
        .collect::<Vec<_>>(),
    );
    let started = Instant::now();
    thread::scope(|scope| {
      for group in sockets.chunks_mut(16) {
        let expected = &expected;
        scope.spawn(move || {
          for socket in group {
            let mut seen = [HashSet::new(), HashSet::new()];
            for _ in 0..2 * burst {
              let frame = recv(socket);
              assert_eq!(frame[0], "EVENT", "{frame}");
              let sub = frame[1].as_str().unwrap().parse::<usize>().unwrap();
              let event = serde_json::from_value::<EventId>(frame[2]["id"].clone()).unwrap();
              assert!(seen[sub].insert(event), "duplicate admission");
            }
            assert_eq!(&seen[0], expected);
            assert_eq!(&seen[1], expected);
          }
        });
      }
    });
    let published = env.snapshot().unwrap();
    assert!(!path.exists());
    assert_eq!(published.payload.batch, base.batch + 1);
    assert_eq!(published.payload.max_seq, base.max_seq + burst as u64);
    assert!(expected.iter().all(|id| published.document(*id).is_some()));
    let (batch, seq, state, samples, seconds) = sample();
    assert_eq!(
      (batch, seq, state),
      (published.payload.batch, published.payload.max_seq, 2)
    );
    assert_eq!(samples, before + 1);
    assert!(seconds.is_finite() && seconds > 0.0);
    let elapsed = seconds * 1_000.0;
    let sample = json!({
        "match_and_enqueue_ms":elapsed,"distinct_conditions":unique,"new_events":burst,
        "deliveries":1000 * burst,"pacing":"setup completed before ingest",
        "delivery_seconds":started.elapsed().as_secs_f64(),
        "generation":published.payload.batch,
        "cpu_pressure":fs::read_to_string("/proc/pressure/cpu").unwrap(),
    });
    println!("S3 C10 {}", sample);
    measurements.push(sample);
    let marker = post(&signer, env.now, 1_001_000 + round, vec![]);
    let marker_path = env.spool(&[env.sourced(&marker, "local-spool", env.now)]);
    wait("fanout sentinel commit", || {
      (!marker_path.exists()).then_some(())
    });
    thread::scope(|scope| {
      for group in sockets.chunks_mut(16) {
        let marker_id = marker.id;
        scope.spawn(move || {
          for socket in group {
            let mut subscriptions = HashSet::new();
            for _ in 0..2 {
              let frame = recv(socket);
              assert_eq!(frame[0], "EVENT", "{frame}");
              assert_eq!(
                frame[2]["id"],
                json!(marker_id),
                "extra admission before sentinel"
              );
              assert!(subscriptions.insert(frame[1].as_str().unwrap().to_owned()));
            }
            assert_eq!(
              subscriptions,
              HashSet::from(["0".to_owned(), "1".to_owned()])
            );
          }
        });
      }
    });
    drop(sockets);
    serve.registered(0);
  }
  if let Some(path) = std::env::var_os("ARGUS_S3_FANOUT_RESULT") {
    fs::write(
      path,
      serde_json::to_string_pretty(&measurements).unwrap() + "\n",
    )
    .unwrap();
  }
  assert!(measurements.iter().all(
    |sample| sample["match_and_enqueue_ms"].as_f64().unwrap() <= C10_LIVE_LIMIT_SECONDS * 1000.0
  ));
}
