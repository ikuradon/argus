//! Relative and absolute `since:`/`until:` of live searches, on a clock the tests set.

use argus_nostr::Event;
use serde_json::{Value, json};

use super::*;
use crate::live::MAX_EDGES;

const HOUR: u64 = 3_600;
const ENDED: &str = "live updates only without an until in the past";

/// An index that only grows (but for [`Self::remove`]) and a clock that starts at `start`.
struct Bench {
  gate: GateFixture,
  start: u64,
  events: Vec<(Event, u64)>,
  batch: u64,
}

impl Bench {
  async fn new(events: Vec<Event>, start: u64) -> Self {
    Self::with(ServeConfig::default(), events, start).await
  }

  async fn with(config: ServeConfig, events: Vec<Event>, start: u64) -> Self {
    let mut bench = Self {
      gate: GateFixture::new(config).await,
      start,
      events: Vec::new(),
      batch: 1,
    };
    bench.clock(0);
    bench.index(events).await;
    bench
  }

  fn clock(&self, after: u64) {
    let clock = &self.gate.app.views.clock;
    clock.store(self.start + after, std::sync::atomic::Ordering::Relaxed);
  }

  /// Index `events`; live is told, not waited for.
  async fn index(&mut self, events: Vec<Event>) {
    let first = self.events.len() as u64 + 2;
    self.events.extend(events.into_iter().zip(first..));
    self.batch += 1;
    self.gate.publish(self.batch, self.events.clone());
    wait_for_batch(&self.gate.app, self.batch).await;
  }

  fn remove(&mut self, event: &Event) {
    self.events.retain(|(held, _)| held.id != event.id);
    fake(&self.gate.app).remove(&[event.id]);
  }

  /// The clock at `start + after`, and every subscription with edges there.
  async fn slide(&self, after: u64) {
    self.clock(after);
    let settled = |(clock, _): &(u64, u64)| clock + 5 > self.start + after;
    self
      .until("clocks", || self.gate.app.live.clocks().iter().all(settled))
      .await;
  }

  async fn until(&self, what: &str, done: impl Fn() -> bool) {
    let waited = tokio::time::timeout(crate::view::WORK, async {
      while !done() {
        self.gate.app.live.wake();
        tokio::time::sleep(Duration::from_millis(2)).await;
      }
    });
    assert!(waited.await.is_ok(), "{what}");
  }

  /// A socket with the live REQ `id` of `filters`, and what came before its EOSE.
  async fn req(&self, id: &str, filters: &[Value]) -> (GateClient, Vec<Value>) {
    static IP: AtomicU64 = AtomicU64::new(1);
    let ip = IP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 250 + 1;
    let mut ws = self.gate.ws(&format!("192.0.2.{ip}")).await.unwrap();
    let first = self.ask(&mut ws, id, filters).await;
    (ws, first)
  }

  async fn ask(&self, ws: &mut GateClient, id: &str, filters: &[Value]) -> Vec<Value> {
    let mut request = vec![json!("REQ"), json!(id)];
    request.extend(filters.iter().cloned());
    let mut reply = gate_wire(ws, Value::Array(request)).await;
    let mut first = Vec::new();
    while reply[0] == "EVENT" {
      first.push(reply[2]["id"].clone());
      reply = gate_recv(ws).await;
    }
    assert_eq!(reply, json!(["EOSE", id]));
    first
  }
}

/// What was queued for `ws` by now: the ids of its EVENTs, and the reason if it was CLOSED.
async fn arrived(ws: &mut GateClient) -> (Vec<Value>, Option<String>) {
  let probe = json!(["REQ", "probe", {"search": "nothing", "limit": 0}]);
  let mut reply = gate_wire(ws, probe).await;
  let (mut ids, mut closed) = (Vec::new(), None);
  while reply != json!(["EOSE", "probe"]) {
    match reply[0].as_str().unwrap() {
      "EVENT" => ids.push(reply[2]["id"].clone()),
      "CLOSED" => closed = Some(reply[2].as_str().unwrap().to_owned()),
      other => panic!("{other}"),
    }
    reply = gate_recv(ws).await;
  }
  (ids, closed)
}

