//! The test server: serve on the in-memory index ([`fake::Fake`]) and the tests of the protocol,
//! limits, live, web, entrance and shutdown paths. Matching semantics are `os_container`'s.

pub(crate) mod fake;

use std::{
  sync::{Arc, Mutex, atomic::AtomicU64},
  time::{Duration, Instant},
};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_proto::ServeConfig;
use secp256k1::{Keypair, Secp256k1, SecretKey};

use crate::{
  Server,
  cursor::CursorCodec,
  http,
  index::Index,
  live::LiveHub,
  metrics::Metrics,
  nip05::Nip05Resolver,
  resources::{Endpoint, Limits},
  view::{Lag, Views, unix_now},
};

pub(crate) fn test_server() -> Arc<Server> {
  test_server_with(ServeConfig::default())
}

pub(crate) fn test_server_with(config: ServeConfig) -> Arc<Server> {
  test_server_on(config, Index::Fake(Arc::new(fake::Fake::new())))
}

/// A test server on `index` (the fake, or a disposable OpenSearch in `os_container`).
pub(crate) fn test_server_on(config: ServeConfig, index: Index) -> Arc<Server> {
  let upstream = crate::relay::Upstream::from_config(&config).unwrap();
  let lag = Lag {
    seconds: config.mirror_lag_limit_seconds,
    seq: config.mirror_lag_limit_seq,
  };
  let semantic = config
    .semantic
    .enabled
    .then(|| crate::semantic::Semantic::fake(&config.semantic));
  let counts = config.reaction_counts;
  let metrics = Arc::new(Metrics::new().unwrap());
  let stats = config
    .stats
    .then(|| crate::stats::Stats::new(index.clone(), &config, &metrics));
  let limits = Limits::new(config).unwrap();
  let views = Arc::new(Views::new(index.clone(), lag, counts, Arc::clone(&metrics)));
  let os = Arc::new(crate::os::OsBackend::new(index, Arc::clone(&metrics)));
  Arc::new(Server {
    live: LiveHub::new(
      Arc::clone(&views),
      Arc::clone(&limits),
      Arc::clone(&metrics),
      Arc::clone(&os),
    ),
    views,
    os,
    resolver: Nip05Resolver::new(Vec::new()),
    follows: crate::following::FollowLists::default(),
    bots: crate::bots::BotList::default(),
    upstream,
    limits,
    metrics,
    cursor: CursorCodec::new().unwrap(),
    next_version: AtomicU64::new(1),
    drain: Arc::default(),
    semantic,
    stats,
    before_initial_fifo: Mutex::default(),
    before_os_recheck: Mutex::default(),
    before_page_confirm: Mutex::default(),
    before_http_handoff: Mutex::default(),
    before_ws_event_handoff: Mutex::default(),
    before_once_completion: Mutex::default(),
    ws_park_delay: Mutex::default(),
    ws_idle: Mutex::default(),
    initial_worker_gates: Mutex::default(),
  })
}

/// The fake under `server`.
pub(crate) fn fake(server: &Server) -> &fake::Fake {
  match &server.os.index {
    Index::Fake(fake) => fake,
    Index::Os(_) => panic!("not a fake index"),
  }
}

/// Make `events` (event, origin_seq) the whole index as mirrored batch `batch`, and read it.
pub(crate) async fn publish(
  server: &Server,
  batch: u64,
  events: impl IntoIterator<Item = (Event, u64)>,
) {
  fake(server).publish(batch, events);
  wait_for_batch(server, batch).await;
}

/// Wait until serve's view is mirrored batch `batch` (polling now rather than on the next tick).
pub(crate) async fn wait_for_batch(server: &Server, batch: u64) {
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      server.views.poll_now().await;
      if server
        .views
        .selected()
        .is_ok_and(|view| view.batch == batch)
      {
        break;
      }
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .unwrap();
  // the bot list follows the batch (serve steps it every few seconds)
  server.bots.step(server).await.unwrap();
}

pub(crate) struct Gate {
  pub(crate) reached: tokio::sync::oneshot::Sender<()>,
  pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

impl Gate {
  pub async fn stop(self) {
    if self.reached.send(()).is_ok() {
      let _ = self.release.await;
    }
  }
}

pub(crate) struct BlockingGate {
  reached: tokio::sync::oneshot::Sender<()>,
  release: std::sync::mpsc::Receiver<()>,
}

impl BlockingGate {
  pub fn pair() -> (
    Self,
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
  ) {
    let (reached, stopped) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    (
      Self {
        reached,
        release: blocked,
      },
      stopped,
      release,
    )
  }

  pub fn stop(self) {
    self.stop_for(crate::view::WORK);
  }

  pub fn stop_for(self, limit: Duration) {
    if self.reached.send(()).is_ok() {
      let _ = self.release.recv_timeout(limit);
    }
  }
}

#[tokio::test]
async fn initial_fifo_catches_up_without_another_publish() {
  use futures_util::{SinkExt, StreamExt};
  use serde_json::{Value, json};
  use tokio::{sync::oneshot, time::timeout};
  use tokio_tungstenite::{connect_async, tungstenite::Message};

  const LIMIT: Duration = Duration::from_secs(5);
  // `reentry`: the event of the initial page is deleted and admitted again (a new origin_seq)
  // while the page waits; both copies are delivered (serve no longer rechecks a page against the
  // store, plan option (c)).
  for reentry in [false, true] {
    let server = test_server();
    let (stopped, observed) = oneshot::channel();
    let (release, blocked) = oneshot::channel();
    *server.before_initial_fifo.lock().unwrap() = Some(Gate {
      reached: stopped,
      release: blocked,
    });
    let old = event("sample original", 1, unix_now() - 1, &[]);
    let next = if reentry {
      old.clone()
    } else {
      event("sample next", 1, old.created_at, &[])
    };
    publish(&server, 1, [(old.clone(), 1)]).await;
    let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
    let addr = listener.local_addr().unwrap();
    let accepting = tokio::spawn(http::listen(listener, Arc::clone(&server), Endpoint::Ws));
    let refreshing = tokio::spawn({
      let views = Arc::clone(&server.views);
      async move { views.run().await }
    });
    let matching = tokio::spawn({
      let server = Arc::clone(&server);
      async move { server.live.run().await }
    });
    let (mut ws, _) = connect_async(format!("ws://{addr}/")).await.unwrap();
    ws.send(Message::Text(
      json!(["REQ","live",{"search":"sample live:true"}])
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    timeout(LIMIT, observed).await.unwrap().unwrap();
    if reentry {
      let keep = event("unrelated position", 1, old.created_at, &[]);
      publish(&server, 2, [(keep.clone(), 2)]).await;
      publish(&server, 3, [(keep, 2), (next.clone(), 3)]).await;
    } else {
      publish(&server, 3, [(old.clone(), 1), (next.clone(), 3)]).await;
    }
    release.send(()).unwrap();
    async fn recv(
      stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
      >,
    ) -> Value {
      let message = timeout(LIMIT, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
      serde_json::from_str(message.to_text().unwrap()).unwrap()
    }
    assert_eq!(recv(&mut ws).await, json!(["EVENT", "live", old]));
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "live"]));
    assert_eq!(recv(&mut ws).await, json!(["EVENT", "live", next]));
    ws.send(Message::Text(
      json!(["COUNT", "sentinel", {}]).to_string().into(),
    ))
    .await
    .unwrap();
    assert_eq!(
      recv(&mut ws).await,
      json!(["CLOSED", "sentinel", "unsupported: COUNT needs search"])
    );
    drop(ws);
    for task in [refreshing, matching] {
      task.abort();
      let _ = task.await;
    }
    accepting.abort();
    let _ = accepting.await;
  }
}

pub(crate) async fn http_page(
  addr: std::net::SocketAddr,
  input: serde_json::Value,
) -> (u16, serde_json::Value) {
  http_page_headers(addr, input, &[("Content-Type", "application/json")]).await
}

async fn http_page_headers(
  addr: std::net::SocketAddr,
  input: serde_json::Value,
  headers: &[(&str, &str)],
) -> (u16, serde_json::Value) {
  http_post(addr, "/api/search", input, headers).await
}

async fn http_post(
  addr: std::net::SocketAddr,
  path: &str,
  input: serde_json::Value,
  headers: &[(&str, &str)],
) -> (u16, serde_json::Value) {
  use http_body_util::{BodyExt, Full};
  use hyper::{Request, body::Bytes, client::conn::http1};
  use hyper_util::rt::TokioIo;

  let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
  let (mut client, connection) = http1::handshake(TokioIo::new(socket)).await.unwrap();
  let driver = tokio::spawn(connection);
  let mut request = Request::post(path).header("Host", addr.to_string());
  for (name, value) in headers {
    request = request.header(*name, *value);
  }
  let request = request
    .body(Full::new(Bytes::from(input.to_string())))
    .unwrap();
  let reply = client.send_request(request).await.unwrap();
  let status = reply.status().as_u16();
  let bytes = reply.into_body().collect().await.unwrap().to_bytes();
  driver.await.unwrap().unwrap();
  (status, serde_json::from_slice(&bytes).unwrap())
}

fn http_handoff_gate(
  server: &Server,
) -> (
  tokio::sync::oneshot::Receiver<()>,
  tokio::sync::oneshot::Sender<()>,
) {
  let (reached, stopped) = tokio::sync::oneshot::channel();
  let (release, resume) = tokio::sync::oneshot::channel();
  *server.before_http_handoff.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  (stopped, release)
}

#[tokio::test]
async fn http_handoff_starts_the_cursor_ttl() {
  use crate::view::{CURSOR, WORK};
  use serde_json::json;
  use tokio::time::{sleep, timeout};

  let app = test_server();
  let when = unix_now();
  publish(
    &app,
    1,
    [
      (event("old", 1, when, &[]), 1),
      (event("new", 1, when, &[]), 2),
    ],
  )
  .await;
  let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let addr = listener.local_addr().unwrap();
  let accept = tokio::spawn(http::listen(listener, app.clone(), Endpoint::Http));
  let views = Arc::clone(&app.views);
  let refresh = tokio::spawn(async move { views.run().await });
  let request = || http_page(addr, json!({"q":"kind:1", "limit":1}));
  let (stopped, release) = http_handoff_gate(&app);
  let first = tokio::spawn(request());
  timeout(WORK, stopped).await.unwrap().unwrap();
  sleep(Duration::from_millis(10)).await;
  let min_expiry = app.cursor.expires(Instant::now());
  release.send(()).unwrap();
  let (status, body) = timeout(WORK, first).await.unwrap().unwrap();
  assert_eq!(status, 200);
  assert_eq!(
    body["generation"],
    json!({"store_id": "fixture", "batch": 1})
  );
  let max_expiry = app.cursor.expires(Instant::now());
  let token = body["next_cursor"].as_str().unwrap();
  let canonical = argus_query::parse("kind:1").unwrap();
  let page = app
    .cursor
    .decode(token, canonical.canonical(), false, Instant::now())
    .unwrap();
  assert!((min_expiry..=max_expiry).contains(&page.expires_ms));
  assert_eq!(page.bound, 2);
  let (status, next) = timeout(
    WORK,
    http_page(addr, json!({"q":"kind:1", "limit":1, "cursor":token})),
  )
  .await
  .unwrap();
  assert_eq!(status, 200);
  assert_eq!(next["hits"].as_array().unwrap().len(), 1);
  assert_ne!(
    next["hits"][0]["event"]["id"],
    body["hits"][0]["event"]["id"]
  );
  assert!(
    app
      .cursor
      .decode(token, canonical.canonical(), false, Instant::now() + CURSOR)
      .is_err()
  );
  accept.abort();
  refresh.abort();
}

#[tokio::test]
async fn http_output_saturation_keeps_ws_initial_and_live_delivery_and_flushes_close() {
  use crate::{resources::HTTP_PAGE_CLASS_BYTES, view::WORK};
  use futures_util::{SinkExt, StreamExt};
  use serde_json::json;
  use tokio::time::timeout;
  use tokio_tungstenite::{connect_async, tungstenite::Message};

  let app = test_server();
  let now = unix_now();
  let first = event("sample stored", 1, now, &[]);
  let second = event("sample live", 1, now, &[]);
  publish(&app, 1, [(first.clone(), 1)]).await;
  let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let addr = listener.local_addr().unwrap();
  let accept = tokio::spawn(http::listen(listener, app.clone(), Endpoint::Http));
  let ws_listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let ws_addr = ws_listener.local_addr().unwrap();
  let accept_ws = tokio::spawn(http::listen(ws_listener, app.clone(), Endpoint::Ws));
  let views = Arc::clone(&app.views);
  let refresh = tokio::spawn(async move { views.run().await });
  let live = {
    let app = app.clone();
    tokio::spawn(async move { app.live.run().await })
  };
  wait_for_batch(&app, 1).await;
  let held = app
    .limits
    .http_first_output
    .try_acquire_many(HTTP_PAGE_CLASS_BYTES as u32)
    .unwrap();
  assert_eq!(
    timeout(WORK, http_page(addr, json!({"q":"sample"})))
      .await
      .unwrap()
      .0,
    503
  );
  let (mut ws, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();
  ws.send(Message::text(
    r#"["REQ","sample",{"search":"sample live:true"}]"#,
  ))
  .await
  .unwrap();

  let expected = [
    json!(["EVENT", "sample", first]),
    json!(["EOSE", "sample"]),
    json!(["EVENT", "sample", second]),
  ];
  for (index, expected) in expected.into_iter().enumerate() {
    if index == 2 {
      publish(&app, 2, [(first.clone(), 1), (second.clone(), 2)]).await;
    }
    let reply = timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(
      serde_json::from_str::<serde_json::Value>(reply.to_text().unwrap()).unwrap(),
      expected
    );
  }
  assert_eq!(app.limits.http_first_output.available_permits(), 0);
  drop(held);
  ws.send(Message::Close(None)).await.unwrap();
  assert_eq!(
    timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap(),
    Message::Close(None)
  );
  accept.abort();
  accept_ws.abort();
  refresh.abort();
  live.abort();
}

#[tokio::test]
async fn ws_handoff_drops_an_event_that_expired_at_the_send_boundary() {
  use crate::view::WORK;
  use futures_util::{SinkExt, StreamExt};
  use std::sync::atomic::Ordering;
  use tokio::{sync::oneshot, time::timeout};
  use tokio_tungstenite::{connect_async, tungstenite::Message};

  let app = test_server();
  let now = unix_now();
  app.views.clock.store(now, Ordering::Relaxed);
  let expiry = (now + 1).to_string();
  publish(
    &app,
    1,
    [(event("sample", 1, now, &[&["expiration", &expiry]]), 1)],
  )
  .await;
  let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let addr = listener.local_addr().unwrap();
  let accept = tokio::spawn(http::listen(listener, app.clone(), Endpoint::Ws));
  let views = Arc::clone(&app.views);
  let refresh = tokio::spawn(async move { views.run().await });
  let (reached, stopped) = oneshot::channel();
  let (release, resume) = oneshot::channel();
  *app.before_ws_event_handoff.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
  ws.send(Message::text(
    r#"["REQ","one",{"search":"sample live:true"}]"#,
  ))
  .await
  .unwrap();
  timeout(WORK, stopped).await.unwrap().unwrap();
  app.views.clock.store(now + 1, Ordering::Relaxed);
  release.send(()).unwrap();
  let first = timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap();
  assert_eq!(first.to_text().unwrap(), r#"["EOSE","one"]"#);
  accept.abort();
  refresh.abort();
}

#[tokio::test]
async fn replacing_a_subscription_holds_its_initial_slot_until_the_worker_exits() {
  use crate::view::WORK;
  use futures_util::{SinkExt, StreamExt};
  use tokio::{sync::oneshot, time::timeout};
  use tokio_tungstenite::{connect_async, tungstenite::Message};

  let app = test_server();
  publish(&app, 1, []).await;
  let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let addr = listener.local_addr().unwrap();
  let accept = tokio::spawn(http::listen(listener, app.clone(), Endpoint::Ws));
  let http_listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
  let http_addr = http_listener.local_addr().unwrap();
  let accept_http = tokio::spawn(http::listen(http_listener, app.clone(), Endpoint::Http));
  let views = Arc::clone(&app.views);
  let refresh = tokio::spawn(async move { views.run().await });
  wait_for_batch(&app, 1).await;
  let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
  let req = Message::text(r#"["REQ","same",{"search":"sample live:true"}]"#);
  let mut workers = Vec::new();
  for _ in 0..4 {
    let (reached, stopped) = oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    app
      .initial_worker_gates
      .lock()
      .unwrap()
      .push_back(BlockingGate {
        reached,
        release: resume,
      });
    ws.send(req.clone()).await.unwrap();
    timeout(WORK, stopped).await.unwrap().unwrap();
    workers.push(release);
  }
  ws.send(req).await.unwrap();
  ws.send(Message::text(r#"["COUNT","sentinel",{}]"#))
    .await
    .unwrap();
  let sentinel = timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap();
  assert_eq!(
    sentinel.to_text().unwrap(),
    r#"["CLOSED","sentinel","unsupported: COUNT needs search"]"#
  );
  assert!(
    timeout(Duration::from_millis(100), ws.next())
      .await
      .is_err()
  );
  let (status, _) = timeout(
    WORK,
    http_page(http_addr, serde_json::json!({"q":"sample"})),
  )
  .await
  .unwrap();
  assert_eq!(status, 200);
  for release in workers {
    release.send(()).unwrap();
  }
  app.limits.background_queries.wait_for_idle().await;
  let eose = timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap();
  assert_eq!(eose.to_text().unwrap(), r#"["EOSE","same"]"#);
  accept.abort();
  accept_http.abort();
  refresh.abort();
}

// --- serve on the index (R2) -------------------------------------------------------------------

/// An HTTP search from a forwarded client.
async fn forwarded_page(
  addr: std::net::SocketAddr,
  input: serde_json::Value,
) -> (u16, serde_json::Value) {
  http_page_headers(
    addr,
    input,
    &[
      ("X-Forwarded-For", "192.0.2.41"),
      ("Content-Type", "application/json"),
    ],
  )
  .await
}

/// `mode:semantic|hybrid` that cannot search says why: semantic search off, the index without
/// vectors (mapping before 6), no words to rank, or profiles and posts together.
#[tokio::test]
async fn semantic_modes_say_why_they_cannot_search() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  gate.publish(2, [(event("omega", 1, unix_now(), &[]), 2)]);
  wait_for_batch(&gate.app, 2).await;
  for q in ["omega mode:semantic", "omega mode:hybrid"] {
    let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    assert_eq!(
      (status, page["code"].as_str()),
      (422, Some("unsupported_mode")),
      "{page}"
    );
  }

  let gate = GateFixture::new(ServeConfig {
    semantic: argus_proto::SemanticConfig {
      enabled: true,
      ..Default::default()
    },
    ..ServeConfig::default()
  })
  .await;
  gate.publish(2, [(event("omega", 1, unix_now(), &[]), 2)]);
  wait_for_batch(&gate.app, 2).await;
  fake(&gate.app).set_mapping(Some(5));
  gate.app.views.poll_now().await;
  for q in ["omega mode:semantic", "omega mode:hybrid"] {
    let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    assert_eq!(
      (status, page["code"].as_str()),
      (503, Some("semantic_unavailable")),
      "{page}"
    );
  }
  // Keyword search is unaffected.
  let (status, page) = forwarded_page(gate.addr, json!({"q": "omega"})).await;
  assert_eq!(status, 200, "{page}");

  fake(&gate.app).set_mapping(Some(argus_os::mapping::MAPPING_VERSION));
  gate.app.views.poll_now().await;
  for input in [
    json!({"q": "-omega has:image mode:semantic"}),
    json!({"q": "omega kind:0 kind:1 mode:semantic"}),
    json!({"filter": {"search": "omega kind:0 mode:hybrid", "kinds": [1]}}),
  ] {
    let (status, page) = forwarded_page(gate.addr, input.clone()).await;
    assert_eq!(
      (status, page["code"].as_str()),
      (400, Some("invalid_mode")),
      "{input} {page}"
    );
  }
}

/// Hits come from the indexed event, up to P: a document above P (indexed, its state write still
/// to come), an expired event and one the mirror deleted are not served; the footer names the
/// mirrored batch, and a relevance continuation keeps its PIT open.
#[tokio::test]
async fn search_serves_indexed_events_up_to_p() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let index = fake(&gate.app);
  let now = unix_now();
  let kept: Vec<_> = (0..3)
    .map(|i| (event(&format!("omega {i}"), 1, now - i, &[]), 2 + i))
    .collect();
  let expired = event("omega expired", 1, now, &[&["expiration", "1"]]);
  let deleted = event("omega deleted", 1, now, &[]);
  let mut events = kept.clone();
  events.extend([(expired, 5), (deleted.clone(), 6)]);
  gate.publish(2, events);
  wait_for_batch(&gate.app, 2).await;
  index.index([(event("omega above p", 1, now, &[]), 7)]);
  index.remove(&[deleted.id]);
  let (status, page) = forwarded_page(
    gate.addr,
    json!({"q": "omega", "limit": 2, "sort": "relevance"}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(
    page["generation"],
    json!({"store_id": "fixture", "batch": 2})
  );
  let hits: Vec<Event> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| serde_json::from_value(hit["event"].clone()).unwrap())
    .collect();
  assert_eq!(
    hits.iter().map(|e| e.id).collect::<Vec<_>>(),
    [kept[0].0.id, kept[1].0.id]
  );
  assert_eq!(index.open_pits(), 1, "kept for the cursor");
  let (status, rest) = forwarded_page(
    gate.addr,
    json!({"q": "omega", "limit": 2, "sort": "relevance", "cursor": page["next_cursor"]}),
  )
  .await;
  assert_eq!(status, 200, "{rest}");
  assert_eq!(rest["hits"].as_array().unwrap().len(), 1);
  assert_eq!(rest["hits"][0]["event"]["id"], json!(kept[2].0.id));
  assert_eq!(rest["next_cursor"], json!(null));
}

/// `/api/aggregate`: counts over hour or JST-day buckets and by kind, bounded to P like a search,
/// expired posts left out; hard limits on the range; keyword mode only; the shape is a metric.
#[tokio::test]
async fn aggregate_counts_hours_days_and_kinds_within_limits() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let index = fake(&gate.app);
  let now = unix_now();
  let hour = i64::try_from(now / 3_600 * 3_600).unwrap();
  let at = |seconds: i64| u64::try_from(hour + seconds).unwrap();
  gate.publish(
    2,
    [
      (event("sigma a", 1, at(-3_600), &[]), 2),
      (event("sigma b", 1, at(-3_599), &[]), 3),
      (event("sigma c", 42, at(-1), &[]), 4),
      (event("sigma d", 1, at(-2), &[&["expiration", "1"]]), 5),
    ],
  );
  wait_for_batch(&gate.app, 2).await;
  index.index([(event("sigma above p", 1, at(-1), &[]), 6)]);
  let post = |body: serde_json::Value| {
    http_post(
      gate.addr,
      "/api/aggregate",
      body,
      &[
        ("X-Forwarded-For", "192.0.2.42"),
        ("Content-Type", "application/json"),
      ],
    )
  };
  let since = hour - 7_200;
  let (status, counts) = post(json!({"q": "sigma", "since": since, "until": hour - 1})).await;
  assert_eq!(status, 200, "{counts}");
  assert_eq!(counts["bucket"], "hour");
  assert_eq!(counts["grammar_version"], argus_query::GRAMMAR_VERSION);
  assert_eq!(
    counts["times"],
    json!([[hour - 7_200, 0], [hour - 3_600, 3]])
  );
  assert_eq!(counts["kinds"], json!([[1, 2], [42, 1]]));
  assert_eq!(counts["other_kinds"], 0);
  // a long range defaults to days; the default range is the last 7 days
  let (status, days) = post(json!({"q": "sigma kind:1"})).await;
  assert_eq!(status, 200, "{days}");
  assert_eq!(days["bucket"], "day");
  let total: u64 = days["times"]
    .as_array()
    .unwrap()
    .iter()
    .map(|bucket| bucket[1].as_u64().unwrap())
    .sum();
  assert_eq!(total, 2);
  for (body, code) in [
    (
      json!({"q": "sigma", "bucket": "hour", "since": 0}),
      "aggregate_range",
    ),
    (
      json!({"q": "sigma", "since": hour, "until": hour - 10}),
      "aggregate_range",
    ),
    (json!({"q": "sigma", "since": -1}), "aggregate_range"),
    (json!({"q": "sigma", "bucket": "week"}), "invalid_request"),
    (json!({"q": "sigma mode:semantic"}), "unsupported_mode"),
    (json!({"q": "sigma", "extra": 1}), "invalid_request"),
  ] {
    let (status, error) = post(body.clone()).await;
    assert!(status >= 400, "{body}");
    assert_eq!(error["code"], code, "{body}: {error}");
  }
  // two at once at most
  let slots: Vec<_> = (0..crate::resources::AGGREGATES)
    .map(|_| {
      Arc::clone(&gate.app.limits.aggregates)
        .try_acquire_owned()
        .unwrap()
    })
    .collect();
  let (status, error) = post(json!({"q": "sigma"})).await;
  assert_eq!((status, &error["code"]), (503, &json!("aggregate_busy")));
  drop(slots);
  // one at a time per client
  let held = gate
    .app
    .limits
    .aggregate("192.0.2.42".parse().unwrap())
    .unwrap();
  let (status, error) = post(json!({"q": "sigma"})).await;
  assert_eq!((status, &error["code"]), (503, &json!("aggregate_busy")));
  let (status, other) = http_post(
    gate.addr,
    "/api/aggregate",
    json!({"q": "sigma"}),
    &[
      ("X-Forwarded-For", "192.0.2.43"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 200, "{other}");
  drop(held);
  let (status, _) = post(json!({"q": "sigma"})).await;
  assert_eq!(status, 200);
  let (status, _) = post(json!({"q": "sigma", "until": i64::MIN})).await;
  assert_eq!(status, 400);
  let metrics = String::from_utf8(gate.app.metrics.encode()).unwrap();
  assert!(
    metrics.contains(
      r#"argus_serve_search_outcomes_total{mode="keyword",outcome="rejected",path="aggregate"} 6"#
    ),
    "{metrics}"
  );
}

/// `following:` reads the newest list on every page: a list replaced between two pages (the mirror
/// deletes the old version) moves the next page to the new list instead of ending it, without a
/// warning. A pubkey with no list or an expired one matches nothing and warns `following_unknown`;
/// `-following:` of it matches everything and still warns.
#[tokio::test]
async fn following_reads_the_newest_list_on_every_page() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let index = fake(&gate.app);
  let now = unix_now();
  let owner = signed("", 3, now - 100, &[], [8; 32]).pubkey;
  let (b, c) = ([9; 32], [10; 32]);
  let b_key = signed("", 1, now, &[], b).pubkey.to_hex();
  let c_key = signed("", 1, now, &[], c).pubkey.to_hex();
  let list = |created_at: u64, keys: &[&str]| {
    let tags: Vec<[&str; 2]> = keys.iter().map(|key| ["p", *key]).collect();
    let tags: Vec<&[&str]> = tags.iter().map(|tag| tag.as_slice()).collect();
    signed("", 3, created_at, &tags, [8; 32])
  };
  let first = list(now - 100, &[&b_key]);
  let posts: Vec<_> = (0..3)
    .map(|i| signed(&format!("omega b{i}"), 1, now - 10 - i, &[], b))
    .collect();
  let late = signed("omega c", 1, now - 50, &[], c);
  let mut events = vec![(first.clone(), 2), (late.clone(), 3)];
  events.extend(
    posts
      .iter()
      .enumerate()
      .map(|(i, e)| (e.clone(), 4 + i as u64)),
  );
  gate.publish(2, events);
  wait_for_batch(&gate.app, 2).await;
  let query = format!("omega following:{}", owner.to_hex());
  let (status, page) = forwarded_page(gate.addr, json!({"q": query, "limit": 2})).await;
  assert_eq!(status, 200, "{page}");
  let ids = |page: &serde_json::Value| -> Vec<serde_json::Value> {
    page["hits"]
      .as_array()
      .unwrap()
      .iter()
      .map(|hit| hit["event"]["id"].clone())
      .collect()
  };
  assert_eq!(ids(&page), [json!(posts[0].id), json!(posts[1].id)]);
  assert!(page.get("warnings").is_none(), "{page}");
  // The owner follows c as well: the new list replaces the old one.
  let second = list(now - 5, &[&b_key, &c_key]);
  index.index([(second, 9)]);
  index.remove(&[first.id]);
  let (status, rest) = forwarded_page(
    gate.addr,
    json!({"q": query, "limit": 2, "cursor": page["next_cursor"]}),
  )
  .await;
  assert_eq!(status, 200, "{rest}");
  assert_eq!(ids(&rest), [json!(posts[2].id), json!(late.id)]);
  assert!(rest.get("warnings").is_none(), "{rest}");

  let stranger = signed("", 1, now, &[], [11; 32]).pubkey.to_hex();
  let (status, none) = forwarded_page(
    gate.addr,
    json!({"q": format!("omega following:{stranger}")}),
  )
  .await;
  assert_eq!(status, 200, "{none}");
  assert_eq!(none["hits"], json!([]));
  assert_eq!(none["warnings"], json!(["following_unknown"]));
  let (status, all) = forwarded_page(
    gate.addr,
    json!({"q": format!("omega -following:{stranger}")}),
  )
  .await;
  assert_eq!(status, 200, "{all}");
  assert_eq!(all["hits"].as_array().unwrap().len(), 4, "{all}");
  assert_eq!(all["warnings"], json!(["following_unknown"]));

  // An expired list is no list.
  let expired = signed(
    "",
    3,
    now,
    &[&["p", &b_key], &["expiration", "1"]],
    [11; 32],
  );
  index.index([(expired, 10)]);
  let (status, gone) = forwarded_page(
    gate.addr,
    json!({"q": format!("omega following:{stranger}")}),
  )
  .await;
  assert_eq!(status, 200, "{gone}");
  assert_eq!(gone["hits"], json!([]));
  assert_eq!(gone["warnings"], json!(["following_unknown"]));
  let metrics = String::from_utf8(gate.app.metrics.encode()).unwrap();
  for result in ["miss", "unknown"] {
    let line = format!("argus_serve_following_lists_total{{result=\"{result}\"}} ");
    assert!(
      metrics
        .lines()
        .any(|l| l.starts_with(&line) && !l.ends_with(" 0")),
      "{result}: {metrics}"
    );
  }
}

/// One request resolves at most four lists: a fifth is refused before any list is read.
#[tokio::test]
async fn following_resolves_at_most_four_lists() {
  let server = test_server();
  let now = unix_now();
  let lists: Vec<_> = (0..5u8)
    .map(|i| {
      let key = format!("{:064x}", u64::from(i) + 1);
      (
        signed("", 3, now - 10, &[&["p", &key]], [20 + i; 32]),
        2 + u64::from(i),
      )
    })
    .collect();
  publish(&server, 2, lists.clone()).await;
  // over two filters of one request
  let queries = |n: usize| {
    lists[..n].chunks(3).map(|lists| {
      let terms: Vec<_> = lists
        .iter()
        .map(|(list, _)| format!("following:{}", list.pubkey.to_hex()))
        .collect();
      argus_query::parse(&terms.join(" ")).unwrap()
    })
  };
  let (five, four): (Vec<_>, Vec<_>) = (queries(5).collect(), queries(4).collect());
  let keys = crate::search::Keys::new();
  let end = Instant::now() + Duration::from_secs(5);
  let error = server
    .follows
    .resolve(&server, &five, &keys, now, end)
    .await
    .err()
    .unwrap();
  assert_eq!(error.code, "following_too_large");
  let first = server
    .follows
    .resolve(&server, &four, &keys, now, end)
    .await
    .unwrap();
  assert!(!first.unknown);
  assert!(first.following.values().all(|set| set.len() == 1));
  let again = server
    .follows
    .resolve(&server, &four, &keys, now, end)
    .await
    .unwrap();
  assert!(
    first
      .following
      .iter()
      .all(|(author, set)| Arc::ptr_eq(set, &again.following[author])),
    "the second resolution reads the cached sets"
  );
}

/// An events index below mapping 4 has no `_source.event` to serve: search is unavailable until
/// the alias points at one that has.
#[tokio::test]
async fn search_needs_mapping_4() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let index = fake(&gate.app);
  index.set_mapping(Some(3));
  gate.app.views.poll_now().await;
  let (status, page) = forwarded_page(gate.addr, json!({"q": "starting"})).await;
  assert_eq!(
    (status, page["code"].as_str()),
    (503, Some("search_unavailable")),
    "{page}"
  );
  assert_eq!(gate.app.metrics.search_available.get(), 0);
  index.set_mapping(Some(argus_os::mapping::MAPPING_VERSION));
  gate.app.views.poll_now().await;
  let (status, page) = forwarded_page(gate.addr, json!({"q": "starting"})).await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"].as_array().unwrap().len(), 1);
}

/// While reactions are not counted, their operators and orders are refused on every path; no answer
/// says that nobody reacted.
#[tokio::test]
async fn reaction_operators_need_the_counts() {
  use serde_json::json;

  let config = |reaction_counts| ServeConfig {
    reaction_counts,
    ..ServeConfig::default()
  };
  let requests = [
    json!({"q": "starting likes:>=1"}),
    json!({"q": "starting -(kappa OR replies:<5)"}),
    json!({"q": "starting", "sort": "top"}),
    json!({"q": "starting", "sort": "hot"}),
    json!({"q": "starting sort:top"}),
  ];
  let gate = GateFixture::new(config(false)).await;
  for request in &requests {
    let (status, page) = forwarded_page(gate.addr, request.clone()).await;
    assert_eq!(
      (status, page["code"].as_str()),
      (422, Some("unsupported_operator")),
      "{request}: {page}"
    );
  }
  let (status, _) = forwarded_page(gate.addr, json!({"q": "starting", "sort": "newest"})).await;
  assert_eq!(status, 200);
  let mut ws = gate.ws("192.0.2.1").await.unwrap();
  for frame in [
    json!(["REQ", "r", {"search": "starting likes:>=1"}]),
    json!(["REQ", "r", {"search": "starting sort:hot"}]),
    json!(["COUNT", "r", {"search": "starting zaps:>=1"}]),
  ] {
    let reply = gate_wire(&mut ws, frame.clone()).await;
    assert_eq!(reply[0], "CLOSED", "{frame}: {reply}");
    assert!(
      reply[2].as_str().unwrap().starts_with("unsupported: "),
      "{frame}: {reply}"
    );
  }
  let gate = GateFixture::new(config(true)).await;
  for request in &requests {
    let (_, page) = forwarded_page(gate.addr, request.clone()).await;
    assert_ne!(page["code"], "unsupported_operator", "{request}: {page}");
  }
}

/// A failed index search is `search_unavailable`; the next one is served.
#[tokio::test]
async fn search_error_is_unavailable() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let index = fake(&gate.app);
  index.fail("search", || argus_os::Error::Unreachable);
  let (status, page) = forwarded_page(gate.addr, json!({"q": "starting"})).await;
  assert_eq!(
    (status, page["code"].as_str()),
    (503, Some("search_unavailable")),
    "{page}"
  );
  index.fail("search", || argus_os::Error::Unreachable);
  index.heal("search");
  let (status, _) = forwarded_page(gate.addr, json!({"q": "starting"})).await;
  assert_eq!(status, 200);
}

/// Until the bot list is first loaded, `is:bot` and `-is:bot` answer 503 `search_unavailable` on
/// HTTP (search, counts, topics) and `CLOSED` on NIP-50 (REQ and COUNT); other searches go on.
#[tokio::test]
async fn is_bot_is_unavailable_until_the_list_is_loaded() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  gate.app.bots.unload();
  let unavailable = (503, Some("search_unavailable"));
  let (status, page) = forwarded_page(gate.addr, json!({"q": "starting -is:bot"})).await;
  assert_eq!((status, page["code"].as_str()), unavailable, "{page}");
  let (status, _) = forwarded_page(gate.addr, json!({"q": "starting"})).await;
  assert_eq!(status, 200);
  let headers = [
    ("X-Forwarded-For", "192.0.2.46"),
    ("Content-Type", "application/json"),
  ];
  for (path, body) in [
    ("/api/topics", json!({})),
    ("/api/aggregate", json!({"q": "starting is:bot"})),
  ] {
    let (status, answer) = http_post(gate.addr, path, body, &headers).await;
    assert_eq!(
      (status, answer["code"].as_str()),
      unavailable,
      "{path} {answer}"
    );
  }
  let mut ws = gate.ws("192.0.2.47").await.unwrap();
  for (verb, id) in [("REQ", "r"), ("COUNT", "c")] {
    let reply = gate_wire(&mut ws, json!([verb, id, {"search": "starting is:bot"}])).await;
    assert_eq!(
      reply,
      json!(["CLOSED", id, "error: search unavailable"]),
      "{verb}"
    );
  }
  // loaded: answered
  gate.app.bots.step(&gate.app).await.unwrap();
  let (status, _) = forwarded_page(gate.addr, json!({"q": "starting -is:bot"})).await;
  assert_eq!(status, 200);
  // a fifth is:bot in one request is refused, on HTTP and over all filters of a REQ
  let (status, page) = forwarded_page(
    gate.addr,
    json!({"q": "starting is:bot -is:bot is:bot -is:bot is:bot"}),
  )
  .await;
  assert_eq!(
    (status, page["code"].as_str()),
    (400, Some("too_many_bot_filters")),
    "{page}"
  );
  let reply = gate_wire(
    &mut ws,
    json!([
      "REQ",
      "five",
      {"search": "starting is:bot -is:bot is:bot"},
      {"search": "starting -is:bot is:bot"}
    ]),
  )
  .await;
  assert_eq!(
    reply,
    json!(["CLOSED", "five", crate::bots::BOTS_TOO_MANY.message])
  );
  assert_eq!(
    crate::bots::BOTS_TOO_MANY.message,
    "invalid: is:bot more than 4 times in one request"
  );
}

/// The mirror state names another store (the store was rebuilt): open live subscriptions end with
/// CLOSED, and a new REQ continues live on the new store.
#[tokio::test]
async fn a_store_change_ends_live_subscriptions() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let mut ws = gate.ws("192.0.2.42").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "a", {"search": "starting live:true", "limit": 10}])
    )
    .await[0],
    "EVENT"
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "a"]));
  gate.registered(1).await;
  let now = unix_now();
  fake(&gate.app).publish_store("rebuilt", 1, [(event("starting again", 1, now, &[]), 1)]);
  gate.app.views.poll_now().await;
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["CLOSED", "a", crate::live::CATCH_UP])
  );
  gate.registered(0).await;
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "b", {"search": "starting live:true", "limit": 10}])
    )
    .await[0],
    "EVENT"
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "b"]));
  gate.registered(1).await;
  let next = event("starting later", 1, now, &[]);
  fake(&gate.app).publish_store(
    "rebuilt",
    2,
    [(event("starting again", 1, now, &[]), 1), (next.clone(), 2)],
  );
  gate.app.views.poll_now().await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "b", next]));
}

