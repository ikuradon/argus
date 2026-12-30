//! Container tests of serve on OpenSearch, ignored by default. Run them against a disposable
//! OpenSearch with `ARGUS_OS_URL=http://host:port cargo test --release -p argus-serve os_container
//! -- --ignored --skip os_live_step_latency` (one times live steps against a new mirror position
//! per step, which only a release build prepares fast enough for); without `ARGUS_OS_URL` an
//! ignored run fails instead of passing silently. The tests seed the events index through
//! [`argus_os::document`] and write the mirror state themselves, as the mirror does. They share the
//! events alias, the state documents and the percolator index, so they run one at a time.

use std::{
  collections::{BTreeMap, BTreeSet, HashMap, HashSet},
  sync::atomic::{AtomicBool, Ordering},
};

use argus_os::{BulkOp, BulkOutcome, Client, MirrorState, SourceState};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::MutexGuard, time::timeout};
use tokio_tungstenite::tungstenite::Message;

use super::*;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const INDEX: &str = "argus-events-serve-test";
const LONG: Duration = Duration::from_secs(30);
/// The lag limits of most tests: the fixture's mirror state is always fresh.
const LAG: Lag = Lag {
  seconds: 600,
  seq: 10_000,
};

fn os_url() -> String {
  std::env::var("ARGUS_OS_URL")
    .ok()
    .filter(|url| !url.is_empty())
    .expect("ARGUS_OS_URL must point at the test OpenSearch for the ignored container tests")
}

fn os_client(url: &str) -> Client {
  client_with_timeout(url, Duration::from_secs(10))
}

fn client_with_timeout(url: &str, timeout: Duration) -> Client {
  Client::new(argus_os::Config {
    url: url.into(),
    timeout,
    connect_timeout: Duration::from_secs(1),
    credentials: None,
  })
  .unwrap()
}

/// An HTTP search from a forwarded client.
async fn os_page(addr: std::net::SocketAddr, input: Value) -> (u16, Value) {
  http_page_headers(
    addr,
    input,
    &[
      ("X-Forwarded-For", "192.0.2.9"),
      ("Content-Type", "application/json"),
    ],
  )
  .await
}

fn config() -> ServeConfig {
  ServeConfig {
    requests_per_minute: 1_000_000,
    request_burst: 100_000,
    http_connections_per_ip: 64,
    feeds: true,
    public_origin: Some("https://search.example.com".into()),
    ..ServeConfig::default()
  }
}

/// Serve on OpenSearch over a fresh events index.
struct OsFixture {
  gate: GateFixture,
  admin: Client,
  uuid: String,
  generation: u64,
  _serial: MutexGuard<'static, ()>,
}

impl OsFixture {
  /// `server_url` is what serve talks to (OpenSearch or a proxy in front of it).
  async fn new(url: &str, server_url: &str, lag: Lag) -> Self {
    Self::with_client(url, os_client(server_url), lag).await
  }

  /// [`Self::new`] with serve's own client (e.g. the production timeout).
  async fn with_client(url: &str, client: Client, lag: Lag) -> Self {
    Self::build(url, client, lag, false).await
  }

  /// [`Self::new`] with semantic search on ([`crate::semantic::Semantic::fake`]).
  async fn semantic(url: &str) -> Self {
    Self::build(url, os_client(url), LAG, true).await
  }

  /// [`Self::new`] with other settings.
  async fn with_config(url: &str, change: impl FnOnce(&mut ServeConfig)) -> Self {
    Self::build_with(url, os_client(url), LAG, change).await
  }

  async fn build(url: &str, client: Client, lag: Lag, semantic: bool) -> Self {
    Self::build_with(url, client, lag, |config| {
      config.semantic.enabled = semantic
    })
    .await
  }

  async fn build_with(
    url: &str,
    client: Client,
    lag: Lag,
    change: impl FnOnce(&mut ServeConfig),
  ) -> Self {
    let serial = SERIAL.lock().await;
    // The fixture's own writes may index MiBs of symbols at once.
    let admin = client_with_timeout(url, Duration::from_secs(120));
    admin.delete_index(INDEX).await.unwrap();
    let uuid = admin.ensure_events_index(INDEX).await.unwrap();
    admin.swap_alias(INDEX).await.unwrap();
    admin.ensure_state_index().await.unwrap();
    // The mirror is at batch 1, position 1, with nothing indexed; the store is no further.
    admin
      .put_state(&mirror_state(&uuid, 1, 1, unix_now()))
      .await
      .unwrap();
    admin
      .put_source(&SourceState {
        store_id: "fixture".into(),
        source_max_seq: 1,
        updated_at: unix_now(),
      })
      .await
      .unwrap();
    let mut config = ServeConfig {
      mirror_lag_limit_seconds: lag.seconds,
      mirror_lag_limit_seq: lag.seq,
      ..config()
    };
    change(&mut config);
    Self {
      gate: GateFixture::on(config, Index::Os(client)).await,
      admin,
      uuid,
      generation: 1,
      _serial: serial,
    }
  }

  fn os(&self) -> &crate::os::OsBackend {
    &self.gate.app.os
  }

  /// Write the mirror state `max_seq` and wait until serve reads it.
  async fn state(&self, max_seq: u64) {
    self.state_at(max_seq, unix_now()).await;
  }

  /// [`Self::state`] as written by the mirror at `updated_at`.
  async fn state_at(&self, max_seq: u64, updated_at: u64) {
    self.write_state(max_seq, updated_at).await;
    self.seen(max_seq).await;
  }

  /// Write the mirror state without waiting for serve (which may not reach OpenSearch).
  async fn write_state(&self, max_seq: u64, updated_at: u64) {
    let state = mirror_state(&self.uuid, self.generation, max_seq, updated_at);
    self.admin.put_state(&state).await.unwrap();
  }

  /// Write the source document: the store has published up to `source_max_seq`.
  async fn source(&self, source_max_seq: u64) {
    let source = SourceState {
      store_id: "fixture".into(),
      source_max_seq,
      updated_at: unix_now(),
    };
    self.admin.put_source(&source).await.unwrap();
    self.gate.app.views.poll_now().await;
  }

