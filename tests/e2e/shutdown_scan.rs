//! SIGTERM during the startup kind 5 history check (adapted to the newest-first walk).
//! Wherever the check is waiting (an events token, a slow page, a slow NEG of a second the
//! pages cannot get below, or the writer answering a large kind 5 snapshot or resolving a large
//! difference), ingest must stop within its bound, exit 0, close the metadata cleanly, and leave
//! the check unfinished and resumable: never done, and the cursor never ahead of the rows it
//! covers. A stop during the startup staging drain is a stop, not a blocked startup.
//!
//! The earlier version also required the timeout-split checkpoint (`reconcile-bootstrap/`) to be
//! unchanged; the walk has no such checkpoint, so the cursor takes its place.

use std::{
  fs,
  path::Path,
  thread,
  time::{Duration, Instant},
};

use super::*;
use argus_proto::{SourcedEvent, Via};
use fixture::{Upstream, recorded_kind5};

fn deletions(env: &Fixture, source: &str) -> BTreeSet<EventId> {
  recorded_kind5(&env.meta_copy().read().unwrap(), source)
}

/// Stop ingest and check the stop was clean, bounded and left the history check open, with its
/// cursor behind the rows of `relay` it covers. Returns the log.
fn stop_cleanly(env: &Fixture, mut ingest: Ingest, bound: Duration, relay: &[Event]) -> Vec<Value> {
  let (status, took) = ingest.stop();
  let logs = ingest.logs();
  assert_eq!(status.code(), Some(0), "{logs:#?}");
  assert!(took < bound, "stopped after {took:?}, bound {bound:?}");
  assert!(logs.iter().any(|f| f["phase"] == "shutdown_finished"));
  assert!(!logs.iter().any(|f| f["phase"] == "shutdown_timeout"));
  assert!(
    !logs
      .iter()
      .any(|f| f["phase"] == "kind5_bootstrap_finished"),
    "an interrupted history check is never finished"
  );
  let meta = env.meta_copy();
  let meta = meta.read().unwrap();
  let history = meta.kind5_history(&Sensitive::new(A.into())).unwrap();
  assert!(!history.done, "the startup fence stays closed");
  if let Some(low) = history.low {
    let held = recorded_kind5(&meta, A);
    assert!(
      relay
        .iter()
        .all(|event| event.created_at <= low || held.contains(&event.id)),
      "the cursor {low} ran ahead of its rows"
    );
  }
  logs
}

/// The writer request that `started` matches was given up: a request is not
/// started after a stop request, so the signal arrived while it was in
/// progress, and no answer left it. The writer answers one request at a time,
/// so the next `writer_request_finished` line is its end.
fn stopped_inside(logs: &[Value], started: impl Fn(&Value) -> bool) {
  let at = logs
    .iter()
    .rposition(|f| f["phase"] == "writer_request_started" && started(f))
    .expect("the request started");
  let finished = logs[at..]
    .iter()
    .find(|f| f["phase"] == "writer_request_finished")
    .expect("the request ended");
  assert_eq!(finished["request"], logs[at]["request"]);
  assert_eq!(
    finished["outcome"], "stopped",
    "it was given up, not answered"
  );
}

/// Start again, check the metadata needed no repair, and let the history check
/// finish with every kind 5 the relay holds.
fn resume(env: &Fixture, sources: &[(&str, &Upstream, u32, u32)], options: Value, all: &[Event]) {
  let mut resumed = env.start(sources, options);
  let open = resumed.logged(0, "meta_open_finished", |_| true);
  assert_eq!(
    open["repaired"], false,
    "the stop closed the metadata cleanly"
  );
  resumed.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut resumed, A);
  assert_eq!(deletions(env, A), ids(all));
}

fn kind5(count: usize, time: u64) -> Vec<Event> {
  kind5_from(0, count, time)
}

fn kind5_from(from: usize, count: usize, time: u64) -> Vec<Event> {
  let signer = Signer::new(7);
  (from..from + count)
    .map(|n| signer.event(5, time, n, vec![vec!["e".into(), format!("{n:064x}")]]))
    .collect()
}

const BOUND: Duration = Duration::from_secs(45);