async fn events(ws: &mut GateClient) -> Vec<Value> {
  let (ids, closed) = arrived(ws).await;
  assert_eq!(closed, None);
  ids
}

fn of(events: &[&Event]) -> Vec<Value> {
  events.iter().map(|event| json!(event.id)).collect()
}

fn post(text: &str, created_at: u64) -> Event {
  event(text, 1, created_at, &[])
}

#[tokio::test]
async fn a_relative_until_delivers_each_post_at_its_bound_once_and_in_order() {
  let t = unix_now();
  let [a, b, c] = [10, 11, 13].map(|n| post(&format!("cat {n}"), t - HOUR + n));
  let mut bench = Bench::new(vec![c.clone(), a.clone(), b.clone()], t).await;
  let (mut ws, first) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  assert_eq!(first, of(&[]));
  bench.slide(9).await;
  assert_eq!(events(&mut ws).await, of(&[]));
  // created_at == now - 1h is in, one second later is not
  bench.slide(10 + 5).await;
  assert_eq!(events(&mut ws).await, of(&[&a, &b, &c]));
  // a post is written, waits its hour, comes once
  let d = post("cat later", t + 20);
  bench.clock(20);
  bench
    .index(vec![d.clone(), post("dog later", t + 20)])
    .await;
  bench.slide(20 + HOUR - 1).await;
  assert_eq!(events(&mut ws).await, of(&[]));
  bench.slide(20 + HOUR + 4).await;
  assert_eq!(events(&mut ws).await, of(&[&d]));
  bench.slide(3 * HOUR).await;
  assert_eq!(events(&mut ws).await, of(&[]));
}

#[tokio::test]
async fn the_second_of_the_bound_is_in_and_the_next_is_not() {
  let t = unix_now();
  let [at, after] = [10, 11].map(|n| post(&format!("cat {n}"), t - HOUR + n));
  let bench = Bench::new(vec![at.clone(), after.clone()], t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  bench.slide(10).await;
  assert_eq!(events(&mut ws).await, of(&[&at]));
  bench.slide(15).await;
  assert_eq!(events(&mut ws).await, of(&[&after]));
}

#[tokio::test]
async fn nothing_is_lost_or_doubled_at_eose() {
  let t = unix_now();
  // of age at the REQ, one second later, and one the first page is too short for
  let old = post("cat old", t - HOUR - 1);
  let at = post("cat at", t - HOUR);
  let next = post("cat next", t - HOUR + 1);
  let mut bench = Bench::new(vec![old, at.clone(), next.clone()], t).await;
  let filter = json!({"search": "cat until:-1h", "limit": 1});
  let (reached, release) = {
    let (reached, reaching) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    *bench.gate.app.before_initial_fifo.lock().unwrap() = Some(Gate {
      reached,
      release: released,
    });
    (reaching, release)
  };
  let mut ws = bench.gate.ws("192.0.2.251").await.unwrap();
  let search = async {
    let first = gate_wire(&mut ws, json!(["REQ", "s", filter])).await;
    assert_eq!(first[2]["id"], json!(at.id));
    assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "s"]));
  };
  // between the search and its EOSE time goes on and posts are indexed: one that came of age
  // meanwhile, one that was of age long ago
  let (while_waiting, late) = (
    post("cat waiting", t - HOUR + 2),
    post("cat late", t - 2 * HOUR),
  );
  let meanwhile = async {
    reached.await.unwrap();
    bench.clock(10);
    bench.index(vec![while_waiting.clone(), late.clone()]).await;
    release.send(()).unwrap();
  };
  tokio::join!(search, meanwhile);
  bench.slide(20).await;
  bench
    .until("position", || bench.gate.app.live.clocks()[0].1 == 6)
    .await;
  let mut got = events(&mut ws).await;
  let mut expected = of(&[&next, &while_waiting, &late]);
  got.sort_by_key(Value::to_string);
  expected.sort_by_key(Value::to_string);
  assert_eq!(got, expected);
  bench.slide(100).await;
  assert_eq!(events(&mut ws).await, of(&[]));
}