  /// Poll until serve's view is the current batch at `max_seq`.
  async fn seen(&self, max_seq: u64) {
    let views = &self.gate.app.views;
    timeout(LONG, async {
      loop {
        views.poll_now().await;
        if views
          .selected()
          .is_ok_and(|view| view.batch == self.generation && view.max_seq == max_seq)
        {
          break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .unwrap();
    // the bot list follows the batch (serve steps it every few seconds)
    self.gate.app.bots.step(&self.gate.app).await.unwrap();
  }

  /// Index `events` in OpenSearch (not the state).
  async fn index(&self, events: &[(Event, u64)]) {
    let ops: Vec<_> = events
      .iter()
      .map(|(event, origin)| BulkOp::Index {
        id: event.id,
        version: *origin,
        document: argus_os::document(
          &argus_rules::IndexedEvent {
            event: event.clone(),
            sources: Default::default(),
            judge_version: 0,
            annotations: Default::default(),
          },
          *origin,
          *origin,
        )
        .unwrap(),
      })
      .collect();
    // OpenSearch analyses a 60 KiB post of symbols for seconds: the bulks run side by side.
    let bulks = ops.chunks(4).map(|ops| self.admin.bulk(INDEX, ops));
    let items = futures_util::future::try_join_all(bulks).await.unwrap();
    for item in items.into_iter().flatten() {
      assert!(
        matches!(
          item.outcome,
          BulkOutcome::Done | BulkOutcome::VersionConflict
        ),
        "{item:?}"
      );
    }
    self.admin.refresh(INDEX).await.unwrap();
  }

  /// Index `docs` in OpenSearch with the embedding (version, text) the scorer would give them:
  /// the vector is [`crate::semantic::fake_vector`] of the text.
  async fn index_embedded(&self, docs: &[Embedded<'_>]) {
    let ops: Vec<_> = docs
      .iter()
      .map(|(event, origin, embedding)| {
        let vector = embedding.map(|(_, text)| crate::semantic::fake_vector(text));
        BulkOp::Index {
          id: event.id,
          version: *origin,
          document: argus_os::scored_document(
            &argus_rules::IndexedEvent {
              event: event.clone(),
              sources: Default::default(),
              judge_version: 0,
              annotations: Default::default(),
            },
            *origin,
            *origin,
            None,
            embedding.map(|(version, _)| argus_os::Embedding {
              version,
              vector: vector.as_deref(),
            }),
            [0; 4],
          )
          .unwrap(),
        }
      })
      .collect();
    let items = self.admin.bulk(INDEX, &ops).await.unwrap();
    for item in items {
      assert!(matches!(item.outcome, BulkOutcome::Done), "{item:?}");
    }
    self.admin.refresh(INDEX).await.unwrap();
  }

  /// The mirror at batch `batch`: `events` indexed (added to what is there), and the state at
  /// their highest origin; serve reads it before this returns.
  async fn publish(&mut self, batch: u64, events: &[(Event, u64)]) {
    let max_seq = self.mirror(batch, events).await;
    self.seen(max_seq).await;
  }

  /// [`Self::publish`] without waiting for serve; the new P.
  async fn mirror(&mut self, batch: u64, events: &[(Event, u64)]) -> u64 {
    self.index(events).await;
    self.generation = batch;
    let max_seq = events.iter().map(|(_, origin)| *origin).max().unwrap_or(1);
    self.write_state(max_seq, unix_now()).await;
    max_seq
  }

  /// Wait until live delivery of `batch` is over.
  async fn delivered(&self, batch: u64) {
    timeout(LONG, async {
      loop {
        let scrape = self.gate.scrape().await;
        let state = metric(&scrape, "argus_serve_live_publication_state");
        if metric(&scrape, "argus_serve_live_publication_batch") == Some(batch as f64) {
          match state {
            // No subscription matched, or every target was delivered.
            Some(0. | 2.) => break,
            Some(3.) => panic!("live publication {batch} incomplete"),
            _ => (),
          }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
      }
    })
    .await
    .unwrap();
  }

  /// Every page of an HTTP search: (event, score) in order.
  async fn search_all(&self, input: Value) -> Vec<(Event, Value)> {
    let mut input = input;
    let mut out = Vec::new();
    loop {
      let (status, page) = os_page(self.gate.addr, input.clone()).await;
      assert_eq!(status, 200, "{page}");
      for hit in page["hits"].as_array().unwrap() {
        out.push((
          serde_json::from_value(hit["event"].clone()).unwrap(),
          hit["score"].clone(),
        ));
      }
      match &page["next_cursor"] {
        Value::Null => return out,
        cursor => input["cursor"] = cursor.clone(),
      }
    }
  }
}

/// An event, its origin, and the embedding (version, text) the scorer gave it.
type Embedded<'a> = (Event, u64, Option<(&'a str, &'a str)>);

/// The mirror state document of the fixture's store.
fn mirror_state(uuid: &str, generation: u64, max_seq: u64, updated_at: u64) -> MirrorState {
  MirrorState {
    store_id: "fixture".into(),
    index_uuid: uuid.into(),
    generation,
    max_seq,
    updated_at,
  }
}

/// Collect the messages of every subscription on `ws` until `done` holds for them or `quiet`
/// passes without a message.
async fn collect(
  ws: &mut GateClient,
  quiet: Duration,
  mut done: impl FnMut(&HashMap<String, Vec<Value>>) -> bool,
) -> HashMap<String, Vec<Value>> {
  let mut seen: HashMap<String, Vec<Value>> = HashMap::new();
  while !done(&seen) {
    let Ok(next) = timeout(quiet, ws.next()).await else {
      break;
    };
    let message = match next.unwrap().unwrap() {
      Message::Text(text) => text,
      Message::Ping(_) | Message::Pong(_) => continue,
      other => panic!("unexpected frame: {other:?}"),
    };
    let value: Value = serde_json::from_str(&message).unwrap();
    let sub = value[1].as_str().unwrap_or_default().to_owned();
    seen.entry(sub).or_default().push(value);
  }
  seen
}

fn ids(messages: &[Value]) -> Vec<EventId> {
  messages
    .iter()
    .filter(|m| m[0] == "EVENT")
    .map(|m| serde_json::from_value::<Event>(m[2].clone()).unwrap().id)
    .collect()
}

fn ended(messages: Option<&Vec<Value>>) -> bool {
  messages.is_some_and(|m| m.iter().any(|m| m[0] == "EOSE" || m[0] == "CLOSED"))
}

// --- spec vectors --------------------------------------------------------------------------

#[derive(Deserialize)]
struct Vectors {
  version: u32,
  /// The evaluation time of expiry and relative dates.
  #[serde(default)]
  now: Option<u64>,
  /// NIP-05 identifiers and their pubkeys (hex).
  #[serde(default)]
  nip05: BTreeMap<String, String>,
  docs: Vec<VectorDoc>,
  cases: Vec<VectorCase>,
}

#[derive(Deserialize)]
struct VectorDoc {
  key: String,
  content: String,
  kind: u16,
  #[serde(default)]
  tags: Vec<Vec<String>>,
  created_at: u64,
  /// The author's secret key (hex); any other key when absent.
  #[serde(default)]
  seckey: Option<String>,
}

#[derive(Deserialize)]
struct VectorCase {
  q: String,
  expect: BTreeSet<String>,
  #[serde(default)]
  note: Option<String>,
  /// The NIP-01 filter of the REQ. The HTTP API has none, so such a case skips it.
  #[serde(default)]
  filter: Option<serde_json::Map<String, Value>>,
}

/// The REQ filter of `case` with `search` and `limit`.
fn req_filter(case: &VectorCase, search: String, limit: usize) -> Value {
  let mut filter = case.filter.clone().unwrap_or_default();
  filter.insert("search".into(), search.into());
  filter.insert("limit".into(), limit.into());
  Value::Object(filter)
}

fn vectors() -> Vectors {
  // ARGUS_OS_VECTORS overrides the file (to try a runner change before the vectors land).
  let path = std::env::var("ARGUS_OS_VECTORS")
    .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/os-vectors.json").into());
  let text = std::fs::read_to_string(&path)
    .unwrap_or_else(|error| panic!("ARGUS_OS_URL is set but {path} is unreadable: {error}"));
  let vectors: Vectors = serde_json::from_str(&text).unwrap();
  assert_eq!(vectors.version, 1);
  vectors
}

fn vector_event(doc: &VectorDoc) -> Event {
  let tags: Vec<Vec<&str>> = doc
    .tags
    .iter()
    .map(|tag| tag.iter().map(String::as_str).collect())
    .collect();
  let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
  let secret = doc.seckey.as_ref().map_or([9; 32], |hex| {
    std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
  });
  signed(&doc.content, doc.kind, doc.created_at, &tags, secret)
}

fn keys_of(
  ids: impl IntoIterator<Item = EventId>,
  names: &HashMap<EventId, String>,
) -> BTreeSet<String> {
  ids
    .into_iter()
    .map(|id| names.get(&id).cloned().unwrap_or_else(|| format!("<{id}>")))
    .collect()
}

/// `q` as a live query. `live:` is a top-level AND key, so `a OR b` is wrapped first (only then:
/// wrapping adds a nesting level, and the depth is limited).
fn live_query(q: &str) -> String {
  if q.contains("live:") {
    return q.to_owned();
  }
  let mut depth = 0usize;
  let mut quoted = false;
  let mut top_level_or = false;
  let mut word = String::new();
  for c in q.chars().chain([' ']) {
    match c {
      '"' => quoted = !quoted,
      '(' if !quoted => depth += 1,
      ')' if !quoted => depth = depth.saturating_sub(1),
      _ => (),
    }
    if c.is_whitespace() || c == '(' || c == ')' {
      top_level_or |= word == "OR" && depth == 0 && !quoted;
      word.clear();
    } else {
      word.push(c);
    }
  }
  if top_level_or {
    format!("({q}) live:true")
  } else {
    format!("{q} live:true")
  }
}

fn describe(case: &VectorCase) -> String {
  match &case.note {
    Some(note) => format!("{:?} ({note})", case.q),
    None => format!("{:?}", case.q),
  }
}

/// tests/os-vectors.json on the live path (percolator leaves + tree), then on the search path
/// (HTTP and the initial REQ): the same expected set on every path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_spec_vectors_on_the_search_and_live_paths() {
  let url = os_url();
  let vectors = vectors();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  if let Some(now) = vectors.now {
    fixture.gate.app.views.clock.store(now, Ordering::Relaxed);
  }
  for (id, key) in &vectors.nip05 {
    let (name, domain) = id.split_once('@').unwrap();
    fixture.gate.app.resolver.seed_for_test(
      argus_query::Nip05 {
        name: name.into(),
        domain: domain.into(),
      },
      key.parse().unwrap(),
    );
  }
  let events: Vec<(Event, u64)> = vectors
    .docs
    .iter()
    .zip(2..)
    .map(|(doc, origin)| (vector_event(doc), origin))
    .collect();
  let names: HashMap<EventId, String> = events
    .iter()
    .zip(&vectors.docs)
    .map(|((event, _), doc)| (event.id, doc.key.clone()))
    .collect();
  assert_eq!(names.len(), vectors.docs.len(), "duplicate vector docs");
  let mut failures = Vec::new();

  // Live: subscribe every case before the docs exist, then publish them. A case that ends in the
  // past is answered once (EOSE, then CLOSED), so it has no live result to check.
  let now = fixture.gate.app.views.now();
  let past = |case: &VectorCase| {
    let wire =
      serde_json::from_value(Value::Object(case.filter.clone().unwrap_or_default())).unwrap();
    argus_os::window::Window::new(&argus_query::parse(&case.q).unwrap(), &wire)
      .end
      .is_some_and(|end| end < now)
  };
  let mut ended_cases = HashSet::new();
  let per_socket = config().max_subscriptions - 1;
  let mut sockets = Vec::new();
  for (chunk_no, chunk) in vectors.cases.chunks(per_socket).enumerate() {
    let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
    for (i, case) in chunk.iter().enumerate() {
      let n = chunk_no * per_socket + i;
      let search = live_query(&case.q);
      ws.send(Message::text(
        json!(["REQ", format!("c{n}"), req_filter(case, search, 0)]).to_string(),
      ))
      .await
      .unwrap();
    }
    let subs: Vec<String> = (0..chunk.len())
      .map(|i| format!("c{}", chunk_no * per_socket + i))
      .collect();
    let replies = collect(&mut ws, LONG, |seen| {
      subs.iter().all(|sub| ended(seen.get(sub)))
    })
    .await;
    for (i, sub) in subs.iter().enumerate() {
      let case = &chunk[i];
      let messages = &replies[sub];
      if past(case) {
        ended_cases.insert(sub.clone());
        if messages.last().map(|m| m[2].as_str())
          != Some(Some("live updates only without an until in the past"))
        {
          failures.push(format!("live {}: {:?}", describe(case), messages));
        }
      } else if messages.iter().any(|m| m[0] == "CLOSED") {
        failures.push(format!("live {}: {:?}", describe(case), messages));
      }
    }
    sockets.push((ws, subs));
  }
  fixture.publish(2, &events).await;
  fixture.delivered(2).await;
  let mut live: HashMap<String, Vec<EventId>> = HashMap::new();
  for (ws, _) in &mut sockets {
    for (sub, messages) in collect(ws, Duration::from_millis(500), |_| false).await {
      live.entry(sub).or_default().extend(ids(&messages));
    }
  }
  for (n, case) in vectors.cases.iter().enumerate() {
    let got = live.remove(&format!("c{n}")).unwrap_or_default();
    if ended_cases.contains(&format!("c{n}")) {
      continue;
    }
    let count = got.len();
    let got = keys_of(got, &names);
    if got.len() != count {
      failures.push(format!("live {}: duplicate delivery", describe(case)));
    }
    if got != case.expect {
      failures.push(format!(
        "live {}: expected {:?}, got {:?}",
        describe(case),
        case.expect,
        got
      ));
    }
  }

  // Search: the same documents, now at or below P.
  let mut ws = fixture.gate.ws("192.0.2.2").await.unwrap();
  for (n, case) in vectors.cases.iter().enumerate() {
    // A socket may send 64 commands at once (then 10 per second): REQ and CLOSE per case.
    if n > 0 && n % 30 == 0 {
      ws = fixture.gate.ws("192.0.2.2").await.unwrap();
    }
    let q = case.q.replace("live:true", "").trim().to_owned();
    let http_sorts: &[&str] = if case.filter.is_some() {
      &[]
    } else {
      &["newest", "relevance"]
    };
    for &sort in http_sorts {
      let hits = fixture
        .search_all(json!({"q": q, "limit": 7, "sort": sort}))
        .await;
      let count = hits.len();
      let got = keys_of(hits.into_iter().map(|(event, _)| event.id), &names);
      if got.len() != count {
        failures.push(format!("http {sort} {}: duplicate hit", describe(case)));
      }
      if got != case.expect {
        failures.push(format!(
          "http {sort} {}: expected {:?}, got {:?}",
          describe(case),
          case.expect,
          got
        ));
      }
    }
    let sub = format!("s{n}");
    ws.send(Message::text(
      json!(["REQ", sub, req_filter(case, q.clone(), 100)]).to_string(),
    ))
    .await
    .unwrap();
    let replies = collect(&mut ws, LONG, |seen| ended(seen.get(&sub))).await;
    let messages = &replies[&sub];
    if messages.last().is_some_and(|m| m[0] == "CLOSED") {
      failures.push(format!("req {}: {:?}", describe(case), messages.last()));
      continue;
    }
    let got = keys_of(ids(messages), &names);
    if got != case.expect {
      failures.push(format!(
        "req {}: expected {:?}, got {:?}",
        describe(case),
        case.expect,
        got
      ));
    }
    ws.send(Message::text(json!(["CLOSE", sub]).to_string()))
      .await
      .unwrap();
  }
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// --- cursors ---------------------------------------------------------------------------------

fn corpus(word: &str, count: u64, first_origin: u64) -> Vec<(Event, u64)> {
  (0..count)
    .map(|i| {
      // Repeat the word a varying number of times so relevance scores differ.
      let text = format!("{} n{i}", vec![word; (i % 4 + 1) as usize].join(" "));
      (event(&text, 1, 1_700_000_000 + i, &[]), first_origin + i)
    })
    .collect()
}

/// Every page of both orders, through the cursor: each event once, in order; a relevance cursor
/// whose PIT is gone is 409 `cursor_expired`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_cursor_round_trips_in_both_orders() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let events = corpus("delta", 45, 2);
  fixture.publish(2, &events).await;
  let all: BTreeSet<EventId> = events.iter().map(|(event, _)| event.id).collect();

  let newest = fixture.search_all(json!({"q": "delta", "limit": 10})).await;
  assert_eq!(newest.len(), 45);
  assert_eq!(
    newest.iter().map(|(e, _)| e.id).collect::<BTreeSet<_>>(),
    all
  );
  assert!(
    newest
      .windows(2)
      .all(|pair| (pair[0].0.created_at, pair[0].0.id) > (pair[1].0.created_at, pair[1].0.id))
  );
  assert!(newest.iter().all(|(_, score)| score.is_null()));

  for input in [
    json!({"q": "delta", "limit": 10, "sort": "relevance"}),
    json!({"q": "delta sort:relevance", "limit": 10}),
  ] {
    let ranked = fixture.search_all(input).await;
    assert_eq!(ranked.len(), 45);
    assert_eq!(
      ranked.iter().map(|(e, _)| e.id).collect::<BTreeSet<_>>(),
      all
    );
    let scores: Vec<i64> = ranked
      .iter()
      .map(|(_, score)| score.as_i64().unwrap())
      .collect();
    assert!(
      scores.windows(2).all(|pair| pair[0] >= pair[1]),
      "{scores:?}"
    );
    assert!(
      scores.first() > scores.last(),
      "scores differ by repetition"
    );
    // The last page closed the PIT.
    assert_eq!(fixture.os().open_pits(), 0);
  }
  // One page and no cursor: the PIT is closed at once, not kept.
  let (status, single) = os_page(
    fixture.gate.addr,
    json!({"q": "delta", "limit": 100, "sort": "relevance"}),
  )
  .await;
  assert_eq!(status, 200);
  assert!(single["next_cursor"].is_null());
  assert_eq!(fixture.os().open_pits(), 0);

  // Sort mismatch between the body and the query.
  let (status, reply) = os_page(
    fixture.gate.addr,
    json!({"q": "delta sort:newest", "sort": "relevance"}),
  )
  .await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (400, Some("sort_conflict")),
    "{reply}"
  );

  // A relevance cursor whose PIT was closed.
  let (status, first) = os_page(
    fixture.gate.addr,
    json!({"q": "delta", "limit": 10, "sort": "relevance"}),
  )
  .await;
  assert_eq!(status, 200);
  assert_eq!(fixture.os().open_pits(), 1, "kept for the cursor");
  assert_eq!(
    os_raw(&url, hyper::Method::DELETE, "/_search/point_in_time/_all").await,
    200
  );
  let (status, reply) = os_page(
    fixture.gate.addr,
    json!({"q": "delta", "limit": 10, "sort": "relevance", "cursor": first["next_cursor"]}),
  )
  .await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (409, Some("cursor_expired")),
    "{reply}"
  );
}

// --- the mirror boundary --------------------------------------------------------------------

/// OpenSearch already holds newer documents than the mirror state says (P = 6): the initial
/// search stops at P, and once P moves live delivers the rest in origin order, each event once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_live_boundary_with_a_lagging_mirror_loses_and_repeats_nothing() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let events = corpus("gamma", 9, 2);
  fixture.index(&events).await;
  fixture.generation = 2;
  fixture.state(6).await;

  // A one-shot search is bounded too.
  let bounded = fixture.search_all(json!({"q": "gamma"})).await;
  assert_eq!(
    bounded.iter().map(|(e, _)| e.id).collect::<BTreeSet<_>>(),
    events[..5]
      .iter()
      .map(|(e, _)| e.id)
      .collect::<BTreeSet<_>>()
  );

  let mut ws = fixture.gate.ws("192.0.2.3").await.unwrap();
  ws.send(Message::text(
    json!(["REQ", "g", {"search": "gamma live:true", "limit": 100}]).to_string(),
  ))
  .await
  .unwrap();
  let replies = collect(&mut ws, LONG, |seen| ended(seen.get("g"))).await;
  let messages = &replies["g"];
  assert_eq!(messages.last().unwrap(), &json!(["EOSE", "g"]));
  assert_eq!(
    ids(messages).into_iter().collect::<BTreeSet<_>>(),
    events[..5]
      .iter()
      .map(|(e, _)| e.id)
      .collect::<BTreeSet<_>>(),
    "the initial search stops at P"
  );

  // The mirror state catches up: live continues from P in origin order.
  fixture.state(10).await;
  let later = collect(&mut ws, LONG, |seen| {
    seen.get("g").is_some_and(|m| ids(m).len() >= 4)
  })
  .await;
  assert_eq!(
    ids(&later["g"]),
    events[5..].iter().map(|(e, _)| e.id).collect::<Vec<_>>(),
  );

  // A new event arrives: delivered once.
  let next = event("gamma next", 1, unix_now(), &[]);
  fixture.publish(3, &[(next.clone(), 11)]).await;
  fixture.delivered(3).await;
  let rest = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(rest.get("g").map_or(&[][..], Vec::as_slice)), [next.id]);
}

/// The store is ahead of the mirror (source at 4) and the mirror state was written long ago, or
/// trails by more than the seq limit: newest-order REQs do not stay open. They are
/// still answered, once, and end with a CLOSED that says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_mirror_behind_closes_live_requests() {
  let url = os_url();
  let mut fixture = OsFixture::new(
    &url,
    &url,
    Lag {
      seconds: 600,
      seq: 1,
    },
  )
  .await;
  let events = corpus("theta", 3, 2);
  fixture.index(&events).await;
  fixture.generation = 2;
  fixture.source(4).await;
  let mut ws = fixture.gate.ws("192.0.2.4").await.unwrap();
  let behind = json!([
    "CLOSED",
    "t",
    "live updates unavailable: search index behind"
  ]);
  let req = json!(["REQ", "t", {"search": "theta", "limit": 10}]);
  let closed = |seen: &HashMap<String, Vec<Value>>| {
    seen
      .get("t")
      .is_some_and(|m| m.iter().any(|m| m[0] == "CLOSED"))
  };
  for step in 0..3 {
    match step {
      // The store is at 4; the mirror's state says 2 and was last written 601 s ago.
      0 => fixture.state_at(2, unix_now() - 601).await,
      // An older mirror that never wrote updated_at counts as old.
      1 => fixture.state_at(2, 0).await,
      // Written just now, but 4 - 2 > 1.
      _ => fixture.state(2).await,
    }
    ws.send(Message::text(req.to_string())).await.unwrap();
    let reply = collect(&mut ws, LONG, closed).await;
    let t = &reply["t"];
    assert_eq!(t[t.len() - 2..], [json!(["EOSE", "t"]), behind.clone()]);
    assert_eq!(ids(t).len(), 1, "answered once up to P");
    if step == 0 {
      assert_eq!(
        metric(&fixture.gate.scrape().await, "argus_serve_mirror_behind"),
        Some(1.)
      );
      let hits = fixture.search_all(json!({"q": "theta"})).await;
      assert_eq!(hits.len(), 1);
    }
  }
  assert_eq!(
    metric(
      &fixture.gate.scrape().await,
      "argus_serve_open_subscriptions"
    ),
    Some(0.)
  );
  // 4 - 3 = 1 is within the seq limit.
  fixture.state(3).await;
  ws.send(Message::text(
    json!(["REQ", "t2", {"search": "theta live:true", "limit": 10}]).to_string(),
  ))
  .await
  .unwrap();
  let reply = collect(&mut ws, LONG, |seen| ended(seen.get("t2"))).await;
  assert_eq!(ids(&reply["t2"]).len(), 2);
  assert_eq!(reply["t2"].last().unwrap(), &json!(["EOSE", "t2"]));
  assert_eq!(
    metric(&fixture.gate.scrape().await, "argus_serve_mirror_behind"),
    Some(0.)
  );
}

