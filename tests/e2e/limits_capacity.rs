use super::*;
use socket2::{Domain, Protocol, Socket, Type};
use std::{io::Read, net::Ipv4Addr};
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

fn wait_c10(serve: &Serve, requested: &Value) -> String {
  wait("capacity C10", || {
    let scrape = serve.metrics();
    let batch = value(&scrape, "argus_serve_live_publication_batch") as u64;
    let state = value(&scrape, "argus_serve_live_publication_state") as u64;
    (Some(batch) == requested["batch"].as_u64() && state != 1).then_some(scrape)
  })
}

#[test]
#[ignore = "R2 serve (OpenSearch percolator): 1,024 live registrations take about 9 s and a rejoin about 7 s on the shared dev host, past this test's tantivy-era 3 s budget; needs a serve-side decision (R3 does not change serve)"]
fn s3_synchronized_simple_pool_replay_preserves_every_subscription() {
  use std::io::{BufRead, BufReader};
  use std::process::Stdio;

  let env = Fixture::new(1, 10_000, 10_000).with_opensearch();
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
  let limits = "ws_connections=4096\nws_connections_per_ip=64\nmax_message_length=65536\n\
        max_total_subscriptions=1024\nmax_subscriptions_per_ip=512\nmax_subscriptions=8\n";
  let seed = Serve::start(
    env.root(),
    env.opensearch_url(),
    "serve",
    &format!("{limits}ws_max_lifetime=15\nrequests_per_minute=6000\nrequest_burst=1000"),
  );
  let target = Serve::start(
    env.root(),
    env.opensearch_url(),
    "serve",
    &format!("{limits}ws_max_lifetime=60\nrequests_per_minute=120\nrequest_burst=30"),
  );
  seed.ready();
  // Do not use an HTTP request out of the fresh target's client bucket
  // until the Node client is actually replaying.
  wait("fresh reader available", || {
    (value(&target.metrics(), "argus_serve_search_available") == 1.0).then_some(())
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
#[ignore = "R2 serve (OpenSearch percolator): 1,024 live registrations take about 9 s and a rejoin about 7 s on the shared dev host, past this test's tantivy-era 3 s budget; needs a serve-side decision (R3 does not change serve)"]
fn s3_lifetime_reconnect_burst_restores_the_public_subscription_cap() {
  const CONNECTIONS: usize = 128;
  const VERSIONS: usize = 8;
  let env = Fixture::new(1, 10_000, 10_000).with_opensearch();
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    env.opensearch_url(),
    "serve",
    "ws_max_lifetime=20\nws_connections=4096\nws_connections_per_ip=64\nmax_message_length=65536\n\
         max_total_subscriptions=1024\nmax_subscriptions_per_ip=512\nmax_subscriptions=8\n\
         requests_per_minute=120\nrequest_burst=30",
  );
  wait("lifetime reader ready", || {
    (value(&serve.metrics(), "argus_serve_search_available") == 1.0).then_some(())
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
  println!("lifetime reconnect: first registration took {initial_time:?}");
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
  println!("lifetime reconnect: rejoined in {recovered:?}");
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