#[tokio::test]
async fn a_post_that_is_gone_when_it_comes_of_age_is_not_delivered() {
  let t = unix_now();
  let deleted = post("cat deleted", t - 60);
  let expiry = (t + 1_000).to_string();
  let expired = event("cat expired", 1, t - 60, &[&["expiration", &expiry]]);
  let kept = post("cat kept", t - 60);
  let mut bench = Bench::new(vec![deleted.clone(), expired, kept.clone()], t).await;
  let (mut ws, first) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  assert_eq!(first, of(&[]));
  bench.slide(1_000).await;
  bench.remove(&deleted);
  bench.slide(HOUR).await;
  assert_eq!(events(&mut ws).await, of(&[&kept]));
}

#[tokio::test]
async fn a_relative_since_moves_for_posts_that_arrive_late() {
  let t = unix_now();
  let mut bench = Bench::new(vec![], t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat since:-1h"})]).await;
  let at = |age: u64| post(&format!("cat {age}"), t + 1_000 - age);
  let (inside, bound, outside) = (at(10), at(HOUR), at(HOUR + 1));
  bench.clock(1_000);
  bench
    .index(vec![outside, bound.clone(), inside.clone()])
    .await;
  let last = post("cat last", t + 1_000);
  bench.index(vec![last.clone()]).await;
  for expected in [bound, inside, last] {
    assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "s", expected]));
  }
  // no clock, no reads
  assert_eq!(bench.gate.app.live.clocks(), []);
  assert!(fake(&bench.gate.app).aged_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn both_bounds_relative_deliver_what_is_between_them() {
  let t = unix_now();
  let soon = post("cat soon", t - HOUR + 10);
  let mut bench = Bench::new(vec![soon.clone()], t).await;
  let filter = json!({"search": "cat since:-2h until:-1h"});
  let (mut ws, _) = bench.req("s", &[filter]).await;
  bench.slide(10).await;
  assert_eq!(events(&mut ws).await, of(&[&soon]));
  // indexed late: between the bounds at once, too old never, too young later
  let [between, too_old, young] =
    [HOUR + 60, 2 * HOUR + 60, HOUR - 60].map(|age| post(&format!("cat {age}"), t + 10 - age));
  bench
    .index(vec![too_old, between.clone(), young.clone()])
    .await;
  bench
    .until("position", || bench.gate.app.live.clocks()[0].1 == 5)
    .await;
  assert_eq!(events(&mut ws).await, of(&[&between]));
  bench.slide(100).await;
  assert_eq!(events(&mut ws).await, of(&[&young]));
}

#[tokio::test]
async fn a_negated_since_delivers_one_second_past_its_bound() {
  let t = unix_now();
  let [a, b] = [10, 11].map(|n| post(&format!("cat {n}"), t - HOUR + n));
  let bench = Bench::new(vec![a.clone(), b.clone()], t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat -since:-1h"})]).await;
  bench.slide(11).await;
  assert_eq!(events(&mut ws).await, of(&[&a]));
  bench.slide(16).await;
  assert_eq!(events(&mut ws).await, of(&[&b]));
}

#[tokio::test]
async fn or_groups_and_filters_deliver_a_post_at_its_first_match_only() {
  let t = unix_now();
  let mut bench = Bench::new(vec![], t).await;
  let reqs = [
    vec![json!({"search": "cat OR (dog until:-1h)"})],
    vec![json!({"search": "cat"}), json!({"search": "dog until:-1h"})],
    vec![json!({"search": "(cat OR dog) (since:-10m OR until:-1h)"})],
  ];
  let mut clients = Vec::new();
  for filters in &reqs {
    clients.push(bench.req("s", filters).await.0);
  }
  let cat = post("cat and dog", t);
  let dog = post("dog", t);
  bench.index(vec![cat.clone(), dog.clone()]).await;
  bench
    .until("position", || {
      bench.gate.app.live.clocks().iter().all(|(_, p)| *p == 3)
    })
    .await;
  assert_eq!(events(&mut clients[0]).await, of(&[&cat]));
  assert_eq!(events(&mut clients[1]).await, of(&[&cat]));
  assert_eq!(events(&mut clients[2]).await, of(&[&cat, &dog]));
  bench.slide(HOUR + 10).await;
  assert_eq!(events(&mut clients[0]).await, of(&[&dog]));
  assert_eq!(events(&mut clients[1]).await, of(&[&dog]));
  // it left the range and came back
  assert_eq!(events(&mut clients[2]).await, of(&[]));
}

#[tokio::test]
async fn an_until_in_the_past_ends_the_search_from_the_text_too() {
  let t = 1_797_728_400; // 2026-12-20T01:00:00Z
  let bench = Bench::new(vec![post("cat old", t - 600)], t).await;
  for (n, filters) in [
    vec![json!({"search": "cat until:2026-12-20T00:59:59Z"})],
    vec![json!({"search": "cat until:2026-12-19"})],
    vec![
      json!({"search": "cat until:2026-12-19"}),
      json!({"search": "cat", "until": t - 1}),
    ],
    vec![json!({"search": "cat until:-1h", "until": t - HOUR - 1})],
    // empty ranges
    vec![json!({"search": "cat until:-1h since:-30m"})],
    vec![json!({"search": "cat since:2026-12-21 until:2026-12-20"})],
  ]
  .iter()
  .enumerate()
  {
    let (mut ws, _) = bench.req("s", filters).await;
    assert_eq!(
      gate_recv(&mut ws).await,
      json!(["CLOSED", "s", ENDED]),
      "{n}"
    );
  }
  bench.gate.registered(0).await;
  assert_eq!(bench.gate.app.limits.reserved_live_subscriptions(), 0);
  // one of them open, or a bound that is no end
  let mut open = Vec::new();
  for filters in [
    vec![
      json!({"search": "cat until:2026-12-19"}),
      json!({"search": "cat"}),
    ],
    vec![json!({"search": "cat OR until:2026-12-19"})],
    vec![json!({"search": "cat -until:2026-12-19"})],
    vec![json!({"search": "cat until:-1h", "until": t - HOUR})],
  ] {
    open.push(bench.req("s", &filters).await);
  }
  bench.gate.registered(4).await;
}

#[tokio::test]
async fn an_until_in_the_future_ends_the_search_when_it_has_passed() {
  let t = 1_797_728_400; // 2026-12-20T01:00:00Z
  let mut bench = Bench::new(vec![], t).await;
  let (mut text, _) = bench
    .req("s", &[json!({"search": "cat until:2026-12-20T01:01Z"})])
    .await;
  let (mut wire, _) = bench
    .req("s", &[json!({"search": "cat", "until": t + 60})])
    .await;
  let (mut open, _) = bench
    .req(
      "s",
      &[
        json!({"search": "cat", "until": t + 60}),
        json!({"search": "cat dog"}),
      ],
    )
    .await;
  // of age an hour after the last of them
  let (mut aged, _) = bench
    .req("s", &[json!({"search": "cat until:-1h", "until": t + 60})])
    .await;
  bench.gate.registered(4).await;
  // the last posts are indexed a few seconds after the moment
  bench.clock(60 + 9);
  for _ in 0..10 {
    bench.gate.app.live.wake();
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert_eq!(bench.gate.app.metrics.registered.get(), 4);
  let (last, past) = (post("cat last", t + 60), post("cat past", t + 61));
  bench.index(vec![last.clone(), past]).await;
  bench.clock(60 + 11);
  for ws in [&mut text, &mut wire] {
    bench.gate.app.live.wake();
    assert_eq!(gate_recv(ws).await, json!(["EVENT", "s", last]));
    assert_eq!(gate_recv(ws).await, json!(["CLOSED", "s", ENDED]));
  }
  assert_eq!(bench.gate.app.limits.reserved_live_subscriptions(), 2);
  for ws in [&mut text, &mut wire] {
    // the id is free again
    let first = bench.ask(ws, "s", &[json!({"search": "cat"})]).await;
    assert_eq!(first.len(), 2);
  }
  assert_eq!(events(&mut open).await, of(&[&last]));
  bench.slide(60 + HOUR - 5).await;
  assert_eq!(arrived(&mut aged).await, (of(&[]), None));
  bench.slide(60 + HOUR).await;
  assert_eq!(events(&mut aged).await, of(&[&last]));
  bench.clock(60 + HOUR + 11);
  bench.gate.app.live.wake();
  assert_eq!(gate_recv(&mut aged).await, json!(["CLOSED", "s", ENDED]));
  assert_eq!(bench.gate.app.live.clocks(), []);
}

#[tokio::test]
async fn an_ended_search_waits_for_an_index_that_is_behind() {
  let t = unix_now();
  let bench = Bench::new(vec![], t).await;
  let (mut ws, _) = bench
    .req("s", &[json!({"search": "cat", "until": t + 60})])
    .await;
  let source = |seq| {
    Some(argus_os::SourceState {
      store_id: "fixture".into(),
      source_max_seq: seq,
      updated_at: t,
    })
  };
  let index = fake(&bench.gate.app);
  index.set_source(source(1_000_000));
  bench.clock(HOUR);
  bench.gate.app.views.poll_now().await;
  assert!(bench.gate.app.views.selected().unwrap().behind);
  tokio::time::sleep(Duration::from_millis(50)).await;
  assert_eq!(
    bench.gate.app.metrics.registered.get(),
    1,
    "still open while posts may come"
  );
  index.set_source(source(0));
  bench.gate.app.views.poll_now().await;
  assert_eq!(gate_recv(&mut ws).await, json!(["CLOSED", "s", ENDED]));
}

#[tokio::test]
async fn different_edges_are_limited_and_equal_ones_shared() {
  let t = unix_now();
  let bench = Bench::new(vec![post("cat old", t - 86_400)], t).await;
  let mut held = Vec::new();
  for n in 1..=MAX_EDGES {
    held.push(
      bench
        .req("s", &[json!({"search": format!("cat until:-{n}h")})])
        .await,
    );
  }
  bench.gate.registered(MAX_EDGES as i64).await;
  let one_more = json!({"search": "cat until:-99m"});
  let (mut ws, first) = bench.req("s", std::slice::from_ref(&one_more)).await;
  assert_eq!(first.len(), 1, "answered in full");
  let refused = "live updates unavailable: sliding range limit";
  assert_eq!(gate_recv(&mut ws).await, json!(["CLOSED", "s", refused]));
  assert_eq!(
    bench.gate.app.limits.reserved_live_subscriptions(),
    MAX_EDGES
  );
  let scrape = bench.gate.scrape().await;
  let count = r#"argus_serve_rate_limited_total{reason="sliding_range_limit"}"#;
  assert_eq!(metric(&scrape, count), Some(1.0));
  // the same edge, and none
  let same = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  let none = bench.req("s", &[json!({"search": "cat since:-99m"})]).await;
  bench.gate.registered(MAX_EDGES as i64 + 2).await;
  // one read brings them all
  bench.slide(5).await;
  {
    let reads = fake(&bench.gate.app).aged_reads.lock().unwrap();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].0.len(), MAX_EDGES);
    assert!(reads[0].0.contains(&(t - HOUR, t - HOUR + 5)));
  }
  drop((held.pop(), same, none));
  bench.gate.registered(MAX_EDGES as i64 - 1).await;
  bench.ask(&mut ws, "s", &[one_more]).await;
  bench.gate.registered(MAX_EDGES as i64).await;
}

#[tokio::test]
async fn posts_of_one_second_come_over_several_pages_in_order() {
  let t = unix_now();
  let posts: Vec<_> = (0..200)
    .map(|n| post(&format!("cat {n}"), t - HOUR + 3))
    .collect();
  let bench = Bench::new(posts.clone(), t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  // the read fails twice first, once as too slow: it goes on in smaller pages
  fake(&bench.gate.app).fail("aged", || argus_os::Error::Timeout);
  fake(&bench.gate.app).fail("aged", || argus_os::Error::Unreachable);
  bench.clock(5);
  bench.gate.app.live.wake();
  let mut ids: Vec<_> = posts.iter().map(|post| post.id).collect();
  ids.sort();
  for id in ids {
    assert_eq!(gate_recv(&mut ws).await[2]["id"], json!(id));
  }
  let sizes: Vec<_> = {
    let reads = fake(&bench.gate.app).aged_reads.lock().unwrap();
    reads.iter().map(|(_, size)| *size).collect()
  };
  assert_eq!(sizes[..4], [128, 32, 32, 128]);
  bench.slide(10).await;
  assert_eq!(events(&mut ws).await, of(&[]));
}

#[tokio::test]
async fn a_page_cut_at_its_bytes_goes_on_after_the_last_post_it_held() {
  let t = unix_now();
  let long = "x".repeat(100_000);
  let posts: Vec<_> = (1..=30)
    .map(|n| {
      event(
        &format!("cat {n}"),
        1,
        t - HOUR + n % 5 + 1,
        &[&["x", &long]],
      )
    })
    .collect();
  let bench = Bench::new(posts.clone(), t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  bench.clock(5);
  bench.gate.app.live.wake();
  let mut keys: Vec<_> = posts.iter().map(|p| (p.created_at, p.id)).collect();
  keys.sort();
  for (_, id) in keys {
    assert_eq!(gate_recv(&mut ws).await[2]["id"], json!(id));
  }
  bench.slide(10).await;
  assert_eq!(events(&mut ws).await, of(&[]));
}

#[tokio::test]
async fn a_new_post_is_matched_at_the_clock_of_the_search_and_comes_once() {
  let t = unix_now();
  let mut bench = Bench::new(vec![], t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  // of age now, but the clock of the search is not there yet
  let soon = post("cat", t + 2 - HOUR);
  bench.clock(3);
  bench.index(vec![soon.clone()]).await;
  bench
    .until("position", || bench.gate.app.live.clocks() == [(t, 2)])
    .await;
  assert_eq!(events(&mut ws).await, of(&[]));
  bench.slide(10).await;
  assert_eq!(events(&mut ws).await, of(&[&soon]));
}

#[tokio::test]
async fn a_sliding_search_ends_only_when_its_clock_has_arrived() {
  let t = unix_now();
  let last = post("cat last", t - 60);
  let bench = Bench::new(vec![last.clone()], t).await;
  let (mut ws, _) = bench
    .req("s", &[json!({"search": "cat until:-1h", "until": t - 60})])
    .await;
  for _ in 0..2 {
    fake(&bench.gate.app).fail("aged", || argus_os::Error::Unreachable);
  }
  bench.clock(2 * HOUR);
  bench.gate.app.live.wake();
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "s", last]));
  assert_eq!(gate_recv(&mut ws).await, json!(["CLOSED", "s", ENDED]));
}

#[tokio::test]
async fn a_long_outage_is_made_up_for_and_new_posts_wait_their_turn() {
  let t = unix_now();
  let aging: Vec<_> = (1..=4)
    .map(|n| post(&format!("cat {n}"), t - HOUR + n * 100))
    .collect();
  let mut bench = Bench::new(aging.clone(), t).await;
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  let (mut other, _) = bench.req("s", &[json!({"search": "cat"})]).await;
  for _ in 0..2 {
    fake(&bench.gate.app).fail("aged", || argus_os::Error::Unreachable);
  }
  bench.clock(500);
  bench.gate.app.live.wake();
  let old = post("cat old", t - 2 * HOUR);
  bench.index(vec![old.clone()]).await;
  // a search without edges does not wait
  assert_eq!(gate_recv(&mut other).await, json!(["EVENT", "s", old]));
  for expected in aging.iter().chain([&old]) {
    assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "s", expected]));
  }
}