/// A step larger than one percolate request is split (70 documents: 32 + 32 + 6) and the slots
/// come back in step order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_percolate_splits_a_large_step() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let os = Arc::clone(&fixture.gate.app.os);
  let leaf = |text: &str| argus_os::TextLeaf {
    text: text.into(),
    quote: false,
    kind: argus_os::LeafKind::Phrase,
    span: argus_query::Span {
      start: 0,
      end: text.len(),
    },
  };
  let (cat, dog) = (leaf("猫"), leaf("犬"));
  let _guard = os.acquire(&[cat.clone(), dog.clone()]).await.unwrap();
  let documents: Vec<Value> = (0..70)
    .map(|i| {
      let content = match i {
        5 | 40 | 69 => "猫がいる".to_owned(),
        31 => "犬と散歩".to_owned(),
        _ => format!("other {i}"),
      };
      json!({ "content": content })
    })
    .collect();
  assert_eq!(crate::os::chunks(&[10; 70]).len(), 3);
  let ids: Vec<_> = (0..70u8).map(|i| EventId::from_bytes([i; 32])).collect();
  let documents: Vec<_> = ids.iter().copied().zip(documents).collect();
  let truth = os.leaves.percolate(&documents).await.unwrap();
  let slots = |leaf: &argus_os::TextLeaf| {
    let mut slots: Vec<_> = truth[&leaf.id()]
      .iter()
      .map(|id| ids.iter().position(|other| other == id).unwrap())
      .collect();
    slots.sort_unstable();
    slots
  };
  assert_eq!(truth.len(), 2, "{truth:?}");
  assert_eq!(slots(&cat), [5, 40, 69]);
  assert_eq!(slots(&dog), [31]);
  // Every row is cached, also those that match nothing; the same step again is answered from it.
  assert_eq!(os.leaves.cached_rows(), 70);
  assert_eq!(os.leaves.percolate(&documents).await.unwrap(), truth);
}

/// A percolate given up (its step dropped) keeps running in OpenSearch; the next percolate is sent
/// only once it has ended, so it does not queue behind it (on a slow cluster every later request
/// would time out too).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_percolate_waits_for_an_abandoned_one() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let os = Arc::clone(&fixture.gate.app.os);
  let document =
    |i: u8, content: String| (EventId::from_bytes([i; 32]), json!({ "content": content }));
  os.leaves
    .percolate(&[document(1, "kappa".into())])
    .await
    .unwrap();
  let big: String = "!?#$%&*+=~^|<>@".chars().cycle().take(60 * 1024).collect();
  let heavy: Vec<_> = (0..32)
    .map(|i| document(i + 2, format!("{i} {big}")))
    .collect();
  assert!(
    timeout(Duration::from_millis(200), os.leaves.percolate(&heavy))
      .await
      .is_err()
  );
  assert!(fixture.admin.percolates_running().await.unwrap() >= 1);
  os.leaves
    .percolate(&[document(99, "kappa two".into())])
    .await
    .unwrap();
  assert_eq!(fixture.admin.percolates_running().await.unwrap(), 0);
}

/// Another client keeps tagged percolates running, so the count of abandoned ones never drops: the
/// wait for them ends at the step's bound, and the step counts as a percolate timeout instead of
/// stalling live. Once the other client stops, live delivers everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_abandoned_percolates_that_never_end_time_steps_out() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let mut live = fixture.gate.ws("192.0.2.17").await.unwrap();
  live
    .send(Message::text(
      json!(["REQ", "k", {"search": "kappa live:true", "limit": 10}]).to_string(),
    ))
    .await
    .unwrap();
  let reply = collect(&mut live, LONG, |seen| ended(seen.get("k"))).await;
  assert_eq!(reply["k"], [json!(["EOSE", "k"])]);
  let os = Arc::clone(&fixture.gate.app.os);
  let sentinel = os.leaves.sentinel().unwrap();
  let big: String = "!?#$%&*+=~^|<>@".chars().cycle().take(60 * 1024).collect();
  let heavy: Vec<Value> = (0..32)
    .map(|i| json!({ "content": format!("{i} {big}") }))
    .collect();
  // The other client: three loops of tagged percolates, so one always runs.
  let stop = std::sync::Arc::new(AtomicBool::new(false));
  let others: Vec<_> = (0..3)
    .map(|_| {
      let (client, heavy, sentinel, stop) = (
        fixture.admin.clone(),
        heavy.clone(),
        sentinel.clone(),
        stop.clone(),
      );
      tokio::spawn(async move {
        while !stop.load(Ordering::Relaxed) {
          let _ = client.percolate(&heavy, 10, &sentinel).await;
        }
      })
    })
    .collect();
  // Serve abandons one of its own.
  let documents: Vec<_> = (0..32u8)
    .map(|i| (EventId::from_bytes([i; 32]), heavy[usize::from(i)].clone()))
    .collect();
  assert!(
    timeout(Duration::from_millis(200), os.leaves.percolate(&documents))
      .await
      .is_err()
  );
  let timeouts = |scrape: &str| metric(scrape, "argus_serve_os_errors_total{kind=\"timeout\"}");
  let before = timeouts(&fixture.gate.scrape().await).unwrap_or(0.);
  let first = event("kappa while busy", 1, unix_now(), &[]);
  let mut events = vec![(first.clone(), 2)];
  fixture.publish(2, &events).await;
  // Steps time out one after another (each after the bound) rather than waiting for ever.
  let started = Instant::now();
  loop {
    let now = timeouts(&fixture.gate.scrape().await).unwrap_or(0.);
    if now >= before + 2. {
      break;
    }
    assert!(started.elapsed() < Duration::from_secs(40), "live stalled");
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  stop.store(true, Ordering::Relaxed);
  for other in others {
    other.await.unwrap();
  }
  let second = event("kappa after", 1, unix_now(), &[]);
  events.push((second.clone(), 3));
  fixture.publish(3, &events).await;
  let got = collect(&mut live, LONG, |seen| {
    seen.get("k").is_some_and(|m| ids(m).len() >= 2)
  })
  .await;
  assert_eq!(ids(&got["k"]), [first.id, second.id]);
}

/// `argus-live` is lost while a live subscription runs: the next steps fail and park, then the
/// index is re-created with the leaves and every event arrives once, in order.
async fn live_index_loss(lose: impl AsyncFnOnce(&Client)) {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let first = event("kappa one", 1, unix_now(), &[]);
  let mut events = vec![(first.clone(), 2)];
  fixture.publish(2, &events).await;
  let mut live = fixture.gate.ws("192.0.2.10").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut live,
      json!(["REQ", "k", {"search": "kappa live:true", "limit": 10}])
    )
    .await,
    json!(["EVENT", "k", first])
  );
  assert_eq!(gate_recv(&mut live).await, json!(["EOSE", "k"]));
  lose(&fixture.admin).await;
  let mut expected = Vec::new();
  let mut delivered = Vec::new();
  for batch in 3..=6u64 {
    let next = event(&format!("kappa {batch}"), 1, unix_now(), &[]);
    expected.push(next.id);
    events.push((next, batch));
    fixture.publish(batch, &events).await;
    let got = collect(&mut live, Duration::from_millis(500), |_| false).await;
    delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  }
  let got = collect(&mut live, Duration::from_secs(2), |_| false).await;
  delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  assert_eq!(delivered, expected, "no loss, no repeat, in order");
  let scrape = fixture.gate.scrape().await;
  assert_eq!(metric(&scrape, "argus_serve_live_reader_parked"), Some(0.));
  // New subscriptions work: an already registered word and a new one.
  let mut again = fixture.gate.ws("192.0.2.11").await.unwrap();
  for (sub, word) in [("a", "kappa"), ("b", "lambda")] {
    again
      .send(Message::text(
        json!(["REQ", sub, {"search": format!("{word} live:true"), "limit": 0}]).to_string(),
      ))
      .await
      .unwrap();
    let reply = collect(&mut again, LONG, |seen| ended(seen.get(sub))).await;
    assert_eq!(reply[sub], [json!(["EOSE", sub])]);
  }
  let last = event("kappa lambda", 1, unix_now(), &[]);
  events.push((last.clone(), 7));
  fixture.publish(7, &events).await;
  let got = collect(&mut again, LONG, |seen| {
    seen.get("a").is_some() && seen.get("b").is_some()
  })
  .await;
  assert_eq!(ids(&got["a"]), [last.id]);
  assert_eq!(ids(&got["b"]), [last.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_live_index_reset_by_someone_else_recovers_without_loss() {
  live_index_loss(async |admin: &Client| {
    admin.reset_live().await.unwrap();
  })
  .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_live_index_deleted_recovers_without_loss() {
  live_index_loss(async |admin: &Client| {
    admin
      .delete_index(argus_os::mapping::LIVE_INDEX)
      .await
      .unwrap();
  })
  .await;
}

/// A step of 32 posts of 60 KiB symbols, then matching posts, with serve's production timeout
/// (2 s): requests are split by bytes, and a timeout shrinks the step, so live gets past them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_large_documents_do_not_stop_live() {
  let url = os_url();
  let client = Client::new(argus_os::Config {
    url: url.clone(),
    ..argus_os::Config::default()
  })
  .unwrap();
  let mut fixture = OsFixture::with_client(&url, client, LAG).await;
  let mut live = fixture.gate.ws("192.0.2.12").await.unwrap();
  live
    .send(Message::text(
      json!(["REQ", "k", {"search": "kappa live:true", "limit": 10}]).to_string(),
    ))
    .await
    .unwrap();
  let reply = collect(&mut live, LONG, |seen| ended(seen.get("k"))).await;
  assert_eq!(reply["k"], [json!(["EOSE", "k"])]);
  let big: String = "!?#$%&*+=~^|<>@".chars().cycle().take(60 * 1024).collect();
  let mut events: Vec<_> = (0..32u64)
    .map(|i| (event(&format!("{i} {big}"), 1, unix_now(), &[]), i + 2))
    .collect();
  let after = event("kappa after the large posts", 1, unix_now(), &[]);
  events.push((after.clone(), 34));
  let mut expected = vec![after.id];
  let mut delivered = Vec::new();
  for batch in 2..=4u64 {
    if batch > 2 {
      let next = event(&format!("kappa {batch}"), 1, unix_now(), &[]);
      expected.push(next.id);
      events.push((next, 32 + batch));
    }
    fixture.publish(batch, &events).await;
    let got = collect(&mut live, Duration::from_secs(5), |seen| {
      seen
        .get("k")
        .is_some_and(|m| ids(m).len() + delivered.len() >= expected.len())
    })
    .await;
    delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  }
  let got = collect(&mut live, Duration::from_secs(10), |seen| {
    seen
      .get("k")
      .is_some_and(|m| ids(m).len() + delivered.len() >= expected.len())
  })
  .await;
  delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  assert_eq!(delivered, expected);
  assert_eq!(
    metric(
      &fixture.gate.scrape().await,
      "argus_serve_live_reader_parked"
    ),
    Some(0.)
  );
}

/// Raw ㋀㋁㋂ (U+32C0–32C2, NFKC "1月2月3月") cannot be analysed in a request with other documents
/// (`content.gram` gave backwards offsets), so such a request is percolated again one document at
/// a time: alone it is analysed and matches `1月`, and the documents around it keep their rows.
/// Live sends NFKC text ([`argus_os::percolate_document`]), which is never rejected: the post
/// arrives through live with its neighbours, and no reader parks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_unanalysable_document_does_not_stop_live() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let mut live = fixture.gate.ws("192.0.2.16").await.unwrap();
  for (sub, search) in [("k", "kappa live:true"), ("m", "1月 live:true")] {
    live
      .send(Message::text(
        json!(["REQ", sub, {"search": search, "limit": 10}]).to_string(),
      ))
      .await
      .unwrap();
    let reply = collect(&mut live, LONG, |seen| ended(seen.get(sub))).await;
    assert_eq!(reply[sub], [json!(["EOSE", sub])]);
  }
  const REJECTED: &str = "argus_serve_os_rejected_documents_total";
  let texts = ["kappa before", "㋀㋁㋂", "kappa after"];
  let os = Arc::clone(&fixture.gate.app.os);
  let sentinel = os.leaves.sentinel().unwrap();

  // The split, on raw documents: in one request they are rejected on the current mapping.
  let raw: Vec<Value> = texts
    .iter()
    .map(|text| json!({ "content": text }))
    .collect();
  let whole = fixture.admin.percolate(&raw, 10, &sentinel).await;
  assert!(
    whole
      .as_ref()
      .is_err_and(argus_os::Error::is_document_rejected),
    "{whole:?}"
  );
  let ids_of_raw: Vec<_> = (1..=3u8).map(|i| EventId::from_bytes([i; 32])).collect();
  let documents: Vec<_> = ids_of_raw.iter().copied().zip(raw).collect();
  let truth = os.leaves.percolate(&documents).await.unwrap();
  let (kappa, month) = (argus_os::leaf_id("kappa"), argus_os::leaf_id("1月"));
  assert_eq!(truth.len(), 2, "{truth:?}");
  assert_eq!(truth[&kappa], HashSet::from([ids_of_raw[0], ids_of_raw[2]]));
  assert_eq!(truth[&month], HashSet::from([ids_of_raw[1]]));
  // Each row came back alone: none was taken as matching nothing.
  assert_eq!(metric(&fixture.gate.scrape().await, REJECTED), Some(0.));

  // Live: the NFKC documents go in one request, and the post arrives with its neighbours.
  let events: Vec<_> = (2..)
    .zip(texts)
    .map(|(seq, text)| (event(text, 1, unix_now(), &[]), seq))
    .collect();
  let normalized: Vec<Value> = events
    .iter()
    .map(|(event, _)| argus_os::percolate_document(event))
    .collect();
  fixture
    .admin
    .percolate(&normalized, 10, &sentinel)
    .await
    .unwrap();
  fixture.publish(2, &events).await;
  let got = collect(&mut live, LONG, |seen| {
    seen.get("k").is_some_and(|m| ids(m).len() >= 2)
      && seen.get("m").is_some_and(|m| !ids(m).is_empty())
  })
  .await;
  assert_eq!(ids(&got["k"]), [events[0].0.id, events[2].0.id]);
  assert_eq!(ids(&got["m"]), [events[1].0.id]);
  assert_eq!(
    metric(
      &fixture.gate.scrape().await,
      "argus_serve_live_reader_parked"
    ),
    Some(0.)
  );
  assert_eq!(metric(&fixture.gate.scrape().await, REJECTED), Some(0.));
}

/// The large step of [`os_large_documents_do_not_stop_live`] while the mirror moves P every
/// second: the step ends at the P it started from, the later positions follow it, and the
/// matching posts arrive while the mirror goes on, not only after it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_large_step_passes_while_the_mirror_moves_every_second() {
  let url = os_url();
  let client = Client::new(argus_os::Config {
    url: url.clone(),
    ..argus_os::Config::default()
  })
  .unwrap();
  let mut fixture = OsFixture::with_client(&url, client, LAG).await;
  let mut live = fixture.gate.ws("192.0.2.14").await.unwrap();
  live
    .send(Message::text(
      json!(["REQ", "k", {"search": "kappa live:true", "limit": 10}]).to_string(),
    ))
    .await
    .unwrap();
  let reply = collect(&mut live, LONG, |seen| ended(seen.get("k"))).await;
  assert_eq!(reply["k"], [json!(["EOSE", "k"])]);
  let big: String = "!?#$%&*+=~^|<>@".chars().cycle().take(60 * 1024).collect();
  let events: Vec<_> = (0..32u64)
    .map(|i| (event(&format!("{i} {big}"), 1, unix_now(), &[]), i + 2))
    .collect();
  let generations = 12u64;
  let posts: Vec<_> = (2..2 + generations)
    .map(|batch| {
      (
        event(&format!("kappa {batch}"), 1, unix_now(), &[]),
        32 + batch,
      )
    })
    .collect();
  let expected: Vec<_> = posts.iter().map(|(event, _)| event.id).collect();
  // The large posts first, out of the timing; then one position per second, as the mirror does.
  fixture.index(&events).await;
  let mut delivered = Vec::new();
  for (n, post) in posts.iter().enumerate() {
    let tick = Instant::now();
    fixture
      .publish(n as u64 + 2, std::slice::from_ref(post))
      .await;
    let got = collect(
      &mut live,
      Duration::from_secs(1).saturating_sub(tick.elapsed()),
      |_| false,
    )
    .await;
    delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  }
  let during = delivered.len();
  let got = collect(&mut live, LONG, |seen| {
    seen
      .get("k")
      .is_some_and(|m| ids(m).len() + delivered.len() >= expected.len())
  })
  .await;
  delivered.extend(ids(got.get("k").map_or(&[][..], Vec::as_slice)));
  assert_eq!(delivered, expected, "each once, in order");
  // Live kept up while publication went on: most posts arrived before it stopped. A debug build
  // prepares the 2 MiB step for seconds, longer than a generation, so only a release build shows
  // it (run the container tests with --release).
  if !cfg!(debug_assertions) {
    assert!(
      during * 2 >= expected.len(),
      "{during} of {} delivered during publication",
      expected.len()
    );
  }
  println!(
    "delivered during publication: {during} of {}",
    expected.len()
  );
}

