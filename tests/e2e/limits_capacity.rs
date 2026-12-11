use super::*;
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::{
  io::Read,
  net::Ipv4Addr,
  sync::{
    Arc, Barrier,
    atomic::{AtomicBool, Ordering},
  },
};
use tungstenite::{Message, client};

fn local_socket(target: SocketAddr, group: u8, ws: bool, slow: bool) -> TcpStream {
  let source = Ipv4Addr::new(127, if ws { 77 } else { 78 }, group, 1);
  bound_socket(target, source, slow)
}

fn bound_socket(target: SocketAddr, source: Ipv4Addr, slow: bool) -> TcpStream {
  assert!(target.ip().is_loopback());
  assert!(source.is_loopback());
  let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
  socket.bind(&SocketAddr::from((source, 0)).into()).unwrap();
  if slow {
    socket.set_recv_buffer_size(4096).unwrap();
  }
  socket
    .connect_timeout(&target.into(), Duration::from_secs(2))
    .unwrap();
  let stream = TcpStream::from(socket);
  stream.set_nodelay(true).unwrap();
  stream
    .set_read_timeout(Some(Duration::from_secs(10)))
    .unwrap();
  stream
    .set_write_timeout(Some(Duration::from_secs(5)))
    .unwrap();
  stream
}

fn value(scrape: &str, key: &str) -> f64 {
  scrape
    .lines()
    .find_map(|line| {
      let (name, value) = line.split_once(' ')?;
      (name == key).then(|| value.parse().unwrap())
    })
    .unwrap_or_else(|| panic!("missing metric {key}"))
}