/// The store is further ahead than the seq limit: a live REQ is answered once, up to P, and ends
/// with a CLOSED that says why.
#[tokio::test]
async fn behind_index_answers_live_once() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig {
    mirror_lag_limit_seq: 10,
    ..ServeConfig::default()
  })
  .await;
  let index = fake(&gate.app);
  index.set_source(Some(argus_os::SourceState {
    store_id: "fixture".into(),
    source_max_seq: 100,
    updated_at: unix_now(),
  }));
  gate.app.views.poll_now().await;
  assert!(gate.app.views.selected().unwrap().behind);
  let mut ws = gate.ws("192.0.2.40").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "s", {"search": "starting live:true", "limit": 10}])
    )
    .await[0],
    "EVENT"
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "s"]));
  assert_eq!(
    gate_recv(&mut ws).await,
    json!([
      "CLOSED",
      "s",
      "live updates unavailable: search index behind"
    ])
  );
}

mod feeds;
mod lists;
mod os_container;
mod sliding;

type GateClient =
  tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct GateFixture {
  app: Arc<Server>,
  addr: std::net::SocketAddr,
  ws_addr: std::net::SocketAddr,
  metrics_addr: std::net::SocketAddr,
  tasks: Vec<tokio::task::AbortHandle>,
}

impl GateFixture {
  async fn new(config: ServeConfig) -> Self {
    Self::on(config, Index::Fake(Arc::new(fake::Fake::new()))).await
  }

  /// [`Self::new`] on `index` (the fake, or OpenSearch in `os_container`), its mirror state
  /// already written (batch 1).
  async fn on(mut config: ServeConfig, index: Index) -> Self {
    config.trusted_proxies = vec!["127.0.0.1/32".into()];
    let app = test_server_on(config, index);
    if let Index::Fake(fake) = &app.os.index {
      fake.publish(1, [(event("starting fixture", 1, unix_now(), &[]), 1)]);
    }
    let bind = || {
      http::bind(
        "127.0.0.1:0".parse().unwrap(),
        app.limits.config.socket_buffer_bytes,
      )
      .unwrap()
    };
    let listener = bind();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(http::listen(listener, Arc::clone(&app), Endpoint::Http));
    let listener = bind();
    let ws_addr = listener.local_addr().unwrap();
    let accept_ws = tokio::spawn(http::listen(listener, Arc::clone(&app), Endpoint::Ws));
    let listener = bind();
    let metrics_addr = listener.local_addr().unwrap();
    let scrape = tokio::spawn(http::metrics(listener, Arc::clone(&app)));
    let views = Arc::clone(&app.views);
    let refresh = tokio::spawn(async move { views.run().await });
    let server = Arc::clone(&app);
    let live = tokio::spawn(async move { server.live.run().await });
    let server = Arc::clone(&app);
    let backend = tokio::spawn(async move { crate::os::run(&server.os).await });
    wait_for_batch(&app, 1).await;
    Self {
      app,
      addr,
      ws_addr,
      metrics_addr,
      tasks: vec![
        accept.abort_handle(),
        accept_ws.abort_handle(),
        scrape.abort_handle(),
        refresh.abort_handle(),
        live.abort_handle(),
        backend.abort_handle(),
      ],
    }
  }

  async fn scrape(&self) -> String {
    use http_body_util::{BodyExt, Empty};
    use hyper::{Request, body::Bytes, client::conn::http1};
    use hyper_util::rt::TokioIo;
    use tokio::{net::TcpStream, time::timeout};

    timeout(crate::view::WORK, async {
      let tcp = TcpStream::connect(self.metrics_addr).await.unwrap();
      let (mut request, driver) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
      let driver = tokio::spawn(driver);
      let reply = request
        .send_request(
          Request::get("/metrics")
            .header("Host", self.metrics_addr.to_string())
            .header("Connection", "close")
            .body(Empty::<Bytes>::new())
            .unwrap(),
        )
        .await
        .unwrap();
      assert_eq!(reply.status(), 200);
      let bytes = reply.collect().await.unwrap().to_bytes();
      driver.await.unwrap().unwrap();
      String::from_utf8(bytes.to_vec()).unwrap()
    })
    .await
    .unwrap()
  }

  async fn ws(
    &self,
    ip: &str,
  ) -> std::result::Result<GateClient, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = format!("ws://{}/", self.ws_addr).into_client_request()?;
    request
      .headers_mut()
      .insert("X-Forwarded-For", ip.parse().unwrap());
    let (ws, _) =
      tokio::time::timeout(crate::view::WORK, tokio_tungstenite::connect_async(request))
        .await
        .unwrap()?;
    Ok(ws)
  }

  async fn search(&self, ip: &str) -> (u16, serde_json::Value) {
    tokio::time::timeout(
      crate::view::WORK,
      http_page_headers(
        self.addr,
        serde_json::json!({"q": "starting"}),
        &[
          ("X-Forwarded-For", ip),
          ("Content-Type", "application/json"),
        ],
      ),
    )
    .await
    .unwrap()
  }

  async fn registered(&self, expected: i64) {
    tokio::time::timeout(crate::view::WORK, async {
      while self.app.metrics.registered.get() != expected {
        tokio::task::yield_now().await;
      }
    })
    .await
    .unwrap();
  }

  /// Make `events` the whole index as batch `batch`; serve reads it on its next poll.
  fn publish(&self, batch: u64, events: impl IntoIterator<Item = (Event, u64)>) {
    fake(&self.app).publish(batch, events);
  }
}

pub(crate) fn metric(scrape: &str, name: &str) -> Option<f64> {
  scrape.lines().find_map(|line| {
    let (key, value) = line.split_once(' ')?;
    (key == name).then(|| value.parse().unwrap())
  })
}

impl Drop for GateFixture {
  fn drop(&mut self) {
    for task in &self.tasks {
      task.abort();
    }
  }
}

async fn gate_wire(ws: &mut GateClient, input: serde_json::Value) -> serde_json::Value {
  use futures_util::SinkExt;
  use tokio_tungstenite::tungstenite::Message;

  ws.send(Message::text(input.to_string())).await.unwrap();
  gate_recv(ws).await
}

async fn gate_recv(ws: &mut GateClient) -> serde_json::Value {
  use futures_util::StreamExt;
  use tokio_tungstenite::tungstenite::Message;

  loop {
    let reply = tokio::time::timeout(crate::view::WORK, ws.next())
      .await
      .unwrap()
      .unwrap()
      .unwrap();
    // a slow run can leave a live client quiet long enough for serve's keepalive Ping
    if matches!(reply, Message::Ping(_) | Message::Pong(_)) {
      continue;
    }
    return serde_json::from_str(reply.to_text().unwrap()).unwrap();
  }
}

#[tokio::test]
async fn s3r_cursor_output_saturation_spares_first_http_page() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::time::timeout;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  fixture.publish(
    2,
    [
      (event("sample first", 1, now, &[]), 2),
      (event("sample second", 1, now, &[]), 3),
    ],
  );
  wait_for_batch(&fixture.app, 2).await;
  let headers = |ip| {
    [
      ("Content-Type", "application/json"),
      ("X-Forwarded-For", ip),
    ]
  };
  let initial = json!({"q":"sample","limit":1});
  let (status, baseline) =
    http_page_headers(fixture.addr, initial.clone(), &headers("192.0.2.1")).await;
  assert_eq!(status, 200);
  let cursor = baseline["next_cursor"].as_str().unwrap();
  let follow = json!({"q":"sample","limit":1,"cursor":cursor});
  let account = &fixture.app.limits.http_cursor_output;
  let capacity = account.available_permits();
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let addr = fixture.addr;
  let waiting = tokio::spawn({
    let follow = follow.clone();
    async move { http_page_headers(addr, follow, &headers("192.0.2.1")).await }
  });
  timeout(WORK, stopped).await.unwrap().unwrap();

  // Supplement the real pending cursor response with synthetic byte reservations.
  // This exhausts its output account without relying on OS socket buffer sizes.
  let available = account.available_permits();
  assert!(available > 0 && available < capacity);
  let held = account.try_acquire_many(available as u32).unwrap();
  assert_eq!(account.available_permits(), 0);
  let (status, rejected) = http_page_headers(addr, follow, &headers("192.0.2.2")).await;
  assert_eq!(status, 503);
  assert_eq!(rejected["code"], "busy");
  let (status, page) = http_page_headers(addr, initial, &headers("192.0.2.3")).await;

  drop(held);
  release.send(()).unwrap();
  let (continued, tail) = timeout(WORK, waiting).await.unwrap().unwrap();
  assert_eq!(continued, 200);
  assert_ne!(
    tail["hits"][0]["event"]["id"],
    baseline["hits"][0]["event"]["id"]
  );
  assert!(tail["next_cursor"].is_null());
  assert_eq!(status, 200, "first search during cursor saturation: {page}");
  assert_eq!(page["generation"], baseline["generation"]);
  assert_eq!(page["hits"], baseline["hits"]);
  assert!(page["next_cursor"].is_string());
  assert_eq!(
    fixture.app.limits.http_first_output.available_permits(),
    capacity
  );
  assert_eq!(account.available_permits(), capacity);
  assert_eq!(fixture.app.limits.cursor_requests.available_permits(), 4);
}