#[test]
// The history check is fetching kind 5 events at one event per second, so it
// spends its time waiting for event tokens.
fn sigterm_while_the_history_check_waits_for_a_rate_token() {
  let env = Fixture::new(1, 10_000, 10_000);
  let events = kind5(40, env.now - 3 * DAY);
  env.a.relay.import(&events, true);
  let options = json!({"query_timeout_seconds": 60});
  let ingest = env.start(&[(A, &env.a, 1, 100)], options.clone());
  let mut ingest = ingest;
  ingest.logged(0, "source_rate_limited", |f| {
    f["source"] == A && f["budget"] == "events"
  });
  stop_cleanly(&env, ingest, BOUND, &events);
  assert!(deletions(&env, A).len() < events.len());
  resume(&env, &[(A, &env.a, 1000, 100)], options, &events);
}

#[test]
// The relay holds the answer to a page of the history walk (P6: SIGTERM mid-page). The earlier
// version held the first COUNT; the walk sends no COUNT.
fn sigterm_during_a_slow_page_of_the_history_walk() {
  let env = Fixture::new(1, 10_000, 10_000);
  let events = kind5(20, env.now - 3 * DAY);
  env.a.relay.import(&events, true);
  let mark = env.a.proxy.mark();
  let hold = env.a.proxy.hold(Response, |f| {
    f[0] == "EOSE" && f[1].as_str().is_some_and(|id| id.starts_with("page-"))
  });
  let options = json!({"query_timeout_seconds": 60});
  let ingest = env.start(&[(A, &env.a, 1000, 100)], options.clone());
  env
    .a
    .proxy
    .seen(mark, |f| f.action == "held" && is(f, "EOSE", Response));
  stop_cleanly(&env, ingest, BOUND, &events);
  assert!(deletions(&env, A).is_empty(), "the held page was not taken");
  drop(hold);
  resume(&env, &[(A, &env.a, 1000, 100)], options, &events);
}

#[test]
// 600 kind 5 events in one second: a full page makes no progress, so the walk compares that
// second by NEG, and the relay holds that NEG-OPEN.
fn sigterm_during_a_slow_neg_of_the_history_check() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut events = kind5(600, env.now - 3 * DAY);
  events.extend(kind5_from(1000, 20, env.now - 4 * DAY));
  env.a.relay.import(&events, true);
  let mark = env.a.proxy.mark();
  let hold = env.a.proxy.hold(Request, |f| {
    f[0] == "NEG-OPEN" && f[2]["kinds"] == json!([5])
  });
  let options = json!({"query_timeout_seconds": 60});
  let ingest = env.start(&[(A, &env.a, 1000, 100)], options.clone());
  let held = env
    .a
    .proxy
    .seen(mark, |f| f.action == "held" && is(f, "NEG-OPEN", Request));
  assert_eq!(held.body[2]["since"], held.body[2]["until"], "one second");
  stop_cleanly(&env, ingest, BOUND, &events);
  drop(hold);
  resume(&env, &[(A, &env.a, 1000, 100)], options, &events);
}

/// Record `count` kind 5 events for `source` through the spool, with no relay configured, so the
/// store is large before the history check starts. `time` gives each event's created_at. Returns
/// the events.
fn preload(env: &Fixture, count: usize, source: &str, time: impl Fn(usize) -> u64) -> Vec<Event> {
  let signer = Signer::new(9);
  let events: Vec<_> = (0..count)
    .map(|n| {
      let target = format!("{:064x}", 1 << 40 | n);
      signer.event(5, time(n), n, vec![vec!["e".into(), target]])
    })
    .collect();
  drain(env, &events, source, Via::Spool, "deletions");
  events
}

/// Record `count` kind 5 events dated 30 days ahead as fetched from A by a
/// relay backfill, with no relay configured: each is refused as from the
/// future, so A has a receipt of `count` excluded kind 5 events before the
/// history check starts, and A's kind 5 snapshot lists them all.
fn preload_exclusions(env: &Fixture, count: usize) {
  let signer = Signer::new(9);
  let time = env.now + 30 * DAY;
  let events: Vec<_> = (0..count)
    .map(|n| {
      let target = format!("{:064x}", 1 << 40 | n);
      signer.event(5, time + n as u64, n, vec![vec!["e".into(), target]])
    })
    .collect();
  drain(
    env,
    &events,
    A,
    Via::RelayBackfill,
    "excluded kind 5 events",
  );
}