#[tokio::test]
async fn a_search_that_cannot_slide_ends_like_a_parked_one() {
  use futures_util::StreamExt;

  let t = unix_now();
  let config = ServeConfig {
    live_park_max: 1,
    ..ServeConfig::default()
  };
  let bench = Bench::with(config, vec![], t).await;
  *bench.gate.app.ws_park_delay.lock().unwrap() = Some(Duration::ZERO);
  let (mut ws, _) = bench.req("s", &[json!({"search": "cat until:-1h"})]).await;
  for _ in 0..100 {
    fake(&bench.gate.app).fail("aged", || argus_os::Error::Unreachable);
  }
  bench.clock(10);
  bench.gate.app.live.wake();
  let end = tokio::time::timeout(crate::view::WORK, ws.next()).await;
  let tokio_tungstenite::tungstenite::Message::Close(Some(close)) = end.unwrap().unwrap().unwrap()
  else {
    panic!("not closed");
  };
  assert_eq!(
    close.reason.as_str(),
    "live delivery interrupted; please reconnect"
  );
}

#[tokio::test]
async fn per_author_counts_posts_that_come_of_age() {
  let t = unix_now();
  let posts: Vec<_> = (1..=3)
    .map(|n| post(&format!("cat {n}"), t - HOUR + n))
    .collect();
  let other = signed("cat other", 1, t - HOUR + 4, &[], [9; 32]);
  let bench = Bench::new([posts.clone(), vec![other.clone()]].concat(), t).await;
  let filter = json!({"search": "cat until:-1h per_author:2"});
  let (mut ws, _) = bench.req("s", &[filter]).await;
  bench.slide(5).await;
  assert_eq!(events(&mut ws).await, of(&[&posts[0], &posts[1], &other]));
}