#[tokio::test]
async fn s3r_http_rebuild_and_disconnect_release_the_page_class() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::{io::AsyncWriteExt, net::TcpStream, time::timeout};

  const FIRST: &str = "argus_serve_work{resource=\"http_first_output_bytes\"}";
  const CURSOR: &str = "argus_serve_work{resource=\"http_cursor_output_bytes\"}";
  let fixture = GateFixture::new(ServeConfig::default()).await;
  // The first two hits in order expire one after the other: each page is prepared again at its
  // handoff, without the event that expired meanwhile.
  let now = unix_now();
  let clock = |at| {
    fixture
      .app
      .views
      .clock
      .store(at, std::sync::atomic::Ordering::Relaxed)
  };
  clock(now);
  let (first, second) = ((now + 1).to_string(), (now + 2).to_string());
  let events = [
    (event("sample A", 1, now, &[&["expiration", &first]]), 2),
    (
      event("sample B", 1, now - 1, &[&["expiration", &second]]),
      3,
    ),
    (event("sample C", 1, now - 2, &[]), 4),
    (event("sample D", 1, now - 3, &[]), 5),
  ];
  fixture.publish(2, events.clone());
  wait_for_batch(&fixture.app, 2).await;
  let headers = [
    ("Content-Type", "application/json"),
    ("X-Forwarded-For", "192.0.2.1"),
  ];
  let addr = fixture.addr;
  let initial = json!({"q":"sample","limit":1});
  let (status, baseline) = http_page_headers(addr, initial.clone(), &headers).await;
  assert_eq!(status, 200);
  let cursor = json!({"q":"sample","limit":1,"cursor":baseline["next_cursor"]});
  let mut samples = Vec::new();
  for (expired, request, bucket, other) in [
    (now + 1, initial, FIRST, CURSOR),
    (now + 2, cursor.clone(), CURSOR, FIRST),
  ] {
    let (stopped, release) = http_handoff_gate(&fixture.app);
    let page = tokio::spawn(async move { http_page_headers(addr, request, &headers).await });
    timeout(WORK, stopped).await.unwrap().unwrap();
    let reserved = fixture.scrape().await;
    let (gate, rebuilding, rebuild) = BlockingGate::pair();
    *fixture.app.before_page_confirm.lock().unwrap() = Some(gate);
    clock(expired);
    release.send(()).unwrap();
    timeout(WORK, rebuilding).await.unwrap().unwrap();
    let during_rebuild = fixture.scrape().await;
    rebuild.send(()).unwrap();
    let (status, rebuilt) = timeout(WORK, page).await.unwrap().unwrap();
    assert_eq!(status, 200);
    assert_eq!(rebuilt["generation"]["batch"], 2);
    assert_eq!(rebuilt["hits"].as_array().unwrap().len(), 1);
    let expected = if expired == now + 1 {
      &events[1].0
    } else {
      &events[2].0
    };
    assert_eq!(rebuilt["hits"][0]["event"]["id"], json!(expected.id));
    samples.push((
      bucket,
      other,
      reserved,
      during_rebuild,
      fixture.scrape().await,
    ));
  }
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let mut tcp = TcpStream::connect(addr).await.unwrap();
  let body = cursor.to_string();
  let wire = format!(
    "POST /api/search HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Forwarded-For: 192.0.2.2\r\nContent-Length: {}\r\n\r\n{body}",
    body.len()
  );
  tcp.write_all(wire.as_bytes()).await.unwrap();
  timeout(WORK, stopped).await.unwrap().unwrap();
  assert_eq!(fixture.app.limits.cursor_requests.available_permits(), 3);
  drop(tcp);
  release.send(()).unwrap();
  timeout(WORK, async {
    while fixture.app.limits.cursor_requests.available_permits() != 4 {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  let (status, retry) = http_page_headers(addr, cursor, &headers).await;
  assert_eq!(status, 200);
  assert_ne!(
    retry["hits"][0]["event"]["id"],
    baseline["hits"][0]["event"]["id"]
  );
  for (bucket, other, reserved, during, after) in samples {
    assert!(
      metric(&reserved, bucket).is_some_and(|bytes| bytes > 0.),
      "{bucket}"
    );
    assert_eq!(metric(&reserved, other), Some(0.));
    for scrape in [during, after] {
      assert_eq!(metric(&scrape, bucket), Some(0.));
      assert_eq!(metric(&scrape, other), Some(0.));
    }
  }
  assert_eq!(fixture.app.limits.cursor_requests.available_permits(), 4);
}

#[tokio::test]
async fn s3r_c10_measures_a_delay_before_matching() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
  };

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","live",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let (reached, stopped) = oneshot::channel();
  let (release, resume) = oneshot::channel();
  *fixture.app.live.before_catch_up.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  let live = &fixture.app.metrics.live;
  let before_count = live.get_sample_count();
  let before_sum = live.get_sample_sum();
  let next = event("sample after adoption", 1, unix_now(), &[]);
  fixture.publish(2, [(next.clone(), 19)]);
  timeout(WORK, stopped).await.unwrap().unwrap();
  assert_eq!(fixture.app.views.selected().unwrap().batch, 2);
  let pause = Duration::from_secs(2);
  sleep(pause).await;
  release.send(()).unwrap();
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "live", next]));
  timeout(WORK, async {
    while live.get_sample_count() == before_count {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  let count = live.get_sample_count() - before_count;
  let seconds = live.get_sample_sum() - before_sum;
  assert_eq!(count, 1);
  let after = fixture.scrape().await;

  assert!(seconds >= pause.as_secs_f64(), "{seconds}");
  assert_eq!(
    metric(&after, "argus_serve_live_publication_batch"),
    Some(2.)
  );
  assert_eq!(
    metric(&after, "argus_serve_live_publication_seq"),
    Some(19.)
  );
  assert_eq!(
    metric(&after, "argus_serve_live_publication_samples"),
    Some(1.)
  );
  assert!(metric(&after, "argus_serve_live_publication_seconds").unwrap() >= pause.as_secs_f64());
}

#[tokio::test]
async fn limits_compiled_subscription_memory_admission_and_release() {
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio_tungstenite::tungstenite::Message;

  let simple = json!(["REQ", "live", {"search": "alpha live:true", "limit": 0}]);
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let pool = &fixture.app.limits.subscription_memory;
  let free = pool.available_permits();
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, simple.clone()).await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let simple_bytes = free - pool.available_permits();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "live", {"search": "alpha beta -gamma live:true"}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  assert!(free - pool.available_permits() > simple_bytes);
  ws.send(Message::text(r#"["CLOSE","live"]"#)).await.unwrap();
  fixture.registered(0).await;
  assert_eq!(pool.available_permits(), free);

  // The frame and AST fit; adding the compiled tree crosses this IP's limit.
  let limited = GateFixture::new(ServeConfig {
    subscription_memory_per_ip: simple_bytes - 1,
    ..Default::default()
  })
  .await;
  let mut ws = limited.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, simple).await,
    json!(["CLOSED", "live", "error: subscription memory limit"])
  );
  limited.registered(0).await;
  assert_eq!(limited.app.limits.subscription_slots_available(), 1024);
  assert_eq!(
    limited.app.limits.subscription_memory.available_permits(),
    free
  );
}

#[tokio::test]
async fn s3r_c10_publications_freeze_versions_and_distinguish_missing_samples() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::{sync::oneshot, time::timeout};

  fn sample(prom: &str) -> Vec<Option<f64>> {
    ["batch", "seq", "state", "samples", "incomplete_total"]
      .map(|name| metric(prom, &format!("argus_serve_live_publication_{name}")))
      .into()
  }
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let no_targets = fixture.scrape().await;
  let mut early = fixture.ws("192.0.2.1").await.unwrap();
  let mut later = fixture.ws("192.0.2.2").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut early,
      json!(["REQ","early",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "early"])
  );
  fixture.registered(1).await;
  let (reached, stopped) = oneshot::channel();
  let (release, resume) = oneshot::channel();
  *fixture.app.live.before_interval_commit.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  let a = event("sample A", 1, unix_now(), &[]);
  fixture.publish(2, [(a.clone(), 7)]);
  timeout(WORK, stopped).await.unwrap().unwrap();
  let pending = fixture.scrape().await;
  assert_eq!(
    gate_wire(
      &mut later,
      json!(["REQ","later",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "later"])
  );
  fixture.registered(2).await;
  let b = event("sample B", 1, unix_now(), &[]);
  fixture.publish(3, [(a.clone(), 7), (b.clone(), 11)]);
  wait_for_batch(&fixture.app, 3).await;
  release.send(()).unwrap();
  assert_eq!(gate_recv(&mut early).await, json!(["EVENT", "early", a]));
  assert_eq!(gate_recv(&mut early).await, json!(["EVENT", "early", b]));
  assert_eq!(gate_recv(&mut later).await, json!(["EVENT", "later", b]));
  let finished = fixture.scrape().await;

  let (reached, stopped) = oneshot::channel();
  let (release, resume) = oneshot::channel();
  *fixture.app.live.before_interval_commit.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  let marker = event("sample C", 1, unix_now(), &[]);
  fixture.publish(4, [(b, 11), (marker.clone(), 23)]);
  timeout(WORK, stopped).await.unwrap().unwrap();
  assert_eq!(
    gate_wire(
      &mut early,
      json!(["REQ","early",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "early"])
  );
  release.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut later).await,
    json!(["EVENT", "later", marker])
  );
  let incomplete = fixture.scrape().await;

  fixture.publish(
    5,
    [(marker, 23), (event("unmatched", 1, unix_now(), &[]), 42)],
  );
  wait_for_batch(&fixture.app, 5).await;
  let unmatched = timeout(WORK, async {
    loop {
      let scrape = fixture.scrape().await;
      if metric(&scrape, "argus_serve_live_publication_state") == Some(2.)
        && metric(&scrape, "argus_serve_live_publication_batch") == Some(5.)
      {
        break scrape;
      }
      if metric(&scrape, "argus_serve_live_publication_state").is_none() {
        break scrape;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  assert_eq!(
    sample(&no_targets),
    [Some(1.), Some(1.), Some(0.), Some(0.), Some(0.)]
  );
  assert_eq!(
    sample(&pending),
    [Some(2.), Some(7.), Some(1.), Some(0.), Some(0.)]
  );
  // A step held at its commit completes its own P (7) before the next P (11) is adopted: two
  // samples, none incomplete. Replacing a target while P 23 is pending makes that one incomplete.
  assert_eq!(
    sample(&finished),
    [Some(3.), Some(11.), Some(2.), Some(2.), Some(0.)]
  );
  assert_eq!(
    sample(&incomplete),
    [Some(4.), Some(23.), Some(3.), Some(2.), Some(1.)]
  );
  assert_eq!(
    sample(&unmatched),
    [Some(5.), Some(42.), Some(2.), Some(3.), Some(1.)]
  );
}

#[tokio::test]
async fn s3r_split_listeners_http_isolated_from_ws_waiting_for_headers() {
  use tokio::{io::AsyncWriteExt, net::TcpStream};

  let fixture = GateFixture::new(ServeConfig {
    http_connections: 2,
    http_connections_per_ip: 2,
    ws_connections: 2,
    ws_connections_per_ip: 2,
    ..Default::default()
  })
  .await;
  let _ws = fixture.ws("192.0.2.1").await.unwrap();
  let mut pending = TcpStream::connect(fixture.ws_addr).await.unwrap();
  pending.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
  assert_eq!(fixture.search("192.0.2.1").await.0, 200);
  let overflow = fixture.ws("192.0.2.2").await;
  assert!(matches!(overflow,
        Err(tokio_tungstenite::tungstenite::Error::Http(reply)) if reply.status() == 503));
}

#[tokio::test]
async fn s3r_split_listeners_ws_isolated_from_http_waiting_for_headers() {
  use tokio::{io::AsyncWriteExt, net::TcpStream, time::timeout};

  let fixture = GateFixture::new(ServeConfig {
    http_connections: 2,
    http_connections_per_ip: 2,
    ws_connections: 2,
    ws_connections_per_ip: 2,
    ..Default::default()
  })
  .await;
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let addr = fixture.addr;
  let classified = tokio::spawn(async move {
    http_page_headers(
      addr,
      serde_json::json!({"q":"starting"}),
      &[
        ("X-Forwarded-For", "192.0.2.1"),
        ("Content-Type", "application/json"),
      ],
    )
    .await
  });
  timeout(crate::view::WORK, stopped).await.unwrap().unwrap();
  let mut pending = TcpStream::connect(addr).await.unwrap();
  // The backend has the beginning of a keep-alive request, but not its headers.
  pending
    .write_all(b"POST /api/search HTTP/1.1\r\nConnection: keep-alive\r\n")
    .await
    .unwrap();
  let _ws = fixture
    .ws("192.0.2.1")
    .await
    .expect("HTTP connections must leave the WS listener's capacity available");
  release.send(()).unwrap();
  assert_eq!(classified.await.unwrap().0, 200);
}

#[tokio::test]
async fn s3r_split_listeners_http_rejects_websocket_upgrade() {
  use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut request = format!("ws://{}/", fixture.addr)
    .into_client_request()
    .unwrap();
  request
    .headers_mut()
    .insert("X-Forwarded-For", "192.0.2.1".parse().unwrap());
  let attempted = tokio_tungstenite::connect_async(request).await;
  assert!(
    matches!(attempted, Err(Error::Http(reply)) if reply.status() == 400
        && reply.body().as_deref().is_some_and(|body|
            String::from_utf8_lossy(body).contains("http_listener")))
  );
}

#[tokio::test]
async fn s3r_split_listeners_ws_rejects_http_search() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let (status, reply) = http_page_headers(
    fixture.ws_addr,
    serde_json::json!({"q":"starting"}),
    &[
      ("X-Forwarded-For", "192.0.2.1"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 426);
  assert_eq!(reply["code"], "websocket_required");
}

#[tokio::test]
async fn s3r_ws_admission_leaves_http_search_and_nip11_available() {
  use http_body_util::{BodyExt, Empty};
  use hyper::{Request, body::Bytes, client::conn::http1};
  use hyper_util::rt::TokioIo;
  use tokio_tungstenite::tungstenite::Error;

  let fixture = GateFixture::new(ServeConfig {
    http_connections: 1,
    http_connections_per_ip: 1,
    ws_connections: 2,
    ws_connections_per_ip: 2,
    ..Default::default()
  })
  .await;
  let sockets = [
    fixture.ws("192.0.2.1").await.unwrap(),
    fixture.ws("192.0.2.2").await.unwrap(),
  ];
  let overflow = fixture.ws("192.0.2.3").await;
  assert!(
    matches!(overflow, Err(Error::Http(reply)) if reply.status() == 503),
    "the third WS Upgrade must be refused"
  );
  assert_eq!(fixture.search("192.0.2.3").await.0, 200);
  let tcp = tokio::net::TcpStream::connect(fixture.addr).await.unwrap();
  let (mut client, driver) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
  let driver = tokio::spawn(driver);
  let response = client
    .send_request(
      Request::get("/")
        .header("Host", fixture.addr.to_string())
        .header("Accept", "application/nostr+json")
        .header("X-Forwarded-For", "192.0.2.3")
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())
        .unwrap(),
    )
    .await
    .unwrap();
  assert_eq!(response.status(), 200);
  let info: serde_json::Value =
    serde_json::from_slice(&response.collect().await.unwrap().to_bytes()).unwrap();
  assert_eq!(info["limitation"]["ws_connections"], 2);
  assert_eq!(info["limitation"]["http_connections"], 1);
  assert_eq!(info["limitation"]["ws_connections_per_ip"], 2);
  assert_eq!(info["limitation"]["http_connections_per_ip"], 1);
  assert_eq!(info["limitation"]["ws_max_lifetime"], 3600);
  let description = info["description"].as_str().unwrap();
  assert!(description.contains("close code 1001"));
  assert!(description.contains("resend REQ"));
  driver.await.unwrap().unwrap();
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_ws_upgrade_rejected_total"
    ),
    Some(1.)
  );
  drop(sockets);
  tokio::time::timeout(crate::view::WORK, async {
    loop {
      match fixture.ws("192.0.2.1").await {
        Ok(_) => break,
        Err(Error::Http(reply)) if reply.status() == 503 => {
          tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err(error) => panic!("unexpected response while reclaiming the WS slot: {error}"),
      }
    }
  })
  .await
  .expect("disconnect must return the WS slot");
}

#[tokio::test]
async fn s3r_ws_admission_leaves_http_capacity_for_the_same_client_ip() {
  use tokio_tungstenite::tungstenite::Error;

  let fixture = GateFixture::new(ServeConfig {
    ws_connections_per_ip: 2,
    ..Default::default()
  })
  .await;
  let ip = "192.0.2.1";
  let sockets = [fixture.ws(ip).await.unwrap(), fixture.ws(ip).await.unwrap()];
  let overflow = fixture.ws(ip).await;
  assert!(
    matches!(overflow, Err(Error::Http(reply)) if reply.status() == 503),
    "the third WS Upgrade from the same IP must be refused"
  );
  assert_eq!(fixture.search(ip).await.0, 200);
  let other = fixture.ws("192.0.2.2").await.unwrap();
  drop(sockets);
  drop(other);
}

#[tokio::test]
async fn ws_live_connections_get_a_ping_instead_of_the_idle_close() {
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio::time::{sleep, timeout};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  *fixture.app.ws_idle.lock().unwrap() =
    Some((Duration::from_millis(300), Duration::from_millis(1500)));

  // a live subscription that keeps reading answers the Ping (tungstenite, like a browser): open
  let mut live = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut live,
      json!(["REQ","a",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "a"])
  );
  let mut pings = 0;
  let open = timeout(Duration::from_secs(4), async {
    loop {
      match live.next().await {
        Some(Ok(Message::Ping(_))) => pings += 1,
        other => return other,
      }
    }
  })
  .await;
  assert!(
    open.is_err(),
    "a live connection that answers Pings stays open: {open:?}"
  );
  assert!(pings >= 2, "one Ping per quiet period: {pings}");

  // no subscription: no Ping, the idle close as before
  let mut quiet = fixture.ws("192.0.2.2").await.unwrap();
  let started = std::time::Instant::now();
  match timeout(Duration::from_secs(4), quiet.next()).await.unwrap() {
    Some(Ok(Message::Close(Some(frame)))) => assert_eq!(frame.code, CloseCode::Away),
    other => panic!("expected the idle close, got {other:?}"),
  }
  assert!(started.elapsed() >= Duration::from_millis(1400));

  // a live connection whose client never answers is still closed as idle
  let mut silent = fixture.ws("192.0.2.3").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut silent,
      json!(["REQ","b",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "b"])
  );
  sleep(Duration::from_millis(2500)).await;
  assert!(matches!(silent.next().await, Some(Ok(Message::Ping(_)))));
  match silent.next().await {
    Some(Ok(Message::Close(Some(frame)))) => assert_eq!(frame.code, CloseCode::Away),
    other => panic!("expected the idle close after an unanswered Ping, got {other:?}"),
  }
  drop(live);
}

#[tokio::test]
async fn s3r_ws_lifetime_closes_active_subscriptions_despite_ping() {
  use futures_util::{SinkExt, StreamExt};
  use hyper::body::Bytes;
  use serde_json::json;
  use tokio::time::{interval, timeout};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    ws_max_lifetime: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  for id in ["one", "two"] {
    assert_eq!(
      gate_wire(
        &mut socket,
        json!(["REQ",id,{"search":"sample live:true","limit":0}])
      )
      .await,
      json!(["EOSE", id])
    );
  }
  fixture.registered(2).await;
  let mut ticks = interval(Duration::from_millis(100));
  let mut pongs = 0;
  timeout(Duration::from_secs(4), async {
        loop {
            tokio::select! {
                biased;
                frame = socket.next() => match frame.unwrap().unwrap() {
                    Message::Pong(_) => pongs += 1,
                    Message::Close(Some(frame)) => {
                        assert_eq!(frame.code, CloseCode::Away);
                        assert_eq!(frame.reason, "connection lifetime reached");
                        break;
                    }
                    frame => panic!("unexpected frame: {frame:?}"),
                },
                _ = ticks.tick() => socket.send(Message::Ping(Bytes::from_static(b"alive"))).await.unwrap(),
            }
        }
    }).await.expect("ongoing Ping must not prolong the absolute WS lifetime");
  assert!(pongs >= 2);
  fixture.registered(0).await;
  assert_eq!(fixture.app.limits.subscription_slots_available(), 1024);
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_ws_lifetime_closed_total"
    ),
    Some(1.)
  );
}

#[tokio::test]
async fn s3r_ws_req_waits_for_the_shared_ip_bucket() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    requests_per_minute: 120,
    request_burst: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","queued",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "queued"])
  );
  fixture.registered(1).await;
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_rate_limited_total{reason=\"rate_limited\"}"
    ),
    None
  );
}

#[tokio::test]
async fn s3r_ws_contended_req_ends_socket_when_the_wait_budget_expires() {
  use futures_util::{SinkExt, StreamExt};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    requests_per_minute: 1,
    request_burst: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  socket
    .send(Message::text(
      r#"["REQ","queued",{"search":"sample live:true","limit":0}]"#,
    ))
    .await
    .unwrap();
  let wire = tokio::time::timeout(Duration::from_secs(15), socket.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(
    matches!(&wire, Message::Close(Some(frame)) if frame.code == CloseCode::Away),
    "{wire:?}"
  );
  assert_eq!(fixture.app.limits.subscription_slots_available(), 1024);
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_rate_limited_total{reason=\"rate_limited\"}"
    ),
    Some(1.0)
  );
}

#[tokio::test]
async fn s3r_ws_lifetime_closes_a_parked_subscription_during_generation_change() {
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio::{sync::oneshot, time::timeout};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    ws_max_lifetime: 3,
    live_park_max: 20,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","parked",{"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "parked"])
  );
  fixture.registered(1).await;
  let now = unix_now();
  let damaged = event("signal damaged", 1, now, &[]);
  let next = event("signal next", 1, now, &[]);
  o1_damaged_publication(&fixture, 2, [(damaged.clone(), 4), (next.clone(), 8)]);
  o1_wait_parked(&fixture).await;
  let (reached, stopped) = oneshot::channel();
  let (resume, release) = oneshot::channel();
  *fixture.app.live.before_interval_commit.lock().unwrap() = Some(Gate { reached, release });
  fixture.publish(3, [(damaged, 4), (next, 8)]);
  tokio::time::timeout(crate::view::WORK, stopped)
    .await
    .unwrap()
    .unwrap();
  let output = Arc::clone(&fixture.app.limits.ws_output)
    .try_acquire_many_owned(crate::resources::WS_OUTPUT_BYTES as u32)
    .expect("the parked connection holds no WS output");
  let frame = timeout(crate::view::WORK, socket.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(
    matches!(&frame, Message::Close(Some(close)) if close.code == CloseCode::Away
            && close.reason == "connection lifetime reached"),
    "expected only Close 1001, received {frame:?}"
  );
  drop(output);
  fixture.registered(0).await;
  resume.send(()).unwrap();
  let scrape = fixture.scrape().await;
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_batch"),
    Some(3.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_state"),
    Some(3.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_incomplete_total"),
    Some(2.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_park_expired_total"),
    Some(0.)
  );
}

#[tokio::test]
async fn forwarded_client_connection_exhaustion_spares_other_clients_and_rejects_unknown() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    http_connections: 24,
    http_connections_per_ip: 1,
    ..Default::default()
  })
  .await;
  let mut busy = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut busy,
      json!(["REQ","kept",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "kept"])
  );
  let others = futures_util::future::join_all((2..=18).map(|i| {
    let fixture = &fixture;
    async move { fixture.ws(&format!("192.0.2.{i}")).await.unwrap() }
  }))
  .await;
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let held = tokio::spawn(http_page_headers(
    fixture.addr,
    json!({"q":"starting"}),
    &[
      ("Content-Type", "application/json"),
      ("X-Forwarded-For", "192.0.2.1"),
    ],
  ));
  tokio::time::timeout(crate::view::WORK, stopped)
    .await
    .unwrap()
    .unwrap();
  assert_eq!(fixture.search("192.0.2.1").await.0, 429);
  assert_eq!(fixture.search("192.0.2.19").await.0, 200);
  release.send(()).unwrap();
  assert_eq!(held.await.unwrap().0, 200);
  for headers in [
    vec![("Content-Type", "application/json")],
    vec![
      ("Content-Type", "application/json"),
      ("X-Forwarded-For", "bad"),
    ],
    vec![
      ("Content-Type", "application/json"),
      ("X-Forwarded-For", "127.0.0.1"),
    ],
  ] {
    let bad = http_page_headers(fixture.addr, json!({"q":"starting"}), &headers).await;
    assert_eq!(bad.0, 400);
    assert_eq!(bad.1["code"], "forwarded_client_required");
  }
  assert_eq!(others.len(), 17);
  assert_eq!(
    gate_wire(&mut busy, json!(["COUNT", "kept", {}])).await[0],
    "CLOSED"
  );
}

#[tokio::test]
async fn ws_input_is_charged_per_client_before_decoding_on_either_socket() {
  use futures_util::{SinkExt, StreamExt};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    max_message_length: 16_384,
    ..Default::default()
  })
  .await;
  let mut a = fixture.ws("192.0.2.1").await.unwrap();
  let mut b = fixture.ws("192.0.2.1").await.unwrap();
  for i in 0..4 {
    let socket = if i % 2 == 0 { &mut a } else { &mut b };
    let mut text = r#"["COUNT","probe",{}]"#.to_owned();
    text.extend(std::iter::repeat_n(' ', 16_384 - text.len()));
    socket.send(Message::text(text)).await.unwrap();
    let reply = tokio::time::timeout(crate::view::WORK, socket.next())
      .await
      .unwrap()
      .unwrap()
      .unwrap();
    assert_eq!(
      reply.to_text().unwrap(),
      r#"["CLOSED","probe","unsupported: COUNT needs search"]"#
    );
  }
  b.send(Message::text("X".repeat(16_384))).await.unwrap();
  let reply = tokio::time::timeout(crate::view::WORK, b.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(matches!(reply, Message::Close(Some(frame)) if frame.code == CloseCode::Policy));
  assert_eq!(fixture.search("192.0.2.2").await.0, 200);
}

#[tokio::test]
async fn retained_subscription_bytes_are_bounded_and_leave_http_search_available() {
  use crate::resources::SUBSCRIPTION_BYTES;
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    requests_per_minute: 6000,
    request_burst: 1000,
    ..Default::default()
  })
  .await;
  let mut sockets = Vec::new();
  let sockets_needed = 16;
  for ip in 1..=sockets_needed {
    sockets.push(fixture.ws(&format!("192.0.2.{ip}")).await.unwrap());
  }
  let inadmissible = gate_wire(
    &mut sockets[0],
    json!(["REQ","long",{"search":"sample live:true","#x":["a".repeat(1025)]}]),
  )
  .await;
  assert_eq!(inadmissible[0], "NOTICE");
  let filter = json!({"search":"sample live:true","#x":vec!["a";512],"limit":0});
  let mut filled = false;
  for id in 0..(sockets_needed * 32) {
    let id_text = id.to_string();
    let response = gate_wire(
      &mut sockets[id % sockets_needed],
      json!(["REQ", id_text, filter, filter, filter, filter]),
    )
    .await;
    if response[0] == "CLOSED" {
      assert_eq!(
        response,
        json!(["CLOSED", id_text, "error: subscription memory limit"])
      );
      assert!(id > 100);
      fixture.registered(id as i64).await;
      filled = true;
      break;
    }
    assert_eq!(response, json!(["EOSE", id_text]));
  }
  assert!(filled);
  let free = fixture.app.limits.subscription_memory.available_permits();
  assert!(free < SUBSCRIPTION_BYTES / 20);
  let (status, response) = fixture.search("192.0.2.30").await;
  assert_eq!(status, 200);
  assert_eq!(response["hits"].as_array().unwrap().len(), 1);
  drop(sockets);
  fixture.registered(0).await;
  assert_eq!(
    fixture.app.limits.subscription_memory.available_permits(),
    SUBSCRIPTION_BYTES
  );
}

#[tokio::test]
async fn expensive_live_subscription_does_not_close_or_advance_another_clients_subscription() {
  assert_live_subscription_isolation(false).await;
}

#[tokio::test]
async fn s3r_live_worker_stall_defers_unstarted_subscriptions() {
  assert_live_subscription_isolation(true).await;
}