/// Ingest `events` from a spool file with `--once` and no relay.
fn drain(env: &Fixture, events: &[Event], source: &str, via: Via, what: &str) {
  let count = events.len();
  env.write_spool(|write| {
    use std::io::Write;
    for event in events {
      let sourced = SourcedEvent {
        via,
        exact_id: false,
        ..env.sourced(event, source, env.now)
      };
      serde_json::to_writer(&mut *write, &sourced).unwrap();
      writeln!(write).unwrap();
    }
  });
  let started = Instant::now();
  let mut drain = env.launch(&[], None, &["--once"], None);
  // Far longer than the usual wait: a debug build judges and commits every event.
  while !drain.exited_successfully() {
    assert!(
      started.elapsed() < Duration::from_secs(900),
      "the spool drain hung"
    );
    thread::sleep(Duration::from_millis(200));
  }
  eprintln!("preloaded {count} {what} in {:?}", started.elapsed());
}

fn spool_drained(data: &Path) -> bool {
  fs::read_dir(data.join("spool")).unwrap().all(|entry| {
    entry
      .unwrap()
      .file_name()
      .to_string_lossy()
      .starts_with('.')
  })
}

#[test]
// The writer is answering the kind 5 snapshot of a large walked range: a walk that was stopped
// with its cursor below 100,000 recorded deletions is compared by NEG after the restart (P8), and
// the local side of that comparison is one window of 100,000 rows. A stop must not wait for the
// read. (The earlier check held the snapshot of the whole history at the start of the check; the walk has none,
// so the large snapshot it can meet is this one.) A also has a receipt of 100,000 excluded kind 5
// events dated 30 days ahead; they fall in the re-check's window after now + 15 min, whose snapshot comes first.
fn sigterm_while_the_writer_builds_a_large_kind5_snapshot() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  let from = env.now - 400 * DAY;
  let local = preload(&env, 100_000, A, |n| from + n as u64);
  preload_exclusions(&env, 100_000);
  assert!(spool_drained(&env.data));
  // A first run walks the relay's one event below them and is stopped in the NEG of its second,
  // with its cursor committed there.
  let anchor = kind5_from(200_000, 1, from - 10);
  env.a.relay.import(&anchor, true);
  let hold = env.a.proxy.hold(Request, |f| {
    f[0] == "NEG-OPEN" && f[2]["kinds"] == json!([5])
  });
  let options = json!({"query_timeout_seconds": 60});
  let first = env.start(&[(A, &env.a, 1000, 100)], options.clone());
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && is(f, "NEG-OPEN", Request));
  first.barrier();
  stop_cleanly(&env, first, BOUND, &anchor);
  drop(hold);
  let low = env
    .meta_copy()
    .read()
    .unwrap()
    .kind5_history(&Sensitive::new(A.into()))
    .unwrap()
    .low;
  assert_eq!(low, Some(from - 10));

  let bound = Duration::from_secs(1);
  env.settings("shutdown_seconds = 1");
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], options.clone());
  // The snapshot of the walked range (the window of the re-check).
  let walked = |f: &Value| {
    f["request"] == "snapshot" && f["source"] == A && f["kind"] == 5 && f["since"] == from - 10
  };
  ingest.logged(0, "writer_request_started", walked);
  let logs = stop_cleanly(&env, ingest, bound + Duration::from_millis(500), &anchor);
  stopped_inside(&logs, walked);
  env.replace_setting("shutdown_seconds = 1", "shutdown_seconds = 45");
  let mut all = local;
  all.extend(anchor);
  resume_held(&env, &all);
}