/// REQ and an immediate CLOSE, 20 times with distinct words: once things settle, no reference
/// is left and argus-live holds no leaf.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_closed_registrations_leave_no_leaves() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let os = Arc::clone(&fixture.gate.app.os);
  // Reset argus-live first so the sentinel is known.
  let warm = argus_os::TextLeaf {
    text: "warm".into(),
    quote: false,
    kind: argus_os::LeafKind::Phrase,
    span: argus_query::Span { start: 0, end: 4 },
  };
  drop(os.acquire(&[warm]).await.unwrap());
  let mut ws = fixture.gate.ws("192.0.2.13").await.unwrap();
  let mut words = vec!["warm".to_owned()];
  for i in 0..20u64 {
    let word = format!("orphan{i}");
    ws.send(Message::text(
      json!(["REQ", "o", {"search": format!("{word} live:true"), "limit": 0}]).to_string(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(i % 10 * 3)).await;
    ws.send(Message::text(json!(["CLOSE", "o"]).to_string()))
      .await
      .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    words.push(word);
  }
  let documents = [json!({ "content": words.join(" ") })];
  let left = timeout(LONG, async {
    loop {
      let sentinel = os.leaves.sentinel().unwrap();
      let found = fixture
        .admin
        .percolate(&documents, 0, &sentinel)
        .await
        .unwrap();
      if os.leaves.referenced() == 0 && found.matches.is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(200)).await;
    }
  })
  .await;
  assert!(left.is_ok(), "leaves left in argus-live");
}

/// Serve caps its open PITs: a new relevance search closes the oldest kept one (that cursor gets
/// 409), and is 503 only when every open PIT is in use by a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_open_pits_are_capped() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let events = corpus("kappa", 12, 2);
  fixture.publish(2, &events).await;
  let os = Arc::clone(&fixture.gate.app.os);
  os.set_pit_cap(2);
  let input = json!({"q": "kappa", "limit": 5, "sort": "relevance"});
  let mut cursors = Vec::new();
  for _ in 0..3 {
    let (status, page) = os_page(fixture.gate.addr, input.clone()).await;
    assert_eq!(status, 200, "{page}");
    cursors.push(page["next_cursor"].clone());
    assert!(os.open_pits() <= 2);
  }
  let next = |cursor: &Value| {
    let mut input = input.clone();
    input["cursor"] = cursor.clone();
    os_page(fixture.gate.addr, input)
  };
  let (status, reply) = next(&cursors[0]).await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (409, Some("cursor_expired")),
    "the oldest PIT was closed: {reply}"
  );
  for cursor in &cursors[1..] {
    assert_eq!(next(cursor).await.0, 200);
  }
  // Two PITs in use by requests: neither can be closed, so a third search is unavailable.
  let end = Instant::now() + Duration::from_secs(10);
  let held = (
    os.open_pit(end).await.unwrap(),
    os.open_pit(end).await.unwrap(),
  );
  assert_eq!(os.open_pits(), 2);
  let (status, reply) = os_page(fixture.gate.addr, input.clone()).await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (503, Some("search_unavailable")),
    "{reply}"
  );
  drop(held);
  assert_eq!(os.open_pits(), 0);
  assert_eq!(os_page(fixture.gate.addr, input).await.0, 200);
}

/// Sixteen registrations queued behind one flush are stored by one bulk; the leaves then match,
/// and registering them again sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_queued_registrations_are_stored_by_one_bulk() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let os = Arc::clone(&fixture.gate.app.os);
  let leaf = |i: usize| {
    let text = format!("group{i}");
    argus_os::TextLeaf {
      span: argus_query::Span {
        start: 0,
        end: text.len(),
      },
      text,
      quote: false,
      kind: argus_os::LeafKind::Phrase,
    }
  };
  let flush = os.leaves.hold_flush().await;
  let waiters: Vec<_> = (0..16)
    .map(|i| {
      let os = Arc::clone(&os);
      tokio::spawn(async move { os.acquire(&[leaf(i)]).await })
    })
    .collect();
  while os.leaves.referenced() < 16 {
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  let before = os.leaves.bulks();
  drop(flush);
  let mut guards = Vec::new();
  for waiter in waiters {
    guards.push(waiter.await.unwrap().unwrap());
  }
  assert_eq!(os.leaves.bulks() - before, 1);
  let words: Vec<_> = (0..16).map(|i| format!("group{i}")).collect();
  let sentinel = os.leaves.sentinel().unwrap();
  let found = fixture
    .admin
    .percolate(&[json!({ "content": words.join(" ") })], 0, &sentinel)
    .await
    .unwrap();
  assert_eq!(found.matches.len(), 16);
  let again = os.acquire(&[leaf(3), leaf(7)]).await.unwrap();
  assert_eq!(os.leaves.bulks() - before, 1);
  drop((again, guards));
}

// --- OpenSearch down -------------------------------------------------------------------------

/// A TCP proxy in front of OpenSearch that can be cut.
struct Proxy {
  url: String,
  up: Arc<AtomicBool>,
  connections: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
  accept: tokio::task::AbortHandle,
}

impl Proxy {
  async fn start(target: &str) -> Self {
    let target = url::Url::parse(target).unwrap();
    let target = format!(
      "{}:{}",
      target.host_str().unwrap(),
      target.port_or_known_default().unwrap()
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let up = Arc::new(AtomicBool::new(true));
    let connections = Arc::new(Mutex::new(Vec::new()));
    let accept = {
      let up = Arc::clone(&up);
      let connections = Arc::clone(&connections);
      tokio::spawn(async move {
        loop {
          let (mut inbound, _) = listener.accept().await.unwrap();
          if !up.load(Ordering::SeqCst) {
            continue;
          }
          let target = target.clone();
          let task = tokio::spawn(async move {
            if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
              let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            }
          });
          connections.lock().unwrap().push(task.abort_handle());
        }
      })
      .abort_handle()
    };
    Self {
      url,
      up,
      connections,
      accept,
    }
  }

  fn set(&self, up: bool) {
    self.up.store(up, Ordering::SeqCst);
    if !up {
      for task in self.connections.lock().unwrap().drain(..) {
        task.abort();
      }
    }
  }
}

impl Drop for Proxy {
  fn drop(&mut self) {
    self.accept.abort();
    self.set(false);
  }
}

/// Workers of a pool, all busy until released.
type Occupied = Vec<(
  std::sync::mpsc::Sender<()>,
  tokio::task::JoinHandle<crate::Result<()>>,
)>;

/// Occupy all 4 workers of the pool `workers` picks, for up to 15 s.
async fn occupy(
  server: &Arc<Server>,
  workers: fn(&crate::resources::Limits) -> &crate::resources::Workers,
) -> Occupied {
  let mut occupied = Vec::new();
  for _ in 0..4 {
    let (gate, started, release) = BlockingGate::pair();
    let server = Arc::clone(server);
    let task = tokio::spawn(async move {
      workers(&server.limits)
        .run(Instant::now() + Duration::from_secs(20), move |_| {
          gate.stop_for(Duration::from_secs(15));
          Ok(())
        })
        .await
    });
    started.await.unwrap();
    occupied.push((release, task));
  }
  occupied
}

async fn release(occupied: Occupied) {
  for (release, task) in occupied {
    release.send(()).unwrap();
    task.await.unwrap().unwrap();
  }
}

/// The page is fetched, but no query worker frees up to recheck it before the request deadline:
/// 503 `search_unavailable`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_search_waiting_past_its_deadline_for_a_worker_is_unavailable() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let occupied = occupy(&fixture.gate.app, |limits| &limits.queries).await;
  let (status, reply) = os_page(fixture.gate.addr, json!({"q": "kappa"})).await;
  release(occupied).await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (503, Some("search_unavailable")),
    "{reply}"
  );
}

/// The NIP-50 initial search on OpenSearch, when no background worker frees up to recheck its page
/// before the request deadline: CLOSED `error: search unavailable`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_initial_search_waiting_past_its_deadline_for_a_worker_is_unavailable() {
  let url = os_url();
  let fixture = OsFixture::new(&url, &url, LAG).await;
  let mut once = fixture.gate.ws("192.0.2.18").await.unwrap();
  let (reached, stopped) = tokio::sync::oneshot::channel();
  let (go, release_gate) = tokio::sync::oneshot::channel();
  *fixture.gate.app.before_os_recheck.lock().unwrap() = Some(Gate {
    reached,
    release: release_gate,
  });
  once
    .send(Message::text(
      json!(["REQ", "x", {"search": "kappa"}]).to_string(),
    ))
    .await
    .unwrap();
  // Parsed and the page fetched; the background workers fill up before the recheck.
  stopped.await.unwrap();
  let occupied = occupy(&fixture.gate.app, |limits| &limits.background_queries).await;
  go.send(()).unwrap();
  let reply = collect(&mut once, LONG, |seen| ended(seen.get("x"))).await;
  release(occupied).await;
  assert_eq!(
    reply["x"],
    [json!(["CLOSED", "x", "error: search unavailable"])]
  );
}

/// OpenSearch down: HTTP 503 `search_unavailable`, REQ CLOSED; live, which cannot read the
/// mirror state either, delivers nothing meanwhile and resumes without loss once OpenSearch is
/// back. (A step that fails after the state was read parks the reader: the fake tests that.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_down_is_unavailable_and_parks_live() {
  let url = os_url();
  let proxy = Proxy::start(&url).await;
  let mut fixture = OsFixture::new(&url, &proxy.url, LAG).await;
  let first = event("kappa one", 1, unix_now(), &[]);
  fixture.publish(2, &[(first.clone(), 2)]).await;
  let mut live = fixture.gate.ws("192.0.2.5").await.unwrap();
  assert_eq!(
    gate_wire(
      &mut live,
      json!(["REQ", "k", {"search": "kappa live:true", "limit": 10}])
    )
    .await,
    json!(["EVENT", "k", first])
  );
  assert_eq!(gate_recv(&mut live).await, json!(["EOSE", "k"]));

  proxy.set(false);
  let (status, reply) = os_page(fixture.gate.addr, json!({"q": "kappa"})).await;
  assert_eq!(
    (status, reply["code"].as_str()),
    (503, Some("search_unavailable")),
    "{reply}"
  );
  let mut once = fixture.gate.ws("192.0.2.6").await.unwrap();
  assert_eq!(
    gate_wire(&mut once, json!(["REQ", "x", {"search": "kappa"}])).await,
    json!(["CLOSED", "x", "error: search unavailable"])
  );

  // The mirror moves while OpenSearch is down for serve: nothing is delivered or lost.
  let second = event("kappa two", 1, unix_now(), &[]);
  fixture
    .mirror(3, &[(first.clone(), 2), (second.clone(), 3)])
    .await;
  fixture.gate.app.views.poll_now().await;
  let scrape = fixture.gate.scrape().await;
  assert!(
    metric(&scrape, "argus_serve_os_errors_total{kind=\"unreachable\"}").unwrap_or(0.)
      + metric(&scrape, "argus_serve_os_errors_total{kind=\"timeout\"}").unwrap_or(0.)
      > 0.,
    "{scrape}"
  );
  assert!(
    timeout(Duration::from_millis(300), live.next())
      .await
      .is_err()
  );

  // Back: live continues from where it was.
  proxy.set(true);
  let third = event("kappa three", 1, unix_now(), &[]);
  fixture
    .publish(4, &[(first, 2), (second.clone(), 3), (third.clone(), 4)])
    .await;
  assert_eq!(gate_recv(&mut live).await, json!(["EVENT", "k", second]));
  assert_eq!(gate_recv(&mut live).await, json!(["EVENT", "k", third]));
  assert_eq!(
    metric(
      &fixture.gate.scrape().await,
      "argus_serve_live_reader_parked"
    ),
    Some(0.)
  );
  let (status, _) = os_page(fixture.gate.addr, json!({"q": "kappa"})).await;
  assert_eq!(status, 200);
}