#[tokio::test]
async fn s3r_o1_large_escaped_publication_delivers_light_subscriptions_in_order() {
  use futures_util::StreamExt;
  use serde_json::{Value, json};
  use tokio::time::timeout;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut sockets = Vec::new();
  for (i, query) in ["signal", "signal", "signal", "absent"]
    .into_iter()
    .enumerate()
  {
    let mut socket = fixture.ws(&format!("192.0.2.{}", i + 1)).await.unwrap();
    assert_eq!(
      gate_wire(
        &mut socket,
        json!(["REQ","live",{"search":format!("{query} live:true"),"limit":0}])
      )
      .await,
      json!(["EOSE", "live"])
    );
    sockets.push(socket);
  }
  fixture.registered(4).await;
  let before = fixture.scrape().await;
  let publication =
    |prom: &str, name: &str| metric(prom, &format!("argus_serve_live_publication_{name}")).unwrap();
  let now = unix_now();
  let padding = "\"".repeat(65_000);
  let events: Vec<_> = (0..200)
    .map(|i| {
      let marker = if matches!(i, 3 | 50 | 100 | 150 | 199) {
        "signal"
      } else {
        "noise"
      };
      event(&format!("{marker} {i} {padding}"), 1, now, &[])
    })
    .collect();
  assert!(serde_json::to_vec(&events[0]).unwrap().len() > 130_000);
  fixture.publish(2, events.iter().cloned().zip(2..));
  wait_for_batch(&fixture.app, 2).await;
  let reads = sockets[..3].iter_mut().map(|socket| async {
    for i in [3, 50, 100, 150, 199] {
      let wire = timeout(Duration::from_secs(50), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap_or_else(|error| panic!("light subscriber read {i}: {error}"));
      let frame: Value = serde_json::from_str(wire.to_text().unwrap()).unwrap();
      if frame[0] == "CLOSED" {
        let observed = fixture.scrape().await;
        panic!(
          "light subscription closed: {frame}, registered={}, state={}",
          fixture.app.metrics.registered.get(),
          publication(&observed, "state")
        );
      }
      assert_eq!(
        (&frame[0], &frame[1], &frame[2]["id"]),
        (&json!("EVENT"), &json!("live"), &json!(events[i].id))
      );
    }
  });
  futures_util::future::join_all(reads).await;
  let after = timeout(Duration::from_secs(20), async {
    loop {
      let after = fixture.scrape().await;
      if publication(&after, "state") != 1. {
        break after;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(publication(&after, "batch"), 2.);
  assert_eq!(publication(&after, "seq"), 201.);
  assert_eq!(publication(&after, "state"), 2.);
  assert_eq!(
    publication(&after, "samples"),
    publication(&before, "samples") + 1.
  );
  assert_eq!(
    publication(&after, "incomplete_total"),
    publication(&before, "incomplete_total")
  );
  println!(
    "O1 adoption to enqueue: {:.3} ms",
    publication(&after, "seconds") * 1000.
  );
  fixture.registered(4).await;

  let marker = event("signal absent next publication", 1, now, &[]);
  fixture.publish(3, events.into_iter().chain([marker.clone()]).zip(2..));
  for socket in &mut sockets {
    assert_eq!(gate_recv(socket).await, json!(["EVENT", "live", marker]));
  }
}

#[tokio::test]
async fn s3r_o1_repeated_preparation_deadlines_preserve_positions_and_publication_time() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::time::timeout;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut plain = fixture.ws("192.0.2.1").await.unwrap();
  let mut raw = fixture.ws("192.0.2.2").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut plain,
      json!(["REQ","plain",{"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "plain"])
  );
  assert_eq!(
    gate_wire(
      &mut raw,
      json!(["REQ","raw",{
          "search":"\"signal\" -t:skip live:true","#t":["keep"],"limit":0
      }])
    )
    .await,
    json!(["EOSE", "raw"])
  );
  fixture.registered(2).await;

  let now = unix_now();
  let first = event("signal first", 1, now, &[&["t", "keep"]]);
  let excluded = event("signal excluded", 1, now, &[&["t", "skip"], &["t", "keep"]]);
  let expired = event(
    "signal expired",
    1,
    now,
    &[&["expiration", "1"], &["t", "keep"]],
  );
  let last = event("signal last", 1, now, &[&["t", "keep"]]);
  let mut gates = (0..3).map(|_| BlockingGate::pair());
  let (gate, mut started, mut release) = gates.next().unwrap();
  *fixture.app.live.before_live_prepare.lock().unwrap() = Some(gate);
  fixture.publish(
    2,
    [
      (first.clone(), 2),
      (excluded.clone(), 4),
      (expired, 7),
      (last.clone(), 9),
    ],
  );
  let publication =
    |prom: &str, name: &str| metric(prom, &format!("argus_serve_live_publication_{name}")).unwrap();
  loop {
    timeout(WORK, started).await.unwrap().unwrap();
    timeout(WORK * 3, fixture.app.limits.live.grace_exceeded.notified())
      .await
      .unwrap();
    let scrape = fixture.scrape().await;
    assert_eq!(publication(&scrape, "state"), 1.);
    assert_eq!(publication(&scrape, "samples"), 0.);
    assert_eq!(publication(&scrape, "incomplete_total"), 0.);
    assert_eq!(fixture.app.metrics.registered.get(), 2);
    let next = gates.next();
    if let Some((gate, next_started, next_release)) = next {
      *fixture.app.live.before_live_prepare.lock().unwrap() = Some(gate);
      release.send(()).unwrap();
      started = next_started;
      release = next_release;
    } else {
      release.send(()).unwrap();
      break;
    }
  }
  for event in [&first, &excluded, &last] {
    assert_eq!(
      gate_recv(&mut plain).await,
      json!(["EVENT", "plain", event])
    );
  }
  for event in [&first, &last] {
    assert_eq!(gate_recv(&mut raw).await, json!(["EVENT", "raw", event]));
  }
  let scrape = fixture.scrape().await;
  assert_eq!(publication(&scrape, "batch"), 2.);
  assert_eq!(publication(&scrape, "seq"), 9.);
  assert_eq!(publication(&scrape, "state"), 2.);
  assert_eq!(publication(&scrape, "samples"), 1.);
  assert_eq!(publication(&scrape, "incomplete_total"), 0.);
  assert!(publication(&scrape, "seconds") >= (WORK * 3).as_secs_f64());
}

async fn o1_light_subscriptions(fixture: &GateFixture) -> [GateClient; 2] {
  use serde_json::json;

  let mut sockets = [
    fixture.ws("192.0.2.1").await.unwrap(),
    fixture.ws("192.0.2.2").await.unwrap(),
  ];
  for socket in &mut sockets {
    assert_eq!(
      gate_wire(
        socket,
        json!(["REQ","live",{"search":"signal live:true","limit":0}])
      )
      .await,
      json!(["EOSE", "live"])
    );
  }
  fixture.registered(2).await;
  sockets
}

#[tokio::test]
async fn s3r_o1_single_document_deadlines_preserve_order_until_repair() {
  assert_single_document_deadlines(false).await;
}

#[tokio::test]
async fn s3r_o1_unidentified_deadline_is_not_a_second_failure_of_the_identified_event() {
  assert_single_document_deadlines(true).await;
}

async fn assert_single_document_deadlines(first_unidentified: bool) {
  use crate::view::WORK;
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio::time::{sleep, timeout};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut sockets = o1_light_subscriptions(&fixture).await;
  let now = unix_now();
  let blocked = event("signal blocked", 1, now, &[]);
  let next = event("signal later", 1, now, &[]);
  let (gate, mut started, mut release) = BlockingGate::pair();
  *fixture.app.live.before_live_prepare.lock().unwrap() = Some(gate);
  fixture.publish(2, [(blocked.clone(), 4), (next.clone(), 8)]);
  for attempt in 1..=5 {
    timeout(WORK, started).await.unwrap().unwrap();
    sleep(WORK + Duration::from_millis(50)).await;
    assert_eq!(fixture.app.metrics.registered.get(), 2);
    if attempt == 5 {
      release.send(()).unwrap();
      break;
    }
    let (gate, next_started, next_release) = BlockingGate::pair();
    let hook = if first_unidentified && attempt == 3 {
      &fixture.app.live.before_live_origin
    } else {
      &fixture.app.live.before_live_prepare
    };
    *hook.lock().unwrap() = Some(gate);
    release.send(()).unwrap();
    started = next_started;
    release = next_release;
  }
  if first_unidentified {
    for socket in &mut sockets {
      assert_eq!(gate_recv(socket).await, json!(["EVENT", "live", blocked]));
      assert_eq!(gate_recv(socket).await, json!(["EVENT", "live", next]));
    }
    let scrape = fixture.scrape().await;
    assert_eq!(
      metric(&scrape, "argus_serve_live_publication_state"),
      Some(2.)
    );
    return;
  }
  let scrape = tokio::select! {
      scrape = o1_wait_parked(&fixture) => scrape,
      frame = sockets[0].next() => panic!("frame before repair: {frame:?}"),
  };
  let (status, page) = http_page_headers(
    fixture.addr,
    json!({"q":"blocked"}),
    &[
      ("X-Forwarded-For", "192.0.2.3"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 200);
  assert_eq!(page["hits"][0]["event"]["id"], json!(blocked.id));
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_state"),
    Some(3.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_samples"),
    Some(0.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_incomplete_total"),
    Some(1.)
  );

  let marker = event("signal next generation", 1, now, &[]);
  fixture.publish(
    3,
    [
      (blocked.clone(), 4),
      (next.clone(), 8),
      (marker.clone(), 12),
    ],
  );
  for socket in &mut sockets {
    for event in [&blocked, &next, &marker] {
      assert_eq!(gate_recv(socket).await, json!(["EVENT", "live", event]));
    }
  }
  fixture.registered(2).await;
}

/// Publish `events` as batch `batch` with the first one unreadable by the live feed (a `_source`
/// that cannot be decoded): every step that reaches it fails until a later publication.
fn o1_damaged_publication(fixture: &GateFixture, batch: u64, events: [(Event, u64); 2]) {
  let damaged = events[0].1;
  fake(&fixture.app).publish(batch, events);
  fake(&fixture.app).damage(damaged);
}

async fn o1_wait_parked(fixture: &GateFixture) -> String {
  use tokio::time::{sleep, timeout};

  timeout(crate::view::WORK, async {
    loop {
      let scrape = fixture.scrape().await;
      if metric(&scrape, "argus_serve_live_reader_parked") == Some(1.) {
        break scrape;
      }
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap()
}

/// The index is read again at the same P (a new poll, nothing new): parked positions stay parked.
async fn o1_reopen_same_batch(fixture: &GateFixture, batch: u64) {
  for _ in 0..3 {
    fixture.app.views.poll_now().await;
    assert_eq!(fixture.app.views.selected().unwrap().batch, batch);
  }
}

#[tokio::test]
async fn s3r_o1_shared_read_error_retries_and_waits_for_a_repaired_publication() {
  use crate::view::WORK;
  use futures_util::{SinkExt, StreamExt};
  use serde_json::json;
  use tokio::time::timeout;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut sockets = o1_light_subscriptions(&fixture).await;
  let now = unix_now();
  let damaged = event("signal repaired", 1, now, &[]);
  let good = event("signal good", 1, now, &[]);
  let (gate, first, release_first) = BlockingGate::pair();
  *fixture.app.live.before_live_origin.lock().unwrap() = Some(gate);
  o1_damaged_publication(&fixture, 2, [(damaged.clone(), 4), (good.clone(), 8)]);
  timeout(WORK, first).await.unwrap().unwrap();
  let (gate, second, release_second) = BlockingGate::pair();
  *fixture.app.live.before_live_origin.lock().unwrap() = Some(gate);
  release_first.send(()).unwrap();
  tokio::select! {
      result = timeout(WORK, second) => result.unwrap().unwrap(),
      frame = sockets[0].next() => panic!("shared read error sent a frame: {frame:?}"),
  }
  assert_eq!(fixture.app.metrics.registered.get(), 2);
  release_second.send(()).unwrap();

  let parked = o1_wait_parked(&fixture).await;
  assert_eq!(
    metric(&parked, "argus_serve_live_publication_state"),
    Some(3.)
  );
  assert_eq!(
    metric(&parked, "argus_serve_live_publication_samples"),
    Some(0.)
  );
  let (gate, retried, release) = BlockingGate::pair();
  *fixture.app.live.before_live_origin.lock().unwrap() = Some(gate);
  o1_reopen_same_batch(&fixture, 2).await;
  assert!(timeout(Duration::from_millis(200), retried).await.is_err());
  drop(release);
  fixture.app.live.before_live_origin.lock().unwrap().take();
  for socket in &mut sockets {
    assert_eq!(
      gate_wire(socket, json!(["COUNT", "still-open", {}])).await,
      json!(["CLOSED", "still-open", "unsupported: COUNT needs search"])
    );
  }
  let memory = &fixture.app.limits.subscription_memory;
  let stable_memory = memory.available_permits();
  let mut churn = fixture.ws("192.0.2.3").await.unwrap();
  let words = (0..32)
    .map(|n| format!("word{n}"))
    .collect::<Vec<_>>()
    .join(" ");
  let mut req = vec![json!("REQ"), json!("work")];
  req.extend((0..8).map(|_| json!({ "search": words, "limit": 0 })));
  let req = Message::text(serde_json::Value::Array(req).to_string());
  let mut cancelled_workers = Vec::new();
  for _ in 0..2 {
    let (gate, started, release) = BlockingGate::pair();
    fixture
      .app
      .initial_worker_gates
      .lock()
      .unwrap()
      .push_back(gate);
    churn.send(req.clone()).await.unwrap();
    timeout(WORK, started).await.unwrap().unwrap();
    cancelled_workers.push(release);
  }
  churn
    .send(Message::text(r#"["CLOSE","work"]"#))
    .await
    .unwrap();
  assert_eq!(
    gate_wire(&mut churn, json!(["COUNT", "cancelled", {}])).await,
    json!(["CLOSED", "cancelled", "unsupported: COUNT needs search"])
  );
  assert!(memory.available_permits() < stable_memory);
  fixture.publish(3, [(damaged.clone(), 4), (good.clone(), 8)]);
  for socket in &mut sockets {
    for event in [&damaged, &good] {
      assert_eq!(gate_recv(socket).await, json!(["EVENT", "live", event]));
    }
  }
  let recovered = fixture.scrape().await;
  assert_eq!(
    metric(
      &recovered,
      "argus_serve_live_publication_registration_in_flight"
    ),
    Some(2.0)
  );
  for release in cancelled_workers {
    release.send(()).unwrap();
  }
  fixture.app.limits.background_queries.wait_for_idle().await;
  assert_eq!(memory.available_permits(), stable_memory);
  assert_eq!(
    metric(&recovered, "argus_serve_live_reader_parked"),
    Some(0.)
  );
  assert_eq!(
    metric(&recovered, "argus_serve_live_publication_state"),
    Some(2.)
  );
  assert_eq!(
    metric(&recovered, "argus_serve_live_publication_samples"),
    Some(1.)
  );
  assert_eq!(
    metric(&recovered, "argus_serve_live_publication_incomplete_total"),
    Some(1.)
  );
  fixture.registered(2).await;
}

#[tokio::test]
async fn s3r_o1_park_deadline_survives_activity_reopen_and_adoption() {
  use futures_util::{SinkExt, StreamExt};
  use serde_json::{Value, json};
  use tokio::time::{sleep, sleep_until, timeout_at};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    live_park_max: 4,
    ..Default::default()
  })
  .await;
  let [mut live, mut also_parked] = o1_light_subscriptions(&fixture).await;
  let now = unix_now();
  let damaged = event("signal damaged", 1, now, &[]);
  o1_damaged_publication(
    &fixture,
    2,
    [
      (damaged.clone(), 4),
      (event("signal initial later", 1, now, &[]), 8),
    ],
  );
  o1_wait_parked(&fixture).await;
  let parked_at = Instant::now();
  let mut healthy = fixture.ws("192.0.2.3").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut healthy,
      json!(["REQ","healthy",{"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "healthy"])
  );
  o1_reopen_same_batch(&fixture, 2).await;
  assert_eq!(
    gate_wire(&mut live, json!(["COUNT", "during-reopen", {}])).await,
    json!(["CLOSED", "during-reopen", "unsupported: COUNT needs search"])
  );

  sleep_until((parked_at + Duration::from_millis(1400)).into()).await;
  let marker = event("signal unaffected", 1, now, &[]);
  o1_damaged_publication(&fixture, 3, [(damaged, 4), (marker.clone(), 12)]);
  wait_for_batch(&fixture.app, 3).await;
  o1_wait_parked(&fixture).await;
  let charged = fixture.app.limits.subscription_memory.available_permits();
  let (unaffected_at, closed_at) = tokio::join!(
    async {
      assert_eq!(
        gate_recv(&mut healthy).await,
        json!(["EVENT", "healthy", marker])
      );
      Instant::now()
    },
    async {
      let mut activity = 0;
      timeout_at((parked_at + Duration::from_millis(9750)).into(), async {
        loop {
          live
            .send(Message::text(r#"["COUNT","activity",{}]"#))
            .await
            .unwrap();
          let wire = live.next().await.unwrap().unwrap();
          if let Message::Close(Some(frame)) = wire {
            assert_eq!(frame.code, CloseCode::Away);
            assert_eq!(frame.reason, "live delivery interrupted; please reconnect");
            assert!(activity >= 2);
            break Instant::now();
          }
          let reply: Value = serde_json::from_str(wire.to_text().unwrap()).unwrap();
          assert_eq!(
            reply,
            json!(["CLOSED", "activity", "unsupported: COUNT needs search"])
          );
          activity += 1;
          sleep(Duration::from_millis(100)).await;
        }
      })
      .await
      .expect("park deadline must remain anchored to the first wait")
    }
  );
  assert!(unaffected_at < closed_at);
  let second = tokio::time::timeout(Duration::from_secs(6), also_parked.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(matches!(second, Message::Close(Some(frame))
        if frame.code == CloseCode::Away && frame.reason == "live delivery interrupted; please reconnect"));
  fixture.registered(1).await;
  let metrics = fixture.scrape().await;
  assert_eq!(
    metric(&metrics, "argus_serve_live_park_expired_total"),
    Some(2.)
  );
  assert_eq!(
    metric(&metrics, "argus_serve_live_park_oldest_seconds"),
    Some(0.)
  );
  assert_eq!(fixture.app.limits.subscription_slots_available(), 1023);
  assert!(fixture.app.limits.subscription_memory.available_permits() > charged);
}

async fn assert_live_subscription_isolation(stall_worker: bool) {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::{sync::oneshot, time::timeout};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let heavy_number = fixture
    .app
    .next_version
    .load(std::sync::atomic::Ordering::Relaxed);
  let mut heavy = fixture.ws("192.0.2.1").await.unwrap();
  let mut light = fixture.ws("192.0.2.2").await.unwrap();
  // Evaluating the heavy subscription takes longer than its share of a step.
  *fixture.app.live.slow_match.lock().unwrap() = Some((heavy_number, Duration::from_millis(200)));
  assert_eq!(
    gate_wire(
      &mut heavy,
      json!(["REQ","heavy",{
          "search":"sample live:true", "#t":["match"], "limit":0
      }])
    )
    .await,
    json!(["EOSE", "heavy"])
  );
  assert_eq!(
    gate_wire(
      &mut light,
      json!(["REQ","light",{
          "search":"sample live:true", "limit":0
      }])
    )
    .await,
    json!(["EOSE", "light"])
  );
  fixture.registered(2).await;
  let events: Vec<_> = (0..12)
    .map(|i| {
      event(
        &format!("sample {i} {}", "filler ".repeat(600)),
        1,
        unix_now(),
        &[&["t", "match"]],
      )
    })
    .collect();
  let stall = stall_worker.then(|| {
    let (reached, stopped) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *fixture.app.live.before_live_match.lock().unwrap() = Some(BlockingGate {
      reached,
      release: blocked,
    });
    (stopped, release)
  });
  fixture.publish(2, events.iter().cloned().zip(2..));
  let registered_before_recovery = if let Some((stopped, release)) = stall {
    timeout(WORK, stopped).await.unwrap().unwrap();
    // Wait for the running worker's own cancellation grace to expire.
    timeout(WORK * 3, fixture.app.limits.live.grace_exceeded.notified())
      .await
      .unwrap();
    let registered = fixture.app.metrics.registered.get();
    release.send(()).unwrap();
    Some(registered)
  } else {
    None
  };
  let first = gate_recv(&mut light).await;
  assert_eq!(
    first[0], "EVENT",
    "the unstarted subscription received {first}"
  );
  assert_eq!(
    first,
    json!(["EVENT", "light", events[0]]),
    "the unstarted subscription must resume from its original position"
  );
  if let Some(registered) = registered_before_recovery {
    assert_eq!(
      registered, 2,
      "both subscriptions were waiting for the worker"
    );
  }
  assert_eq!(
    gate_recv(&mut heavy).await,
    json!(["CLOSED", "heavy", "error: live catch-up unavailable"])
  );
  if stall_worker {
    assert_eq!(
      *fixture.app.live.own_cost_failures.lock().unwrap(),
      [heavy_number]
    );
  }
  for event in &events[1..] {
    assert_eq!(
      gate_recv(&mut light).await,
      json!(["EVENT", "light", event])
    );
  }
  let marker = event("sample marker", 1, unix_now(), &[]);
  fixture.publish(3, events.into_iter().chain([marker.clone()]).zip(2..));
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", marker])
  );
  assert_eq!(fixture.app.metrics.registered.get(), 1);
}

#[tokio::test]
async fn s3r_live_recovery_crosses_positions_and_preserves_versions() {
  use crate::view::WORK;
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::time::timeout;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut slow = fixture.ws("192.0.2.1").await.unwrap();
  let mut light = fixture.ws("192.0.2.2").await.unwrap();
  let mut other = fixture.ws("192.0.2.3").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut light,
      json!(["REQ","light",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "light"])
  );
  let slow_number = fixture
    .app
    .next_version
    .load(std::sync::atomic::Ordering::Relaxed);
  assert_eq!(
    gate_wire(
      &mut slow,
      json!(["REQ","slow",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "slow"])
  );
  for id in ["close", "replace"] {
    assert_eq!(
      gate_wire(
        &mut other,
        json!(["REQ",id,{"search":"sample live:true","limit":0}])
      )
      .await,
      json!(["EOSE", id])
    );
  }
  fixture.registered(4).await;
  let (gate, stopped, release) = BlockingGate::pair();
  *fixture.app.live.before_live_match.lock().unwrap() = Some(gate);
  let removed = event("sample removed", 1, unix_now(), &[]);
  fixture.publish(2, [(removed, 4)]);
  timeout(WORK, stopped).await.unwrap().unwrap();
  let available = fixture.app.limits.subscription_memory.available_permits();
  other
    .send(Message::text(r#"["CLOSE","close"]"#))
    .await
    .unwrap();
  assert_eq!(
    gate_wire(
      &mut other,
      json!(["REQ","replace",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "replace"])
  );
  fixture.registered(3).await;
  assert!(fixture.app.limits.subscription_memory.available_permits() < available);

  let first = event("sample current", 1, unix_now(), &[]);
  let expired = event("sample expired", 1, unix_now(), &[&["expiration", "1"]]);
  fixture.publish(3, [(first.clone(), 8), (expired, 9)]);
  wait_for_batch(&fixture.app, 3).await;
  let (gate, stopped_individual, release_individual) = BlockingGate::pair();
  *fixture.app.live.before_individual_match.lock().unwrap() = Some((slow_number, gate));
  timeout(WORK * 3, fixture.app.limits.live.grace_exceeded.notified())
    .await
    .unwrap();
  release.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", first])
  );
  assert_eq!(
    gate_recv(&mut other).await,
    json!(["EVENT", "replace", first])
  );
  timeout(WORK * 2, stopped_individual)
    .await
    .unwrap()
    .unwrap();

  let marker = event("sample marker", 1, unix_now(), &[]);
  fixture.publish(4, [(first.clone(), 8), (marker.clone(), 13)]);
  wait_for_batch(&fixture.app, 4).await;
  timeout(WORK * 3, fixture.app.limits.live.grace_exceeded.notified())
    .await
    .unwrap();
  release_individual.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", marker])
  );
  assert_eq!(
    gate_recv(&mut other).await,
    json!(["EVENT", "replace", marker])
  );
  assert_eq!(
    gate_wire(&mut light, json!(["COUNT", "end", {}])).await,
    json!(["CLOSED", "end", "unsupported: COUNT needs search"])
  );
  assert_eq!(gate_recv(&mut slow).await, json!(["EVENT", "slow", first]));
  assert_eq!(gate_recv(&mut slow).await, json!(["EVENT", "slow", marker]));
  assert!(fixture.app.limits.subscription_memory.available_permits() > available);
}

#[tokio::test]
async fn s3r_live_worker_deadlines_count_across_adoptions() {
  assert_individual_interruptions_across_adoptions().await;
}

async fn assert_individual_interruptions_across_adoptions() {
  use crate::view::WORK;
  use serde_json::json;
  use tokio::time::timeout;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut light = fixture.ws("192.0.2.2").await.unwrap();
  let mut slow = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut light,
      json!(["REQ","light",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "light"])
  );
  let number = fixture
    .app
    .next_version
    .load(std::sync::atomic::Ordering::Relaxed);
  assert_eq!(
    gate_wire(
      &mut slow,
      json!(["REQ","slow",{"search":"sample live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "slow"])
  );
  fixture.registered(2).await;
  let (shared, started, release_shared) = BlockingGate::pair();
  let (first, first_started, release_first) = BlockingGate::pair();
  *fixture.app.live.before_live_match.lock().unwrap() = Some(shared);
  *fixture.app.live.before_individual_match.lock().unwrap() = Some((number, first));
  let mut events = vec![(event("sample initial", 1, unix_now(), &[]), 2)];
  fixture.publish(2, events.clone());
  timeout(WORK, started).await.unwrap().unwrap();
  let grace = &fixture.app.limits.live.grace_exceeded;
  timeout(WORK * 3, grace.notified()).await.unwrap();
  release_shared.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", events[0].0])
  );
  timeout(WORK, first_started).await.unwrap().unwrap();

  let (second, second_started, release_second) = BlockingGate::pair();
  *fixture.app.live.before_individual_match.lock().unwrap() = Some((number, second));
  events.push((event("sample second", 1, unix_now(), &[]), 4));
  fixture.publish(3, events.clone());
  wait_for_batch(&fixture.app, 3).await;
  timeout(WORK * 3, grace.notified()).await.unwrap();
  release_first.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", events[1].0])
  );
  timeout(WORK, second_started).await.unwrap().unwrap();

  events.push((event("sample third", 1, unix_now(), &[]), 7));
  fixture.publish(4, events.clone());
  wait_for_batch(&fixture.app, 4).await;
  timeout(WORK * 3, grace.notified()).await.unwrap();
  release_second.send(()).unwrap();
  assert_eq!(
    gate_recv(&mut light).await,
    json!(["EVENT", "light", events[2].0])
  );
  let actual = gate_recv(&mut slow).await;
  assert_eq!(
    actual[0], "CLOSED",
    "worker deadlines must survive a new P, got {}",
    actual[0]
  );
  assert_eq!(
    actual,
    json!(["CLOSED", "slow", "error: live catch-up unavailable"])
  );
  fixture.registered(1).await;
  assert_eq!(
    gate_wire(&mut light, json!(["COUNT", "end", {}])).await,
    json!(["CLOSED", "end", "unsupported: COUNT needs search"])
  );
}

#[tokio::test]
async fn s3r_c10_excludes_versions_closed_before_adoption() {
  use crate::view::WORK;
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::time::timeout;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ended = fixture.ws("192.0.2.1").await.unwrap();
  let mut active = fixture.ws("192.0.2.2").await.unwrap();
  for (socket, id) in [(&mut ended, "ended"), (&mut active, "active")] {
    assert_eq!(
      gate_wire(
        socket,
        json!(["REQ",id,{"search":"sample live:true","limit":0}])
      )
      .await,
      json!(["EOSE", id])
    );
  }
  fixture.registered(2).await;
  let (reached, pause) = tokio::sync::oneshot::channel();
  let (resume, release) = tokio::sync::oneshot::channel();
  *fixture.app.live.before_interval_commit.lock().unwrap() = Some(Gate { reached, release });
  let superseded = event("sample superseded", 1, unix_now(), &[]);
  fixture.publish(2, [(superseded.clone(), 3)]);
  timeout(WORK, pause).await.unwrap().unwrap();
  let (reached, stopped) = tokio::sync::oneshot::channel();
  let (release_removal, release) = tokio::sync::oneshot::channel();
  *fixture.app.live.before_version_remove.lock().unwrap() = Some(Gate { reached, release });
  ended
    .send(Message::text(r#"["CLOSE","ended"]"#))
    .await
    .unwrap();
  timeout(WORK, stopped).await.unwrap().unwrap();
  let marker = event("sample marker", 1, unix_now(), &[]);
  fixture.publish(3, [(marker.clone(), 6)]);
  wait_for_batch(&fixture.app, 3).await;
  release_removal.send(()).unwrap();
  resume.send(()).unwrap();
  // The held step completes its P (3) with the event it fetched, though the index has since
  // dropped it (serve does not recheck a step against the store, plan option (c)).
  assert_eq!(
    gate_recv(&mut active).await,
    json!(["EVENT", "active", superseded])
  );
  assert_eq!(
    gate_recv(&mut active).await,
    json!(["EVENT", "active", marker])
  );
  fixture.registered(1).await;
  let scrape = fixture.scrape().await;
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_state"),
    Some(2.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_live_publication_incomplete_total"),
    Some(1.)
  );
}

#[tokio::test]
async fn search_rejects_ambiguous_content_types_and_accepts_one_charset() {
  use serde_json::json;
  let fixture = GateFixture::new(ServeConfig::default()).await;
  for (values, expected) in [
    (vec!["application/json", "application/json"], 415),
    (vec!["application/json, application/json"], 415),
    (vec!["application/json; charset=utf-8; charset=utf-8"], 415),
    (vec!["application/json; charset=\"utf-8"], 415),
    (vec!["application/json; charset=\"UTF-8\""], 200),
  ] {
    let mut headers = vec![("X-Forwarded-For", "192.0.2.1")];
    headers.extend(values.into_iter().map(|value| ("Content-Type", value)));
    let result = http_page_headers(fixture.addr, json!({"q":"starting"}), &headers).await;
    assert_eq!(result.0, expected);
  }
}

pub(crate) fn event(text: &str, kind: u16, created_at: u64, tags: &[&[&str]]) -> Event {
  signed(text, kind, created_at, tags, [7; 32])
}

/// An event signed with `secret`.
pub(crate) fn signed(
  text: &str,
  kind: u16,
  created_at: u64,
  tags: &[&[&str]],
  secret: [u8; 32],
) -> Event {
  let secp = Secp256k1::new();
  let key = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array(secret).unwrap());
  let mut event = Event {
    id: EventId::from_bytes([0; 32]),
    pubkey: Pubkey::from_bytes(key.x_only_public_key().0.serialize()),
    sig: Signature::from_bytes([0; 64]),
    created_at,
    kind,
    tags: tags
      .iter()
      .map(|tag| tag.iter().map(|value| (*value).into()).collect())
      .collect(),
    content: Sensitive::new(text.into()),
  };
  event.id = event.compute_id();
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &key)
      .to_byte_array(),
  );
  event
}

#[test]
fn limits_public_acceptance() {
  let config = ServeConfig {
    http_connections: 512,
    http_connections_per_ip: 64,
    ws_connections: 4096,
    ws_connections_per_ip: 64,
    max_message_length: 65536,
    ..Default::default()
  };
  assert!(
    Limits::new(config).is_ok(),
    "public limits must be accepted"
  );
}

#[tokio::test]
async fn limits_codec_small_replies_leave_capacity_for_large_events() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let budget = &fixture.app.limits.ws_backing;
  let _pressure = budget
    .try_acquire_many((budget.available_permits() - 4 * 64 * 1024) as u32)
    .unwrap();
  let mut connections = Vec::new();
  for client in 1..=4 {
    let mut ws = fixture.ws(&format!("192.0.2.{client}")).await.unwrap();
    assert_eq!(
      gate_wire(&mut ws, json!(["COUNT", "ready", {}])).await,
      json!(["CLOSED", "ready", "unsupported: COUNT needs search"])
    );
    connections.push(ws);
  }
  let ws = &mut connections[0];
  assert_eq!(
    gate_wire(
      ws,
      json!(["REQ", "live", {"search":"paid live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let large = event(&format!("paid {}", "\"".repeat(65_000)), 1, unix_now(), &[]);
  fixture.publish(2, [(large.clone(), 2)]);
  assert_eq!(
    gate_recv(&mut connections[0]).await,
    json!(["EVENT", "live", large])
  );
  for ws in &mut connections[1..] {
    assert_eq!(
      gate_wire(ws, json!(["COUNT", "alive", {}])).await,
      json!(["CLOSED", "alive", "unsupported: COUNT needs search"])
    );
  }
}

#[tokio::test]
async fn limits_codec_upgrade_and_control_survive_growth_exhaustion() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let budget = &fixture.app.limits.ws_backing;
  let _pressure = budget
    .try_acquire_many(budget.available_permits() as u32)
    .unwrap();
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "live", {"search":"paid live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let large = event(&format!("paid {}", "\"".repeat(65_000)), 1, unix_now(), &[]);
  fixture.publish(2, [(large, 2)]);
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["CLOSED", "live", "error: subscription output limit"])
  );
  fixture.registered(0).await;
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "alive", {}])).await,
    json!(["CLOSED", "alive", "unsupported: COUNT needs search"])
  );
}

#[tokio::test]
async fn limits_codec_base_reservation_precedes_upgrade() {
  use serde_json::json;
  use tokio_tungstenite::tungstenite::Error;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let base = &fixture.app.limits.ws_codec_base;
  let reserve = base
    .try_acquire_many(base.available_permits() as u32)
    .unwrap();
  let Err(Error::Http(reply)) = fixture.ws("192.0.2.1").await else {
    panic!("Upgrade was not rejected as HTTP before admitting a session");
  };
  assert_eq!(reply.status(), 503);
  drop(reserve);
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "alive", {}])).await,
    json!(["CLOSED", "alive", "unsupported: COUNT needs search"])
  );
}

#[tokio::test]
async fn limits_codec_drops_unused_growth_after_close() {
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::sync::oneshot;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","live",{"search":"paid live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let before = fixture.app.limits.ws_backing_bytes();
  let (reached, sending) = oneshot::channel();
  let (release, resume) = oneshot::channel();
  *fixture.app.before_ws_event_handoff.lock().unwrap() = Some(Gate {
    reached,
    release: resume,
  });
  let posted = event(&format!("paid {}", "\"".repeat(65_000)), 1, unix_now(), &[]);
  fixture.publish(2, [(posted, 2)]);
  tokio::time::timeout(crate::view::WORK, sending)
    .await
    .unwrap()
    .unwrap();
  ws.send(Message::text(r#"["CLOSE","live"]"#)).await.unwrap();
  fixture.registered(0).await;
  release.send(()).unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "alive", {}])).await,
    json!(["CLOSED", "alive", "unsupported: COUNT needs search"])
  );
  assert_eq!(fixture.app.limits.ws_backing_bytes(), before);
}

#[tokio::test]
async fn limits_codec_retains_charge_after_close() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ws = fixture.ws("192.0.2.20").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","one",{"search":"paid live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "one"])
  );
  let gauge = "argus_serve_work{resource=\"ws_backing_bytes\"}";
  let before = metric(&fixture.scrape().await, gauge).unwrap_or_default();
  // Escaping makes the serialized EVENT large while keeping the content within 64 KiB.
  let posted = event(&format!("paid {}", "\"".repeat(65_000)), 1, unix_now(), &[]);
  fixture.publish(2, [(posted.clone(), 2)]);
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "one", posted]));
  use futures_util::SinkExt;
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    r#"["CLOSE","one"]"#,
  ))
  .await
  .unwrap();
  fixture.registered(0).await;
  assert!(metric(&fixture.scrape().await, gauge).unwrap_or_default() > before);
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "alive", {}])).await[0],
    "CLOSED"
  );
  drop(ws);
  tokio::time::timeout(crate::view::WORK, async {
    while metric(&fixture.scrape().await, gauge).unwrap_or_default() != 0.0 {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
}

#[tokio::test]
async fn limits_subscription_rejection_reasons() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    max_subscriptions: 1,
    ..Default::default()
  })
  .await;
  let mut ws = fixture.ws("192.0.2.20").await.unwrap();
  for id in ["one", "two"] {
    let reply = gate_wire(
      &mut ws,
      json!(["REQ",id,{"search":"starting live:true","limit":0}]),
    )
    .await;
    assert_eq!(reply, json!(["EOSE", id]));
    if id == "two" {
      // over the connection's live slots: answered once, then closed with the reason
      assert_eq!(
        gate_recv(&mut ws).await,
        json!([
          "CLOSED",
          "two",
          "live updates unavailable: connection subscription limit"
        ])
      );
    }
  }
  fixture.registered(1).await;
  assert_eq!(fixture.search("192.0.2.20").await.0, 200);
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_max_total_subscriptions"
    ),
    Some(1024.0)
  );
}