fn docker_text(name: &str, script: &str) -> String {
  let output = Command::new("docker")
    .args(["exec", name, "sh", "-ec", script])
    .output()
    .unwrap();
  assert!(
    output.status.success(),
    "{}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).unwrap()
}

fn resources(serve: &Serve, stage: &str, minimum_fds: usize) -> (f64, f64) {
  let stat = docker_text(
    &serve.name,
    r#"
        cd /sys/fs/cgroup
        for key in memory.current memory.peak memory.max memory.swap.current memory.swap.max cpu.max; do
            printf '%s ' "$key"; cat "$key"
        done
        sed -nE '/^(anon|file|sock|kernel|slab|pagetables) /p' memory.stat
        cat memory.events
        cat memory.pressure
        awk '/Max open files/ {print "nofile", $4, $5}' /proc/1/limits
        printf 'fd '; ls /proc/1/fd | wc -l
    "#,
  );
  assert!(stat.contains("memory.max 8589934592\n"));
  assert!(stat.contains("memory.swap.current 0\n") && stat.contains("memory.swap.max 0\n"));
  assert!(stat.contains("cpu.max 400000 100000\n"));
  assert!(stat.contains("nofile 16384 16384\n"));
  for name in ["oom", "oom_kill"] {
    assert_eq!(value(&stat, name), 0.0);
  }
  assert!(value(&stat, "memory.current") <= (7 * 1024_u64.pow(3)) as f64);
  assert!(value(&stat, "memory.peak") <= (7 * 1024_u64.pow(3)) as f64);
  let fd = value(&stat, "fd") as usize;
  assert!((minimum_fds..=8192).contains(&fd), "{stage}: {stat}");
  let restart = Command::new("docker")
    .args(["inspect", "-f", "{{.RestartCount}}", &serve.name])
    .output()
    .unwrap();
  assert!(restart.status.success());
  assert_eq!(String::from_utf8(restart.stdout).unwrap().trim(), "0");
  let scrape = serve.metrics();
  let backing = value(&scrape, "argus_serve_work{resource=\"ws_backing_bytes\"}");
  let output = value(&scrape, "argus_serve_work{resource=\"ws_output_bytes\"}");
  let generation = value(&scrape, "argus_serve_live_publication_batch");
  let reader = value(&scrape, "argus_serve_reader_available");
  let registered = value(&scrape, "argus_serve_registered_subscriptions");
  assert_eq!(reader, 1.0);
  println!(
    "capacity {stage}: backing={backing} output={output} batch={generation} reader={reader} subscriptions={registered}\n{stat}"
  );
  (backing, output)
}

fn select_batch(snapshots: &Path, batch: u64) {
  let previous: u64 = fs::read_to_string(snapshots.join("CURRENT"))
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  let previous_dir = fs::File::open(snapshots.join(previous.to_string())).unwrap();
  previous_dir
    .set_modified(std::time::SystemTime::now())
    .unwrap();
  let next = snapshots.join("CURRENT.next");
  fs::write(&next, format!("{batch}\n")).unwrap();
  fs::rename(&next, snapshots.join("CURRENT")).unwrap();
}

fn wait_c10(serve: &Serve, requested: &Value) -> String {
  wait("capacity C10", || {
    let scrape = serve.metrics();
    let batch = value(&scrape, "argus_serve_live_publication_batch") as u64;
    let state = value(&scrape, "argus_serve_live_publication_state") as u64;
    (Some(batch) == requested["batch"].as_u64() && state != 1).then_some(scrape)
  })
}

fn report_c10(scrape: &str, requested: &Value) {
  let key = |suffix| value(scrape, &format!("argus_serve_live_publication_{suffix}"));
  assert_eq!(Some(key("seq") as u64), requested["seq"].as_u64());
  println!(
    "capacity C10 batch={} seconds={} http={} registration={} state={} incomplete={}",
    key("batch"),
    key("seconds"),
    key("http_in_flight"),
    key("registration_in_flight"),
    key("state"),
    key("incomplete_total")
  );
  assert_eq!(key("state"), 2.0);
  assert_eq!(key("incomplete_total"), 0.0);
  assert!(key("seconds") > 0.0 && key("seconds") <= C10_LIVE_LIMIT_SECONDS);
  assert!(key("http_in_flight") > 0.0);
  assert_eq!(
    value(
      scrape,
      "argus_serve_query_compiler_calls_total{path=\"live\"}"
    ),
    0.0
  );
}

fn assert_deliveries(ws: &mut relay::Socket, history: &HashSet<String>, ids: &HashSet<String>) {
  let mut eose = HashSet::new();
  let mut seen_history = HashSet::new();
  let mut seen = HashSet::new();
  let delayed = !history.is_empty();
  while seen.len() < 2 * ids.len() {
    let frame = recv(ws);
    let sub = frame[1].as_str().unwrap();
    assert!(sub == "0" || sub == "1");
    if delayed && frame[0] == "EOSE" {
      assert!(eose.insert(sub.to_owned()));
      continue;
    }
    assert_eq!(frame[0], "EVENT", "{frame}");
    let id = frame[2]["id"].as_str().unwrap();
    if delayed && !eose.contains(sub) {
      assert_eq!(sub, "0");
      assert!(history.contains(id) && seen_history.insert(id.to_owned()));
    } else {
      assert!(ids.contains(id) && seen.insert((sub.to_owned(), id.to_owned())));
    }
  }
  assert_eq!(&seen_history, history);
  send(ws, json!(["COUNT", "sentinel", {}]));
  assert_eq!(
    recv(ws),
    json!(["CLOSED", "sentinel", "unsupported: COUNT"])
  );
}

fn id_set(value: &Value) -> HashSet<String> {
  serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn s3_synchronized_simple_pool_replay_preserves_every_subscription() {
  use std::io::{BufRead, BufReader};
  use std::process::Stdio;

  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let before = post(&signer, env.now, 4003, vec![]);
  let after = post(&signer, env.now, 4004, vec![]);
  let prior = env.snapshot().unwrap().payload;
  env.spool(&[env.sourced(&before, "local-spool", env.now)]);
  wait("replay seed published", || {
    env
      .snapshot()
      .filter(|snapshot| snapshot.payload.batch > prior.batch)
      .map(|snapshot| snapshot.payload)
  });
  let snapshots = env.data.join("snapshots");
  let limits = "ws_connections=4096\nws_connections_per_ip=64\nmax_message_length=65536\n\
        max_total_subscriptions=1024\nmax_subscriptions_per_ip=512\nmax_subscriptions=8\n";
  let seed = Serve::start(
    env.root(),
    &snapshots,
    "serve",
    &format!("{limits}ws_max_lifetime=15\nrequests_per_minute=6000\nrequest_burst=1000"),
  );
  let target = Serve::start(
    env.root(),
    &snapshots,
    "serve",
    &format!("{limits}ws_max_lifetime=60\nrequests_per_minute=120\nrequest_burst=30"),
  );
  seed.ready();
  // Do not use an HTTP request out of the fresh target's client bucket
  // until the Node client is actually replaying.
  wait("fresh reader available", || {
    (value(&target.metrics(), "argus_serve_reader_available") == 1.0).then_some(())
  });
  let deps = std::env::var_os("ARGUS_E2E_NOSTR_CLIENT").expect("run through just e2e");
  let client =
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/e2e/nostr-client/replay.mjs");
  let mut node = Command::new("timeout")
    .args(["65s", "node"])
    .arg(client)
    .arg(deps)
    .arg(format!("ws://{}", seed.ws_addr))
    .arg(format!("ws://{}", target.ws_addr))
    .arg(format!("http://{}/api/search", target.addr))
    .arg(json!(before.id).as_str().unwrap())
    .arg(json!(after.id).as_str().unwrap())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
  let mut output = BufReader::new(node.stdout.take().unwrap()).lines();
  let sample = output.next().expect("missing replay measurements").unwrap();
  let sample: Value = serde_json::from_str(&sample).unwrap();
  println!("synchronized replay: {sample}");
  if sample["lost"] != 0 {
    assert!(!node.wait().unwrap().success());
    panic!("replayed subscriptions were lost");
  }
  target.registered(1024);
  let snapshot = env.snapshot().unwrap().payload;
  env.spool(&[env.sourced(&after, "local-spool", env.now)]);
  let result = output
    .next()
    .expect("missing delivery confirmation")
    .unwrap();
  assert!(node.wait().unwrap().success());
  assert_eq!(result, "delivered");
  let scrape = wait_c10(
    &target,
    &json!({"batch": snapshot.batch + 1, "seq": snapshot.max_seq + 1}),
  );
  let metric = |name| value(&scrape, &format!("argus_serve_live_publication_{name}"));
  assert_eq!(metric("state"), 2.0);
  assert_eq!(metric("samples"), 1.0);
  assert_eq!(metric("incomplete_total"), 0.0);
  let seconds = metric("seconds");
  assert!(
    seconds > 0.0 && seconds <= C10_LIVE_LIMIT_SECONDS,
    "C10 took {:.3} ms",
    seconds * 1000.0
  );
  println!(
    "synchronized replay: retained=1024 delivered=1024 C10_ms={:.3}",
    seconds * 1000.0
  );
}

#[test]
fn s3_lifetime_reconnect_burst_restores_the_public_subscription_cap() {
  const CONNECTIONS: usize = 128;
  const VERSIONS: usize = 8;
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    &env.data.join("snapshots"),
    "serve",
    "ws_max_lifetime=8\nws_connections=4096\nws_connections_per_ip=64\nmax_message_length=65536\n\
         max_total_subscriptions=1024\nmax_subscriptions_per_ip=512\nmax_subscriptions=8\n\
         requests_per_minute=120\nrequest_burst=30",
  );
  wait("lifetime reader ready", || {
    (value(&serve.metrics(), "argus_serve_reader_available") == 1.0).then_some(())
  });
  let register = || {
    let started = Instant::now();
    // Each pair shares a client IP. Upgrade the cohort as a burst, then
    // pace initial REQs separately to fit the four active workers.
    let mut sessions: Vec<_> = (0..CONNECTIONS)
      .map(|n| {
        client(
          format!("ws://{}", serve.ws_addr),
          local_socket(serve.ws_addr, (n / 2) as u8, true, false),
        )
        .unwrap()
        .0
      })
      .collect();
    let upgraded = started.elapsed();
    for (group, sockets) in sessions.chunks_mut(8).enumerate() {
      thread::scope(|scope| {
        for (offset, ws) in sockets.iter_mut().enumerate() {
          scope.spawn(move || {
                        let n = group * 8 + offset;
                        for sub in 0..VERSIONS {
                            assert!(
                                initial(
                                    ws,
                                    &sub.to_string(),
                                    &[json!({"search":format!("sample -absent{} live:true", n * VERSIONS + sub), "limit":0})]
                                )
                                .is_empty()
                            );
                        }
                    });
        }
      });
    }
    serve.registered((CONNECTIONS * VERSIONS) as u64);
    (sessions, upgraded, started.elapsed())
  };

  let (mut sessions, _, initial_time) = register();
  let expected = tungstenite::protocol::frame::coding::CloseCode::Away;
  let mut first_close = None;
  for ws in &mut sessions {
    let closed = ws.read().unwrap();
    assert!(
      matches!(&closed, Message::Close(Some(frame)) if frame.code == expected
                && frame.reason == "connection lifetime reached"),
      "{closed:?}"
    );
    first_close.get_or_insert_with(Instant::now);
  }
  let expiry_span = first_close.unwrap().elapsed();
  assert!(expiry_span < Duration::from_secs(3), "{expiry_span:?}");
  drop(sessions);
  serve.registered(0);
  assert_eq!(
    value(&serve.metrics(), "argus_serve_ws_lifetime_closed_total"),
    CONNECTIONS as f64
  );
  let (mut sessions, upgraded, recovered) = register();
  assert!(recovered < Duration::from_secs(3), "{recovered:?}");

  // The ordinary reconnects all fit the public per-IP rate. Excess
  // requests from one of the same clients still encounter its own bucket.
  assert!(!serve.metrics().contains("reason=\"rate_limited\""));
  let mut accepted = 0;
  for _ in 0..32 {
    let mut tcp = local_socket(serve.addr, 0, true, false);
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/nostr+json\r\nConnection: close\r\n\r\n").unwrap();
    let mut reply = String::new();
    tcp.read_to_string(&mut reply).unwrap();
    if reply.starts_with("HTTP/1.1 429 ") {
      break;
    }
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    accepted += 1;
  }
  assert!(accepted < 32, "the shared client IP was never rate limited");
  assert_eq!(serve.search("sample", 1, None).0, 200);
  serve.registered((CONNECTIONS * VERSIONS) as u64);

  let signer = Signer::new(7);
  let events = (0..10)
    .map(|n| post(&signer, env.now, 4000 + n, vec![]))
    .collect::<Vec<_>>();
  let expected = events.iter().map(|event| event.id).collect::<HashSet<_>>();
  let before = env.snapshot().unwrap().payload;
  env.spool(
    &events
      .iter()
      .map(|event| env.sourced(event, "local-spool", env.now))
      .collect::<Vec<_>>(),
  );
  thread::scope(|scope| {
    for group in sessions.chunks_mut(16) {
      let expected = &expected;
      scope.spawn(move || {
        for ws in group {
          let mut seen: [HashSet<_>; VERSIONS] = std::array::from_fn(|_| HashSet::new());
          for _ in 0..VERSIONS * expected.len() {
            let frame = recv(ws);
            assert_eq!(frame[0], "EVENT", "{frame}");
            let sub: usize = frame[1].as_str().unwrap().parse().unwrap();
            let event: EventId = serde_json::from_value(frame[2]["id"].clone()).unwrap();
            assert!(seen[sub].insert(event), "duplicate admission");
          }
          assert!(seen.iter().all(|ids| ids == expected));
        }
      });
    }
  });
  let scrape = wait_c10(
    &serve,
    &json!({"batch":before.batch + 1, "seq":before.max_seq + 10}),
  );
  let metric = |name| value(&scrape, &format!("argus_serve_live_publication_{name}"));
  assert_eq!(metric("state"), 2.0);
  assert_eq!(metric("samples"), 1.0);
  assert_eq!(metric("incomplete_total"), 0.0);
  let seconds = metric("seconds");
  assert!(seconds > 0.0 && seconds <= C10_LIVE_LIMIT_SECONDS);
  println!(
    "lifetime reconnect: connections={CONNECTIONS} subscriptions={} initial={initial_time:?} close_span={expiry_span:?} upgraded={upgraded:?} rejoined={recovered:?} same_ip_before_429={accepted} deliveries={} C10_ms={:.3}",
    CONNECTIONS * VERSIONS,
    CONNECTIONS * VERSIONS * expected.len(),
    seconds * 1000.0
  );
}

#[test]
fn limits_full_capacity() {
  let Some(work) = std::env::var_os("ARGUS_S3_CAPACITY_DIR").map(PathBuf::from) else {
    // Uses the explicit local 2-million-document fixture, like the mixed load run.
    return;
  };
  let snapshots = work.join("stress/snapshots");
  let changes: Value =
    serde_json::from_slice(&fs::read(work.join("switches.json")).unwrap()).unwrap();
  let requested = &changes[0];
  let history: HashSet<String> =
    serde_json::from_slice(&fs::read(work.join("capacity-history.json")).unwrap()).unwrap();
  let ids = id_set(&requested["ids"]);
  let bytes: u32 = std::env::var("ARGUS_S3_CAPACITY_TCP_BYTES")
    .unwrap()
    .parse()
    .unwrap();
  assert!(matches!(bytes, 32768 | 65536));
  let env = Fixture::new(1, 10_000, 10_000);
  let serve = Serve::start(
    env.root(),
    &snapshots,
    "serve",
    &format!(
      "http_connections=512\nhttp_connections_per_ip=64\nws_connections=4096\nws_connections_per_ip=64\n\
         max_total_subscriptions=1024\nmax_subscriptions_per_ip=512\nmax_subscriptions=8\nmax_message_length=65536\n\
         socket_buffer_bytes={bytes}\nrequests_per_minute=600000\nrequest_burst=10000"
    ),
  );
  wait("capacity reader ready", || {
    (value(&serve.metrics(), "argus_serve_reader_available") == 1.0).then_some(())
  });
  resources(&serve, "baseline", 9);
  let mut sessions = Vec::new();
  for n in 0..4096 {
    let (mut ws, _) = client(
      format!("ws://{}", serve.ws_addr),
      local_socket(serve.ws_addr, (n / 64) as u8, true, n < 16),
    )
    .unwrap();
    send(&mut ws, json!(["COUNT", "hello", {}]));
    assert_eq!(
      recv(&mut ws),
      json!(["CLOSED", "hello", "unsupported: COUNT"])
    );
    sessions.push(ws);
  }
  let (base, _) = resources(&serve, "idle-ws", 4105);
  assert_eq!(base, (4096 * 32768) as f64);
  // Exercise a maximum-size legal frame on a separate socket from each group.
  let command = r#"["COUNT","input",{}]"#;
  let input = format!("{command}{}", " ".repeat(65536 - command.len()));
  assert_eq!(input.len(), 65536);
  for ws in sessions.iter_mut().skip(63).step_by(64) {
    ws.send(Message::text(input.clone())).unwrap();
    assert_eq!(recv(ws), json!(["CLOSED", "input", "unsupported: COUNT"]));
  }
  resources(&serve, "max-input", 4105);
  for ws in sessions.iter_mut().skip(16).take(64) {
    let received = initial(
      ws,
      "history",
      &[json!({"search":"argus codec pressure live:true", "limit":8})],
    );
    assert_eq!(
      received
        .iter()
        .map(|id| json!(id).as_str().unwrap().to_owned())
        .collect::<HashSet<_>>(),
      history
    );
    send(ws, json!(["CLOSE", "history"]));
  }
  for ws in sessions.iter_mut().take(512).skip(16) {
    for sub in ["0", "1"] {
      assert!(
        initial(
          ws,
          sub,
          &[json!({"search":"argus comparison fixture live:true","limit":0})]
        )
        .is_empty()
      );
    }
  }
  serve.registered(992);
  let (retained, _) = resources(&serve, "retained-codec", 4105);
  assert!(retained > base);
  let (code, page) = serve.search("kind:1 nostter", 1, None);
  assert_eq!(code, 200);
  let cursor = page["next_cursor"].clone();
  assert!(cursor.is_string());
  let original_generation = page["generation"].clone();
  // Delay the reads of these initial EVENTs while measuring the full socket set.
  // Each group fits into the public initial-search worker limit.
  for (group, pair) in sessions[..16].chunks_mut(2).enumerate() {
    for ws in pair {
      send(
        ws,
        json!(["REQ","0",{"search":"argus (codec OR comparison) live:true", "limit":8}]),
      );
      send(
        ws,
        json!(["REQ","1",{"search":"argus comparison fixture live:true", "limit":0}]),
      );
    }
    serve.registered(992 + (group as u64 + 1) * 4);
  }
  let mut holders: Vec<_> = (0..512)
    .map(|n| local_socket(serve.addr, (n / 64) as u8, false, false))
    .collect();
  let (backing, output) = resources(&serve, "full-with-slow-readers", 4617);
  assert!(backing > retained && output > 0.0);
  holders.truncate(495);
  thread::sleep(Duration::from_millis(25));
  let before = value(&serve.metrics(), "argus_serve_http_search_started_total");
  let finished = AtomicBool::new(false);
  let (scrape, searches) = thread::scope(|scope| {
    let serve = &serve;
    let finished = &finished;
    let ready = Arc::new(Barrier::new(17));
    let http: Vec<_> = (0..16)
      .map(|_| {
        let ready = Arc::clone(&ready);
        scope.spawn(move || {
          ready.wait();
          // Keep searches active through the reader poll and cursor continuation.
          let limit = Instant::now() + Duration::from_secs(4);
          let mut completed = 0;
          while completed < 20 || (Instant::now() < limit && !finished.load(Ordering::Relaxed)) {
            assert_eq!(serve.search("kind:1 nostter", 20, None).0, 200);
            completed += 1;
          }
          completed
        })
      })
      .collect();
    ready.wait();
    wait("capacity HTTP in flight", || {
      (value(&serve.metrics(), "argus_serve_http_search_started_total") >= before + 10.0)
        .then_some(())
    });
    select_batch(&snapshots, requested["batch"].as_u64().unwrap());
    let scrape = wait_c10(serve, requested);
    let (backing, output) = resources(serve, "adopted-with-slow-readers", 4600);
    assert!(backing > retained && output > 0.0);
    let (code, continued) = serve.search("kind:1 nostter", 1, Some(&cursor));
    assert_eq!(code, 200);
    assert_eq!(continued["generation"], original_generation);
    // Release the delayed receivers before the ordinary WS send deadline.
    scope.spawn(|| {
      for (index, ws) in sessions[..512].iter_mut().enumerate() {
        if index < 16 {
          SockRef::from(ws.get_ref())
            .set_recv_buffer_size(65536)
            .unwrap();
        }
      }
      thread::scope(|reads| {
        for (group, sockets) in sessions[..512].chunks_mut(16).enumerate() {
          let history = &history;
          let ids = &ids;
          reads.spawn(move || {
            let empty = HashSet::new();
            for ws in sockets {
              assert_deliveries(ws, if group == 0 { history } else { &empty }, ids);
            }
          });
        }
      });
    });
    finished.store(true, Ordering::Relaxed);
    let searches = http
      .into_iter()
      .map(|client| client.join().unwrap())
      .sum::<u64>();
    (scrape, searches)
  });
  report_c10(&scrape, requested);
  println!("capacity HTTP: {searches} searches and one old-generation cursor succeeded");
  assert!(searches >= 320);
  assert_eq!(
    value(&serve.metrics(), "argus_serve_http_search_started_total"),
    before + searches as f64 + 1.0
  );
  drop(holders);
  drop(sessions);
  serve.registered(0);
  resources(&serve, "released", 9);
  if bytes == 65536 {
    reconnect(&serve);
  }
}
fn reconnect(serve: &Serve) {
  // Fill the public table using normal NIP-11 requests, one local connection at a time.
  let rejected = (0..8193).find(|&n| {
        let ip = Ipv4Addr::new(127, 79, (n / 256) as u8, (n % 256) as u8);
        let mut tcp = bound_socket(serve.addr, ip, false);
        tcp.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/nostr+json\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        tcp.read_to_string(&mut reply).unwrap();
        if reply.starts_with("HTTP/1.1 429 ") {
            assert!(reply.contains("ip_rate_table_full"));
            true
        } else {
            assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
            false
        }
    }).expect("the shared rate table reached its limit");
  let before = value(&serve.metrics(), "argus_serve_http_search_started_total");
  assert_eq!(serve.search("kind:1 nostter", 1, None).0, 200);
  let begin = Instant::now();
  thread::scope(|scope| {
    let ready = Arc::new(Barrier::new(2));
    let http_ready = Arc::clone(&ready);
    let samples = scope.spawn(move || {
      http_ready.wait();
      for _ in 0..32 {
        assert_eq!(serve.search("kind:1 nostter", 1, None).0, 200);
      }
    });
    ready.wait();
    let mut connections = Vec::new();
    for n in 0..4096 {
      let (ws, _) = client(
        format!("ws://{}", serve.ws_addr),
        local_socket(serve.ws_addr, (n / 64) as u8, true, false),
      )
      .unwrap();
      connections.push(ws);
    }
    samples.join().unwrap();
    resources(serve, "reconnected-known-ips", 4105);
  });
  assert_eq!(
    value(&serve.metrics(), "argus_serve_http_search_started_total"),
    before + 33.0
  );
  println!(
    "capacity reconnect: fresh_ips={rejected} until 429, reconnect=4096, concurrent_http=32, elapsed={:?}",
    begin.elapsed()
  );
}