// --- raw requests ----------------------------------------------------------------------------

/// One request to OpenSearch outside the client; the status.
async fn os_raw(url: &str, method: hyper::Method, path: &str) -> u16 {
  use http_body_util::{BodyExt, Empty};
  use hyper::{Request, body::Bytes, client::conn::http1};
  use hyper_util::rt::TokioIo;

  let parsed = url::Url::parse(url).unwrap();
  let authority = format!(
    "{}:{}",
    parsed.host_str().unwrap(),
    parsed.port_or_known_default().unwrap()
  );
  let tcp = tokio::net::TcpStream::connect(&authority).await.unwrap();
  let (mut request, driver) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
  let driver = tokio::spawn(driver);
  let reply = request
    .send_request(
      Request::builder()
        .method(method)
        .uri(path)
        .header("Host", authority)
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())
        .unwrap(),
    )
    .await
    .unwrap();
  let status = reply.status().as_u16();
  reply.into_body().collect().await.unwrap();
  driver.await.unwrap().unwrap();
  status
}

// --- measurement -----------------------------------------------------------------------------

fn env_count(name: &str, default: usize) -> usize {
  std::env::var(name)
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(default)
}

/// A word of the measurement vocabulary: CJK pairs and latin words.
fn vocabulary(n: usize) -> String {
  if n.is_multiple_of(2) {
    let base = 0x4e00 + (n * 7) % 0x5000;
    [base, base + 1]
      .into_iter()
      .map(|c| char::from_u32(c as u32).unwrap())
      .collect()
  } else {
    format!("word{n}")
  }
}

/// Live step latency with many percolated subscriptions (the 500 ms line of C10, docs/history/plan.md).
/// `ARGUS_OS_URL=... cargo test -p argus-serve os_live_step_latency -- --ignored --nocapture`;
/// `ARGUS_OS_MEASURE_SUBS` (1024), `_STEPS` (10), `_EVENTS` (200 per step) change the load.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement: needs ARGUS_OS_URL"]
async fn os_live_step_latency() {
  let url = os_url();
  let subs = env_count("ARGUS_OS_MEASURE_SUBS", 1024);
  let steps = env_count("ARGUS_OS_MEASURE_STEPS", 10);
  let per_step = env_count("ARGUS_OS_MEASURE_EVENTS", 200);
  let words = 2 * subs;
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let per_socket = config().max_subscriptions;
  let mut sockets = Vec::new();
  let started = Instant::now();
  for (socket, chunk) in (0..subs).collect::<Vec<_>>().chunks(per_socket).enumerate() {
    let mut ws = fixture
      .gate
      .ws(&format!("198.51.{}.{}", socket / 250, socket % 250 + 1))
      .await
      .unwrap();
    for &i in chunk {
      let a = vocabulary(i);
      let b = vocabulary((i * 31 + 7) % words);
      let q = match i % 4 {
        0 => a,
        1 => format!("{a} {b}"),
        2 => format!("\"{a}\" OR {b}"),
        _ => format!("{a} -{b}"),
      };
      ws.send(Message::text(
        json!(["REQ", format!("m{i}"), {"search": live_query(&q), "limit": 0}]).to_string(),
      ))
      .await
      .unwrap();
    }
    let names: Vec<String> = chunk.iter().map(|i| format!("m{i}")).collect();
    let replies = collect(&mut ws, LONG, |seen| {
      names.iter().all(|sub| ended(seen.get(sub)))
    })
    .await;
    for name in &names {
      assert_eq!(replies[name], [json!(["EOSE", name])], "{name}");
    }
    sockets.push(ws);
  }
  let registration = started.elapsed();
  // Drain deliveries in the background so slow sockets do not stall the steps.
  let readers: Vec<_> = sockets
    .into_iter()
    .map(|mut ws| tokio::spawn(async move { while let Some(Ok(_)) = ws.next().await {} }))
    .collect();

  let mut origin = 2;
  let mut samples = Vec::new();
  for step in 0..steps {
    let events: Vec<(Event, u64)> = (0..per_step)
      .map(|j| {
        let seed = step * per_step + j;
        let text = (0..6)
          .map(|k| vocabulary((seed * 131 + k * 977) % words))
          .collect::<Vec<_>>()
          .join(" ");
        origin += 1;
        (event(&text, 1, unix_now(), &[]), origin)
      })
      .collect();
    let before = fixture.gate.scrape().await;
    let batch = step as u64 + 2;
    fixture.publish(batch, &events).await;
    fixture.delivered(batch).await;
    let after = fixture.gate.scrape().await;
    let delta =
      |name: &str| metric(&after, name).unwrap_or(0.) - metric(&before, name).unwrap_or(0.);
    samples.push((
      delta("argus_serve_live_match_seconds_sum"),
      delta("argus_serve_live_match_seconds_count"),
      delta("argus_serve_live_stage_seconds_total{stage=\"percolate\"}"),
      ["prepare", "roundtrip", "enqueue"].map(|stage| {
        delta(&format!(
          "argus_serve_live_stage_seconds_total{{stage=\"{stage}\"}}"
        )) * 1000.
      }),
    ));
  }
  for reader in readers {
    reader.abort();
  }
  let mut latencies: Vec<f64> = samples.iter().map(|s| s.0 * 1000.).collect();
  latencies.sort_by(f64::total_cmp);
  let percolate: Vec<f64> = samples.iter().map(|s| s.2 * 1000.).collect();
  eprintln!(
    "subscriptions={subs} steps={steps} events/step={per_step} registration={:.1}s \
     leaves={} step_ms p50={:.1} max={:.1} percolate_ms={:?} complete_steps={} \
     prepare/roundtrip/enqueue_ms={:?}",
    registration.as_secs_f64(),
    fixture.os().leaves.referenced(),
    latencies[latencies.len() / 2],
    latencies[latencies.len() - 1],
    percolate
      .iter()
      .map(|ms| (ms * 10.).round() / 10.)
      .collect::<Vec<_>>(),
    samples.iter().map(|s| s.1).sum::<f64>(),
    samples
      .iter()
      .map(|s| s.3.map(|ms| ms.round()))
      .collect::<Vec<_>>(),
  );
  assert!(
    latencies[latencies.len() - 1] < 500.,
    "a live step above 500 ms"
  );
}

/// A live REQ whose modifier sits in an OR branch (`a OR b live:true`, the form a client types)
/// is accepted, with limit 0 and with a limit, and delivers posts of either branch
/// (it was CLOSED `invalid: query value or limit`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_live_or_with_the_modifier_in_a_branch() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  let cases = [
    ("a", "ラーメン OR うどん live:true", 0),
    ("b", "ラーメン OR うどん live:true", 20),
    ("c", "cat OR dog sort:newest live:true", 0),
  ];
  for (sub, q, limit) in cases {
    ws.send(Message::text(
      json!(["REQ", sub, {"search": q, "limit": limit}]).to_string(),
    ))
    .await
    .unwrap();
  }
  let replies = collect(&mut ws, LONG, |seen| {
    cases.iter().all(|(sub, _, _)| ended(seen.get(*sub)))
  })
  .await;
  for (sub, q, _) in cases {
    assert_eq!(replies[sub], vec![json!(["EOSE", sub])], "{q}");
  }
  let events = vec![
    (event("今日はラーメン", 1, 1_700_000_001, &[]), 2),
    (event("うどんを食べた", 1, 1_700_000_002, &[]), 3),
    (event("そばにした", 1, 1_700_000_003, &[]), 4),
    (event("a dog walks", 1, 1_700_000_004, &[]), 5),
  ];
  fixture.publish(2, &events).await;
  fixture.delivered(2).await;
  let live = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  let got = |sub: &str| -> BTreeSet<EventId> { ids(&live[sub]).into_iter().collect() };
  let want =
    |which: &[usize]| -> BTreeSet<EventId> { which.iter().map(|&i| events[i].0.id).collect() };
  assert_eq!(got("a"), want(&[0, 1]));
  assert_eq!(got("b"), want(&[0, 1]));
  assert_eq!(got("c"), want(&[3]));
}

/// v3 phase 4: `offset:` skips that many results of the order (from/size on the first page, then
/// search_after), and NIP-45 COUNT is OpenSearch's `_count` of the translated filters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_offset_pages_and_count() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let events: Vec<_> = (0..6u64)
    .map(|n| {
      let text = format!("ページ送り page {}", "x".repeat(n as usize + 1));
      (event(&text, 1, 1_700_000_100 + n, &[]), 2 + n)
    })
    .collect();
  fixture.publish(2, &events).await;
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  let mut page = async |sub: &str, q: &str, limit: u64| -> Vec<EventId> {
    ws.send(Message::text(
      json!(["REQ", sub, {"search": q, "limit": limit}]).to_string(),
    ))
    .await
    .unwrap();
    // a one-shot REQ ends with EOSE and then CLOSED: wait for both, the ids are reused
    let replies = collect(&mut ws, LONG, |seen| {
      seen
        .get(sub)
        .is_some_and(|m| m.iter().any(|m| m[0] == "CLOSED"))
    })
    .await;
    ids(&replies[sub])
  };
  for order in ["sort:newest", "sort:relevance"] {
    let all = page("all", &format!("page {order}"), 6).await;
    assert_eq!(all.len(), 6, "{order}");
    assert_eq!(
      page("p2", &format!("page {order} offset:2"), 2).await,
      all[2..4],
      "{order}"
    );
    assert_eq!(
      page("p5", &format!("page {order} offset:5"), 20).await,
      all[5..],
      "{order}"
    );
  }
  for (sub, filters, want) in [
    ("all", json!([{"search": "page"}]), 6),
    ("kind", json!([{"search": "page", "kinds": [0]}]), 0),
    (
      "union",
      json!([{"search": "page", "since": 1_700_000_104}, {"search": "ページ送り"}]),
      6,
    ),
    (
      "since",
      json!([{"search": "page", "since": 1_700_000_104}]),
      2,
    ),
  ] {
    let mut frame = vec![json!("COUNT"), json!(sub)];
    frame.extend(filters.as_array().unwrap().iter().cloned());
    ws.send(Message::text(json!(frame).to_string()))
      .await
      .unwrap();
    let reply = collect(&mut ws, LONG, |seen| seen.contains_key(sub)).await;
    assert_eq!(
      reply[sub],
      vec![json!(["COUNT", sub, {"count": want, "approximate": true}])],
      "{sub}"
    );
  }
  // HTTP takes a NIP-01 filter (v3 §5): the wire conditions are pushed down and rechecked, and
  // the cursor is bound to them
  for sort in ["sort:newest", "sort:relevance"] {
    let filter = json!({"search": format!("page {sort}"), "since": 1_700_000_102, "limit": 2});
    let (status, first) = os_page(fixture.gate.addr, json!({"filter": filter})).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["hits"].as_array().unwrap().len(), 2, "{sort}");
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let (status, second) = os_page(
      fixture.gate.addr,
      json!({"filter": filter, "cursor": cursor}),
    )
    .await;
    assert_eq!(status, 200, "{second}");
    let mut seen: Vec<u64> = [&first, &second]
      .iter()
      .flat_map(|page| page["hits"].as_array().unwrap().clone())
      .map(|hit| hit["event"]["created_at"].as_u64().unwrap())
      .collect();
    seen.sort_unstable();
    assert_eq!(
      seen,
      [1_700_000_102, 1_700_000_103, 1_700_000_104, 1_700_000_105],
      "{sort}"
    );
    let (status, other) = os_page(
      fixture.gate.addr,
      json!({"filter": {"search": format!("page {sort}"), "limit": 2}, "cursor": cursor}),
    )
    .await;
    assert_eq!(
      (status, &other["code"]),
      (400, &json!("invalid_cursor")),
      "{other}"
    );
  }
  let (_, none) = os_page(
    fixture.gate.addr,
    json!({"filter": {"search": "page", "kinds": [0]}}),
  )
  .await;
  assert_eq!(none["hits"], json!([]), "{none}");
}

/// `following:` on OpenSearch: the HTTP search, the REQ initial results and live delivery take the
/// authors of the newest list, a fifth list in one REQ is refused with `CLOSED`, and the live feed
/// never carries a follow list (a page of `size` documents is `size` posts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_following_and_the_feed_without_lists() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let followed = signed("", 1, now, &[], [9; 32]).pubkey.to_hex();
  let list = signed("", 3, now - 100, &[&["p", &followed]], [8; 32]);
  let owner = list.pubkey.to_hex();
  let posts = vec![
    (list.clone(), 2),
    (signed("omega one", 1, now - 30, &[], [9; 32]), 3),
    (signed("omega other", 1, now - 20, &[], [10; 32]), 4),
    (signed("omega two", 1, now - 10, &[], [9; 32]), 5),
  ];
  fixture.publish(2, &posts).await;
  let (status, page) = os_page(
    fixture.gate.addr,
    json!({"q": format!("omega following:{owner}")}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  let hits: Vec<Value> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect();
  assert_eq!(hits, [json!(posts[3].0.id), json!(posts[1].0.id)]);

  // The feed skips the list: two documents after position 1 are the two posts after it.
  let feed = fixture.admin.feed(1, 5, 2).await.unwrap();
  assert_eq!(
    feed.iter().map(|doc| doc.origin_seq).collect::<Vec<_>>(),
    [3, 4]
  );

  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  let stranger = |n: u8| signed("", 1, now, &[], [30 + n; 32]).pubkey.to_hex();
  ws.send(Message::text(
    json!(["REQ", "follow", {"search": format!("omega following:{owner} live:true")}]).to_string(),
  ))
  .await
  .unwrap();
  // Five lists over three filters: one more than a request resolves.
  ws.send(Message::text(
    json!([
      "REQ",
      "many",
      {"search": format!("omega following:{} following:{}", stranger(1), stranger(2))},
      {"search": format!("omega following:{} following:{}", stranger(3), stranger(4))},
      {"search": format!("omega following:{}", stranger(5))},
    ])
    .to_string(),
  ))
  .await
  .unwrap();
  let replies = collect(&mut ws, LONG, |seen| {
    ended(seen.get("follow")) && ended(seen.get("many"))
  })
  .await;
  assert_eq!(
    ids(&replies["follow"]),
    [posts[3].0.id, posts[1].0.id],
    "{:?}",
    replies["follow"]
  );
  assert_eq!(replies["many"][0][0], "CLOSED", "{:?}", replies["many"]);
  assert!(
    replies["many"][0][2]
      .as_str()
      .unwrap()
      .contains("too many follow lists"),
    "{:?}",
    replies["many"]
  );
  let live = vec![
    (signed("omega three", 1, now - 5, &[], [9; 32]), 6),
    (signed("omega stranger", 1, now - 4, &[], [10; 32]), 7),
    (signed("", 3, now - 3, &[&["p", &followed]], [11; 32]), 8),
  ];
  fixture.publish(3, &live).await;
  fixture.delivered(3).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(&more["follow"]), [live[0].0.id]);
}