#[tokio::test]
async fn limits_ip_subscription_boundary_and_replacement() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    ws_connections_per_ip: 4,
    max_subscriptions: 2,
    max_total_subscriptions: 5,
    max_subscriptions_per_ip: Some(3),
    ..Default::default()
  })
  .await;
  let req = |id| json!(["REQ",id,{"search":"starting live:true","limit":0}]);
  let mut one = fixture.ws("192.0.2.1").await.unwrap();
  let mut two = fixture.ws("192.0.2.1").await.unwrap();
  let mut other = fixture.ws("192.0.2.2").await.unwrap();
  let mut spare = fixture.ws("192.0.2.3").await.unwrap();
  assert_eq!(gate_wire(&mut one, req("a")).await, json!(["EOSE", "a"]));
  assert_eq!(gate_wire(&mut one, req("b")).await, json!(["EOSE", "b"]));
  assert_eq!(gate_wire(&mut two, req("c")).await, json!(["EOSE", "c"]));
  let ip_full = json!([
    "CLOSED",
    "d",
    "live updates unavailable: client subscription limit"
  ]);
  assert_eq!(gate_wire(&mut two, req("d")).await, json!(["EOSE", "d"]));
  assert_eq!(gate_recv(&mut two).await, ip_full);
  assert_eq!(gate_wire(&mut one, req("d")).await, json!(["EOSE", "d"]));
  assert_eq!(gate_recv(&mut one).await, ip_full);
  assert_eq!(gate_wire(&mut other, req("a")).await, json!(["EOSE", "a"]));
  assert_eq!(gate_wire(&mut other, req("b")).await, json!(["EOSE", "b"]));
  fixture.registered(5).await;
  assert_eq!(gate_wire(&mut spare, req("a")).await, json!(["EOSE", "a"]));
  assert_eq!(
    gate_recv(&mut spare).await,
    json!([
      "CLOSED",
      "a",
      "live updates unavailable: subscription limit"
    ])
  );
  assert_eq!(gate_wire(&mut two, req("c")).await, json!(["EOSE", "c"]));
  fixture.registered(5).await;
  assert_eq!(fixture.search("192.0.2.2").await.0, 200);
  drop(two);
  fixture.registered(4).await;
  assert_eq!(gate_wire(&mut spare, req("a")).await, json!(["EOSE", "a"]));
}

/// A search in newest order stays open after EOSE without any modifier, and its client ends it.
#[tokio::test]
async fn newest_order_stays_open_until_close() {
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  for (id, search) in [("plain", "starting"), ("newest", "starting sort:newest")] {
    assert_eq!(
      gate_wire(&mut ws, json!(["REQ",id,{"search":search,"limit":0}])).await,
      json!(["EOSE", id])
    );
  }
  fixture.registered(2).await;
  let item = event("starting fresh", 1, unix_now(), &[]);
  fixture.publish(2, [(item.clone(), 2)]);
  let mut got = [gate_recv(&mut ws).await, gate_recv(&mut ws).await];
  got.sort_by_key(|m| m[1].as_str().unwrap().to_owned());
  assert_eq!(
    got,
    [
      json!(["EVENT", "newest", item]),
      json!(["EVENT", "plain", item])
    ]
  );
  ws.send(Message::text(r#"["CLOSE","plain"]"#))
    .await
    .unwrap();
  fixture.registered(1).await;
  // an older page (every filter ends in the past) cannot get new posts: one-time
  let past = unix_now() - 60;
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","older",{"search":"starting","until":past,"limit":0}])
    )
    .await,
    json!(["EOSE", "older"])
  );
  assert_eq!(
    gate_recv(&mut ws).await,
    json!([
      "CLOSED",
      "older",
      "live updates only without an until in the past"
    ])
  );
  assert_eq!(fixture.app.limits.reserved_live_subscriptions(), 1);
  // one filter open towards the future keeps the REQ live
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","mixed",{"search":"starting","until":past,"limit":0},{"search":"starting","until":past + 3600,"limit":0}])
    )
    .await,
    json!(["EOSE", "mixed"])
  );
  fixture.registered(2).await;
  assert_eq!(fixture.app.limits.reserved_live_subscriptions(), 2);
  // replacing a live REQ by a past one frees its slot and registration
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","mixed",{"search":"starting","until":past,"limit":0}])
    )
    .await,
    json!(["EOSE", "mixed"])
  );
  assert_eq!(
    gate_recv(&mut ws).await,
    json!([
      "CLOSED",
      "mixed",
      "live updates only without an until in the past"
    ])
  );
  fixture.registered(1).await;
  assert_eq!(fixture.app.limits.reserved_live_subscriptions(), 1);
}

#[tokio::test]
async fn limits_empty_subscription_survives() {
  use futures_util::{SinkExt, StreamExt};
  use serde_json::json;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ","quiet",{"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "quiet"])
  );
  fixture.registered(1).await;
  let no_match = event("unrelated", 1, unix_now(), &[]);
  fixture.publish(2, [(no_match.clone(), 2)]);
  wait_for_batch(&fixture.app, 2).await;
  ws.send(Message::Ping(vec![9].into())).await.unwrap();
  assert_eq!(
    ws.next().await.unwrap().unwrap(),
    Message::Pong(vec![9].into())
  );
  fixture.registered(1).await;
  let posted = event("signal", 1, unix_now(), &[]);
  fixture.publish(3, [(no_match, 2), (posted.clone(), 3)]);
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "quiet", posted]));
}

#[tokio::test]
async fn limits_output_failure_after_handoff() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut saturated = fixture.ws("192.0.2.5").await.unwrap();
  let mut healthy = fixture.ws("192.0.2.6").await.unwrap();
  let req = |id| json!(["REQ",id,{"search":"signal live:true","limit":0}]);
  assert_eq!(
    gate_wire(&mut saturated, req("at-cap")).await,
    json!(["EOSE", "at-cap"])
  );
  assert_eq!(
    gate_wire(&mut healthy, req("normal")).await,
    json!(["EOSE", "normal"])
  );
  fixture.registered(2).await;
  fixture.app.live.fill_output_budget_for_test(1);
  let posted = event("signal", 1, unix_now(), &[]);
  fixture.publish(2, [(posted.clone(), 2)]);
  assert_eq!(
    gate_recv(&mut saturated).await,
    json!(["CLOSED", "at-cap", "error: subscription output limit"])
  );
  assert_eq!(
    gate_recv(&mut healthy).await,
    json!(["EVENT", "normal", posted])
  );
  fixture.registered(1).await;
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_live_publication_state"
    ),
    Some(3.0)
  );
  assert_eq!(
    gate_wire(&mut saturated, req("again")).await,
    json!(["EOSE", "again"])
  );
}

#[tokio::test]
async fn s3r_once_completes_in_wire_order() {
  use serde_json::json;
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let first = gate_wire(
    &mut socket,
    json!(["REQ", "once", {"search":"starting sort:relevance"}]),
  )
  .await;
  assert_eq!(first[0], "EVENT");
  assert_eq!(gate_recv(&mut socket).await, json!(["EOSE", "once"]));
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "once",
      "live updates only in newest order without offset:"
    ])
  );
  fixture.registered(0).await;
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ", "live", {"search":"starting live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let later = event("starting next", 1, unix_now(), &[]);
  fixture.publish(2, [(later.clone(), 2)]);
  assert_eq!(
    gate_recv(&mut socket).await,
    json!(["EVENT", "live", later])
  );
}

#[tokio::test]
async fn s3r_http_live_modifier_requires_ws() {
  use serde_json::json;
  let fixture = GateFixture::new(ServeConfig::default()).await;
  for q in ["starting live:false", "starting live:true"] {
    let (status, payload) = http_page_headers(
      fixture.addr,
      json!({"q":q,"cursor":"invalid"}),
      &[
        ("Content-Type", "application/json"),
        ("X-Forwarded-For", "192.0.2.1"),
      ],
    )
    .await;
    assert_eq!(status, 422, "{payload}");
    assert!(
      payload.to_string().contains("live_requires_websocket"),
      "{payload}"
    );
  }
}

#[tokio::test]
async fn s3r_live_park_expiry_disconnects_without_closed() {
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    live_park_max: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  for id in ["live", "also-live"] {
    assert_eq!(
      gate_wire(
        &mut socket,
        json!(["REQ", id, {"search":"signal live:true","limit":0}])
      )
      .await,
      json!(["EOSE", id])
    );
  }
  fixture.registered(2).await;
  o1_damaged_publication(
    &fixture,
    2,
    [
      (event("signal damaged", 1, unix_now(), &[]), 4),
      (event("signal later", 1, unix_now(), &[]), 8),
    ],
  );
  o1_wait_parked(&fixture).await;
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ", "healthy", {"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "healthy"]),
  );
  fixture.registered(3).await;

  let result = tokio::time::timeout(Duration::from_secs(7), socket.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  let Message::Close(Some(reason)) = result else {
    panic!("expected close frame, got {result:?}")
  };
  assert_eq!(reason.code, CloseCode::Away);
  assert_eq!(reason.reason, "live delivery interrupted; please reconnect");
  let metrics = fixture.scrape().await;
  assert_eq!(
    metric(&metrics, "argus_serve_live_park_expired_total"),
    Some(2.)
  );
  assert_eq!(
    metric(&metrics, "argus_serve_ws_live_park_closed_total"),
    Some(1.)
  );
}

#[tokio::test]
async fn s3r_initial_wait_includes_worker_queue() {
  use futures_util::{SinkExt, StreamExt};
  use tokio::time::{sleep_until, timeout};
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig {
    requests_per_minute: 7,
    request_burst: 1,
    ..Default::default()
  })
  .await;
  let mut blocked = Vec::new();
  for _ in 0..4 {
    let (gate, started, release) = BlockingGate::pair();
    let server = Arc::clone(&fixture.app);
    let task = tokio::spawn(async move {
      server
        .limits
        .background_queries
        .run(Instant::now() + Duration::from_secs(20), move |_| {
          gate.stop_for(Duration::from_secs(15));
          Ok(())
        })
        .await
    });
    started.await.unwrap();
    blocked.push((release, task));
  }
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let start = Instant::now();
  socket
    .send(Message::text(
      r#"["REQ","queued",{"search":"starting live:true","limit":0}]"#,
    ))
    .await
    .unwrap();
  assert!(
    timeout(Duration::from_secs(9), socket.next())
      .await
      .is_err()
  );
  let release = async {
    sleep_until((start + Duration::from_millis(10_500)).into()).await;
    for (release, task) in blocked {
      release.send(()).unwrap();
      task.await.unwrap().unwrap();
    }
  };
  let (reply, ()) = tokio::join!(timeout(Duration::from_secs(3), socket.next()), release);
  let reply = reply.unwrap().unwrap().unwrap();
  assert!(matches!(reply, Message::Close(Some(frame)) if frame.code == CloseCode::Away));
}

#[tokio::test]
async fn s3r_initial_worker_unhealthy_closes_only_affected_req() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","healthy",{"search":"starting live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "healthy"]),
  );
  fixture.registered(1).await;
  let (gate, started, release) = BlockingGate::pair();
  let app = Arc::clone(&fixture.app);
  let exhausted = tokio::spawn(async move {
    app
      .limits
      .background_queries
      .run(Instant::now() + Duration::from_millis(100), move |_| {
        gate.stop_for(Duration::from_secs(8));
        Ok(())
      })
      .await
  });
  started.await.unwrap();
  assert!(exhausted.await.unwrap().is_err());
  tokio::time::sleep(Duration::from_millis(5_100)).await;
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","affected",{"search":"starting live:true","limit":0}])
    )
    .await,
    json!([
      "CLOSED",
      "affected",
      "error: initial search worker unavailable"
    ]),
  );
  release.send(()).unwrap();
  let item = event("starting later", 1, unix_now(), &[]);
  fixture.publish(2, [(item.clone(), 2)]);
  assert_eq!(
    gate_recv(&mut socket).await,
    json!(["EVENT", "healthy", item])
  );
  fixture.registered(1).await;
  assert_eq!(
    metric(
      &fixture.scrape().await,
      "argus_serve_initial_worker_unhealthy"
    ),
    Some(1.)
  );
}

#[test]
fn s3r_initial_blocking_queue_unhealthy_closes_only_the_queued_req() {
  use crate::{resources::INITIAL_WORKER_UNHEALTHY, view::WORK};
  use futures_util::{SinkExt, StreamExt};
  use serde_json::{Value, json};
  use tokio::time::timeout;
  use tokio_tungstenite::tungstenite::Message;

  tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .unwrap()
    .block_on(async {
      let fixture = GateFixture::new(ServeConfig::default()).await;
      let mut socket = fixture.ws("192.0.2.1").await.unwrap();
      let req = |id| json!(["REQ",id,{"search":"starting live:true","limit":0}]);
      assert_eq!(
        gate_wire(&mut socket, req("healthy")).await,
        json!(["EOSE", "healthy"])
      );
      fixture.registered(1).await;

      let (gate, started, release) = BlockingGate::pair();
      let app = Arc::clone(&fixture.app);
      let running = tokio::spawn(async move {
        let end = Instant::now() + Duration::from_millis(200);
        app
          .limits
          .background_queries
          .run_initial(end, Some(end), move |_| {
            gate.stop_for(WORK * 3);
            Ok(())
          })
          .await
      });
      timeout(WORK, started).await.unwrap().unwrap();
      let slots = &fixture.app.limits.ws_initial_queries;
      let free_slots = slots.available_permits();
      socket
        .send(Message::text(req("queued").to_string()))
        .await
        .unwrap();
      timeout(Duration::from_secs(1), async {
        while slots.available_permits() == free_slots {
          tokio::task::yield_now().await;
        }
      })
      .await
      .unwrap();
      assert!(!fixture.app.limits.background_queries.unhealthy());
      assert_eq!(
        running.await.unwrap().unwrap_err().code,
        INITIAL_WORKER_UNHEALTHY.code
      );

      let reply = timeout(WORK + Duration::from_secs(1), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
      if let Message::Close(frame) = &reply {
        panic!("expected CLOSED for queued REQ, received WebSocket Close {frame:?}");
      }
      assert_eq!(
        serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap(),
        json!([
          "CLOSED",
          "queued",
          "error: initial search worker unavailable"
        ])
      );
      assert_eq!(fixture.app.limits.initial_count(), 1);
      release.send(()).unwrap();

      let item = event("starting after queue failure", 1, unix_now(), &[]);
      fixture.publish(2, [(item.clone(), 2)]);
      assert_eq!(
        gate_recv(&mut socket).await,
        json!(["EVENT", "healthy", item])
      );
      fixture.registered(1).await;
      assert_eq!(fixture.app.limits.initial_count(), 0);
      assert_eq!(
        gate_wire(&mut socket, json!(["COUNT", "probe", {}])).await,
        json!(["CLOSED", "probe", "unsupported: COUNT needs search"])
      );
    });
}

#[tokio::test]
async fn s3r_once_and_live_budgets_are_independent() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    max_subscriptions: 1,
    max_total_subscriptions: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","live",{"search":"starting live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"]),
  );
  // no live slot left: the newest-order search is still answered, once (`live:false` is ignored)
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","over",{"search":"starting live:false","limit":0}])
    )
    .await,
    json!(["EOSE", "over"]),
  );
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "over",
      "live updates unavailable: subscription limit"
    ]),
  );
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","once",{"search":"starting sort:relevance","limit":0}])
    )
    .await,
    json!(["EOSE", "once"]),
  );
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "once",
      "live updates only in newest order without offset:"
    ]),
  );
  // one filter in relevance order makes the whole REQ one-time (no longer an error)
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","mixed",{"search":"starting live:true","limit":0},{"search":"starting sort:relevance","limit":0}])
    )
    .await,
    json!(["EOSE", "mixed"]),
  );
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "mixed",
      "live updates only in newest order without offset:"
    ]),
  );
  fixture.registered(1).await;
  let metrics = fixture.scrape().await;
  assert_eq!(
    metric(
      &metrics,
      r#"argus_serve_rate_limited_total{reason="subscription_limit_global"}"#
    ),
    Some(1.)
  );
}

#[tokio::test]
async fn s3r_once_and_live_share_subscription_bytes() {
  use serde_json::json;
  let fixture = GateFixture::new(ServeConfig {
    subscription_memory_per_ip: 65_536,
    ..Default::default()
  })
  .await;
  let ip = "192.0.2.1";
  let held = fixture
    .app
    .limits
    .reserve_subscription(ip.parse().unwrap(), 65_536)
    .unwrap();
  let mut socket = fixture.ws(ip).await.unwrap();
  for (id, search) in [
    ("once", "starting sort:relevance"),
    ("live", "starting live:true"),
  ] {
    assert_eq!(
      gate_wire(&mut socket, json!(["REQ",id,{"search":search,"limit":0}])).await,
      json!(["CLOSED", id, "error: subscription memory limit"]),
    );
  }
  drop(held);
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","once",{"search":"starting sort:relevance","limit":0}])
    )
    .await,
    json!(["EOSE", "once"]),
  );
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "once",
      "live updates only in newest order without offset:"
    ])
  );
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","live",{"search":"starting live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"]),
  );
  fixture.registered(1).await;
}