#[test]
// 50,000 kind 5 events in one second, which the store already recorded from another source: the
// pages cannot get below that second, so the walk compares it by NEG, which reports 49,500 missing
// (the first page recorded 500), and the writer resolves them in one request. A stop must not
// wait for it.
fn sigterm_while_the_writer_resolves_a_large_difference() {
  // The relay counts and negotiates the second in one window.
  let mut env = Fixture::new(1, 100_000, 100_000);
  let second = env.now - 400 * DAY;
  let events = preload(&env, 50_000, "local-spool", |_| second);
  assert!(spool_drained(&env.data));
  env.a.relay.import(&events, true);
  let bound = Duration::from_secs(1);
  env.settings("shutdown_seconds = 1");
  let mark = env.a.proxy.mark();
  let options = json!({"query_timeout_seconds": 60});
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], options.clone());
  // The NEG of the second is done: the Resolve of its difference follows.
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-CLOSE", Request) && f.sent.is_some());
  let difference =
    |f: &Value| f["request"] == "resolve" && f["source"] == A && f["ids"] == events.len() - 500;
  ingest.logged(0, "writer_request_started", difference);
  let logs = stop_cleanly(&env, ingest, bound + Duration::from_millis(500), &events);
  stopped_inside(&logs, difference);
  assert_eq!(
    deletions(&env, A).len(),
    500,
    "only the first page: nothing was resolved or fetched"
  );

  // Resume: every one of them is fetched from A by ID (schema 2 keeps no original to reload)
  // and recorded for A.
  env.replace_setting("shutdown_seconds = 1", "shutdown_seconds = 45");
  let mut resumed = env.start(&[(A, &env.a, 100_000, 100)], options);
  let open = resumed.logged(0, "meta_open_finished", |_| true);
  assert_eq!(
    open["repaired"], false,
    "the stop closed the metadata cleanly"
  );
  let started = Instant::now();
  // Far longer than the usual wait: a debug build judges and commits every event again.
  while !resumed.log_contains("kind5_bootstrap_finished") {
    assert!(
      started.elapsed() < Duration::from_secs(900),
      "the resumed history check did not finish"
    );
    thread::sleep(Duration::from_millis(500));
  }
  assert_eq!(deletions(&env, A), ids(&events));
}

/// Start again after a stop in a large walked range and let the check finish (a debug build reads
/// the walked range again).
fn resume_held(env: &Fixture, all: &[Event]) {
  let mut resumed = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds": 60}),
  );
  let open = resumed.logged(0, "meta_open_finished", |_| true);
  assert_eq!(open["repaired"], false);
  let started = Instant::now();
  while !resumed.log_contains("kind5_bootstrap_finished") {
    assert!(
      started.elapsed() < Duration::from_secs(900),
      "the resumed history check did not finish"
    );
    thread::sleep(Duration::from_millis(500));
  }
  ready(&mut resumed, A);
  assert_eq!(deletions(env, A), ids(all));
}

#[test]
// Two sources; B's live subscription is held, so the startup fence stays closed and A's live
// notes are staged. When B is released, A drains its staged notes at one event per second, and
// the stop lands in that drain. It is a stop, not a blocked startup.
fn sigterm_during_the_startup_staging_drain() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let hold_b = b.proxy.hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let signer = Signer::new(7);
  let notes: Vec<_> = (0..12)
    .map(|n| signer.event(1, env.now - 5, n, vec![]))
    .collect();
  let mut ingest = env.start(&[(A, &env.a, 1, 100), (B, b, 1000, 100)], json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && f.body[1] == "live");
  env.a.proxy.seen(0, |f| {
    is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
  });
  let mut writer = env.a.relay.socket();
  for note in &notes {
    Relay::publish(&mut writer, note);
  }
  // Give the live lane time to stage them behind the closed fence.
  thread::sleep(Duration::from_millis(500));
  drop(hold_b);
  ingest.logged(0, "source_rate_limited", |f| {
    f["source"] == A && f["budget"] == "events"
  });
  let (status, took) = ingest.stop();
  let logs = ingest.logs();
  assert_eq!(status.code(), Some(0), "{logs:#?}");
  assert!(took < BOUND, "stopped after {took:?}");
  assert!(logs.iter().any(|f| f["phase"] == "shutdown_finished"));
  assert!(!logs.iter().any(|f| f["phase"] == "shutdown_timeout"));
  assert!(
    !logs.iter().any(|f| f["phase"] == "startup_staging_blocked"),
    "a stop during the drain is not a blocked startup: {logs:#?}"
  );

  // Resume: the metadata opens without repair and every note arrives.
  let mut resumed = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  let open = resumed.logged(0, "meta_open_finished", |_| true);
  assert_eq!(
    open["repaired"], false,
    "the stop closed the metadata cleanly"
  );
  for note in &notes {
    env.has(note, A);
  }
  assert!(
    !resumed
      .logs()
      .iter()
      .any(|f| f["phase"] == "startup_staging_blocked")
  );
}