// --- bots (is:bot) ------------------------------------------------------------------------------

/// `is:bot` on OpenSearch: the authors whose newest profile says `"bot": true` (NIP-24), from
/// serve's list. HTTP and the REQ initial results take the list; a live subscription reads the
/// list of the moment, so an author who drops the flag is no longer a bot for later posts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_bots_in_search_and_live() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let (bot, person) = ([12; 32], [13; 32]);
  let posts = vec![
    (
      signed(r#"{"name":"b","bot":true}"#, 0, now - 100, &[], bot),
      2,
    ),
    (
      signed(r#"{"name":"p","bot":false}"#, 0, now - 100, &[], person),
      3,
    ),
    (signed("omega bot one", 1, now - 30, &[], bot), 4),
    (signed("omega person one", 1, now - 20, &[], person), 5),
  ];
  fixture.publish(2, &posts).await;
  assert_eq!(
    metric(&fixture.gate.scrape().await, "argus_serve_bot_authors"),
    Some(1.0)
  );
  let addr = fixture.gate.addr;
  let page = |q: &str| os_page(addr, json!({"q": q}));
  let only_ids = |page: &Value| -> Vec<Value> {
    page["hits"]
      .as_array()
      .unwrap()
      .iter()
      .map(|hit| hit["event"]["id"].clone())
      .collect()
  };
  let (status, bots) = page("omega is:bot").await;
  assert_eq!(status, 200, "{bots}");
  assert_eq!(only_ids(&bots), [json!(posts[2].0.id)]);
  let (_, people) = page("omega -is:bot").await;
  assert_eq!(only_ids(&people), [json!(posts[3].0.id)]);

  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  for (name, q) in [
    ("only", "omega is:bot live:true"),
    ("not", "omega -is:bot live:true"),
  ] {
    ws.send(Message::text(
      json!(["REQ", name, {"search": q}]).to_string(),
    ))
    .await
    .unwrap();
  }
  let replies = collect(&mut ws, LONG, |seen| {
    ended(seen.get("only")) && ended(seen.get("not"))
  })
  .await;
  assert_eq!(ids(&replies["only"]), [posts[2].0.id]);
  assert_eq!(ids(&replies["not"]), [posts[3].0.id]);
  // live, the bot still flagged
  let first = vec![(signed("omega bot two", 1, now - 10, &[], bot), 6)];
  fixture.publish(3, &first).await;
  fixture.delivered(3).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(&more["only"]), [first[0].0.id]);
  assert!(
    more.get("not").is_none_or(|seen| ids(seen).is_empty()),
    "{more:?}"
  );
  // the author drops the flag (a newer profile): later posts are no bot's
  fixture
    .publish(4, &[(signed(r#"{"name":"b"}"#, 0, now - 5, &[], bot), 7)])
    .await;
  assert_eq!(
    metric(&fixture.gate.scrape().await, "argus_serve_bot_authors"),
    Some(0.0)
  );
  let later = vec![(signed("omega bot three", 1, now - 2, &[], bot), 8)];
  fixture.publish(5, &later).await;
  fixture.delivered(5).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(&more["not"]), [later[0].0.id]);
  assert!(
    more.get("only").is_none_or(|seen| ids(seen).is_empty()),
    "{more:?}"
  );
  let (_, bots) = page("omega is:bot").await;
  assert_eq!(only_ids(&bots), Vec::<Value>::new());
}

/// `per_author:` keeps the first posts of each author on every path: an HTTP page, the REQ initial
/// results and, for an hour of one subscription, live delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_per_author_on_every_path() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let (loud, quiet) = ([12; 32], [13; 32]);
  let mut posts: Vec<_> = (0..30u64)
    .map(|n| {
      let text = format!("omega loud {n}");
      (signed(&text, 1, now - 100 + n, &[], loud), 2 + n)
    })
    .collect();
  posts.push((signed("omega quiet", 1, now - 200, &[], quiet), 40));
  fixture.publish(2, &posts).await;
  let want = [posts[29].0.id, posts[28].0.id, posts[30].0.id];
  let (status, page) = os_page(
    fixture.gate.addr,
    json!({"q": "omega per_author:2", "limit": 3}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  let got: Vec<Value> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect();
  assert_eq!(got, want.map(|id| json!(id)));

  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  ws.send(Message::text(
    json!(["REQ", "s", {"search": "omega per_author:2 live:true", "limit": 3}]).to_string(),
  ))
  .await
  .unwrap();
  let replies = collect(&mut ws, LONG, |seen| ended(seen.get("s"))).await;
  assert_eq!(ids(&replies["s"]), want);
  // live: two of each author, over all steps (what the first page showed is not counted)
  let texts = ["one", "two", "three"];
  let step: Vec<_> = texts
    .into_iter()
    .flat_map(|n| [(n, loud), (n, quiet)])
    .zip(41..)
    .map(|((n, author), seq)| {
      let text = format!("omega live {n}");
      (signed(&text, 1, now - 60 + seq, &[], author), seq)
    })
    .collect();
  fixture.publish(3, &step[..2]).await;
  fixture.delivered(3).await;
  fixture.publish(4, &step[2..]).await;
  fixture.delivered(4).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  let got: HashSet<EventId> = ids(&more["s"]).into_iter().collect();
  assert_eq!(got.len(), 4, "{more:?}");
  for author in [0, 1] {
    let of_author = step.iter().skip(author).step_by(2);
    assert_eq!(
      of_author
        .filter(|(event, _)| got.contains(&event.id))
        .count(),
      2
    );
  }
}

/// Posts that come of age for a live `until:-1h`: the range read of OpenSearch in pages, its order,
/// words answered by the percolator, and a deletion before the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_relative_until_slides() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let clock = |at: u64| fixture.gate.app.views.clock.store(at, Ordering::Relaxed);
  clock(now);
  let post = |text: &str, n: u64| event(&format!("{text} {n}"), 1, now - 3_600 + n, &[]);
  // 150 in one second (more than a page), then one a second, other words between them
  let mut posts: Vec<_> = (0..150)
    .map(|n| post(&format!("東京タワー{n}"), 3))
    .collect();
  posts.extend((4..10).map(|n| post("東京タワー", n)));
  posts.extend((1..10).map(|n| post("京都", n)));
  let deleted = posts[155].id;
  let origins: Vec<_> = posts.iter().cloned().zip(2..).collect();
  fixture.publish(2, &origins).await;
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  for (id, search) in [("a", "タワー until:-1h"), ("b", "タワー -since:-1h")] {
    ws.send(Message::text(
      json!(["REQ", id, {"search": search, "limit": 10}]).to_string(),
    ))
    .await
    .unwrap();
  }
  let replies = collect(&mut ws, LONG, |seen| {
    ended(seen.get("a")) && ended(seen.get("b"))
  })
  .await;
  assert!(ids(&replies["a"]).is_empty() && ids(&replies["b"]).is_empty());
  fixture
    .admin
    .bulk(
      INDEX,
      &[BulkOp::Delete {
        id: deleted,
        version: 1_000,
      }],
    )
    .await
    .unwrap();
  fixture.admin.refresh(INDEX).await.unwrap();
  fixture
    .gate
    .app
    .views
    .clock
    .store(now + 9, Ordering::Relaxed);
  let mut expected: Vec<_> = posts[..155]
    .iter()
    .map(|post| (post.created_at, post.id))
    .collect();
  expected.sort_unstable();
  let expected: Vec<_> = expected.into_iter().map(|(_, id)| id).collect();
  let more = collect(&mut ws, LONG, |seen| {
    let count = |id| seen.get(id).map_or(0, Vec::len);
    count("a") >= 155 && count("b") >= 154
  })
  .await;
  assert_eq!(ids(&more["a"]), expected);
  assert_eq!(ids(&more["b"]), expected[..154]);
}

/// While the searched index has mapping 6, the operators of grammar 7 answer `unsupported_operator`
/// on every path instead of an empty result, and everything else goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_an_older_index_refuses_the_new_operators() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  // an index of the release before: no fields of mapping 7, documents without them
  let mut body = argus_os::mapping::events_index_body();
  body["mappings"]["_meta"][argus_os::mapping::MAPPING_VERSION_KEY] = json!(6);
  fixture.admin.delete_index(INDEX).await.unwrap();
  fixture.admin.create_index(INDEX, body).await.unwrap();
  fixture.admin.swap_alias(INDEX).await.unwrap();
  fixture.uuid = fixture.admin.index_uuid(INDEX).await.unwrap().unwrap();
  let post = (event("omega", 1, unix_now() - 9, &[&["t", "x"]]), 2);
  fixture.publish(2, std::slice::from_ref(&post)).await;
  assert_eq!(fixture.gate.app.views.mapping_version(), 6);
  let addr = fixture.gate.addr;
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  for (q, span) in [
    ("omega len:>=1", (6, 13)),
    ("omega -(kappa OR title:x)", (17, 24)),
    ("is:quote", (0, 8)),
    ("has:cw omega", (0, 6)),
    ("geo:xn7", (0, 7)),
  ] {
    let (status, body) = os_page(addr, json!({"q": q})).await;
    assert_eq!(
      (status, &body["code"], &body["span"]),
      (
        422,
        &json!("unsupported_operator"),
        &json!({"start": span.0, "end": span.1})
      ),
      "{q}: {body}"
    );
    let (status, body) = http_post(
      addr,
      "/api/aggregate",
      json!({"q": q}),
      &[
        ("X-Forwarded-For", "192.0.2.9"),
        ("Content-Type", "application/json"),
      ],
    )
    .await;
    assert_eq!(
      (status, &body["code"]),
      (422, &json!("unsupported_operator")),
      "{q}: {body}"
    );
    for frame in [
      json!(["REQ", "r", {"search": q}]),
      json!(["REQ", "r", {"search": format!("({q}) live:true")}]),
      json!(["COUNT", "r", {"search": q}]),
    ] {
      ws.send(Message::text(frame.to_string())).await.unwrap();
      let replies = collect(&mut ws, LONG, |seen| ended(seen.get("r"))).await;
      let reason = replies["r"][0][2].as_str().unwrap();
      assert!(reason.starts_with("unsupported: "), "{frame}: {reason}");
    }
  }
  for q in ["omega", "t:x", "omega per_author:1", "has:url OR omega"] {
    let (status, body) = os_page(addr, json!({"q": q})).await;
    assert_eq!(status, 200, "{q}: {body}");
    assert_eq!(body["hits"][0]["event"]["id"], json!(post.0.id), "{q}");
  }
}

/// `/api/topics` leaves out the posts of bot authors: a templated bot that posts a word often
/// does not make it a topic (the background, the whole index, keeps them).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_topics_leave_out_bots() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let (bot, person) = ([12; 32], [13; 32]);
  let mut events = vec![(
    signed(r#"{"name":"b","bot":true}"#, 0, now - 900, &[], bot),
    2,
  )];
  events.extend((0..40).map(|i| {
    (
      signed(&format!("速報のお知らせ {i}"), 1, now - 600 + i, &[], bot),
      3 + i,
    )
  }));
  events.extend((0..40).map(|i| {
    (
      signed(
        &format!("ザップが届いた {i}"),
        1,
        now - 500 + i,
        &[],
        person,
      ),
      100 + i,
    )
  }));
  // older posts, the background only
  events.extend((0..400).map(|i| {
    (
      signed("今日は良い天気です", 1, now - 3 * 86_400 + i, &[], person),
      200 + i,
    )
  }));
  fixture.publish(2, &events).await;
  let (status, answer) = crate::test_fixture::http_post(
    fixture.gate.addr,
    "/api/topics",
    json!({"range": "24h", "size": 20}),
    &[
      ("X-Forwarded-For", "192.0.2.50"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 200, "{answer}");
  // only the person's 40 posts are sampled
  assert_eq!(answer["sampled"], 40, "{answer}");
  let words = answer["topics"].to_string();
  assert!(words.contains("ザップ"), "{answer}");
  assert!(!words.contains("速報"), "{answer}");
}

/// The bot list has no limit at the 10,000 hits OpenSearch answers at most for one search: it is
/// read page by page, the last bot as well as the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_bot_list_reads_more_than_10000_profiles() {
  const BOTS: u64 = 10_500;
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  // made-up keys: the index does not check signatures
  let key = |n: u64| {
    let mut key = [3; 32];
    key[..8].copy_from_slice(&n.to_be_bytes());
    key
  };
  let model = event(r#"{"name":"b","bot":true}"#, 0, unix_now() - 60, &[]);
  let documents: Vec<_> = (0..BOTS)
    .map(|n| {
      let mut event = model.clone();
      event.id = EventId::from_bytes(key(n));
      event.pubkey = Pubkey::from_bytes(key(n));
      let origin = n + 2;
      let indexed = argus_rules::IndexedEvent {
        event,
        sources: Default::default(),
        judge_version: 0,
        annotations: Default::default(),
      };
      BulkOp::Index {
        id: indexed.event.id,
        version: origin,
        document: argus_os::document(&indexed, origin, origin).unwrap(),
      }
    })
    .collect();
  for bulk in documents.chunks(1_500) {
    let items = fixture.admin.bulk(INDEX, bulk).await.unwrap();
    assert!(
      items
        .iter()
        .all(|item| matches!(item.outcome, BulkOutcome::Done))
    );
  }
  fixture.admin.refresh(INDEX).await.unwrap();
  fixture.generation = 2;
  fixture.state(BOTS + 1).await;
  // load the list from nothing, not by following the new profiles
  fixture.gate.app.bots.unload();
  fixture.gate.app.bots.step(&fixture.gate.app).await.unwrap();
  let bots = fixture.gate.app.bots.current().unwrap();
  assert_eq!(bots.len() as u64, BOTS);
  assert!(bots.contains(&Pubkey::from_bytes(key(BOTS - 1))));
}

/// `/api/stats` on OpenSearch: every rule on names, the bars and the attachments, and the
/// deletion of a post.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_stats_follow_the_rules() {
  let url = os_url();
  let mut fixture = OsFixture::with_config(&url, |config| {
    config.stats = true;
    config.stats_hidden = Sensitive::new("#Hushed, Hushed App".into());
  })
  .await;
  let now = unix_now();
  let author = |n: u8| [n + 1; 32];
  let mut events = Vec::new();
  let mut post = |by: u8, client: &str, tag: &str, text: &str| {
    let n = events.len() as u64;
    let text = format!("今日は良い天気です {n} {text}");
    let tags: &[&[&str]] = &[&["client", client], &["t", tag]];
    let event = signed(&text, 1, now - 100 - n, tags, author(by));
    events.push((event.clone(), n + 2));
    event
  };
  for n in 0..11 {
    post(n, "Eleven", "eleven", "");
  }
  for n in 0..20 {
    post(n % 10, "ten", "ten", "");
  }
  // authors 20 to 29 say bot, 30 does not
  for n in 20..31 {
    post(n, "botnet", "botnet", "");
  }
  for n in 0..15 {
    post(n, "Hushed App", "Hushed", "");
  }
  post(0, "ten", "ten", "https://media.example/a.jpg");
  post(0, "ten", "ten", "https://media.example/a.mp4");
  let mut origin = events.len() as u64 + 2;
  let mut add = |event: Event| {
    events.push((event, origin));
    origin += 1;
  };
  for n in 20..30 {
    add(signed(
      r#"{"name":"b","bot":true}"#,
      0,
      now - 900,
      &[],
      author(n),
    ));
  }
  // not counted: the profiles above, an expired post, a post before the year
  let expired = (now - 10).to_string();
  add(signed(
    "期限切れ",
    1,
    now - 50,
    &[&["expiration", &expired]],
    author(1),
  ));
  add(signed("去年の天気", 1, now - 380 * 86_400, &[], author(1)));
  let article: &[&[&str]] = &[&["d", "a"], &["client", "eleven"]];
  let months_ago = now - 200 * 86_400;
  add(signed(
    "長い記事です",
    30023,
    months_ago,
    article,
    author(1),
  ));
  let first = events[0].0.id;
  fixture.publish(2, &events).await;

  let count = |range: &'static str| {
    let app = Arc::clone(&fixture.gate.app);
    let addr = fixture.gate.addr;
    async move {
      app.stats.as_ref().unwrap().count_all(&app).await;
      let (status, _, body) = raw_http(addr, "GET", "/api/stats", &[]).await;
      assert_eq!(status, 200);
      let text = String::from_utf8(body).unwrap();
      assert!(!text.to_lowercase().contains("hushed"), "{text}");
      let answer: Value = serde_json::from_str(&text).unwrap();
      assert_eq!(answer["periods"].as_array().unwrap().len(), 4, "{answer}");
      let mut periods = answer["periods"].as_array().unwrap().iter();
      periods
        .find(|period| period["range"] == range)
        .unwrap()
        .clone()
    }
  };
  let day = count("24h").await;
  assert_eq!(day["total"], 59, "{day}");
  assert_eq!(
    day["clients"],
    json!({"top": [["eleven", 11]], "other": 48, "none": 0})
  );
  assert_eq!(
    day["languages"],
    json!({"top": [["ja", 59]], "other": 0, "none": 0})
  );
  assert_eq!(day["media"], json!({"image": 1, "video": 1, "none": 57}));
  assert_eq!((&day["bots"], day.get("hashtags")), (&json!(10), None));
  assert_eq!(day["kinds"], json!([[1, 59]]));
  for (range, bars) in [("24h", 25), ("7d", 169), ("30d", 31), ("1y", 53)] {
    let period = count(range).await;
    let times = period["times"].as_array().unwrap();
    assert_eq!(times.len(), bars, "{range}");
    let posts: u64 = times.iter().map(|bar| bar[1].as_u64().unwrap()).sum();
    assert_eq!(posts, period["total"].as_u64().unwrap(), "{range}");
    assert_eq!(posts, if range == "1y" { 60 } else { 59 });
    if range != "24h" {
      assert_eq!(period["hashtags"], json!([["eleven", 11]]), "{range}");
    }
  }
  // the eleventh author's post is deleted: the name goes with the next count
  let deleted = [BulkOp::Delete {
    id: first,
    version: origin,
  }];
  fixture.admin.bulk(INDEX, &deleted).await.unwrap();
  fixture.admin.refresh(INDEX).await.unwrap();
  let week = count("7d").await;
  assert_eq!(
    (&week["total"], &week["hashtags"]),
    (&json!(58), &json!([]))
  );
}

// --- similar: by words (grammar 6) -------------------------------------------------------------

/// Without vectors `similar:` is `more_like_this` with the post's text (read from `_source`): the
/// posts sharing its words, best first, never the post itself; with other operators as filters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_similar_by_words() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let base = event("窓辺で猫が昼寝している日曜日", 1, 1_700_000_010, &[]);
  let close = event("窓辺の猫が昼寝している", 1, 1_700_000_011, &[]);
  let some = event("猫が窓辺にいる", 42, 1_700_000_012, &[]);
  let far = event("駅前のラーメン屋に行った", 1, 1_700_000_013, &[]);
  let filler: Vec<(Event, u64)> = (0..6)
    .map(|i| {
      (
        event(&format!("今日のラーメン {i}"), 1, 1_700_000_020 + i, &[]),
        6 + i,
      )
    })
    .collect();
  let mut events = vec![
    (base.clone(), 2),
    (close.clone(), 3),
    (some.clone(), 4),
    (far.clone(), 5),
  ];
  events.extend(filler);
  fixture.publish(2, &events).await;
  let q = format!("similar:{}", base.id.to_hex());
  let hits = fixture.search_all(json!({"q": q, "limit": 10})).await;
  let got: Vec<EventId> = hits.iter().map(|(event, _)| event.id).collect();
  assert_eq!(got.first(), Some(&close.id), "{got:?}");
  assert!(got.contains(&some.id), "{got:?}");
  assert!(!got.contains(&base.id) && !got.contains(&far.id), "{got:?}");
  assert!(hits.iter().all(|(_, score)| score.is_number()));
  let filtered = fixture
    .search_all(json!({"q": format!("{q} kind:42"), "limit": 10}))
    .await;
  assert_eq!(
    filtered
      .iter()
      .map(|(event, _)| event.id)
      .collect::<Vec<_>>(),
    [some.id]
  );
}

// --- recent topics (add-ons D) -----------------------------------------------------------------

/// `/api/topics` on the real mapping: `significant_text` reads `event.content` from `_source`
/// (`content` is not stored) over the posts of the range and finds the word they share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_topics_from_recent_posts() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let plain = [
    "今日は良い天気です",
    "ラーメンを食べた",
    "仕事が終わった",
    "電車が遅れている",
  ];
  let mut events: Vec<(Event, u64)> = (0..120)
    .map(|i| {
      let text = if i % 3 == 0 {
        format!("ザップが届いた{i}、{}", plain[i % 4])
      } else {
        plain[i % 4].to_owned()
      };
      (event(&text, 1, now - 600 + i as u64, &[]), 2 + i as u64)
    })
    .collect();
  // older posts are the background only
  events.extend((0..120).map(|i| {
    (
      event(plain[i % 4], 1, now - 3 * 86_400 + i as u64, &[]),
      200 + i as u64,
    )
  }));
  fixture.publish(2, &events).await;
  let (status, answer) = crate::test_fixture::http_post(
    fixture.gate.addr,
    "/api/topics",
    json!({"range": "24h", "size": 5}),
    &[
      ("X-Forwarded-For", "192.0.2.46"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 200, "{answer}");
  assert_eq!(answer["sampled"], 120, "{answer}");
  let words: Vec<&str> = answer["topics"]
    .as_array()
    .unwrap()
    .iter()
    .map(|topic| topic["text"].as_str().unwrap())
    .collect();
  assert!(words.contains(&"ザップ"), "{answer}");
}

/// Words of one post only do not crowd out the shared ones (every answer would be empty).
/// Each newest post has five words found nowhere else, the most significant words there are; a
/// shard sends only its `shard_size` best candidates, so without `shard_min_doc_count` they are all
/// such words and the final `min_doc_count` leaves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_topics_are_not_crowded_out_by_single_post_words() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  // a letters-only word per (post, slot): "qx" + base-26 digits
  let unique = |n: usize| -> String {
    let mut word = String::from("qx");
    let mut n = n + 26 * 26;
    while n > 0 {
      word.push(char::from(b'a' + (n % 26) as u8));
      n /= 26;
    }
    word
  };
  let mut events: Vec<(Event, u64)> = (0..200)
    .map(|i| {
      let words = (0..5)
        .map(|j| unique(i * 5 + j))
        .collect::<Vec<_>>()
        .join(" ");
      let shared = if i % 4 == 0 {
        "ザップが届いた"
      } else {
        "今日は良い天気です"
      };
      (
        event(&format!("{shared} {words}"), 1, now - 600 + i as u64, &[]),
        2 + i as u64,
      )
    })
    .collect();
  // An older background of 4000 posts, a fifth of them with the shared words: these stay
  // significant in the sample (a quarter there) but score below words seen once in the whole
  // index, as on a real index of millions of posts.
  events.extend((0..4_000).map(|i| {
    let text = if i % 5 == 0 {
      "ザップが届いた"
    } else {
      "今日は良い天気です"
    };
    (
      event(text, 1, now - 3 * 86_400 + i as u64, &[]),
      300 + i as u64,
    )
  }));
  fixture.publish(2, &events).await;
  let (status, answer) = crate::test_fixture::http_post(
    fixture.gate.addr,
    "/api/topics",
    json!({"range": "24h", "size": 5}),
    &[
      ("X-Forwarded-For", "192.0.2.48"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(status, 200, "{answer}");
  assert_eq!(answer["sampled"], 200, "{answer}");
  assert!(answer["topics"].to_string().contains("ザップ"), "{answer}");
  // control: the premise holds, the same body without the shard minimum finds nothing
  let mut body = argus_os::topics::topics_body(
    unix_now(),
    now - 86_400,
    u64::MAX >> 1,
    2_000,
    &argus_os::PubkeySet::default(),
  );
  let words = &mut body["aggs"]["sample"]["aggs"]["words"]["significant_text"];
  assert!(
    words
      .as_object_mut()
      .unwrap()
      .remove("shard_min_doc_count")
      .is_some()
  );
  let (topics, sampled) = fixture.admin.topics(INDEX, &body).await.unwrap();
  assert_eq!(sampled, 200);
  assert!(topics.is_empty(), "{topics:?}");
}

/// Each range shows its own posts: 1h samples the last hour, 7d samples the week, not the newest
/// posts again (on a busy index the newest 200 were the same for every range). The posts of the
/// hour and of days ago each share a word of their own, over a background older than the week;
/// the older posts are indexed first, in their own segment, as in a grown index.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_topics_ranges_show_their_own_posts() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let posts =
    |shared: &str, every: usize, n: usize, oldest: u64, first: u64| -> Vec<(Event, u64)> {
      (0..n)
        .map(|i| {
          let text = if i % every == 0 {
            shared
          } else {
            "今日は良い天気です"
          };
          let at = now - oldest + (i as u64 * oldest / n as u64 / 2);
          (event(text, 1, at, &[]), first + i as u64)
        })
        .collect()
    };
  // background: 20 to 10 days old, outside every range
  fixture
    .publish(2, &posts("今日は良い天気です", 1, 2_000, 20 * 86_400, 2))
    .await;
  fixture.admin.refresh(INDEX).await.unwrap();
  // the week: 600 posts six to three days old, a quarter with 雪だるま
  fixture
    .publish(3, &posts("雪だるまを作った", 4, 600, 6 * 86_400, 3_000))
    .await;
  fixture.admin.refresh(INDEX).await.unwrap();
  // the hour: 200 posts, a quarter with ザップ
  fixture
    .publish(4, &posts("ザップが届いた", 4, 200, 3_000, 4_000))
    .await;
  fixture.admin.refresh(INDEX).await.unwrap();
  let mut answers = Vec::new();
  for (range, ip) in [("1h", "192.0.2.47"), ("7d", "192.0.2.49")] {
    let (status, answer) = crate::test_fixture::http_post(
      fixture.gate.addr,
      "/api/topics",
      json!({"range": range, "size": 20}),
      &[
        ("X-Forwarded-For", ip),
        ("Content-Type", "application/json"),
      ],
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["sampled"], 200, "{answer}");
    answers.push(answer["topics"].to_string());
  }
  // the hour: its own word only
  assert!(answers[0].contains("ザップ"), "{}", answers[0]);
  assert!(!answers[0].contains("\"雪\""), "{}", answers[0]);
  // the week: a random sample of its 800 posts, mostly the older ones (about 37 with 雪だるま,
  // which Sudachi reads as 雪 and だるま; the word filter drops the short kana)
  assert!(answers[1].contains("\"雪\""), "{}", answers[1]);
}

// --- semantic search -------------------------------------------------------------------------

/// `mode:semantic` ranks the posts with this embedding version by similarity (one page, at most
/// K, the operators and the wire filter applied), `kind:0` searches profiles instead, and
/// `mode:hybrid` pages the keyword hits first and then the semantic hits that are not keyword
/// hits. Over a REQ both are one-shot; COUNT has no semantic mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_semantic_and_hybrid_search() {
  let url = os_url();
  let mut fixture = OsFixture::semantic(&url).await;
  const V: &str = "fake-ruri";
  let keyword = event("猫 keyword", 1, 1_700_000_010, &[]);
  // Similar to "猫", less so the more other words they have.
  let similar: Vec<(Event, String)> = (0..4)
    .map(|i| {
      let extra = (0..=i)
        .map(|j| format!("w{j}"))
        .collect::<Vec<_>>()
        .join(" ");
      (
        event(&format!("ねこ n{i}"), 1, 1_700_000_020 + i, &[]),
        format!("猫 {extra}"),
      )
    })
    .collect();
  let far = event("とり", 1, 1_700_000_030, &[]);
  let old = event("ねこ old", 1, 1_700_000_031, &[]);
  let plain = event("ねこ plain", 1, 1_700_000_032, &[]);
  let profile = event(r#"{"name":"p","about":"ねこ"}"#, 0, 1_700_000_040, &[]);
  let mut docs = vec![(keyword.clone(), 2, Some((V, "猫")))];
  for (n, (event, text)) in similar.iter().enumerate() {
    docs.push((event.clone(), 3 + n as u64, Some((V, text.as_str()))));
  }
  docs.extend([
    (far.clone(), 7, Some((V, "鳥"))),
    // Another model's vectors and a post without one are never semantic hits.
    (old.clone(), 8, Some(("old-ruri", "猫"))),
    (plain.clone(), 9, None),
    (profile.clone(), 10, Some((V, "猫"))),
  ]);
  fixture.index_embedded(&docs).await;
  fixture.generation = 2;
  fixture.write_state(10, unix_now()).await;
  fixture.seen(10).await;
  let similar: Vec<EventId> = similar.iter().map(|(event, _)| event.id).collect();
  let ids_of = |hits: &[(Event, Value)]| hits.iter().map(|(e, _)| e.id).collect::<Vec<_>>();

  // One page by similarity, scores falling; no cursor.
  let (status, page) = os_page(
    fixture.gate.addr,
    json!({"q": "猫 mode:semantic", "limit": 10}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  assert!(page["next_cursor"].is_null());
  let hits: Vec<(Event, Value)> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| {
      (
        serde_json::from_value(hit["event"].clone()).unwrap(),
        hit["score"].clone(),
      )
    })
    .collect();
  let mut want = vec![keyword.id];
  want.extend(&similar);
  want.push(far.id);
  assert_eq!(ids_of(&hits), want);
  let scores: Vec<f64> = hits.iter().map(|(_, s)| s.as_f64().unwrap()).collect();
  assert!(scores.windows(2).all(|p| p[0] >= p[1]), "{scores:?}");
  let (status, page) = os_page(
    fixture.gate.addr,
    json!({"q": "猫 mode:semantic", "limit": 3}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"].as_array().unwrap().len(), 3);
  assert!(page["next_cursor"].is_null());
  // grammar 6: `similar:` ranks by the post's own text (re-embedded), the post left out; a REQ
  // answers it once
  let similar_q = format!("similar:{}", keyword.id.to_hex());
  let (status, page) = os_page(fixture.gate.addr, json!({"q": similar_q, "limit": 10})).await;
  assert_eq!(status, 200, "{page}");
  let got: Vec<EventId> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["event"]["id"].as_str().unwrap().parse().unwrap())
    .collect();
  assert_eq!(got, want[1..]);

  // Newest first, the operators and the wire filter.
  let newest = fixture
    .search_all(json!({"q": "猫 mode:semantic sort:newest"}))
    .await;
  let mut reversed = want.clone();
  reversed.reverse();
  assert_eq!(ids_of(&newest), reversed);
  let since = fixture
    .search_all(json!({"filter": {"search": "猫 mode:semantic", "since": 1_700_000_022}}))
    .await;
  assert_eq!(ids_of(&since), [similar[2], similar[3], far.id]);
  let without = fixture
    .search_all(json!({"q": "猫 -とり mode:semantic"}))
    .await;
  assert!(!ids_of(&without).contains(&far.id));
  assert_eq!(ids_of(&without).len(), want.len() - 1);

  // Profiles alone.
  let profiles = fixture
    .search_all(json!({"q": "猫 kind:0 mode:semantic"}))
    .await;
  assert_eq!(ids_of(&profiles), [profile.id]);

  // Hybrid: the keyword hit, then the semantic hits without it, over cursor pages.
  let hybrid = fixture
    .search_all(json!({"q": "猫 mode:hybrid", "limit": 2}))
    .await;
  assert_eq!(ids_of(&hybrid), want);
  assert!(hybrid[0].1.is_null(), "a keyword hit in newest order");
  // The keyword hits fill their last page exactly (1 of limit 1): the semantic hits still follow,
  // in both orders, and no PIT is left open.
  for input in [
    json!({"q": "猫 mode:hybrid", "limit": 1}),
    json!({"q": "猫 mode:hybrid sort:relevance", "limit": 1}),
  ] {
    let paged = fixture.search_all(input.clone()).await;
    assert_eq!(ids_of(&paged), want, "{input}");
  }
  assert_eq!(fixture.os().open_pits(), 0);
  // A semantic search in relevance order opens no PIT.
  let (status, page) = os_page(
    fixture.gate.addr,
    json!({"q": "猫 mode:semantic sort:relevance", "limit": 3}),
  )
  .await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(fixture.os().open_pits(), 0);

  // REQ: one-shot, `offset:` past the keyword hits skips into the semantic ones.
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  let mut req = async |sub: &str, q: &str, limit: u64| -> (Vec<EventId>, Value) {
    ws.send(Message::text(
      json!(["REQ", sub, {"search": q, "limit": limit}]).to_string(),
    ))
    .await
    .unwrap();
    let replies = collect(&mut ws, LONG, |seen| {
      seen
        .get(sub)
        .is_some_and(|m| m.iter().any(|m| m[0] == "CLOSED"))
    })
    .await;
    let closed = replies[sub].iter().find(|m| m[0] == "CLOSED").unwrap()[2].clone();
    (ids(&replies[sub]), closed)
  };
  let (got, closed) = req("s", "猫 mode:semantic", 3).await;
  assert_eq!(got, want[..3]);
  assert_eq!(closed, json!("live updates only in keyword mode"));
  let (got, _) = req("h", "猫 mode:hybrid", 3).await;
  assert_eq!(got, want[..3]);
  let (got, _) = req("o", "猫 mode:hybrid offset:2", 2).await;
  assert_eq!(got, want[2..4]);
  let (got, _) = req("p", "猫 kind:0 mode:semantic", 5).await;
  assert_eq!(got, [profile.id]);
  ws.send(Message::text(
    json!(["COUNT", "c", {"search": "猫 mode:semantic"}]).to_string(),
  ))
  .await
  .unwrap();
  let reply = collect(&mut ws, LONG, |seen| seen.contains_key("c")).await;
  assert_eq!(
    reply["c"],
    vec![json!(["CLOSED", "c", "unsupported: search mode"])]
  );
  // Old and vectorless documents stay keyword hits.
  let (status, page) = os_page(fixture.gate.addr, json!({"q": "ねこ"})).await;
  assert_eq!(status, 200, "{page}");
  assert_eq!(page["hits"].as_array().unwrap().len(), 7);
  let _ = (old, plain);
}

/// Add-ons D highlighting on OpenSearch: `matched_queries` give each hit the query spans of the
/// text leaves it matched (proximity and prefix leaves too); a negated leaf is never listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_hits_list_the_leaves_they_matched() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let both = event("東京タワーとnostrの話", 1, 1_700_000_010, &[]);
  let one = event("nostrichです", 1, 1_700_000_011, &[]);
  let none = event("大阪の話", 1, 1_700_000_012, &[]);
  fixture
    .publish(2, &[(both.clone(), 2), (one.clone(), 3), (none.clone(), 4)])
    .await;
  // 東京 AROUND 2 タワー: 1..26, nost*: 30..35
  let q = "(東京 AROUND 2 タワー OR nost*) -大阪";
  let (status, page) = os_page(fixture.gate.addr, json!({"q": q, "limit": 10})).await;
  assert_eq!(status, 200, "{page}");
  let matched: std::collections::HashMap<String, Value> = page["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| {
      (
        hit["event"]["id"].as_str().unwrap().to_owned(),
        hit["matched"].clone(),
      )
    })
    .collect();
  assert_eq!(matched.len(), 2, "{page}");
  assert_eq!(
    matched[&both.id.to_hex()],
    json!([{"start": 1, "end": 26}, {"start": 30, "end": 35}])
  );
  assert_eq!(matched[&one.id.to_hex()], json!([{"start": 30, "end": 35}]));
}

/// A bare word finds its synonyms in a search, a COUNT, the counts over time and live, the answer
/// names them, and a quoted word finds itself alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_synonyms_on_every_path() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let written = event("今日は寿司", 1, now - 30, &[]);
  let other = event("Sushi tonight", 1, now - 20, &[]);
  let none = event("今日は天ぷら", 1, now - 10, &[]);
  fixture
    .publish(2, &[(written.clone(), 2), (other.clone(), 3), (none, 4)])
    .await;
  let addr = fixture.gate.addr;
  let named = json!([{"span": {"start": 0, "end": 6}, "words": ["鮨", "sushi"]}]);
  for sort in ["newest", "relevance"] {
    let (status, page) = os_page(addr, json!({"q": "寿司", "sort": sort})).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["synonyms"], named);
    let hits = page["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{page}");
    for hit in hits {
      assert_eq!(hit["matched"], json!([{"start": 0, "end": 6}]));
    }
  }
  let (_, page) = os_page(addr, json!({"q": "\"寿司\""})).await;
  assert_eq!(page["hits"].as_array().unwrap().len(), 1, "{page}");
  assert!(page.get("synonyms").is_none(), "{page}");
  // a negated word hides only itself
  let (_, page) = os_page(addr, json!({"q": "kind:1 -寿司"})).await;
  assert_eq!(page["hits"].as_array().unwrap().len(), 2, "{page}");

  let headers = [
    ("X-Forwarded-For", "192.0.2.1"),
    ("Content-Type", "application/json"),
  ];
  let (status, parsed) = http_post(addr, "/api/query/parse", json!({"q": "寿司"}), &headers).await;
  assert_eq!(status, 200, "{parsed}");
  assert_eq!(parsed["synonyms"], named);
  assert_eq!(parsed["canonical"], "寿司");
  assert_eq!(parsed["ast"]["type"], "predicate");
  let (status, counts) = http_post(addr, "/api/aggregate", json!({"q": "寿司"}), &headers).await;
  assert_eq!(status, 200, "{counts}");
  assert_eq!(counts["synonyms"], named);
  assert_eq!(counts["kinds"], json!([[1, 2]]));

  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  for frame in [
    json!(["COUNT", "c", {"search": "寿司"}]),
    json!(["REQ", "s", {"search": "寿司"}]),
    json!(["REQ", "q", {"search": "\"寿司\""}]),
  ] {
    ws.send(Message::text(frame.to_string())).await.unwrap();
  }
  let replies = collect(&mut ws, LONG, |seen| {
    seen.contains_key("c") && ended(seen.get("s")) && ended(seen.get("q"))
  })
  .await;
  assert_eq!(replies["c"][0][2]["count"], 2, "{replies:?}");
  assert_eq!(ids(&replies["s"]), [other.id, written.id]);
  assert_eq!(ids(&replies["q"]), [written.id]);
  let fresh = event("鮨屋にいる", 1, now, &[]);
  fixture.publish(3, &[(fresh.clone(), 5)]).await;
  fixture.delivered(3).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(&more["s"]), [fresh.id]);
  assert!(!more.contains_key("q"), "{more:?}");
}