#[tokio::test]
async fn s3r_ws_resend_of_completed_once_is_bounded() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let ip = "192.0.2.1";
  let mut socket = fixture.ws(ip).await.unwrap();
  let request = json!(["REQ", "once", {"search":"starting sort:relevance","limit":0}]);
  let mut rate_limited = 0;
  for n in 0..34 {
    if n >= 28 {
      let (status, _) = fixture.search(ip).await;
      assert!(matches!(status, 200 | 429));
      rate_limited += usize::from(status == 429);
    }
    assert_eq!(
      gate_wire(&mut socket, request.clone()).await,
      json!(["EOSE", "once"])
    );
    assert_eq!(
      gate_recv(&mut socket).await,
      json!([
        "CLOSED",
        "once",
        "live updates only in newest order without offset:"
      ]),
    );
  }
  assert!(
    rate_limited > 0,
    "shared 120/minute, burst 30 did not throttle HTTP"
  );
  let (status, _) = fixture.search("192.0.2.2").await;
  assert_eq!(status, 200);
  tokio::time::timeout(crate::view::WORK, async {
    while fixture.app.limits.initial_count() != 0 {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  fixture.registered(0).await;
  println!("once completions=34 CLOSED=34 HTTP_429={rate_limited} WS_1001=0");
}

#[tokio::test]
async fn s3r_close_after_eose_cancels_once_completion() {
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::sync::oneshot;
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let (reached, waiting) = oneshot::channel();
  let (resume, release) = oneshot::channel();
  *fixture.app.before_once_completion.lock().unwrap() = Some(Gate { reached, release });

  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","id",{"search":"starting sort:relevance","limit":0}])
    )
    .await,
    json!(["EOSE", "id"]),
  );
  waiting.await.unwrap();
  assert_eq!(fixture.app.limits.initial_count(), 1);
  socket
    .send(Message::text(r#"["CLOSE","id"]"#))
    .await
    .unwrap();
  socket
    .send(Message::text(
      r#"["REQ","id",{"search":"starting live:true","limit":0}]"#,
    ))
    .await
    .unwrap();
  fixture.registered(1).await;
  resume.send(()).unwrap();
  assert_eq!(gate_recv(&mut socket).await, json!(["EOSE", "id"]));
  assert_eq!(
    gate_wire(&mut socket, json!(["COUNT", "probe", {}])).await,
    json!(["CLOSED", "probe", "unsupported: COUNT needs search"])
  );
}

#[test]
fn s3r_initial_blocking_queue_cancellation_preserves_other_reqs_on_the_socket() {
  use crate::{resources::INITIAL_WAIT_EXCEEDED, view::WORK};
  use serde_json::json;
  use tokio::time::timeout;

  tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .unwrap()
    .block_on(async {
      let fixture = GateFixture::new(ServeConfig::default()).await;
      let mut socket = fixture.ws("192.0.2.1").await.unwrap();
      assert_eq!(
        gate_wire(
          &mut socket,
          json!(["REQ","healthy",{"search":"starting live:true","limit":0}])
        )
        .await,
        json!(["EOSE", "healthy"])
      );
      fixture.registered(1).await;

      let (gate, started, release) = BlockingGate::pair();
      let blocker = tokio::task::spawn_blocking(move || gate.stop_for(WORK + WORK));
      started.await.unwrap();
      let error = fixture
        .app
        .limits
        .background_queries
        .run_initial(
          Instant::now() + Duration::from_millis(100),
          None,
          |_| -> crate::Result<()> { panic!("cancelled job must never start") },
        )
        .await
        .unwrap_err();
      assert_eq!(error.code, INITIAL_WAIT_EXCEEDED.code);
      release.send(()).unwrap();
      blocker.await.unwrap();

      let item = event("starting later", 1, unix_now(), &[]);
      fixture.publish(2, [(item.clone(), 2)]);
      assert_eq!(
        gate_recv(&mut socket).await,
        json!(["EVENT", "healthy", item])
      );
      assert_eq!(
        gate_wire(
          &mut socket,
          json!(["REQ","new",{"search":"starting sort:relevance","limit":0}])
        )
        .await,
        json!(["EOSE", "new"])
      );
      assert_eq!(
        gate_recv(&mut socket).await,
        json!([
          "CLOSED",
          "new",
          "live updates only in newest order without offset:"
        ])
      );
      fixture.registered(1).await;
      timeout(WORK, async {
        while fixture.app.limits.initial_count() != 0 {
          tokio::task::yield_now().await;
        }
      })
      .await
      .unwrap();
      assert_eq!(
        metric(
          &fixture.scrape().await,
          "argus_serve_initial_worker_unhealthy"
        ),
        Some(0.)
      );
    });
}

#[tokio::test]
async fn s3r_live_capacity_scrape_includes_replacement_credit() {
  use crate::view::WORK;
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::{
    task::yield_now,
    time::{sleep, timeout},
  };
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig {
    max_subscriptions: 1,
    max_total_subscriptions: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let req = json!(["REQ","live",{"search":"starting live:true","limit":0}]);
  assert_eq!(
    gate_wire(&mut socket, req.clone()).await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;
  let keep_queued = timeout(
    WORK,
    Arc::clone(&fixture.app.limits.ws_initial_queries).acquire_many_owned(16),
  )
  .await
  .unwrap()
  .unwrap();
  socket.send(Message::text(req.to_string())).await.unwrap();
  timeout(WORK, async {
    while fixture.app.metrics.live_credits.get() == 0 {
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  fixture.registered(0).await;
  let scrape = fixture.scrape().await;
  assert_eq!(
    metric(&scrape, "argus_serve_max_total_subscriptions"),
    Some(1.)
  );
  assert_eq!(metric(&scrape, "argus_serve_open_subscriptions"), Some(0.));
  assert_eq!(
    metric(&scrape, "argus_serve_live_replacement_credits"),
    Some(1.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_reserved_live_subscriptions"),
    Some(1.)
  );

  socket
    .send(Message::text(r#"["CLOSE","live"]"#))
    .await
    .unwrap();
  timeout(WORK, async {
    while fixture.app.metrics.live_credits.get() != 0
      || fixture.app.limits.subscription_slots_available() != 1
    {
      yield_now().await;
    }
  })
  .await
  .unwrap();
  drop(keep_queued);
  let scrape = fixture.scrape().await;
  assert_eq!(
    metric(&scrape, "argus_serve_reserved_live_subscriptions"),
    Some(0.)
  );
}

#[tokio::test]
async fn s3r_once_backpressure_releases_all_initial_slots_after_completion() {
  use crate::{resources::INITIAL_REQUESTS_PER_WS, view::WORK};
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
  };
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig {
    request_burst: 128,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let (reached, waiting) = oneshot::channel();
  let (resume, release) = oneshot::channel();
  *fixture.app.before_once_completion.lock().unwrap() = Some(Gate { reached, release });
  let req = |id: &str| json!(["REQ",id,{"search":"starting sort:relevance","limit":0}]);
  assert_eq!(gate_wire(&mut socket, req("0")).await, json!(["EOSE", "0"]));
  timeout(WORK, waiting).await.unwrap().unwrap();
  assert_eq!(fixture.app.limits.initial_count(), 1);
  for id in 1..INITIAL_REQUESTS_PER_WS {
    socket
      .send(Message::text(req(&id.to_string()).to_string()))
      .await
      .unwrap();
  }
  timeout(WORK, async {
    while fixture.app.limits.initial_count() != INITIAL_REQUESTS_PER_WS {
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  socket
    .send(Message::text(req("overflow").to_string()))
    .await
    .unwrap();
  timeout(WORK, async {
    loop {
      let metrics = fixture.scrape().await;
      if metric(
        &metrics,
        r#"argus_serve_rate_limited_total{reason="initial_request_capacity"}"#,
      ) == Some(1.)
      {
        break;
      }
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(fixture.app.limits.initial_count(), INITIAL_REQUESTS_PER_WS);
  resume.send(()).unwrap();

  let mut stages = [0; INITIAL_REQUESTS_PER_WS];
  stages[0] = 1;
  let mut rejected = 0;
  for _ in 0..INITIAL_REQUESTS_PER_WS * 2 {
    let reply = gate_recv(&mut socket).await;
    let id = reply[1].as_str().unwrap();
    if id == "overflow" {
      assert_eq!(
        reply,
        json!([
          "CLOSED",
          "overflow",
          "rate-limited: initial request capacity"
        ])
      );
      rejected += 1;
    } else {
      let stage = &mut stages[id.parse::<usize>().unwrap()];
      match *stage {
        0 => assert_eq!(reply, json!(["EOSE", id])),
        1 => assert_eq!(
          reply,
          json!([
            "CLOSED",
            id,
            "live updates only in newest order without offset:"
          ])
        ),
        _ => panic!("extra reply {reply:?}"),
      }
      *stage += 1;
    }
  }
  assert_eq!(rejected, 1);
  assert_eq!(stages, [2; INITIAL_REQUESTS_PER_WS]);
  timeout(WORK, async {
    while fixture.app.limits.initial_count() != 0 {
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(
    gate_wire(&mut socket, req("again")).await,
    json!(["EOSE", "again"])
  );
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "again",
      "live updates only in newest order without offset:"
    ])
  );
}

#[tokio::test]
async fn s3r_once_in_flight_at_adoption_creates_no_c10_target_or_park() {
  use crate::view::WORK;
  use futures_util::SinkExt;
  use serde_json::json;
  use tokio::time::{sleep, timeout};
  use tokio_tungstenite::tungstenite::Message;

  let fixture = GateFixture::new(ServeConfig {
    live_park_max: 1,
    ..Default::default()
  })
  .await;
  let mut socket = fixture.ws("192.0.2.1").await.unwrap();
  let (gate, started, release) = BlockingGate::pair();
  fixture
    .app
    .initial_worker_gates
    .lock()
    .unwrap()
    .push_back(gate);
  socket
    .send(Message::text(
      r#"["REQ","once",{"search":"starting sort:relevance","limit":0}]"#,
    ))
    .await
    .unwrap();
  timeout(WORK, started).await.unwrap().unwrap();
  assert_eq!(fixture.app.limits.initial_count(), 1);
  let now = unix_now();
  o1_damaged_publication(
    &fixture,
    2,
    [
      (event("starting damaged", 1, now, &[]), 2),
      (event("starting later", 1, now, &[]), 3),
    ],
  );
  let scrape = timeout(WORK, async {
    loop {
      let scrape = fixture.scrape().await;
      if metric(&scrape, "argus_serve_live_publication_batch") == Some(2.) {
        break scrape;
      }
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(fixture.app.limits.initial_count(), 1);
  assert_eq!(
    metric(
      &scrape,
      "argus_serve_live_publication_registration_in_flight"
    ),
    Some(1.)
  );
  for name in [
    "argus_serve_live_publication_state",
    "argus_serve_live_publication_targets",
    "argus_serve_live_publication_samples",
    "argus_serve_live_publication_incomplete_total",
    "argus_serve_live_reader_parked",
    "argus_serve_live_park_oldest_seconds",
    "argus_serve_live_park_expired_total",
  ] {
    assert_eq!(metric(&scrape, name), Some(0.), "{name}");
  }
  release.send(()).unwrap();
  assert_eq!(gate_recv(&mut socket).await, json!(["EOSE", "once"]));
  assert_eq!(
    gate_recv(&mut socket).await,
    json!([
      "CLOSED",
      "once",
      "live updates only in newest order without offset:"
    ])
  );
}

#[tokio::test]
async fn s3r_live_park_close_waits_for_partially_flushed_event() {
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio::{
    io::AsyncReadExt,
    net::TcpSocket,
    time::{sleep, timeout},
  };
  use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async,
    tungstenite::{
      Message,
      client::IntoClientRequest,
      protocol::{Role, frame::coding::CloseCode},
    },
  };

  let fixture = GateFixture::new(ServeConfig {
    socket_buffer_bytes: 32 * 1024,
    live_park_max: 1,
    ..Default::default()
  })
  .await;
  *fixture.app.ws_park_delay.lock().unwrap() = Some(Duration::ZERO);
  let tcp = TcpSocket::new_v4().unwrap();
  tcp.set_recv_buffer_size(4 * 1024).unwrap();
  let tcp = tcp.connect(fixture.ws_addr).await.unwrap();
  let mut request = format!("ws://{}/", fixture.ws_addr)
    .into_client_request()
    .unwrap();
  request
    .headers_mut()
    .insert("X-Forwarded-For", "192.0.2.1".parse().unwrap());
  let (mut socket, _) = client_async(request, MaybeTlsStream::Plain(tcp))
    .await
    .unwrap();
  assert_eq!(
    gate_wire(
      &mut socket,
      json!(["REQ","live",{"search":"signal live:true","limit":0}])
    )
    .await,
    json!(["EOSE", "live"])
  );
  fixture.registered(1).await;

  let now = unix_now();
  let contents = format!("signal {}", '"'.to_string().repeat(65_000));
  let large = event(&contents, 1, now, &[]);
  fixture.publish(2, [(large.clone(), 2)]);
  let mut tcp = socket.into_inner();
  let mut prefix = vec![0; 256];
  timeout(crate::view::WORK, tcp.read_exact(&mut prefix))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(&prefix[..2], &[0x81, 127], "unmasked large text frame");
  let length = u64::from_be_bytes(prefix[2..10].try_into().unwrap());
  assert!(length >= 130_000);
  assert!(prefix[10..].starts_with(br#"["EVENT","live","#));
  assert!(fixture.app.limits.ws_output.available_permits() < crate::resources::WS_OUTPUT_BYTES);

  o1_damaged_publication(
    &fixture,
    3,
    [
      (event("signal damaged", 1, now, &[]), 4),
      (event("signal later", 1, now, &[]), 8),
    ],
  );
  timeout(Duration::from_secs(4), async {
    while fixture.app.metrics.ws_live_park_closed.get() == 0 {
      sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("O1 close selected while the peer is still holding the TCP window closed");
  assert_eq!(fixture.app.metrics.live_park_expired.get(), 1);
  assert!(
    fixture.app.limits.ws_output.available_permits() < crate::resources::WS_OUTPUT_BYTES,
    "the partial EVENT must still hold its output reservation at O1 shutdown"
  );

  let mut socket = WebSocketStream::from_partially_read(tcp, prefix, Role::Client, None).await;
  let expected = json!(["EVENT", "live", large]);
  assert_eq!(gate_recv(&mut socket).await, expected);
  assert_eq!(
    serde_json::to_string(&expected).unwrap().len() as u64,
    length
  );
  let next = timeout(crate::view::WORK, socket.next())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(
    matches!(next, Message::Close(Some(ref close)) if close.code == CloseCode::Away
        && close.reason == "live delivery interrupted; please reconnect"),
    "expected O1 Close 1001 immediately after the whole EVENT, got {next:?}"
  );
  fixture.registered(0).await;
  let metrics = fixture.scrape().await;
  assert_eq!(
    metric(&metrics, "argus_serve_ws_live_park_closed_total"),
    Some(1.)
  );
  assert_eq!(
    metric(&metrics, r#"argus_serve_work{resource="ws_output_bytes"}"#),
    Some(0.)
  );
}

// ---- WebUI delivery (docs/history/s5-design.md §6, §10.1, §10.5, §10.6) ----

async fn raw_http(
  addr: std::net::SocketAddr,
  method: &str,
  path: &str,
  headers: &[(&str, &str)],
) -> (u16, hyper::HeaderMap, Vec<u8>) {
  use http_body_util::{BodyExt, Empty};
  use hyper::{Request, body::Bytes, client::conn::http1};
  use hyper_util::rt::TokioIo;

  let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
  let (mut client, connection) = http1::handshake(TokioIo::new(socket)).await.unwrap();
  let driver = tokio::spawn(connection);
  let mut request = Request::builder()
    .method(method)
    .uri(path)
    .header("Host", addr.to_string())
    .header("X-Forwarded-For", "192.0.2.50");
  for (name, value) in headers {
    request = request.header(*name, *value);
  }
  let reply = client
    .send_request(request.body(Empty::<Bytes>::new()).unwrap())
    .await
    .unwrap();
  let status = reply.status().as_u16();
  let headers = reply.headers().clone();
  let bytes = reply.into_body().collect().await.unwrap().to_bytes();
  driver.await.unwrap().unwrap();
  (status, headers, bytes.to_vec())
}

fn header<'a>(headers: &'a hyper::HeaderMap, name: &str) -> &'a str {
  headers
    .get(name)
    .and_then(|v| v.to_str().ok())
    .unwrap_or("")
}

#[tokio::test]
async fn web_index_has_security_headers_and_is_revalidated() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let (status, headers, body) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[("Accept", "text/html,application/xhtml+xml")],
  )
  .await;
  assert_eq!(status, 200);
  assert!(!body.is_empty());
  assert_eq!(header(&headers, "content-type"), "text/html; charset=utf-8");
  assert_eq!(header(&headers, "cache-control"), "no-cache");
  assert_eq!(header(&headers, "vary"), "Accept, Accept-Encoding");
  assert_eq!(header(&headers, "x-content-type-options"), "nosniff");
  assert_eq!(header(&headers, "referrer-policy"), "no-referrer");
  let policy = header(&headers, "content-security-policy");
  assert!(policy.starts_with("default-src 'none'; script-src 'self'; style-src 'self'"));
  assert!(policy.contains("connect-src 'self';"));
  assert!(!policy.contains("unsafe-"));
  let etag = header(&headers, "etag").to_string();
  assert!(etag.starts_with('"') && etag.ends_with('"'));
  let (status, headers, body) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[("Accept", "text/html"), ("If-None-Match", &etag)],
  )
  .await;
  assert_eq!(status, 304);
  assert!(body.is_empty());
  assert_eq!(header(&headers, "etag"), etag);
  assert_eq!(header(&headers, "cache-control"), "no-cache");
  assert_eq!(header(&headers, "vary"), "Accept, Accept-Encoding");
  // an ETag of another representation must not produce a 304
  let (status, _, _) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[
      ("Accept", "text/html"),
      ("If-None-Match", "\"other-representation\""),
    ],
  )
  .await;
  assert_eq!(status, 200);
}

#[tokio::test]
async fn web_encodings_are_negotiated_per_representation() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let get = |encoding: &'static str| {
    let addr = fixture.addr;
    async move {
      raw_http(
        addr,
        "GET",
        "/",
        &[("Accept", "text/html"), ("Accept-Encoding", encoding)],
      )
      .await
    }
  };
  let (status, plain, identity) = get("identity").await;
  assert_eq!(status, 200);
  assert_eq!(header(&plain, "content-encoding"), "");
  if crate::web::STUB {
    let (_, headers, _) = get("br, gzip").await;
    assert_eq!(header(&headers, "content-encoding"), "");
  } else {
    let (_, br, br_body) = get("br, gzip").await;
    assert_eq!(header(&br, "content-encoding"), "br");
    let (_, gz, gz_body) = get("gzip;q=1, br;q=0.5").await;
    assert_eq!(header(&gz, "content-encoding"), "gzip");
    assert_ne!(header(&br, "etag"), header(&gz, "etag"));
    assert_ne!(header(&br, "etag"), header(&plain, "etag"));
    assert_ne!(br_body, identity);
    assert_ne!(gz_body, identity);
    // a gzip ETag presented for a br response selects a different representation: 200
    let (status, _, _) = raw_http(
      fixture.addr,
      "GET",
      "/",
      &[
        ("Accept", "text/html"),
        ("Accept-Encoding", "br"),
        ("If-None-Match", header(&gz, "etag")),
      ],
    )
    .await;
    assert_eq!(status, 200);
  }
  let (status, headers, _) = get("identity;q=0").await;
  assert_eq!(status, 406);
  assert_eq!(header(&headers, "cache-control"), "no-store");
  assert_eq!(get("br;q=0, gzip;q=0, identity;q=0").await.0, 406);
}

#[tokio::test]
async fn web_unknown_paths_and_methods_never_fall_back_to_html() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  for path in [
    "/nope",
    "/index.html",
    "/stats.html",
    "/stats",
    "/stats/",
    "/assets/none.js",
    "/api/unknown",
    "/assets/",
    "/assets/../x",
  ] {
    let (status, headers, body) =
      raw_http(fixture.addr, "GET", path, &[("Accept", "text/html")]).await;
    assert_eq!(status, 404, "{path}");
    assert_eq!(header(&headers, "cache-control"), "no-store", "{path}");
    assert!(!String::from_utf8_lossy(&body).contains("<html"), "{path}");
  }
  assert_eq!(raw_http(fixture.addr, "HEAD", "/", &[]).await.0, 405);
  assert_eq!(raw_http(fixture.addr, "POST", "/", &[]).await.0, 405);
  assert_eq!(raw_http(fixture.addr, "OPTIONS", "/", &[]).await.0, 204);
  let (status, headers, body) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[("Accept", "application/nostr+json")],
  )
  .await;
  assert_eq!(status, 200);
  assert_eq!(header(&headers, "cache-control"), "no-store");
  assert_eq!(
    serde_json::from_slice::<serde_json::Value>(&body).unwrap()["name"],
    "Argus"
  );
}

#[tokio::test]
async fn web_static_requests_do_not_spend_the_api_rate() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let ip = ("X-Forwarded-For", "192.0.2.77");
  let mut ok = 0;
  for _ in 0..40 {
    let (status, _, _) = raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html"), ip]).await;
    assert_eq!(status, 200);
    ok += 1;
  }
  assert_eq!(ok, 40);
  // the static bucket is empty now, the API bucket (burst 30) is untouched
  let (status, headers, _) =
    raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html"), ip]).await;
  assert_eq!(status, 429);
  assert_eq!(header(&headers, "retry-after"), "1");
  for _ in 0..30 {
    let (status, _) = fixture.search("192.0.2.77").await;
    assert_eq!(status, 200);
  }
  // and the reverse: an exhausted API bucket still serves static files for another client
  let (status, _) = fixture.search("192.0.2.77").await;
  assert_eq!(status, 429);
  let other = ("X-Forwarded-For", "192.0.2.78");
  for _ in 0..30 {
    assert_eq!(fixture.search("192.0.2.78").await.0, 200);
  }
  assert_eq!(fixture.search("192.0.2.78").await.0, 429);
  let (status, _, _) = raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html"), other]).await;
  assert_eq!(status, 200);
}

#[test]
fn web_required_mode_embeds_the_real_ui() {
  if option_env!("ARGUS_REQUIRE_WEB") == Some("1") {
    if crate::web::STUB {
      panic!("ARGUS_REQUIRE_WEB=1 must never embed the stub");
    }
    assert!(
      crate::web::ASSETS
        .iter()
        .any(|asset| asset.path.starts_with("/assets/"))
    );
  } else if crate::web::STUB {
    assert_eq!(crate::web::ASSETS.len(), 1);
  }
}

#[tokio::test]
async fn web_public_origin_is_validated_at_startup() {
  for origin in [
    "https://x.example/path",
    "ftp://x.example",
    "https://u@x.example",
    "x",
  ] {
    let config = ServeConfig {
      public_origin: Some(origin.into()),
      ..ServeConfig::default()
    };
    let result = crate::run_server(&config, &Default::default()).await;
    assert!(result.is_err(), "{origin}");
  }
  // feeds name the relay they are made for
  let config = ServeConfig {
    feeds: true,
    ..ServeConfig::default()
  };
  let error = crate::run_server(&config, &Default::default())
    .await
    .unwrap_err();
  assert_eq!(error.to_string(), "[serve] feeds needs public_origin");
  let fixture = GateFixture::new(ServeConfig {
    public_origin: Some("https://search.example".into()),
    ..ServeConfig::default()
  })
  .await;
  let (_, headers, _) = raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html")]).await;
  let policy = header(&headers, "content-security-policy");
  assert!(policy.contains("connect-src 'self' wss://search.example;"));
  assert!(policy.ends_with("upgrade-insecure-requests"));
}

#[tokio::test]
async fn web_public_origin_fills_the_link_preview_and_serves_the_images() {
  let fixture = GateFixture::new(ServeConfig {
    public_origin: Some("https://search.example".into()),
    ..ServeConfig::default()
  })
  .await;
  let (status, headers, body) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[("Accept", "text/html"), ("Accept-Encoding", "br, gzip")],
  )
  .await;
  assert_eq!(status, 200);
  if crate::web::STUB {
    return;
  }
  // the page with absolute preview tags is sent as its one uncompressed representation
  assert_eq!(header(&headers, "content-encoding"), "");
  let page = String::from_utf8_lossy(&body);
  assert!(
    page.contains("content=\"https://search.example/og.jpg\""),
    "{page}"
  );
  assert!(!page.contains("argus:og"));
  let (status, _, _) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[
      ("Accept", "text/html"),
      ("If-None-Match", header(&headers, "etag")),
    ],
  )
  .await;
  assert_eq!(status, 304);
  // only the preview image may be embedded by other sites
  for (path, mime, corp) in [
    ("/og.jpg", "image/jpeg", "cross-origin"),
    ("/apple-touch-icon.png", "image/png", "same-origin"),
    ("/favicon.svg", "image/svg+xml", "same-origin"),
  ] {
    let (status, headers, _) = raw_http(fixture.addr, "GET", path, &[]).await;
    assert_eq!(status, 200, "{path}");
    assert_eq!(header(&headers, "content-type"), mime, "{path}");
    assert_eq!(
      header(&headers, "cross-origin-resource-policy"),
      corp,
      "{path}"
    );
  }
  // without a public origin the page keeps no preview image at all
  let local = GateFixture::new(ServeConfig::default()).await;
  let (_, _, body) = raw_http(local.addr, "GET", "/", &[("Accept", "text/html")]).await;
  assert!(!String::from_utf8_lossy(&body).contains("og:image"));
}

#[tokio::test]
async fn web_accept_header_decides_between_nip11_and_the_ui() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  // (Accept header, is NIP-11). Traefik matches `nostr\+json` as a substring and ignores q, case and
  // lists, so a request such as `application/nostr+json;q=0` is routed to the API pool there but
  // is the UI (static class, static bucket) here: docs/operations.md §3.9.
  let cases = [
    ("application/nostr+json", true),
    ("Application/Nostr+JSON", true),
    ("text/html, application/nostr+json;q=0.5", true),
    ("application/nostr+json;q=0, */*", false),
    ("application/nostr+json;q=0.0, text/html", false),
    ("application/nostr+json;q=2", false),
    ("*/*", false),
    ("text/html,application/xhtml+xml", false),
  ];
  for (accept, nip11) in cases {
    let (status, headers, body) = raw_http(fixture.addr, "GET", "/", &[("Accept", accept)]).await;
    assert_eq!(status, 200, "{accept}");
    let is_json = header(&headers, "content-type").starts_with("application/json")
      || serde_json::from_slice::<serde_json::Value>(&body).is_ok();
    assert_eq!(is_json, nip11, "{accept}");
  }
}

#[tokio::test]
async fn web_refusals_are_counted_apart_from_api_refusals() {
  let fixture = GateFixture::new(ServeConfig::default()).await;
  let ip = ("X-Forwarded-For", "192.0.2.91");
  for _ in 0..40 {
    raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html"), ip]).await;
  }
  assert_eq!(
    raw_http(fixture.addr, "GET", "/", &[("Accept", "text/html"), ip])
      .await
      .0,
    429
  );
  let scrape = fixture.scrape().await;
  assert!(
    scrape.contains("static_rate_limited"),
    "static refusals need their own reason in the metrics"
  );
}

// ---------------------------------------------------------------------------------------------
// Graceful shutdown: stop accepting, finish in-flight HTTP, close every WS with 1001 and no CLOSED,
// release everything within a bound.
// ---------------------------------------------------------------------------------------------

async fn refused(addr: std::net::SocketAddr) -> bool {
  for _ in 0..100 {
    match tokio::net::TcpStream::connect(addr).await {
      Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => return true,
      _ => tokio::time::sleep(Duration::from_millis(20)).await,
    }
  }
  false
}

#[tokio::test]
async fn s3r_shutdown_lets_an_in_flight_http_request_finish_and_refuses_new_connections() {
  use serde_json::json;
  use tokio::time::{sleep, timeout};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let request = tokio::spawn(http_page_headers(
    fixture.addr,
    json!({"q": "starting"}),
    &[
      ("X-Forwarded-For", "192.0.2.9"),
      ("Content-Type", "application/json"),
    ],
  ));
  timeout(crate::view::WORK, stopped).await.unwrap().unwrap();
  let app = Arc::clone(&fixture.app);
  let draining = tokio::spawn(async move { crate::shutdown(&app, Duration::from_secs(10)).await });
  assert!(refused(fixture.addr).await, "HTTP stops accepting");
  assert!(refused(fixture.ws_addr).await, "WS stops accepting");
  sleep(Duration::from_millis(100)).await;
  assert!(!draining.is_finished(), "the drain waits for the request");
  release.send(()).unwrap();
  let (status, body) = timeout(crate::view::WORK, request).await.unwrap().unwrap();
  assert_eq!(status, 200, "the in-flight request completes: {body}");
  assert!(body["hits"].is_array());
  timeout(crate::view::WORK, draining)
    .await
    .unwrap()
    .unwrap()
    .expect("a clean drain is not an error");
  assert_eq!(fixture.app.drain.active(), 0);
  // The metrics listener stays up for a last scrape.
  assert!(fixture.scrape().await.contains("argus_serve_"));
}

#[tokio::test]
async fn s3r_shutdown_closes_every_websocket_with_1001_and_never_sends_closed() {
  use futures_util::StreamExt;
  use serde_json::json;
  use tokio::time::timeout;
  use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let mut sockets = Vec::new();
  for (index, ip) in ["192.0.2.1", "192.0.2.2", "192.0.2.3"].iter().enumerate() {
    let mut socket = fixture.ws(ip).await.unwrap();
    for id in ["one", "two"] {
      assert_eq!(
        gate_wire(
          &mut socket,
          json!(["REQ", id, {"search": "starting live:true", "limit": 0}])
        )
        .await,
        json!(["EOSE", id]),
        "socket {index}"
      );
    }
    sockets.push(socket);
  }
  // An idle one without any subscription, too.
  sockets.push(fixture.ws("192.0.2.4").await.unwrap());
  fixture.registered(6).await;
  crate::shutdown(&fixture.app, Duration::from_secs(10))
    .await
    .expect("clean drain");
  for (index, socket) in sockets.iter_mut().enumerate() {
    let frame = timeout(crate::view::WORK, socket.next())
      .await
      .unwrap_or_else(|_| panic!("socket {index} got no frame"))
      .unwrap()
      .unwrap();
    match frame {
      Message::Close(Some(frame)) => {
        assert_eq!(frame.code, CloseCode::Away, "socket {index}");
        assert_eq!(frame.reason, "server shutting down", "socket {index}");
      }
      other => panic!("socket {index}: expected a bare close, got {other:?}"),
    }
  }
  fixture.registered(0).await;
  assert_eq!(fixture.app.limits.subscription_slots_available(), 1024);
  assert_eq!(fixture.app.drain.active(), 0);
  // Completion and failure are counted separately: a close that could not be flushed is not a
  // close.
  let scrape = fixture.scrape().await;
  assert_eq!(
    metric(&scrape, "argus_serve_ws_shutdown_close_sent_total"),
    Some(4.)
  );
  assert_eq!(
    metric(&scrape, "argus_serve_ws_shutdown_close_failed_total"),
    Some(0.)
  );
}

#[tokio::test]
async fn s3r_shutdown_is_not_held_up_by_idle_connections() {
  use tokio::{io::AsyncReadExt, net::TcpStream, time::timeout};

  let fixture = GateFixture::new(ServeConfig::default()).await;
  // Connections that never send a request: one for HTTP and one for the WS port.
  let mut idle_http = TcpStream::connect(fixture.addr).await.unwrap();
  let _idle_ws = TcpStream::connect(fixture.ws_addr).await.unwrap();
  tokio::time::sleep(Duration::from_millis(100)).await;
  let started = Instant::now();
  crate::shutdown(&fixture.app, Duration::from_secs(10))
    .await
    .expect("clean drain");
  assert!(
    started.elapsed() < Duration::from_secs(3),
    "{:?}",
    started.elapsed()
  );
  let mut buffer = [0; 16];
  assert_eq!(
    timeout(Duration::from_secs(2), idle_http.read(&mut buffer))
      .await
      .unwrap()
      .unwrap_or(0),
    0,
    "the idle connection is closed without a reply"
  );
}

#[tokio::test]
async fn s3r_shutdown_beyond_the_bound_reports_a_fixed_reason_and_an_error() {
  use serde_json::json;
  use tokio::time::timeout;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let (stopped, release) = http_handoff_gate(&fixture.app);
  let request = tokio::spawn(http_page_headers(
    fixture.addr,
    json!({"q": "starting"}),
    &[
      ("X-Forwarded-For", "192.0.2.9"),
      ("Content-Type", "application/json"),
    ],
  ));
  timeout(crate::view::WORK, stopped).await.unwrap().unwrap();
  let started = Instant::now();
  let error = crate::shutdown(&fixture.app, Duration::from_millis(300))
    .await
    .expect_err("a stuck request exceeds the bound");
  assert_eq!(error.to_string(), "serve shutdown bound exceeded");
  assert!(started.elapsed() >= Duration::from_millis(300));
  assert!(started.elapsed() < Duration::from_secs(5));
  assert_eq!(fixture.app.drain.active(), 1);
  drop(release);
  let _ = request.await;
}

/// The ids a one-shot REQ returns before its EOSE (and the CLOSED that ends it).
async fn once_ids(ws: &mut GateClient, sub: &str, search: &str, limit: u64) -> Vec<String> {
  use serde_json::json;

  let mut ids = Vec::new();
  let mut reply = gate_wire(ws, json!(["REQ", sub, {"search": search, "limit": limit}])).await;
  while reply[0] == "EVENT" {
    ids.push(reply[2]["id"].as_str().unwrap().to_owned());
    reply = gate_recv(ws).await;
  }
  assert_eq!(reply, json!(["EOSE", sub]), "{search}");
  assert_eq!(
    gate_recv(ws).await,
    json!([
      "CLOSED",
      sub,
      "live updates only in newest order without offset:"
    ])
  );
  ids
}

#[tokio::test]
async fn v3_http_takes_a_nip01_filter_and_binds_its_cursor_to_it() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  // five kind 1 and two kind 1111 events with the same word, newest first by created_at
  let mut events: Vec<_> = (0..5)
    .map(|n| (event(&format!("filtered note {n}"), 1, now - n, &[]), 2 + n))
    .collect();
  events.push((event("filtered reply", 1111, now - 10, &[]), 7));
  events.push((event("filtered reply two", 1111, now - 11, &[]), 8));
  fixture.publish(2, events.clone());
  wait_for_batch(&fixture.app, 2).await;
  let post = |body: serde_json::Value| {
    http_page_headers(
      fixture.addr,
      body,
      &[
        ("Content-Type", "application/json"),
        ("X-Forwarded-For", "192.0.2.1"),
      ],
    )
  };
  let kinds = |reply: &serde_json::Value| -> Vec<u64> {
    reply["hits"]
      .as_array()
      .unwrap()
      .iter()
      .map(|hit| hit["event"]["kind"].as_u64().unwrap())
      .collect()
  };
  // the wire conditions narrow the results like in a REQ; limit is the page size
  let filter = json!({"search": "filtered", "kinds": [1], "limit": 2});
  let (status, first) = post(json!({"filter": filter})).await;
  assert_eq!(status, 200, "{first}");
  assert_eq!(kinds(&first), [1, 1]);
  let cursor = first["next_cursor"].as_str().unwrap().to_owned();
  let (status, second) = post(json!({"filter": filter, "cursor": cursor})).await;
  assert_eq!(status, 200, "{second}");
  assert_eq!(kinds(&second), [1, 1]);
  let cursor2 = second["next_cursor"].as_str().unwrap().to_owned();
  let (_, third) = post(json!({"filter": filter, "cursor": cursor2})).await;
  assert_eq!(kinds(&third), [1]);
  assert_eq!(third["next_cursor"], json!(null));
  let (_, reactions) = post(json!({"filter": {"search": "filtered", "kinds": [1111]}})).await;
  assert_eq!(kinds(&reactions), [1111, 1111]);
  let (_, since) = post(json!({"filter": {"search": "filtered", "since": now - 1}})).await;
  assert_eq!(kinds(&since), [1, 1]);
  // the same conditions with the lists in another order or repeated
  let (status, again) = post(json!({
    "filter": {"search": "filtered", "kinds": [1, 1], "limit": 2},
    "cursor": cursor
  }))
  .await;
  assert_eq!(status, 200, "{again}");
  assert_eq!(again["hits"], second["hits"]);
  let wide = json!({"search": "filtered", "kinds": [1111, 1], "limit": 1});
  let (_, first_wide) = post(json!({"filter": wide})).await;
  let cursor_wide = first_wide["next_cursor"].as_str().unwrap().to_owned();
  let (status, reply) = post(json!({
    "filter": {"search": "filtered", "kinds": [1, 1111, 1], "limit": 1},
    "cursor": cursor_wide
  }))
  .await;
  assert_eq!(status, 200, "{reply}");
  // a cursor belongs to its query and its conditions
  for other in [
    json!({"filter": {"search": "filtered", "kinds": [1111], "limit": 2}, "cursor": cursor}),
    json!({"q": "filtered", "limit": 2, "cursor": cursor}),
  ] {
    let (status, reply) = post(other).await;
    assert_eq!(
      (status, &reply["code"]),
      (400, &json!("invalid_cursor")),
      "{reply}"
    );
  }
  for (body, code) in [
    (json!({"filter": {"kinds": [1]}}), "search_required"),
    (
      json!({"filter": {"search": "filtered"}, "q": "filtered"}),
      "invalid_request",
    ),
    (
      json!({"filter": {"search": "filtered", "limit": 101}}),
      "invalid_request",
    ),
    (
      json!({"filter": {"search": "filtered offset:2"}}),
      "offset_requires_websocket",
    ),
    (
      json!({"filter": {"search": "filtered live:true"}}),
      "live_requires_websocket",
    ),
  ] {
    let (status, reply) = post(body.clone()).await;
    assert_eq!(reply["code"], json!(code), "{body} -> {status} {reply}");
  }
}

#[tokio::test]
async fn v3_offset_pages_a_req_and_count_answers_search_filters() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let events: Vec<_> = (0..5)
    .map(|n| (event(&format!("paged sample {n}"), 1, now - n, &[]), 2 + n))
    .collect();
  fixture.publish(2, events.clone());
  wait_for_batch(&fixture.app, 2).await;
  let mut ws = fixture.ws("192.0.2.1").await.unwrap();
  let all = once_ids(&mut ws, "all", "paged sort:relevance", 5).await;
  assert_eq!(all.len(), 5);
  assert_eq!(
    once_ids(&mut ws, "page", "paged offset:2", 2).await,
    all[2..4]
  );
  assert_eq!(
    once_ids(&mut ws, "tail", "paged offset:4", 20).await,
    all[4..]
  );
  // the depth cap shrinks the page: nothing beyond MAX_DEPTH results is ever read
  assert!(
    once_ids(&mut ws, "deep", "paged offset:999", 100)
      .await
      .is_empty()
  );
  // the abolished live:true is ignored: an offset: page in newest order is still one-time
  assert_eq!(
    once_ids(&mut ws, "live", "paged offset:2 live:true", 2).await,
    all[2..4]
  );
  // NIP-45 COUNT: approximate, the union of the filters, no subscription held
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"search": "paged"}])).await,
    json!(["COUNT", "c", {"count": 5, "approximate": true}])
  );
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["COUNT", "u", {"search": "paged", "kinds": [1]}, {"search": "paged sample"}])
    )
    .await,
    json!(["COUNT", "u", {"count": 5, "approximate": true}])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "none", {"search": "absentword"}])).await,
    json!(["COUNT", "none", {"count": 0, "approximate": true}])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "bad", {"search": "-paged"}])).await,
    json!(["CLOSED", "bad", "invalid: positive query term required"])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "plain", {"kinds": [1]}])).await,
    json!(["CLOSED", "plain", "unsupported: COUNT needs search"])
  );
  // HTTP pages with next_cursor
  let (status, reply) = http_page_headers(
    fixture.addr,
    json!({"q": "paged offset:2", "limit": 2}),
    &[
      ("Content-Type", "application/json"),
      ("X-Forwarded-For", "192.0.2.1"),
    ],
  )
  .await;
  assert_eq!(
    (status, &reply["code"]),
    (422, &json!("offset_requires_websocket")),
    "{reply}"
  );
}