#[tokio::test]
async fn ten_years_ago_is_a_range_like_any_other() {
  let t = unix_now();
  let ago = 3_650 * 86_400;
  let old = post("cat old", t - ago + 3);
  let bench = Bench::new(vec![old.clone(), post("cat new", t)], t).await;
  let (mut ws, _) = bench
    .req("s", &[json!({"search": "cat until:-3650d"})])
    .await;
  bench.slide(5).await;
  assert_eq!(events(&mut ws).await, of(&[&old]));
}

/// The bounds a `feed:` definition holds slide and end like written ones.
#[tokio::test]
async fn the_bounds_of_a_feed_slide_and_end() {
  let t = unix_now();
  let feed = |d: &str, search: &str| {
    let definition = json!(["search", search]).to_string();
    signed(
      "feed",
      31890,
      t - 60,
      &[&["d", d], &["title", d], &["feed", &definition]],
      [21; 32],
    )
  };
  let sliding = feed("sliding", "cat until:-1h");
  let ended = feed("ended", "cat until:2020-01-01");
  let soon = post("cat soon", t - HOUR + 3);
  let term =
    |feed: &Event, d: &str| json!({"search": format!("feed:a:31890:{}:{d}", feed.pubkey.to_hex())});
  let filters = [term(&sliding, "sliding"), term(&ended, "ended")];
  let config = ServeConfig {
    feeds: true,
    public_origin: Some("https://search.example.com".into()),
    ..ServeConfig::default()
  };
  let bench = Bench::with(config, vec![sliding, ended, soon.clone()], t).await;
  let (mut ws, first) = bench.req("s", &filters[..1]).await;
  assert_eq!(first, of(&[]));
  bench.slide(5).await;
  assert_eq!(events(&mut ws).await, of(&[&soon]));
  bench.ask(&mut ws, "s", &filters[1..]).await;
  assert_eq!(gate_recv(&mut ws).await, json!(["CLOSED", "s", ENDED]));
}