/// Named feeds by their address as the index has it (long and odd `d` tags, two of them), their
/// words on every path and live, and the feed itself only when asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ARGUS_OS_URL"]
async fn os_named_feeds_on_every_path() {
  let url = os_url();
  let mut fixture = OsFixture::new(&url, &url, LAG).await;
  let now = unix_now();
  let long = "猫".repeat(100);
  let feed = |ds: &[&str], search: &str, at: u64| {
    let definition = json!(["search", search]).to_string();
    let mut tags: Vec<Vec<&str>> = ds.iter().map(|d| vec!["d", d]).collect();
    tags.push(vec!["feed", &definition]);
    tags.push(vec!["description", "寿司の投稿"]);
    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
    signed("", 31890, at, &tags, [31; 32])
  };
  let wanted = event("今日は寿司", 1, now - 30, &[]);
  let other = event("今日は天ぷら", 1, now - 20, &[]);
  let feeds = [
    feed(&["my \"feed\" (1)"], "寿司", now - 50),
    feed(&[&long], "寿司", now - 50),
    feed(&["x"], "寿司", now - 50),
    // its first `d` counts
    feed(&["y", "x"], "天ぷら", now - 40),
  ];
  let author = feeds[0].pubkey.to_hex();
  let mut events = vec![(wanted.clone(), 2), (other, 3)];
  events.extend((4..).zip(feeds.clone()).map(|(seq, feed)| (feed, seq)));
  fixture.publish(2, &events).await;
  let addr = fixture.gate.addr;
  let found = async |q: String| {
    let (status, page) = os_page(addr, json!({"q": q})).await;
    assert_eq!(status, 200, "{q}: {page}");
    page["hits"]
      .as_array()
      .unwrap()
      .iter()
      .map(|hit| hit["event"]["id"].as_str().unwrap().to_owned())
      .collect::<Vec<_>>()
  };
  for d in [
    "\"a:31890:KEY:my \\\"feed\\\" (1)\"",
    "a:31890:KEY:LONG",
    "a:31890:KEY:x",
  ] {
    let term = format!("feed:{}", d.replace("KEY", &author).replace("LONG", &long));
    assert_eq!(found(term).await, [wanted.id.to_hex()], "{d}");
  }
  assert_eq!(found("寿司".into()).await, [wanted.id.to_hex()]);
  assert_eq!(found("寿司 kind:31890".into()).await.len(), 4);

  let x = format!("feed:a:31890:{author}:x");
  let mut ws = fixture.gate.ws("192.0.2.1").await.unwrap();
  for frame in [
    json!(["COUNT", "c", {"search": x}]),
    json!(["COUNT", "all", {"search": "寿司"}]),
    json!(["REQ", "s", {"search": format!("{x} -東京")}]),
  ] {
    ws.send(Message::text(frame.to_string())).await.unwrap();
  }
  let replies = collect(&mut ws, LONG, |seen| {
    seen.contains_key("c") && seen.contains_key("all") && ended(seen.get("s"))
  })
  .await;
  assert_eq!(replies["c"][0][2]["count"], 1, "{replies:?}");
  assert_eq!(replies["all"][0][2]["count"], 1, "{replies:?}");
  assert_eq!(ids(&replies["s"]), [wanted.id]);
  let fresh = event("鮨と sushi", 1, now, &[]);
  let away = event("東京の寿司", 1, now, &[]);
  let another = feed(&["z"], "寿司", now);
  fixture
    .publish(3, &[(fresh.clone(), 10), (away, 11), (another, 12)])
    .await;
  fixture.delivered(3).await;
  let more = collect(&mut ws, Duration::from_millis(500), |_| false).await;
  assert_eq!(ids(&more["s"]), [fresh.id]);
}