/// A stand-in for the upstream relay of the entrance (v3 §6): it sends an AUTH challenge on
/// connect, answers REQ with one EVENT and EOSE, EVENT and AUTH with OK, COUNT with 7, records
/// every message and the `X-Forwarded-For` of each connection, and can push frames to every
/// connection or drop them all.
struct FakeRelay {
  url: String,
  received: Arc<Mutex<Vec<(usize, String)>>>,
  forwarded: Arc<Mutex<Vec<String>>>,
  push: tokio::sync::broadcast::Sender<Option<String>>,
  task: tokio::task::AbortHandle,
}

impl Drop for FakeRelay {
  fn drop(&mut self) {
    self.task.abort();
  }
}

impl FakeRelay {
  async fn start() -> Self {
    Self::listen(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap())
  }

  fn listen(listener: tokio::net::TcpListener) -> Self {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{
      Message,
      handshake::server::{Request, Response},
    };

    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let forwarded = Arc::new(Mutex::new(Vec::new()));
    let (push, _) = tokio::sync::broadcast::channel(16);
    let (log, headers, pushes) = (Arc::clone(&received), Arc::clone(&forwarded), push.clone());
    let task = tokio::spawn(async move {
      let mut number = 0;
      loop {
        let (tcp, _) = listener.accept().await.unwrap();
        number += 1;
        let connection = number;
        let (log, headers, mut pushed) = (Arc::clone(&log), Arc::clone(&headers), pushes.subscribe());
        tokio::spawn(async move {
          let callback = |request: &Request, response: Response| {
            let xff = request
              .headers()
              .get("X-Forwarded-For")
              .map(|v| v.to_str().unwrap().to_owned())
              .unwrap_or_default();
            headers.lock().unwrap().push(xff);
            Ok(response)
          };
          let mut ws = tokio_tungstenite::accept_hdr_async(tcp, callback)
            .await
            .unwrap();
          let _ = ws
            .send(Message::text(r#"["AUTH","challenge-1"]"#))
            .await;
          loop {
            tokio::select! {
              frame = pushed.recv() => match frame {
                Ok(Some(text)) => {
                  let _ = ws.send(Message::text(text)).await;
                }
                // drop the connection
                _ => return,
              },
              message = ws.next() => {
                let Some(Ok(Message::Text(text))) = message else { return };
                log.lock().unwrap().push((connection, text.to_string()));
                let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                let answers = match value[0].as_str().unwrap() {
                  "REQ" => vec![
                    serde_json::json!(["EVENT", value[1], {"id": "ee", "kind": 1, "content": "relayed"}]),
                    serde_json::json!(["EOSE", value[1]]),
                  ],
                  "EVENT" | "AUTH" => vec![serde_json::json!(["OK", value[1]["id"], true, ""])],
                  "COUNT" => vec![serde_json::json!(["COUNT", value[1], {"count": 7}])],
                  _ => vec![],
                };
                for answer in answers {
                  let _ = ws.send(Message::text(answer.to_string())).await;
                }
              }
            }
          }
        });
      }
    })
    .abort_handle();
    Self {
      url,
      received,
      forwarded,
      push,
      task,
    }
  }

  fn messages(&self) -> Vec<(usize, String)> {
    self.received.lock().unwrap().clone()
  }

  /// Waits until the relay has received `n` messages in all.
  async fn wait_messages(&self, n: usize) -> Vec<(usize, String)> {
    tokio::time::timeout(crate::view::WORK, async {
      loop {
        let messages = self.messages();
        if messages.len() >= n {
          return messages;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    })
    .await
    .unwrap()
  }
}

async fn entrance(upstream: &str, max: usize) -> GateFixture {
  entrance_with(ServeConfig {
    upstream_url: Some(upstream.into()),
    upstream_max_subscriptions: max,
    ..ServeConfig::default()
  })
  .await
}

async fn entrance_with(config: ServeConfig) -> GateFixture {
  let fixture = GateFixture::new(config).await;
  let now = unix_now();
  fixture.publish(2, [(event("entrance sample", 1, now, &[]), 2)]);
  wait_for_batch(&fixture.app, 2).await;
  fixture
}

#[tokio::test]
async fn v3_entrance_answers_search_and_relays_the_rest_per_client() {
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance(&relay.url, 64).await;
  let mut ws = fixture.ws("192.0.2.9").await.unwrap();
  // search stays with Argus: no upstream connection yet
  assert_eq!(
    once_ids(&mut ws, "s", "entrance sort:relevance", 5)
      .await
      .len(),
    1
  );
  assert!(relay.forwarded.lock().unwrap().is_empty());
  // a REQ without search opens the client's own upstream connection
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1], "limit": 1}])).await,
    json!(["AUTH", "challenge-1"])
  );
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["EVENT", "p", {"id": "ee", "kind": 1, "content": "relayed"}])
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  assert_eq!(*relay.forwarded.lock().unwrap(), ["192.0.2.9"]);
  // writes, NIP-42 AUTH and COUNT without search pass through
  assert_eq!(
    gate_wire(&mut ws, json!(["EVENT", {"id": "e1", "kind": 1}])).await,
    json!(["OK", "e1", true, ""])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["AUTH", {"id": "a1", "kind": 22242}])).await,
    json!(["OK", "a1", true, ""])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"kinds": [4]}])).await,
    json!(["COUNT", "c", {"count": 7}])
  );
  // COUNT with search is Argus's
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"search": "entrance"}])).await,
    json!(["COUNT", "c", {"count": 1, "approximate": true}])
  );
  // a mix is refused
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "m", {"search": "entrance"}, {"kinds": [1]}])
    )
    .await,
    json!([
      "CLOSED",
      "m",
      "unsupported: search and filters without search in one request"
    ])
  );
  // a search REQ with the id of an upstream subscription takes it over: the upstream one is
  // closed and its late frames are dropped
  assert_eq!(
    once_ids(&mut ws, "p", "entrance sort:relevance", 5)
      .await
      .len(),
    1
  );
  // upstream, the subscription has Argus's own id
  let messages = relay.wait_messages(5).await;
  assert_eq!(messages[0].1, r#"["REQ","r1",{"kinds":[1],"limit":1}]"#);
  assert_eq!(messages[3].1, r#"["COUNT","c2",{"kinds":[4]}]"#);
  assert_eq!(messages[4].1, r#"["CLOSE","r1"]"#);
  relay
    .push
    .send(Some(json!(["EVENT", "r1", {"id": "late"}]).to_string()))
    .unwrap();
  relay
    .push
    .send(Some(json!(["NOTICE", "marker"]).to_string()))
    .unwrap();
  assert_eq!(gate_recv(&mut ws).await, json!(["NOTICE", "marker"]));
  // CLOSE of an upstream subscription goes upstream
  gate_wire(&mut ws, json!(["REQ", "q", {"kinds": [0]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "q"]));
  use futures_util::SinkExt;
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    json!(["CLOSE", "q"]).to_string(),
  ))
  .await
  .unwrap();
  let messages = relay.wait_messages(7).await;
  assert_eq!(messages[6].1, r#"["CLOSE","r3"]"#);
  // a mixed request is refused and, like any REQ, ends what the id held upstream
  gate_wire(&mut ws, json!(["REQ", "q", {"kinds": [0]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "q"]));
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "q", {"search": "x"}, {"kinds": [1]}])
    )
    .await[0],
    "CLOSED"
  );
  let messages = relay.wait_messages(9).await;
  assert_eq!(messages[8].1, r#"["CLOSE","r4"]"#);
  // one connection for this client, nothing about search ever reached the relay
  let messages = relay.messages();
  assert!(messages.iter().all(|(connection, _)| *connection == 1));
  assert!(messages.iter().all(|(_, text)| !text.contains("search")));
  // another client gets its own connection with its own address
  let mut other = fixture.ws("192.0.2.10").await.unwrap();
  assert_eq!(
    gate_wire(&mut other, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut other).await;
  assert_eq!(gate_recv(&mut other).await, json!(["EOSE", "p"]));
  assert_eq!(
    *relay.forwarded.lock().unwrap(),
    ["192.0.2.9", "192.0.2.10"]
  );
  // a live search whose id then goes upstream is replaced quietly (no CLOSED from Argus)
  assert_eq!(
    gate_wire(
      &mut other,
      json!(["REQ", "x", {"search": "entrance live:true", "limit": 1}])
    )
    .await[0],
    "EVENT"
  );
  assert_eq!(gate_recv(&mut other).await, json!(["EOSE", "x"]));
  assert_eq!(
    gate_wire(&mut other, json!(["REQ", "x", {"kinds": [1]}])).await[0],
    "EVENT"
  );
  assert_eq!(gate_recv(&mut other).await, json!(["EOSE", "x"]));
  relay
    .push
    .send(Some(json!(["NOTICE", "marker"]).to_string()))
    .unwrap();
  assert_eq!(gate_recv(&mut other).await, json!(["NOTICE", "marker"]));
  // and a live post for that search is not delivered any more
  fixture.publish(3, [(event("entrance later", 1, unix_now(), &[]), 3)]);
  wait_for_batch(&fixture.app, 3).await;
  relay
    .push
    .send(Some(json!(["NOTICE", "marker2"]).to_string()))
    .unwrap();
  assert_eq!(gate_recv(&mut other).await, json!(["NOTICE", "marker2"]));
}

#[tokio::test]
async fn v3_entrance_keeps_search_when_the_relay_is_down_or_lost() {
  use serde_json::json;

  // nothing listens there
  let closed = {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("ws://{}/", listener.local_addr().unwrap())
  };
  let fixture = entrance(&closed, 64).await;
  let mut ws = fixture.ws("192.0.2.11").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["CLOSED", "p", "error: relay unavailable"])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["EVENT", {"id": "e1", "kind": 1}])).await,
    json!(["OK", "e1", false, "error: relay unavailable"])
  );
  assert_eq!(
    once_ids(&mut ws, "s", "entrance sort:relevance", 5)
      .await
      .len(),
    1
  );
  drop(ws);
  drop(fixture);

  // a relay that drops the connection: the client connection is closed (1012) after a short
  // delay, as a relay of its own would drop it, so the client reconnects and subscribes again
  let relay = FakeRelay::start().await;
  let fixture = entrance(&relay.url, 64).await;
  let mut ws = fixture.ws("192.0.2.12").await.unwrap();
  gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1]}])).await;
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  relay.push.send(None).unwrap();
  let started = Instant::now();
  let close = tokio::time::timeout(Duration::from_secs(5), async {
    use futures_util::StreamExt;
    loop {
      match ws.next().await {
        Some(Ok(tokio_tungstenite::tungstenite::Message::Close(frame))) => return frame,
        Some(Ok(_)) => {}
        other => panic!("no close frame: {other:?}"),
      }
    }
  })
  .await
  .unwrap()
  .unwrap();
  assert_eq!(u16::from(close.code), 1012);
  assert_eq!(close.reason.as_str(), "relay connection lost");
  // the delay is 1 to 3 s (jittered)
  assert!(started.elapsed() >= Duration::from_millis(900));
  let mut ws = fixture.ws("192.0.2.12").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  assert_eq!(
    *relay.forwarded.lock().unwrap(),
    ["192.0.2.12", "192.0.2.12"]
  );
}

#[tokio::test]
async fn v3_entrance_caps_upstream_subscriptions_per_connection() {
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance(&relay.url, 2).await;
  // NIP-11: one subscription figure for both sides; writes are the relay's to restrict
  let (_, _, body) = raw_http(
    fixture.addr,
    "GET",
    "/",
    &[("Accept", "application/nostr+json")],
  )
  .await;
  let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
  assert_eq!(info["limitation"]["max_subscriptions"], 2);
  assert!(info["limitation"].get("restricted_writes").is_none());
  assert!(
    info["description"]
      .as_str()
      .unwrap()
      .starts_with("Nostr relay entrance.")
  );
  let mut ws = fixture.ws("192.0.2.13").await.unwrap();
  gate_wire(&mut ws, json!(["REQ", "a", {"kinds": [1]}])).await;
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "a"]));
  gate_wire(&mut ws, json!(["REQ", "b", {"kinds": [1]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "b"]));
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "c", {"kinds": [1]}])).await,
    json!(["CLOSED", "c", "error: too many subscriptions"])
  );
  // replacing a held id is not a new subscription
  gate_wire(&mut ws, json!(["REQ", "a", {"kinds": [0]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "a"]));
  use futures_util::SinkExt;
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    json!(["CLOSE", "b"]).to_string(),
  ))
  .await
  .unwrap();
  gate_wire(&mut ws, json!(["REQ", "c", {"kinds": [1]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "c"]));
  // a COUNT (search or not) leaves an upstream REQ of the same id open, as on a relay of its own
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"search": "entrance"}])).await,
    json!(["COUNT", "c", {"count": 1, "approximate": true}])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"kinds": [4]}])).await,
    json!(["COUNT", "c", {"count": 7}])
  );
  // upstream: REQ r1, REQ r2, CLOSE r1, REQ r3, CLOSE r2, REQ r4 (c), COUNT c5
  let messages = relay.wait_messages(7).await;
  assert_eq!(messages[5].1, r#"["REQ","r4",{"kinds":[1]}]"#);
  assert_eq!(messages[6].1, r#"["COUNT","c5",{"kinds":[4]}]"#);
  assert!(messages.iter().all(|(_, text)| text != r#"["CLOSE","r4"]"#));
  relay
    .push
    .send(Some(json!(["EVENT", "r4", {"id": "still"}]).to_string()))
    .unwrap();
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["EVENT", "c", {"id": "still"}])
  );
}

/// While the relay restarts, messages for it wait (up to a hold) instead of being refused, so a
/// client that reconnected after a 1012 keeps its subscriptions.
#[tokio::test]
async fn v3_entrance_holds_messages_while_the_relay_restarts() {
  use futures_util::SinkExt;
  use serde_json::json;

  let addr = {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
  };
  let fixture = entrance(&format!("ws://{addr}/"), 64).await;
  let mut ws = fixture.ws("192.0.2.14").await.unwrap();
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    json!(["REQ", "p", {"kinds": [1]}]).to_string(),
  ))
  .await
  .unwrap();
  tokio::time::sleep(Duration::from_millis(300)).await;
  let relay = FakeRelay::listen(tokio::net::TcpListener::bind(addr).await.unwrap());
  assert_eq!(gate_recv(&mut ws).await, json!(["AUTH", "challenge-1"]));
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  assert_eq!(relay.messages().len(), 1);
}

/// Negentropy passes through, a relay message as large as the relay sends (up to
/// `upstream_max_message_length`) reaches the client, and a larger one answers what the client held
/// there without closing the client.
#[tokio::test]
async fn v3_entrance_passes_large_messages_and_survives_an_oversized_one() {
  use futures_util::SinkExt;
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance(&relay.url, 64).await;
  let mut ws = fixture.ws("192.0.2.15").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    json!(["NEG-OPEN", "n", {"kinds": [1]}, "61"]).to_string(),
  ))
  .await
  .unwrap();
  let messages = relay.wait_messages(2).await;
  assert_eq!(messages[1].1, r#"["NEG-OPEN","n",{"kinds":[1]},"61"]"#);
  // an event of about 800 KB, as a relay with raised limits stores
  let large = "x".repeat(800_000);
  relay
    .push
    .send(Some(json!(["EVENT", "r1", {"content": large}]).to_string()))
    .unwrap();
  assert_eq!(
    gate_recv(&mut ws).await[2]["content"]
      .as_str()
      .unwrap()
      .len(),
    800_000
  );
  drop(ws);
  drop(fixture);

  let fixture = entrance_with(ServeConfig {
    upstream_url: Some(relay.url.clone()),
    upstream_max_message_length: 64 * 1024,
    ..ServeConfig::default()
  })
  .await;
  let mut ws = fixture.ws("192.0.2.15").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut ws).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "p"]));
  relay
    .push
    .send(Some(
      json!(["EVENT", "r1", {"content": "x".repeat(100_000)}]).to_string(),
    ))
    .unwrap();
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["CLOSED", "p", "error: relay message too large"])
  );
  assert_eq!(
    once_ids(&mut ws, "s", "entrance sort:relevance", 5)
      .await
      .len(),
    1
  );
}

/// A client that replays its follow-list REQs (tens of KiB each) while the relay restarts gets
/// them all through.
#[tokio::test]
async fn v3_entrance_queues_large_requests_while_the_relay_restarts() {
  use futures_util::SinkExt;
  use serde_json::json;

  let addr = {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
  };
  let fixture = entrance_with(ServeConfig {
    upstream_url: Some(format!("ws://{addr}/")),
    max_message_length: 64 * 1024,
    ..ServeConfig::default()
  })
  .await;
  let mut ws = fixture.ws("192.0.2.18").await.unwrap();
  let authors: Vec<String> = (0..450).map(|n| format!("{n:064x}")).collect();
  for n in 0..4 {
    ws.send(tokio_tungstenite::tungstenite::Message::text(
      json!(["REQ", format!("s{n}"), {"authors": authors, "kinds": [1]}]).to_string(),
    ))
    .await
    .unwrap();
  }
  tokio::time::sleep(Duration::from_millis(300)).await;
  let relay = FakeRelay::listen(tokio::net::TcpListener::bind(addr).await.unwrap());
  let mut ended = Vec::new();
  while ended.len() < 4 {
    let frame = gate_recv(&mut ws).await;
    assert_ne!(frame[0], "CLOSED", "{frame}");
    if frame[0] == "EOSE" {
      ended.push(frame[1].as_str().unwrap().to_owned());
    }
  }
  ended.sort();
  assert_eq!(ended, ["s0", "s1", "s2", "s3"]);
  assert_eq!(relay.messages().len(), 4);
}

/// One address holds at most `upstream_max_connections_per_ip` upstream connections.
#[tokio::test]
async fn v3_entrance_shares_upstream_connections_per_address() {
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance_with(ServeConfig {
    upstream_url: Some(relay.url.clone()),
    upstream_max_connections_per_ip: 1,
    ..ServeConfig::default()
  })
  .await;
  let mut first = fixture.ws("192.0.2.16").await.unwrap();
  assert_eq!(
    gate_wire(&mut first, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  let mut second = fixture.ws("192.0.2.16").await.unwrap();
  assert_eq!(
    gate_wire(&mut second, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["CLOSED", "p", "error: relay busy"])
  );
  let mut other = fixture.ws("198.51.100.7").await.unwrap();
  assert_eq!(
    gate_wire(&mut other, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  // the share comes back with the connection
  drop(first);
  tokio::time::timeout(crate::view::WORK, async {
    loop {
      tokio::time::sleep(Duration::from_millis(50)).await;
      if gate_wire(&mut second, json!(["REQ", "q", {"kinds": [1]}])).await
        == json!(["AUTH", "challenge-1"])
      {
        break;
      }
    }
  })
  .await
  .unwrap();
}

/// A CLOSE or replacing REQ never overtakes the REQ it ends on the way upstream: a REQ still
/// queued is skipped instead, so nothing stays open on the relay that Argus forgot.
#[tokio::test]
async fn v3_entrance_never_closes_before_the_request_upstream() {
  use futures_util::SinkExt;
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance(&relay.url, 64).await;
  let mut ws = fixture.ws("192.0.2.17").await.unwrap();
  // all queued behind the connect of the first
  for message in [
    json!(["REQ", "a", {"kinds": [1]}]),
    json!(["REQ", "c", {"kinds": [1]}]),
    json!(["REQ", "c", {"kinds": [2]}]),
    json!(["CLOSE", "c"]),
    json!(["REQ", "d", {"kinds": [1]}]),
    json!(["CLOSE", "d"]),
    json!(["REQ", "z", {"kinds": [1]}]),
  ] {
    ws.send(tokio_tungstenite::tungstenite::Message::text(
      message.to_string(),
    ))
    .await
    .unwrap();
  }
  while gate_recv(&mut ws).await != json!(["EOSE", "z"]) {}
  // then once more without a backlog
  gate_wire(&mut ws, json!(["REQ", "e", {"kinds": [1]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "e"]));
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    json!(["CLOSE", "e"]).to_string(),
  ))
  .await
  .unwrap();
  gate_wire(&mut ws, json!(["REQ", "y", {"kinds": [1]}])).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "y"]));
  let messages = relay.messages();
  let mut open = std::collections::HashSet::new();
  for (_, text) in &messages {
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    let id = value[1].as_str().unwrap().to_owned();
    match value[0].as_str().unwrap() {
      "REQ" => assert!(open.insert(id), "{messages:?}"),
      "CLOSE" => assert!(open.remove(&id), "CLOSE before its REQ: {messages:?}"),
      _ => {}
    }
  }
  // a, z and y stay open upstream, nothing else
  assert_eq!(open.len(), 3, "{messages:?}");
}

/// After a failed connect, one connect at a time tries the relay again for every waiting client
///.
#[tokio::test]
async fn v3_entrance_probes_a_failed_relay_with_one_connect() {
  use futures_util::SinkExt;
  use serde_json::json;

  // a relay that takes the TCP connection and drops it (the handshake fails)
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let addr = listener.local_addr().unwrap();
  let accepts = Arc::new(Mutex::new(Vec::new()));
  let seen = Arc::clone(&accepts);
  let task = tokio::spawn(async move {
    loop {
      let (tcp, _) = listener.accept().await.unwrap();
      seen.lock().unwrap().push(Instant::now());
      drop(tcp);
    }
  });
  let fixture = entrance(&format!("ws://{addr}/"), 64).await;
  let mut clients = Vec::new();
  for n in 0..6 {
    let mut ws = fixture.ws(&format!("192.0.2.{}", 30 + n)).await.unwrap();
    ws.send(tokio_tungstenite::tungstenite::Message::text(
      json!(["REQ", "p", {"kinds": [1]}]).to_string(),
    ))
    .await
    .unwrap();
    clients.push(ws);
  }
  // every client is answered once the hold runs out
  for ws in &mut clients {
    assert_eq!(
      gate_recv(ws).await,
      json!(["CLOSED", "p", "error: relay unavailable"])
    );
  }
  task.abort();
  let accepts = accepts.lock().unwrap().clone();
  let first = accepts[0];
  // the first round may race; after it, one connect per pause, not one per client
  let later = accepts
    .iter()
    .filter(|at| at.duration_since(first) > Duration::from_millis(300))
    .count();
  assert!(later <= 6, "{} connects after the first round", later);
  assert!(accepts.len() <= 6 + later);
}

/// After an oversized message the client keeps its upstream slot (and the relay codec memory it
/// took) until it closes, so the relay's codec pool never runs short for other clients.
#[tokio::test]
async fn v3_entrance_keeps_the_slot_of_a_client_after_an_oversized_message() {
  use serde_json::json;

  let relay = FakeRelay::start().await;
  let fixture = entrance_with(ServeConfig {
    upstream_url: Some(relay.url.clone()),
    upstream_max_connections: 1,
    upstream_max_connections_per_ip: 1,
    upstream_max_message_length: 64 * 1024,
    ..ServeConfig::default()
  })
  .await;
  let mut first = fixture.ws("192.0.2.40").await.unwrap();
  assert_eq!(
    gate_wire(&mut first, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut first).await;
  assert_eq!(gate_recv(&mut first).await, json!(["EOSE", "p"]));
  relay
    .push
    .send(Some(
      json!(["EVENT", "r1", {"content": "x".repeat(100_000)}]).to_string(),
    ))
    .unwrap();
  assert_eq!(
    gate_recv(&mut first).await,
    json!(["CLOSED", "p", "error: relay message too large"])
  );
  let mut other = fixture.ws("198.51.100.40").await.unwrap();
  assert_eq!(
    gate_wire(&mut other, json!(["REQ", "q", {"kinds": [1]}])).await,
    json!(["CLOSED", "q", "error: relay busy"])
  );
  // the client itself opens its next upstream connection on that slot
  assert_eq!(
    gate_wire(&mut first, json!(["REQ", "p", {"kinds": [1]}])).await,
    json!(["AUTH", "challenge-1"])
  );
  gate_recv(&mut first).await;
  assert_eq!(gate_recv(&mut first).await, json!(["EOSE", "p"]));
  // and gives it back when it closes
  drop(first);
  tokio::time::timeout(crate::view::WORK, async {
    loop {
      tokio::time::sleep(Duration::from_millis(50)).await;
      if gate_wire(&mut other, json!(["REQ", "q", {"kinds": [1]}])).await
        == json!(["AUTH", "challenge-1"])
      {
        break;
      }
    }
  })
  .await
  .unwrap();
}

/// Add-ons C: synonyms answer like their canonical key; words that look like operators of unknown
/// keys stay words and are named in the parse, search and count answers (`unknown_operator`) and in
/// a NOTICE before the answer of a REQ or COUNT (NIP-50 has no warning of its own).
#[tokio::test]
async fn synonyms_and_unknown_operators_over_http_and_nip50() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let post = event("kappa colour:red", 1, now - 5, &[&["t", "kappa"]]);
  gate.publish(2, [(post.clone(), 2)]);
  wait_for_batch(&gate.app, 2).await;
  let headers = [
    ("X-Forwarded-For", "192.0.2.43"),
    ("Content-Type", "application/json"),
  ];

  let (status, parsed) = http_post(
    gate.addr,
    "/api/query/parse",
    json!({"q": "kappa hashtag:#kappa -colour:blue"}),
    &headers,
  )
  .await;
  assert_eq!(status, 200, "{parsed}");
  assert_eq!(parsed["canonical"], "kappa t:kappa -colour:blue");
  assert_eq!(parsed["warnings"], json!(["unknown_operator"]));
  assert_eq!(
    parsed["unknown_operators"],
    json!([{"key": "colour", "span": {"start": 22, "end": 29}}])
  );
  let (status, plain) = http_post(
    gate.addr,
    "/api/query/parse",
    json!({"q": "kappa"}),
    &headers,
  )
  .await;
  assert_eq!(status, 200, "{plain}");
  assert_eq!(plain["unknown_operators"], json!([]));

  let (status, page) =
    forwarded_page(gate.addr, json!({"q": "kappa tag:kappa form:x OR kappa"})).await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"][0]["event"]["id"], json!(post.id));
  assert_eq!(page["warnings"], json!(["unknown_operator"]));
  assert_eq!(
    page["unknown_operators"],
    json!([{"key": "form", "span": {"start": 16, "end": 21}, "suggestion": "from"}])
  );
  let (status, page) = forwarded_page(gate.addr, json!({"q": "Kappa After:-1h"})).await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"][0]["event"]["id"], json!(post.id));
  assert!(page.get("warnings").is_none(), "{page}");
  assert!(page.get("unknown_operators").is_none(), "{page}");

  let (status, counts) = http_post(
    gate.addr,
    "/api/aggregate",
    json!({"q": "kappa colour:red"}),
    &headers,
  )
  .await;
  assert_eq!(status, 200, "{counts}");
  assert_eq!(counts["warnings"], json!(["unknown_operator"]));
  assert_eq!(counts["unknown_operators"][0]["key"], "colour");

  let mut ws = gate.ws("192.0.2.43").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["REQ", "s", {"search": "kappa colour:red sort:latest"}, {"search": "kappa autor:x replied:9"}])
    )
    .await,
    json!([
      "NOTICE",
      "warning: unknown_operator colour:, autor: (did you mean from:?), replied: (did you mean replies:?) are searched as words"
    ])
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "s", post]));
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "s"]));
  assert_eq!(
    gate_wire(
      &mut ws,
      json!(["COUNT", "c", {"search": "kappa Colour:red"}])
    )
    .await,
    json!([
      "NOTICE",
      "warning: unknown_operator Colour: is searched as words"
    ])
  );
  assert_eq!(gate_recv(&mut ws).await[0], "COUNT");
  assert_eq!(
    // a URL is no operator: no NOTICE (no post has it)
    gate_wire(
      &mut ws,
      json!(["REQ", "q", {"search": "kappa https://example.com"}])
    )
    .await,
    json!(["EOSE", "q"])
  );
}

/// Grammar 6 `similar:`: posts like one, without it, by its words when the server has no vectors;
/// one-shot on REQ, refused by counts, an unknown post refused.
#[tokio::test]
async fn similar_ranks_posts_like_one_once() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let base = event("alpha beta gamma", 1, now - 30, &[]);
  let like = event("beta delta", 1, now - 20, &[]);
  let other = event("omega", 1, now - 10, &[]);
  gate.publish(
    4,
    [(base.clone(), 2), (like.clone(), 3), (other.clone(), 4)],
  );
  wait_for_batch(&gate.app, 4).await;
  let q = format!("similar:{}", base.id.to_hex());
  let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
  assert_eq!(status, 200, "{page}");
  let ids: Vec<_> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect();
  assert_eq!(ids, [json!(like.id)]);
  // relevance order: a score per hit
  assert!(page["hits"][0]["score"].is_number(), "{page}");
  let (status, page) = forwarded_page(
    gate.addr,
    json!({"q": format!("similar:{}", "ab".repeat(32))}),
  )
  .await;
  assert_eq!(status, 422, "{page}");
  assert_eq!(page["code"], "similar_not_found");
  let headers = [
    ("X-Forwarded-For", "192.0.2.44"),
    ("Content-Type", "application/json"),
  ];
  let (status, counts) = http_post(gate.addr, "/api/aggregate", json!({"q": q}), &headers).await;
  assert_eq!(status, 422, "{counts}");
  assert_eq!(counts["code"], "unsupported_similar");

  let mut ws = gate.ws("192.0.2.44").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "s", {"search": q}])).await,
    json!(["EVENT", "s", like])
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "s"]));
  assert_eq!(
    gate_recv(&mut ws).await,
    json!(["CLOSED", "s", "live updates only without similar:"])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"search": q}])).await,
    json!([
      "CLOSED",
      "c",
      "unsupported: similar: is answered by a search, not a count"
    ])
  );
}

/// `/api/topics` (add-ons D): the words of a random sample of a fixed range, light by
/// construction (a fixed range, at most 20 words) and reused for a minute.
#[tokio::test]
async fn topics_answer_the_words_of_recent_posts() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let posts = [
    event("リレー ザップ 届いた", 1, now - 50, &[]),
    event("ザップ ありがとう", 1, now - 40, &[]),
    event("リレー 調子 ザップ", 42, now - 30, &[]),
    event("ザップ リレー old", 1, now - 3 * 86_400, &[]),
    event("ザップ ザップ profile", 0, now - 20, &[]),
  ];
  gate.publish(6, posts.iter().cloned().zip(2..).collect::<Vec<_>>());
  wait_for_batch(&gate.app, 6).await;
  let headers = [
    ("X-Forwarded-For", "192.0.2.45"),
    ("Content-Type", "application/json"),
  ];
  let (status, answer) = http_post(gate.addr, "/api/topics", json!({}), &headers).await;
  assert_eq!(status, 200, "{answer}");
  assert_eq!(answer["range"], "24h");
  assert_eq!(answer["sampled"], 3);
  assert_eq!(
    answer["topics"],
    json!([
      {"text": "ザップ", "count": 3, "background": 3},
      {"text": "リレー", "count": 2, "background": 2}
    ])
  );
  let (status, week) = http_post(
    gate.addr,
    "/api/topics",
    json!({"range": "7d", "size": 1}),
    &headers,
  )
  .await;
  assert_eq!(status, 200, "{week}");
  assert_eq!(
    week["topics"],
    json!([{"text": "ザップ", "count": 4, "background": 4}])
  );
  // reused within a minute: a new post is not seen yet
  gate.publish(7, [(event("ザップ new", 1, now - 5, &[]), 7)]);
  wait_for_batch(&gate.app, 7).await;
  let (_, again) = http_post(gate.addr, "/api/topics", json!({}), &headers).await;
  assert_eq!(again, answer);
  // a cached answer takes no aggregate slot: it is given while every slot is busy
  let held: Vec<_> = ["192.0.2.70", "192.0.2.71"]
    .into_iter()
    .map(|ip| gate.app.limits.aggregate(ip.parse().unwrap()).unwrap())
    .collect();
  let (status, cached) = http_post(gate.addr, "/api/topics", json!({}), &headers).await;
  assert_eq!((status, &cached), (200, &answer));
  let (status, busy) = http_post(gate.addr, "/api/topics", json!({"range": "1h"}), &headers).await;
  assert_eq!(status, 503, "{busy}");
  assert_eq!(busy["code"], "aggregate_busy");
  drop(held);
  for body in [
    json!({"range": "2d"}),
    json!({"size": 0}),
    json!({"size": 21}),
    json!({"q": "x"}),
  ] {
    let (status, error) = http_post(gate.addr, "/api/topics", body.clone(), &headers).await;
    assert_eq!(status, 400, "{body} {error}");
  }
}

/// `GET /api/stats`: the same bytes from memory whatever the query string, revalidated by `ETag`,
/// without a place of `/api/aggregate` or of the searches; an unknown route when it is off.
#[tokio::test]
async fn stats_a_query_string_changes_nothing() {
  let gate = GateFixture::new(ServeConfig {
    stats: true,
    ..ServeConfig::default()
  })
  .await;
  let get = |method: &'static str, path: &'static str, extra: Vec<(&'static str, String)>| {
    let addr = gate.addr;
    async move {
      let headers: Vec<_> = extra
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
      raw_http(addr, method, path, &headers).await
    }
  };
  let (status, headers, body) = get("GET", "/api/stats", Vec::new()).await;
  assert_eq!(status, 503);
  assert_eq!(header(&headers, "cache-control"), "no-store");
  assert!(String::from_utf8_lossy(&body).contains("stats_loading"));
  gate.app.bots.step(&gate.app).await.unwrap();
  let app = Arc::clone(&gate.app);
  let task = tokio::spawn(async move { crate::stats::run(&app).await });
  let first = tokio::time::timeout(Duration::from_secs(10), async {
    loop {
      let (status, headers, body) = get("GET", "/api/stats", Vec::new()).await;
      if status == 200 {
        return (headers, body);
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .unwrap();
  task.abort();
  let (headers, body) = first;
  assert_eq!(header(&headers, "content-type"), "application/json");
  assert_eq!(header(&headers, "cache-control"), "public, max-age=60");
  let etag = header(&headers, "etag").to_owned();
  assert!(etag.starts_with('"'), "{etag}");
  // no place of the searches or the counts is needed
  let held = Arc::clone(&gate.app.limits.http_requests)
    .try_acquire_many_owned(gate.app.limits.http_requests.available_permits() as u32)
    .unwrap();
  for path in [
    "/api/stats?q=from:me",
    "/api/stats?range=1y&size=1000",
    "/api/stats?",
  ] {
    let (status, headers, again) = get("GET", path, Vec::new()).await;
    assert_eq!((status, &again), (200, &body), "{path}");
    assert_eq!(header(&headers, "etag"), etag, "{path}");
  }
  drop(held);
  let (status, headers, empty) =
    get("GET", "/api/stats?x", vec![("If-None-Match", etag.clone())]).await;
  assert_eq!((status, empty.len()), (304, 0));
  assert_eq!(header(&headers, "etag"), etag);
  assert_eq!(header(&headers, "cache-control"), "public, max-age=60");
  let (status, _, _) = get("POST", "/api/stats", Vec::new()).await;
  assert_eq!(status, 405);
  // off
  let gate = GateFixture::new(ServeConfig::default()).await;
  for method in ["GET", "POST"] {
    let (status, _, body) = raw_http(gate.addr, method, "/api/stats", &[]).await;
    assert_eq!(status, 404);
    assert!(String::from_utf8_lossy(&body).contains("not_found"));
  }
}

/// The page `/stats` is there when the numbers are, and NIP-11 tells the search page so.
#[tokio::test]
async fn stats_the_page_and_its_mark_follow_the_setting() {
  for stats in [true, false] {
    let gate = GateFixture::new(ServeConfig {
      stats,
      ..ServeConfig::default()
    })
    .await;
    let nip11 = [("Accept", "application/nostr+json")];
    let (_, _, body) = raw_http(gate.addr, "GET", "/", &nip11).await;
    let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["limitation"]["stats"], stats);
    let html = [("Accept", "text/html")];
    let (status, headers, body) = raw_http(gate.addr, "GET", "/stats?x=1", &html).await;
    if !stats || crate::web::STUB {
      assert_eq!(status, 404);
      continue;
    }
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-type"), "text/html; charset=utf-8");
    assert_eq!(header(&headers, "cache-control"), "no-cache");
    assert!(header(&headers, "content-security-policy").starts_with("default-src 'none'"));
    assert!(String::from_utf8_lossy(&body).contains("<div id=\"stats\">"));
    let (status, _, _) = raw_http(gate.addr, "POST", "/stats", &html).await;
    assert_eq!(status, 404);
  }
}

/// `similar:` reads at most the first 2,000 characters of the post.
#[tokio::test]
async fn similar_reads_the_start_of_a_long_post() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let text = format!(
    "alpha {} omega",
    "z".repeat(crate::semantic::SIMILAR_TEXT_CHARS)
  );
  let long = event(&text, 1, now - 30, &[]);
  let start = event("alpha here", 1, now - 20, &[]);
  let end = event("omega here", 1, now - 10, &[]);
  gate.publish(4, [(long.clone(), 2), (start.clone(), 3), (end.clone(), 4)]);
  wait_for_batch(&gate.app, 4).await;
  let (status, page) = forwarded_page(
    gate.addr,
    json!({"q": format!("similar:{}", long.id.to_hex())}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  let ids: Vec<_> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect();
  assert_eq!(ids, [json!(start.id)]);
}

/// Add-ons D highlighting: each hit lists the query spans of the text leaves it matched; a hit
/// with none (no text leaf) has no `matched`.
#[tokio::test]
async fn hits_list_the_leaves_they_matched() {
  use serde_json::json;

  let gate = GateFixture::new(ServeConfig::default()).await;
  let now = unix_now();
  let both = event("alpha and beta", 1, now - 30, &[]);
  let one = event("only beta here", 1, now - 20, &[]);
  gate.publish(3, [(both.clone(), 2), (one.clone(), 3)]);
  wait_for_batch(&gate.app, 3).await;
  let (status, page) = forwarded_page(gate.addr, json!({"q": "alpha OR beta"})).await;
  assert_eq!(status, 200, "{page}");
  let matched = |id: &argus_nostr::EventId| {
    page["hits"]
      .as_array()
      .unwrap()
      .iter()
      .find(|hit| hit["event"]["id"] == json!(id))
      .map(|hit| hit["matched"].clone())
  };
  assert_eq!(
    matched(&both.id),
    Some(json!([{"start": 0, "end": 5}, {"start": 9, "end": 13}]))
  );
  assert_eq!(matched(&one.id), Some(json!([{"start": 9, "end": 13}])));
  let (status, page) = forwarded_page(gate.addr, json!({"q": "kind:1"})).await;
  assert_eq!(status, 200, "{page}");
  assert!(page["hits"][0].get("matched").is_none(), "{page}");
}

/// The live prefix cap over NIP-50: the 17th distinct word prefix is answered once and closed with
/// the reason (not an error), its slot given back; a closed prefix frees its place.
#[tokio::test]
async fn live_prefixes_over_the_cap_are_answered_once() {
  use serde_json::json;

  let fixture = GateFixture::new(ServeConfig {
    max_subscriptions: 20,
    ..Default::default()
  })
  .await;
  let mut ws = fixture.ws("192.0.2.46").await.unwrap();
  let cap = crate::os::MAX_LIVE_PREFIXES;
  let req = |n: usize| json!(["REQ", format!("p{n}"), {"search": format!("nost{n}*"), "limit": 0}]);
  for n in 0..cap {
    assert_eq!(
      gate_wire(&mut ws, req(n)).await,
      json!(["EOSE", format!("p{n}")])
    );
  }
  fixture.registered(cap as i64).await;
  assert_eq!(
    gate_wire(&mut ws, req(cap)).await,
    json!(["EOSE", format!("p{cap}")])
  );
  assert_eq!(
    gate_recv(&mut ws).await,
    json!([
      "CLOSED",
      format!("p{cap}"),
      "live updates unavailable: prefix limit"
    ])
  );
  fixture.registered(cap as i64).await;
  assert!(
    metric(
      &fixture.scrape().await,
      "argus_serve_live_prefix_refused_total"
    )
    .unwrap_or_default()
      >= 1.0
  );
  // a closed prefix subscription frees its place
  use futures_util::SinkExt;
  ws.send(tokio_tungstenite::tungstenite::Message::text(
    r#"["CLOSE","p0"]"#,
  ))
  .await
  .unwrap();
  fixture.registered(cap as i64 - 1).await;
  assert_eq!(
    gate_wire(&mut ws, req(cap)).await,
    json!(["EOSE", format!("p{cap}")])
  );
  fixture.registered(cap as i64).await;
}
