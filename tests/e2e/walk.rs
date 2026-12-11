//! The first fetch of the kind 5 history: newest first by
//! `REQ {kinds:[5], until, limit}`, one durable cursor in `k5_history`, a one-second NEG for a page
//! that makes no progress, the end only on an empty answer, and a NEG re-check of the walked range
//! before a restarted walk goes on. The startup fence is the one it always was.

use super::*;
use fixture::{history_page, recorded_kind5};

/// `count` kind 5 events at `time`, each deleting its own dummy target.
fn burst(signer: &Signer, time: u64, from: usize, count: usize) -> Vec<Event> {
  (from..from + count)
    .map(|n| {
      let target = format!("{:064x}", (n as u128) << 32 | 0x77);
      signer.event(5, time, n, vec![vec!["e".into(), target]])
    })
    .collect()
}

/// `count` kind 5 events, one every `step` seconds from `start`.
fn spread(signer: &Signer, start: u64, step: u64, from: usize, count: usize) -> Vec<Event> {
  (0..count)
    .flat_map(|n| burst(signer, start + n as u64 * step, from + n, 1))
    .collect()
}

fn delete_for(signer: &Signer, victim: &Event, time: u64, nonce: usize) -> Event {
  signer.event(5, time, nonce, vec![vec!["e".into(), victim.id.to_hex()]])
}

fn assert_never_published(env: &Fixture, victims: &[Event]) {
  for n in 0..=env.current_generation().unwrap() {
    let snapshot = env.generation(n).unwrap();
    for victim in victims {
      assert!(
        snapshot.document(victim.id).is_none(),
        "deleted post was published in generation {n}"
      );
    }
  }
}

fn finished(ingest: &mut Ingest) -> Value {
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A)
}

fn recorded(env: &Fixture) -> BTreeSet<EventId> {
  recorded_kind5(&env.meta_copy().read().unwrap(), A)
}

fn cursor(env: &Fixture) -> argus_meta::Kind5History {
  env
    .meta_copy()
    .read()
    .unwrap()
    .kind5_history(&Sensitive::new(A.into()))
    .unwrap()
}

/// The cursor never runs ahead of its rows: every relay kind 5 newer than `low` is recorded.
fn assert_cursor_behind_rows(env: &Fixture, relay: &[Event]) -> Option<u64> {
  let history = cursor(env);
  assert!(!history.done, "a walk that was stopped is never done");
  let held = recorded(env);
  if let Some(low) = history.low {
    let ahead: Vec<_> = relay
      .iter()
      .filter(|event| event.created_at > low && !held.contains(&event.id))
      .map(|event| event.created_at)
      .collect();
    assert!(
      ahead.is_empty(),
      "cursor {low} ran ahead of rows at {ahead:?}"
    );
  }
  history.low
}

fn page_requests(frames: &[Frame]) -> Vec<&Frame> {
  frames
    .iter()
    .filter(|f| f.direction == Request && f.sent.is_some() && history_page(&f.body))
    .collect()
}

/// The answer to one page request: EVENT frames before its EOSE.
fn page_events(frames: &[Frame], request: &Frame) -> usize {
  frames
    .iter()
    .filter(|f| wire::reply_to(f, request, "EVENT") && f.sent.is_some())
    .count()
}

/// The kind 5 windows the history compared by NEG (`window_checked` of its `bootstrap` runs). The
/// ordinary reconnect window after the fence opens is not part of the history.
fn kind5_windows(ingest: &Ingest) -> Vec<(u64, u64)> {
  ingest
    .logs()
    .into_iter()
    .filter(|f| f["phase"] == "window_checked" && f["trigger"] == "bootstrap" && f["kind"] == 5)
    .map(|f| (f["since"].as_u64().unwrap(), f["until"].as_u64().unwrap()))
    .collect()
}

/// `COUNT {kinds:[5], until}` requests of the walk (the end check): no `since`, unlike the COUNT of
/// a reconciliation window.
fn history_counts(frames: &[Frame]) -> Vec<&Frame> {
  frames
    .iter()
    .filter(|f| {
      is(f, "COUNT", Request)
        && f.sent.is_some()
        && f.body[2]["kinds"] == json!([5])
        && f.body[2].get("since").is_none()
    })
    .collect()
}

/// Start, let the walk run until a page matching `hold` is asked, and stop it cleanly with every
/// cursor sent so far committed. Returns the cursor.
fn walk_until(
  env: &Fixture,
  relay: &[Event],
  options: Value,
  hold: impl Fn(&Value) -> bool + Send + 'static,
) -> u64 {
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| history_page(f) && hold(f));
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], options);
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.barrier();
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  drop(gate);
  assert_cursor_behind_rows(env, relay).expect("part of the history walked")
}

/// `window_split` lines of the history's kind 5 NEG windows (the runs whose windows are checked
/// with trigger `bootstrap`; a split line names no trigger).
fn kind5_splits(ingest: &Ingest) -> Vec<Value> {
  let logs = ingest.logs();
  let runs: BTreeSet<_> = logs
    .iter()
    .filter(|f| f["phase"] == "window_checked" && f["trigger"] == "bootstrap")
    .map(|f| f["run"].clone().to_string())
    .collect();
  logs
    .into_iter()
    .filter(|f| {
      f["phase"] == "window_split" && f["kind"] == 5 && runs.contains(&f["run"].to_string())
    })
    .collect()
}

fn progress(ingest: &Ingest) -> Vec<Value> {
  ingest
    .logs()
    .into_iter()
    .filter(|f| f["phase"] == "history_progress" && f["source"] == A)
    .collect()
}

#[test]
// P6: 501 and 1,200 kind 5 events in one second each, between seconds of three. A full page that
// makes no progress hands its second to NEG, which has no page limit.
fn the_walk_reads_bursts_of_501_and_1200_in_one_second() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let mut events = spread(&signer, base, 5, 0, 600);
  let (first, second) = (base + 1003, base + 2001);
  events.extend(burst(&signer, first, 1000, 501));
  events.extend(burst(&signer, second, 2000, 1200));
  env.a.relay.import(&events, true);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  let boot = finished(&mut ingest);
  ready(&mut ingest, A);
  assert_eq!(recorded(&env), ids(&events), "difference 0");

  let frames = env.a.proxy.frames();
  let windows = kind5_windows(&ingest);
  for at in [first, second] {
    assert!(
      windows.contains(&(at, at)),
      "second {at} by NEG: {windows:?}"
    );
  }
  assert!(
    windows.iter().all(|(since, until)| since == until),
    "a fresh walk has no window wider than one second: {windows:?}"
  );
  let pages = page_requests(&frames);
  assert!(pages.iter().all(|f| f.body[2]["limit"] == 500));
  assert!(
    pages[0].body[2]["until"].is_null(),
    "the first page has no until"
  );
  // 2,301 events at 500 a page, the bursts re-read once each, plus the end.
  assert!(
    (5..=12).contains(&pages.len()),
    "{} page requests",
    pages.len()
  );
  assert_eq!(boot["pages"], pages.len());
  let lines = progress(&ingest);
  assert_eq!(lines.len(), pages.len());
  for line in &lines {
    for field in ["id", "ids", "content", "pubkey", "npub"] {
      assert!(line.get(field).is_none(), "{line}");
    }
  }
  // Each burst is read once in full pages and its rest by NEG; the boundary seconds are read twice.
  let read: u64 = lines.iter().map(|f| f["events"].as_u64().unwrap()).sum();
  let again: u64 = lines
    .iter()
    .map(|f| f["duplicates"].as_u64().unwrap())
    .sum();
  assert!(read < events.len() as u64, "{read}");
  assert!(again > 0, "{lines:#?}");
}

/// P6: `kill -9` at one commit of the walk, then a restart that must end with the relay's kind 5 set
/// and `k5_seen` equal. Pages of 500 span several batches of 100 events, so the rows of a page and
/// its cursor commit apart.
fn kill_and_resume(phase: &str, cause: &str) {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("batch_events = 100");
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let mut events = spread(&signer, base, 3, 0, 900);
  events.extend(burst(&signer, base + 1501, 1000, 501));
  events.extend(burst(&signer, base + 2401, 2000, 1200));
  env.a.relay.import(&events, true);
  let gate = env.a.proxy.hold(Request, history_page);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.send(json!({"op": "arm_checkpoint", "phase": phase, "cause": cause, "source": A}));
  drop(gate);
  ingest.logged(0, phase, |f| f["message"] == "test checkpoint");
  ingest.kill();
  let low = assert_cursor_behind_rows(&env, &events);
  if cause == "history" {
    assert_eq!(low.is_some(), phase == "after_redb", "{phase}: {low:?}");
  }

  let mut resumed = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  finished(&mut resumed);
  ready(&mut resumed, A);
  assert_eq!(
    recorded(&env),
    ids(&events),
    "difference 0 after {phase}/{cause}"
  );
}

#[test]
fn kill_before_the_first_page_rows_commit() {
  kill_and_resume("before_redb", "catchup");
}

#[test]
fn kill_after_page_rows_commit_before_their_cursor() {
  kill_and_resume("after_redb", "catchup");
}

#[test]
fn kill_before_the_cursor_commit() {
  kill_and_resume("before_redb", "history");
}

#[test]
fn kill_after_the_cursor_commit() {
  kill_and_resume("after_redb", "history");
}

#[test]
// P7: while the walk runs, kind 5 events with an old created_at reach the relay on both sides of
// the cursor: one in the part already walked (only the live subscription can bring it), one below
// the cursor (the walk reaches it). Both are applied before the fence opens.
fn old_kind5_stored_during_the_walk_on_both_sides_of_the_cursor() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let events = spread(&signer, base, 10, 0, 1500);
  env.a.relay.import(&events, true);
  let victims: Vec<_> = (0..2)
    .map(|n| signer.event(1, env.now - 5, 5000 + n, vec![]))
    .collect();
  let spool = env.spool(&[
    env.sourced(&victims[0], "local-spool", env.now),
    env.sourced(&victims[1], "local-spool", env.now),
  ]);
  // Hold the walk once it is below the middle of the history.
  let middle = base + 750 * 10;
  let gate = env.a.proxy.hold(Request, move |f| {
    history_page(f) && f[2]["until"].as_u64().is_some_and(|until| until < middle)
  });
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  let held = env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  let until = held.body[2]["until"].as_u64().unwrap();
  let ahead = delete_for(&signer, &victims[0], until + 15, 6000);
  let behind = delete_for(&signer, &victims[1], base + 15, 6001);
  let mut writer = env.a.relay.socket();
  Relay::publish(&mut writer, &ahead);
  Relay::publish(&mut writer, &behind);
  ingest.barrier();
  assert!(spool.exists(), "the fence is closed while the walk runs");
  drop(gate);
  finished(&mut ingest);
  ready(&mut ingest, A);
  wait("spool released", || (!spool.exists()).then_some(()));
  let mut all = events.clone();
  all.extend([ahead, behind]);
  assert_eq!(recorded(&env), ids(&all));
  assert_never_published(&env, &victims);
}

#[test]
// P8: stopped half way, the relay receives an old kind 5 inside the walked range while Argus is
// down. The next start compares the walked range by NEG before the walk goes on, so the deletion
// is applied before the fence opens and its target is never published.
fn a_restart_rechecks_the_walked_range_before_the_walk_goes_on() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let events = spread(&signer, base, 10, 0, 1500);
  env.a.relay.import(&events, true);
  let middle = base + 750 * 10;
  let gate = env.a.proxy.hold(Request, move |f| {
    history_page(f) && f[2]["until"].as_u64().is_some_and(|until| until < middle)
  });
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  // Every cursor sent so far is committed.
  ingest.barrier();
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  drop(gate);
  let low = assert_cursor_behind_rows(&env, &events).expect("half the history walked");
  assert!((base..middle).contains(&low), "{low}");

  let victim = signer.event(1, env.now - 5, 9000, vec![]);
  let late = delete_for(&signer, &victim, low + 25, 9001);
  env.a.relay.import(std::slice::from_ref(&late), true);
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mark = env.a.proxy.mark();
  let mut resumed = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  finished(&mut resumed);
  ready(&mut resumed, A);
  wait("spool released", || (!spool.exists()).then_some(()));
  let frames = env.a.proxy.frames();
  let recheck = frames[mark..]
    .iter()
    .position(|f| {
      is(f, "NEG-OPEN", Request) && f.body[2]["kinds"] == json!([5]) && f.body[2]["since"] == low
    })
    .expect("the walked range was compared by NEG");
  let first_page = frames[mark..]
    .iter()
    .position(|f| f.direction == Request && history_page(&f.body))
    .unwrap();
  assert!(
    recheck < first_page,
    "the re-check comes before the walk goes on"
  );
  assert_eq!(
    frames[mark..][first_page].body[2]["until"],
    low,
    "the walk goes on from its cursor"
  );
  let mut all = events.clone();
  all.push(late);
  assert_eq!(recorded(&env), ids(&all));
  assert_never_published(&env, &[victim]);
}

#[test]
// P9: two sources. Nothing is indexed or published before the history of every source is done;
// a deletion in the history of the slower source blocks a post the faster source serves live.
fn the_fence_waits_for_the_history_of_every_source() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let survivor = signer.event(1, env.now - 10, 1, vec![]);
  let mut history_b = spread(&signer, base, 7, 100, 700);
  history_b.push(delete_for(&signer, &victim, base + 3, 2));
  b.relay.import(&history_b, true);
  env
    .a
    .relay
    .import(&spread(&signer, base, 11, 2000, 600), true);
  let held = b.proxy.hold(Request, history_page);
  let from_spool = signer.event(1, env.now - 3, 3, vec![]);
  let spool = env.spool(&[env.sourced(&from_spool, "local-spool", env.now)]);
  let mut ingest = env.start(
    &[(A, &env.a, 100_000, 100), (B, b, 100_000, 100)],
    json!({}),
  );
  b.proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  finished(&mut ingest);
  let mut writer = env.a.relay.socket();
  Relay::publish(&mut writer, &victim);
  Relay::publish(&mut writer, &survivor);
  ingest.barrier();
  assert!(spool.exists(), "the spool waits for every history");
  assert!(
    env
      .snapshot()
      .is_none_or(|s| s.document(survivor.id).is_none())
  );
  drop(held);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == B);
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  env.has(&survivor, A);
  env.has(&from_spool, "local-spool");
  assert_never_published(&env, &[victim]);
  assert_eq!(
    recorded_kind5(&env.meta_copy().read().unwrap(), B),
    ids(&history_b)
  );
}

#[test]
// End of the walk: a relay that answers fewer events than asked (here 100 of 500) is
// not at its end. Only an empty answer below the oldest second ends the walk.
fn a_relay_capped_below_the_limit_is_walked_to_the_end() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 100, None);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let mut events = spread(&signer, base, 4, 0, 450);
  events.extend(burst(&signer, base + 901, 1000, 150));
  env.a.relay.import(&events, true);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  finished(&mut ingest);
  ready(&mut ingest, A);
  assert_eq!(recorded(&env), ids(&events));
  let frames = env.a.proxy.frames();
  let pages = page_requests(&frames);
  assert!(pages.iter().all(|f| f.body[2]["limit"] == 500));
  assert!(
    pages.len() >= 6,
    "{} pages for 600 events at 100",
    pages.len()
  );
  let last = pages.last().unwrap();
  assert_eq!(
    page_events(&frames, last),
    0,
    "the walk ends on an empty answer"
  );
  let before = &pages[pages.len() - 2];
  assert!(page_events(&frames, before) > 0);
  assert!(
    last.body[2]["until"].as_u64() < before.body[2]["until"].as_u64(),
    "the empty answer is below the last second read"
  );
  assert!(kind5_windows(&ingest).contains(&(base + 901, base + 901)));
}

#[test]
// A page holding an event Argus cannot decode on every delivery, its exact-ID copy included (as
// the content-null kind 5 of a production relay): the frame is counted, fetched by exact ID once,
// isolated there and its readable created_at still moves the cursor; the walk is never
// failed as a whole and never stalls on it.
fn a_malformed_event_in_a_page_moves_the_cursor() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let events = spread(&signer, base, 10, 0, 30);
  let oldest = events[0].clone();
  env.a.relay.import(&events, true);
  env.a.proxy.corrupt(oldest.id);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  finished(&mut ingest);
  ready(&mut ingest, A);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["frames"], 30);
  assert_eq!(lines[0]["events"], 29);
  assert_eq!(lines[0]["malformed"], 1);
  assert_eq!(
    lines[0]["oldest"], oldest.created_at,
    "the undecodable frame moved the cursor"
  );
  assert_eq!(lines[0]["refetched"], 0);
  assert_eq!(lines[0]["isolated"], 1);
  assert_eq!(exact_id_requests(&env, oldest.id), 1, "one exact-ID fetch");
  assert!(
    env
      .meta_copy()
      .read()
      .unwrap()
      .invalid(oldest.id, &Sensitive::new(A.into()), env.now)
      .unwrap()
      .is_some(),
    "isolated after the exact-ID copy was malformed too"
  );
  assert_eq!(recorded(&env), ids(&events[1..]));
  assert!(
    env.metrics().lines().any(
      |line| line.starts_with("argus_relay_malformed_events_total")
        && line.contains(A)
        && !line.ends_with(" 0")
    ),
    "the frame was counted"
  );
}

#[test]
// An undecodable frame in the boundary second is read by two pages: it is counted (and isolated)
// once, and its second read is a duplicate like any other.
fn a_malformed_event_at_a_page_boundary_counts_once() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let events = spread(&signer, env.now - 30 * DAY, 10, 0, 600);
  // The oldest event of the first page of 500, which the second page reads again.
  let boundary = events[100].clone();
  env.a.relay.import(&events, true);
  env.a.proxy.corrupt(boundary.id);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  let done = finished(&mut ingest);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["malformed"], 1);
  assert_eq!(lines[0]["oldest"], boundary.created_at);
  assert_eq!(lines[1]["until"], boundary.created_at);
  assert_eq!(
    lines[1]["malformed"], 0,
    "the second read is not counted again"
  );
  assert_eq!(lines[1]["duplicates"], 1);
  assert_eq!(done["malformed"], 1);
  assert_eq!(
    exact_id_requests(&env, boundary.id),
    1,
    "fetched by exact ID once"
  );
  let mut held = events.clone();
  held.remove(100);
  assert_eq!(recorded(&env), ids(&held));
}

#[test]
// An empty relay: one page, an empty answer, one COUNT that agrees, done. No NEG.
fn an_empty_relay_ends_the_walk_with_one_page() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  finished(&mut ingest);
  ready(&mut ingest, A);
  let frames = env.a.proxy.frames();
  let pages = page_requests(&frames);
  assert_eq!(pages.len(), 1);
  assert!(pages[0].body[2]["until"].is_null());
  assert_eq!(page_events(&frames, pages[0]), 0);
  let counts = history_counts(&frames);
  assert_eq!(counts.len(), 1, "one COUNT confirms the end");
  assert!(counts[0].body[2]["until"].is_null() && counts[0].body[2]["since"].is_null());
  assert!(kind5_windows(&ingest).is_empty());
  assert!(cursor(&env).done);
  assert!(recorded(&env).is_empty());
}

#[test]
// P8 with many re-check windows: about 1,000 walked rows cut into windows of 100. While
// Argus is down the relay receives old kind 5 events in the oldest and in a middle window of the
// walked range; both are applied before the fence opens. (Comparing only the newest window
// misses them.)
fn a_restart_rechecks_every_window_of_the_walked_range() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 30 * DAY;
  let events = spread(&signer, base, 10, 0, 2000);
  env.a.relay.import(&events, true);
  let options = json!({"recheck_rows": 100});
  // Hold the first page below the middle of the history: about 1,000 rows are walked.
  let middle = base + 10_015;
  let low = walk_until(&env, &events, options.clone(), move |f| {
    f[2]["until"].as_u64().is_some_and(|until| until < middle)
  });
  let top = events.iter().map(|e| e.created_at).max().unwrap();
  let walked = events.iter().filter(|e| e.created_at >= low).count();
  assert!((900..1200).contains(&walked), "{walked}");

  let victims: Vec<_> = (0..2)
    .map(|n| signer.event(1, env.now - 5, 9000 + n, vec![]))
    .collect();
  let late = [
    delete_for(&signer, &victims[0], low + 25, 9100),
    delete_for(&signer, &victims[1], low + (top - low) / 2 + 5, 9101),
  ];
  env.a.relay.import(&late, true);
  let spool = env.spool(
    &victims
      .iter()
      .map(|victim| env.sourced(victim, "local-spool", env.now))
      .collect::<Vec<_>>(),
  );
  let mark = env.a.proxy.mark();
  let mut resumed = env.start(&[(A, &env.a, 100_000, 100)], options);
  finished(&mut resumed);
  ready(&mut resumed, A);
  wait("spool released", || (!spool.exists()).then_some(()));
  let mut all = events.clone();
  all.extend(late.clone());
  assert_eq!(
    recorded(&env),
    ids(&all),
    "both late deletions are recorded"
  );
  assert_never_published(&env, &victims);
  let windows: Vec<_> = kind5_windows(&resumed)
    .into_iter()
    .filter(|(since, _)| *since >= low)
    .collect();
  assert!(windows.len() >= 10, "{windows:?}");
  // The two late deletions sit in different windows, neither of them the newest.
  let holding = |at: u64| {
    windows
      .iter()
      .position(|(since, until)| (*since..=*until).contains(&at))
  };
  let (oldest, middle) = (holding(late[0].created_at), holding(late[1].created_at));
  assert!(oldest.is_some() && middle.is_some() && oldest != middle);
  let first_page = env.a.proxy.frames()[mark..]
    .iter()
    .find(|f| f.direction == Request && history_page(&f.body))
    .unwrap()
    .body[2]["until"]
    .clone();
  assert_eq!(first_page, low, "the walk goes on from its cursor");
}

#[test]
// A re-check window that does not finish (here: its split budget runs out) is retried on the same
// startup subscription, from the unfinished part, not the whole range again (the
// test of the unfinished split in the same subscription, for the re-check).
fn an_unfinished_recheck_window_is_retried_on_the_same_subscription() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let events = spread(&signer, env.now - 20 * DAY, 3 * DAY, 0, 6);
  env.a.relay.import(&events, true);
  // The first page reads all six; the page at their oldest second is held.
  let low = walk_until(&env, &events, json!({}), |f| f[2]["until"].is_u64());
  assert_eq!(low, events[0].created_at);

  let mark = env.a.proxy.mark();
  let mut resumed = env.start(
    &[(A, &env.a, 100_000, 100)],
    json!({"count_threshold": 1, "max_window_splits": 1}),
  );
  let first = resumed.logged(0, "window_incomplete", |f| {
    f["kind"] == 5 && f["reason"] == "split_budget"
  });
  let unfinished = first["until"].as_u64().unwrap();
  assert!(first["since"].as_u64().unwrap() >= low && unfinished < env.now + 3600);
  let outcome = resumed.finished(&first["run"]);
  assert_eq!(outcome["outcome"], "incomplete");
  let logs = resumed.logs();
  let after = logs.iter().position(|f| f == &outcome).unwrap();
  let retried = resumed.logged(after + 1, "window_split", |f| f["kind"] == 5);
  assert!(
    retried["until"].as_u64().unwrap() <= unfinished,
    "the retry scanned the whole range again: {} > {unfinished}",
    retried["until"]
  );
  // (Not `source_ready`: with these options the ordinary reconnect window after the fence never
  // completes either.)
  finished(&mut resumed);
  let frames = &env.a.proxy.frames()[mark..];
  assert_eq!(
    frames
      .iter()
      .filter(|f| is(f, "REQ", Request) && f.body[1] == "kind5-startup")
      .count(),
    1,
    "one startup subscription"
  );
  // The whole data window [low, now + margin] (not a child of it, which ends before now).
  let data_window = frames
    .iter()
    .filter(|f| {
      is(f, "COUNT", Request)
        && f.body[2]["kinds"] == json!([5])
        && f.body[2]["since"] == low
        && f.body[2]["until"]
          .as_u64()
          .is_some_and(|until| until >= env.now)
    })
    .count();
  assert_eq!(data_window, 1, "the whole re-check range is counted once");
  assert_eq!(recorded(&env), ids(&events));
}

#[test]
// The re-check's data window ends at now plus a margin: 750 walked rows against a COUNT
// threshold of 500 split once or twice, not about 40 times as a window ending at u64::MAX does.
fn a_large_recheck_window_splits_within_real_time() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let events = spread(&signer, env.now - 3600 - 750 * 60, 60, 0, 750);
  env.a.relay.import(&events, true);
  let oldest = events[0].created_at;
  // Pages of 500 and 251; the page at the oldest second is held, so all 750 rows are walked.
  let low = walk_until(&env, &events, json!({}), move |f| f[2]["until"] == oldest);
  assert_eq!(low, oldest);
  let mut resumed = env.start(
    &[(A, &env.a, 100_000, 100)],
    json!({"count_threshold": 500}),
  );
  finished(&mut resumed);
  let splits = kind5_splits(&resumed);
  assert!(
    (1..=2).contains(&splits.len()),
    "{} splits: {splits:?}",
    splits.len()
  );
  // The rest of time is its own window, after the data window's end.
  let windows = kind5_windows(&resumed);
  let edge = windows
    .iter()
    .find(|(_, until)| *until == u64::MAX)
    .expect("a window up to u64::MAX")
    .0;
  assert!(edge > env.now && edge <= env.now + 3600, "{edge}");
  assert_eq!(recorded(&env), ids(&events));
}

/// A spool victim and its deletion on a relay that answers every page with a bare EOSE (its REQ
/// cap is 0); with `count`, its COUNT answers are replaced by that answer. The walk must refuse
/// the end with `reason` at least twice, and the fence stays closed.
fn bare_eose_refused(count: Option<fn(&Value) -> Value>, reason: &str) {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 0, None);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 5, 0, vec![]);
  let deletion = delete_for(&signer, &victim, env.now - 40 * DAY, 1);
  env.a.relay.import(std::slice::from_ref(&deletion), true);
  if let Some(count) = count {
    for _ in 0..40 {
      env
        .a
        .proxy
        .fault(Response, |f| f[0] == "COUNT", Action::Replace(count));
    }
  }
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.relay_ingest();
  // The empty page is asked again, and again refused as the end.
  wait("two refused ends, or the end", || {
    ingest.assert_running();
    let logs = ingest.logs();
    let refused = logs
      .iter()
      .filter(|f| f["phase"] == "history_page_failed" && f["reason"] == reason)
      .count();
    (refused >= 2
      || logs
        .iter()
        .any(|f| f["phase"] == "kind5_bootstrap_finished"))
    .then_some(())
  });
  ingest.barrier();
  assert!(
    !ingest.log_contains("kind5_bootstrap_finished"),
    "the walk ended on a COUNT refused as {reason}"
  );
  assert!(spool.exists(), "the fence keeps the spool gated");
  let counts = history_counts(&env.a.proxy.frames())
    .into_iter()
    .map(|f| f.body[2].clone())
    .collect::<Vec<_>>();
  assert!(
    counts.iter().all(|filter| filter["until"].is_null()),
    "no cursor yet: {counts:?}"
  );
  ingest.kill();
  assert!(!cursor(&env).done);
  assert_never_published(&env, &[victim]);
}

#[test]
// A relay that answers every page with a bare EOSE while it holds kind
// 5 events does not end the walk: the COUNT at the cursor is not 0, so the page is asked again and
// the fence stays closed.
fn a_bare_eose_relay_never_opens_the_fence() {
  bare_eose_refused(None, "history_count_nonzero");
}

#[test]
// The same relay when its COUNT says `{count: 0, approximate: true}`. An estimate of
// zero is not a proof of zero: only an exact zero ends the walk, as an ordinary reconciliation
// window already requires (reconcile.rs, `count_limited`).
fn an_approximate_zero_count_never_opens_the_fence() {
  bare_eose_refused(
    Some(|f| json!(["COUNT", f[1], {"count": 0, "approximate": true}])),
    "history_count_approximate",
  );
}

#[test]
// A COUNT of `{count: 0, limited: true}` is no proof either.
fn a_limited_zero_count_never_opens_the_fence() {
  bare_eose_refused(
    Some(|f| json!(["COUNT", f[1], {"count": 0, "limited": true}])),
    "history_count_approximate",
  );
}

/// A relay holding an older deletion and a newer deletion of a spool victim, where `corrupt` makes
/// page answers carry the newer deletion as a frame the walk cannot decode (the proxy's `action`
/// names it). Returns the fixture, the running ingest after the walk finished, the newer deletion
/// and the victim.
fn corrupted_newer_deletion(
  corrupt: impl FnOnce(&Fixture, &Event),
  action: &str,
) -> (Fixture, Ingest, Event, Event) {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 5, 0, vec![]);
  let older = burst(&signer, env.now - 30 * DAY, 0, 1).remove(0);
  let newer = delete_for(&signer, &victim, env.now - 20 * DAY, 1);
  env.a.relay.import(&[older.clone(), newer.clone()], true);
  corrupt(&env, &newer);
  env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.relay_ingest();
  finished(&mut ingest);
  assert!(
    env.a.proxy.frames().iter().any(|f| f.action == action
      && is(f, "EVENT", Response)
      && f.body[1].as_str().is_some_and(|s| s.starts_with("page-"))),
    "a page carried the newer deletion {action}"
  );
  assert!(
    recorded(&env).contains(&newer.id),
    "the newer deletion is recorded before the fence opens"
  );
  (env, ingest, newer, victim)
}

/// The newer deletion with a `created_at` nobody can read on `rules` page answers.
fn untimed_newer_deletion(rules: usize) -> (Fixture, Ingest, Event, Event) {
  corrupted_newer_deletion(
    |env, newer| {
      let id = newer.id.to_hex();
      for _ in 0..rules {
        let id = id.clone();
        env.a.proxy.fault(
          Response,
          move |f| {
            f[0] == "EVENT"
              && f[1].as_str().is_some_and(|s| s.starts_with("page-"))
              && f[2]["id"] == id.as_str()
          },
          Action::Replace(|f| {
            let mut f = f.clone();
            f[2]["created_at"] = json!("soon");
            f
          }),
        );
      }
    },
    "replaced",
  )
}

fn assert_not_isolated(env: &Fixture, id: EventId) {
  assert!(
    env
      .meta_copy()
      .read()
      .unwrap()
      .invalid(id, &Sensitive::new(A.into()), env.now)
      .unwrap()
      .is_none(),
    "a frame whose valid copy can be read is never recorded as malformed"
  );
}

fn exact_id_requests(env: &Fixture, id: EventId) -> usize {
  env
    .a
    .proxy
    .frames()
    .iter()
    .filter(|f| {
      is(f, "REQ", Request) && f.sent.is_some() && f.body[2]["ids"] == json!([id.to_hex()])
    })
    .count()
}

#[test]
// The newer deletion arrives with `content: null` on every page read,
// its `created_at` readable, while its exact-ID copy is valid. A page never records `Invalid`: the
// walk fetches the frame by exact ID before the cursor moves and ingests the valid copy, so no
// rejection masks it in a later NEG.
fn a_frame_malformed_only_on_pages_is_fetched_by_id_before_the_cursor_moves() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| env.a.proxy.corrupt_on(newer.id, &["page-"]),
    "corrupted",
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert!(exact_id_requests(&env, newer.id) >= 1);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["refetched"], 1, "{lines:?}");
  assert_eq!(lines[0]["isolated"], 0, "{lines:?}");
  assert_never_published(&env, &[victim]);
}

#[test]
// I1 with one corrupted page delivery only: the same, when the relay serves the frame
// malformed once.
fn a_frame_malformed_on_one_page_delivery_is_fetched_by_id() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| {
      let id = newer.id.to_hex();
      env.a.proxy.fault(
        Response,
        move |f| {
          f[0] == "EVENT"
            && f[1].as_str().is_some_and(|s| s.starts_with("page-"))
            && f[2]["id"] == id.as_str()
        },
        Action::Corrupt,
      );
    },
    "corrupted",
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert_never_published(&env, &[victim]);
}

#[test]
// The newer deletion's `created_at` is unreadable on its first delivery only. The
// page's readable minimum (the older deletion) is below it, so moving the cursor there would skip
// it for good. The walk does not move past a page with an untimed frame until a NEG of
// `[oldest, until]` against `k5_seen` resolved it; its exact-ID fetch reads the valid copy.
fn an_untimed_frame_is_resolved_before_the_cursor_moves() {
  let (env, mut ingest, newer, victim) = untimed_newer_deletion(1);
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert_never_published(&env, &[victim]);
}

#[test]
// G1 when every page read keeps the `created_at` unreadable: the NEG of the page's range fetches
// the event by exact ID, which is no page, and records it. No in-memory hint or `Invalid` record of
// the page read masks that fetch.
fn an_untimed_frame_on_every_page_read_is_fetched_by_id() {
  let (env, mut ingest, newer, victim) = untimed_newer_deletion(20);
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "history_page_unresolved" && f["source"] == A),
    "the page range was compared by NEG"
  );
  assert_never_published(&env, &[victim]);
}

#[test]
// The walk's second end. A page all in second 0 hands that second to NEG, and
// nothing lies below second 0 (`created_at` is unsigned), so the complete NEG of `[0, 0]` is the
// proof of the end. No end COUNT is asked: `COUNT {kinds:[5], until: 0}` would count the very
// events of second 0, which the NEG has just compared.
fn a_walk_through_second_zero_ends_on_its_neg() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let mut events = burst(&signer, 0, 0, 3);
  events.extend(burst(&signer, 5, 3, 2));
  env.a.relay.import(&events, true);
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  let done = finished(&mut ingest);
  ready(&mut ingest, A);
  let lines = progress(&ingest);
  let last = lines.last().unwrap();
  assert_eq!(last["step"], "second");
  assert_eq!(last["until"], 0);
  assert!(last.get("next").is_none(), "the walk ended in second 0");
  assert_eq!(done["seconds"], 1);
  assert!(kind5_windows(&ingest).contains(&(0, 0)));
  assert!(
    history_counts(&env.a.proxy.frames()).is_empty(),
    "no end COUNT after the NEG of second 0"
  );
  assert!(cursor(&env).done);
  assert_eq!(recorded(&env), ids(&events));
}

#[test]
// A page whose every frame has a `created_at` nobody can read gives no cursor.
// The walk fails closed and asks the page again, with the same warn line and metric on each
// attempt and a wait that doubles from 250 ms.
fn an_all_untimed_page_fails_closed_with_backoff() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 5, 0, vec![]);
  let deletion = delete_for(&signer, &victim, env.now - 20 * DAY, 1);
  env.a.relay.import(std::slice::from_ref(&deletion), true);
  for _ in 0..40 {
    env.a.proxy.fault(
      Response,
      |f| f[0] == "EVENT" && f[1].as_str().is_some_and(|s| s.starts_with("page-")),
      Action::Replace(|f| {
        let mut f = f.clone();
        f[2]["created_at"] = json!("soon");
        f
      }),
    );
  }
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.relay_ingest();
  let failed = wait("three refused pages", || {
    ingest.assert_running();
    let failed: Vec<_> = ingest
      .logs()
      .into_iter()
      .filter(|f| f["phase"] == "history_page_failed")
      .collect();
    (failed.len() >= 3).then_some(failed)
  });
  for (n, line) in failed.iter().take(3).enumerate() {
    assert_eq!(line["reason"], "page_unreadable", "{line}");
    assert!(line["until"].is_null(), "{line}");
    assert_eq!(line["attempt"], n + 1, "{line}");
    assert_eq!(line["retry_ms"], 250 << n, "{line}");
  }
  // The metric counts each refusal.
  wait("the refusals counted", || {
    env
      .metrics()
      .lines()
      .find_map(|line| {
        line
          .strip_prefix(&format!(
            r#"argus_sync_incomplete_total{{reason="page_unreadable",source="{A}"}} "#
          ))?
          .parse::<u64>()
          .ok()
      })
      .filter(|count| *count >= 3)
  });
  ingest.barrier();
  assert!(!ingest.log_contains("kind5_bootstrap_finished"));
  assert!(spool.exists(), "the fence keeps the spool gated");
  ingest.kill();
  assert!(!cursor(&env).done);
  assert_never_published(&env, &[victim]);
}

#[test]
// I1 when the page frame's `created_at` is readable but wrong (corrupted to an older second): the
// frame decodes but fails the ID check, so the judge would record `Invalid` for its ID from it, and
// on a relay that caps pages at 2 the wrong time would be the page's oldest and move the cursor
// below the next deletion, which no page would read again. The walk checks each page event, and
// one that fails is fetched by exact ID like a malformed frame: the valid copy is ingested and its
// time places the frame, so the next page still reads that deletion.
fn a_wrong_time_on_a_malformed_frame_never_moves_the_cursor_past_unread_events() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 2, None);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 5, 0, vec![]);
  let newest = burst(&signer, env.now - 10 * DAY, 0, 1).remove(0);
  let middle = burst(&signer, env.now - 20 * DAY, 1, 1).remove(0);
  let deletion = delete_for(&signer, &victim, env.now - 30 * DAY, 2);
  env
    .a
    .relay
    .import(&[newest.clone(), middle, deletion.clone()], true);
  let id = newest.id.to_hex();
  for _ in 0..10 {
    let id = id.clone();
    env.a.proxy.fault(
      Response,
      move |f| {
        f[0] == "EVENT"
          && f[1].as_str().is_some_and(|s| s.starts_with("page-"))
          && f[2]["id"] == id.as_str()
      },
      Action::Replace(|f| {
        let mut f = f.clone();
        f[2]["created_at"] = json!(f[2]["created_at"].as_u64().unwrap() - 30 * DAY);
        f
      }),
    );
  }
  env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.relay_ingest();
  finished(&mut ingest);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["refetched"], 1, "{lines:?}");
  assert_eq!(
    lines[0]["oldest"],
    env.now - 20 * DAY,
    "the valid copy's time places the frame"
  );
  assert!(
    recorded(&env).contains(&deletion.id),
    "the deletion below the wrong time is recorded before the fence opens"
  );
  assert!(recorded(&env).contains(&newest.id));
  assert_not_isolated(&env, newest.id);
  ready(&mut ingest, A);
  ingest.barrier();
  assert_never_published(&env, &[victim]);
}

#[test]
// I1, the other side: a page event whose signature fails on every read, its exact-ID copy included.
// The walk fetches it by exact ID once, then hands the page copy to the judge, which rejects it
// (`Invalid`) as before; the cursor moves past it and the walk ends.
fn a_page_event_that_fails_its_check_on_every_read_is_rejected_as_before() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let events = spread(&signer, env.now - 30 * DAY, 10, 0, 3);
  let bad = events[1].clone();
  env.a.relay.import(&events, true);
  let id = bad.id.to_hex();
  for _ in 0..20 {
    let id = id.clone();
    env.a.proxy.fault(
      Response,
      move |f| f[0] == "EVENT" && f[2]["id"] == id.as_str(),
      Action::Replace(|f| {
        let mut f = f.clone();
        f[2]["sig"] = json!("00".repeat(64));
        f
      }),
    );
  }
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  let done = finished(&mut ingest);
  ready(&mut ingest, A);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["frames"], 3);
  assert_eq!(lines[0]["refetched"], 0, "{lines:?}");
  assert_eq!(lines[0]["isolated"], 1, "{lines:?}");
  assert_eq!(done["isolated"], 1);
  assert_eq!(exact_id_requests(&env, bad.id), 1, "one exact-ID fetch");
  let mut held = events.clone();
  held.remove(1);
  assert_eq!(recorded(&env), ids(&held));
  assert!(
    env
      .meta_copy()
      .read()
      .unwrap()
      .invalid(bad.id, &Sensitive::new(A.into()), env.now)
      .unwrap()
      .is_some(),
    "the judge rejected the page copy"
  );
}

// ---------------------------------------------------------------------------------------------
// One rule for every frame of a page. A page moves the cursor without a range NEG only when every
// frame is accounted for: a verified event (from the page or its delivered exact-ID copy), or a
// frame whose delivered exact-ID copy is bad too (isolated). Any other frame is unresolved: it
// never places the page, `[oldest, until]` is compared by NEG first, and no `Invalid` is recorded
// for it.
// ---------------------------------------------------------------------------------------------

/// `rules` page answers carrying `id` are changed by `action`.
fn page_fault(env: &Fixture, id: EventId, rules: usize, action: fn(&Value) -> Value) {
  let id = id.to_hex();
  for _ in 0..rules {
    let id = id.clone();
    env.a.proxy.fault(
      Response,
      move |f| {
        f[0] == "EVENT"
          && f[1].as_str().is_some_and(|s| s.starts_with("page-"))
          && f[2]["id"] == id.as_str()
      },
      Action::Replace(action),
    );
  }
}

/// `rules` exact-ID answers carrying `id` are dropped: the relay delivers no copy.
fn drop_exact(env: &Fixture, id: EventId, rules: usize) {
  let id = id.to_hex();
  for _ in 0..rules {
    let id = id.clone();
    env.a.proxy.fault(
      Response,
      move |f| {
        f[0] == "EVENT"
          && f[1].as_str().is_some_and(|s| s.starts_with("req-"))
          && f[2]["id"] == id.as_str()
      },
      Action::Drop,
    );
  }
}

fn isolated_id(env: &Fixture, id: EventId) -> bool {
  env
    .meta_copy()
    .read()
    .unwrap()
    .invalid(id, &Sensitive::new(A.into()), env.now)
    .unwrap()
    .is_some()
}

#[test]
// P1c: the newer deletion's content is changed on its first page delivery: the frame decodes but
// fails the ID check. Its valid exact-ID copy is ingested.
fn a_frame_that_fails_its_check_once_is_fetched_by_id() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| {
      page_fault(env, newer.id, 1, |f| {
        let mut f = f.clone();
        f[2]["content"] = json!("tampered");
        f
      })
    },
    "replaced",
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert_never_published(&env, &[victim]);
}

#[test]
// P6: the newer deletion's `id` is unreadable on its first page delivery, its `created_at` intact.
// The frame has no ID to fetch, so it is unresolved: the NEG of the page's range finds the real
// event by set difference before the cursor moves.
fn a_frame_with_an_unreadable_id_is_found_by_neg() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| {
      page_fault(env, newer.id, 1, |f| {
        let mut f = f.clone();
        f[2]["id"] = json!("zz");
        f
      })
    },
    "replaced",
  );
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "history_page_unresolved" && f["unresolved"] == 1),
    "the page range was compared by NEG"
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert_never_published(&env, &[victim]);
}

/// `id` with its first hex digit changed: a readable ID of no event.
fn flipped(id: EventId) -> EventId {
  let hex = id.to_hex();
  let first = if hex.starts_with('0') { "1" } else { "0" };
  format!("{first}{}", &hex[1..]).parse().unwrap()
}

#[test]
// P6b: one hex digit of the newer deletion's `id` changed on its first page delivery. The frame
// decodes and fails the ID check; the exact-ID fetch of that claimed ID returns nothing, so it is
// unresolved: no `Invalid` for the claimed ID, and the NEG finds the real event.
fn a_frame_with_a_wrong_id_is_found_by_neg() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| {
      page_fault(env, newer.id, 1, |f| {
        let mut f = f.clone();
        let id = f[2]["id"].as_str().unwrap().to_owned();
        let first = if id.starts_with('0') { "1" } else { "0" };
        f[2]["id"] = json!(format!("{first}{}", &id[1..]));
        f
      })
    },
    "replaced",
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert_not_isolated(&env, newer.id);
  assert!(
    !isolated_id(&env, flipped(newer.id)),
    "no rejection is recorded for a claimed ID with nothing behind it"
  );
  assert_never_published(&env, &[victim]);
}

#[test]
// P7, two faults: on a relay that caps pages at 2, the newest event's `created_at` is corrupted to
// an older readable second on page reads, and its exact-ID reply is missing. Its wrong time must
// not place the page: the cursor moves to the oldest verified time after a NEG of the range.
fn a_wrong_time_with_no_exact_id_copy_never_places_the_page() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 2, None);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 5, 0, vec![]);
  let newest = burst(&signer, env.now - 10 * DAY, 0, 1).remove(0);
  let middle = burst(&signer, env.now - 20 * DAY, 1, 1).remove(0);
  let deletion = delete_for(&signer, &victim, env.now - 30 * DAY, 2);
  env
    .a
    .relay
    .import(&[newest.clone(), middle, deletion.clone()], true);
  page_fault(&env, newest.id, 10, |f| {
    let mut f = f.clone();
    f[2]["created_at"] = json!(f[2]["created_at"].as_u64().unwrap() - 30 * DAY);
    f
  });
  // The page's exact-ID fetch and the first two NEG attempts get no copy; the NEG backs off
  // (250 ms, 500 ms) and completes on the third.
  drop_exact(&env, newest.id, 3);
  env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.relay_ingest();
  finished(&mut ingest);
  let lines = progress(&ingest);
  assert_eq!(lines[0]["oldest"], env.now - 20 * DAY, "{lines:?}");
  assert!(
    recorded(&env).contains(&deletion.id),
    "the deletion below the wrong time is recorded before the fence opens"
  );
  assert!(!isolated_id(&env, newest.id));
  ready(&mut ingest, A);
  ingest.barrier();
  assert_never_published(&env, &[victim]);
}

#[test]
// P9, two faults: `content: null` on page reads and no exact-ID reply. A missing copy is no proof
// that the stored copy is bad: no `Invalid`; the NEG of the range fetches the event once the relay
// delivers it, and the walk reads on below.
fn a_malformed_frame_with_no_exact_id_copy_is_not_isolated() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let older = burst(&signer, env.now - 30 * DAY, 0, 1).remove(0);
  let newer = burst(&signer, env.now - 20 * DAY, 1, 1).remove(0);
  let oldest = burst(&signer, env.now - 40 * DAY, 2, 1).remove(0);
  env
    .a
    .relay
    .import(&[older.clone(), newer.clone(), oldest.clone()], true);
  env.a.proxy.corrupt_on(newer.id, &["page-"]);
  // The page's exact-ID fetch and the first two NEG attempts get no copy; the NEG backs off
  // (250 ms, 500 ms) and completes on the third.
  drop_exact(&env, newer.id, 3);
  let mut ingest = env.relay_ingest();
  finished(&mut ingest);
  ready(&mut ingest, A);
  assert_eq!(recorded(&env), ids(&[older, newer.clone(), oldest]));
  assert!(
    !isolated_id(&env, newer.id),
    "no rejection for a missing copy"
  );
}

#[test]
// A history NEG that stays incomplete (here its exact-ID fetch gets no
// copy three times: `ids_missing`) is retried with the backoff of a page, 250 ms doubling, with a
// warn line and a metric on every retry, and the cursor moves only once it completes.
fn an_incomplete_history_neg_is_retried_with_backoff() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let older = burst(&signer, env.now - 30 * DAY, 0, 1).remove(0);
  let newer = burst(&signer, env.now - 20 * DAY, 1, 1).remove(0);
  env.a.relay.import(&[older.clone(), newer.clone()], true);
  // The page frame is unresolved: malformed, and its exact-ID copy is missing. The NEG of the
  // page's range then misses it three more times.
  env.a.proxy.corrupt_on(newer.id, &["page-"]);
  drop_exact(&env, newer.id, 4);
  let mut ingest = env.relay_ingest();
  finished(&mut ingest);
  assert_eq!(recorded(&env), ids(&[older, newer.clone()]));
  let retries: Vec<_> = ingest
    .logs()
    .into_iter()
    .filter(|f| f["phase"] == "history_neg_retry" && f["source"] == A)
    .collect();
  assert_eq!(retries.len(), 3, "{retries:?}");
  for (n, line) in retries.iter().enumerate() {
    assert_eq!(line["attempt"], n + 1, "{line}");
    assert_eq!(line["retry_ms"], 250 << n, "{line}");
    assert_eq!(line["since"], env.now - 30 * DAY, "{line}");
  }
  // The exact-ID requests of the NEG attempts are further and further apart.
  let at: Vec<_> = env
    .a
    .proxy
    .frames()
    .into_iter()
    .filter(|f| {
      is(f, "REQ", Request) && f.sent.is_some() && f.body[2]["ids"] == json!([newer.id.to_hex()])
    })
    .map(|f| f.at)
    .collect();
  assert_eq!(at.len(), 5, "the page's fetch and four NEG attempts");
  let gaps: Vec<_> = at[1..].windows(2).map(|w| w[1] - w[0]).collect();
  for (n, gap) in gaps.iter().enumerate() {
    assert!(
      *gap >= std::time::Duration::from_millis(250 << n),
      "gap {n} of {gaps:?}"
    );
  }
  wait("the retries counted", || {
    env
      .metrics()
      .lines()
      .find_map(|line| {
        line
          .strip_prefix(&format!(
            r#"argus_sync_incomplete_total{{reason="history_neg_incomplete",source="{A}"}} "#
          ))?
          .parse::<u64>()
          .ok()
      })
      .filter(|count| *count == 3)
  });
}

// ---------------------------------------------------------------------------------------------
// A delivered exact-ID copy whose content does not hash to the
// requested ID proves nothing about the stored event, so its frame is unresolved, as a missing
// copy is: `[oldest, until]` is compared by NEG before the cursor moves. A copy that is malformed
// or hashes to the ID with a bad signature still accounts for its frame under rule (b).
// ---------------------------------------------------------------------------------------------

/// The content changed after signing: the copy decodes but fails the ID check.
fn changed_content(frame: &Value) -> Value {
  let mut frame = frame.clone();
  frame[2]["content"] = json!("tampered");
  frame
}

#[test]
// Probe X4: the newer deletion's page frame and its exact-ID reply are each changed once. The
// reply does not hash to the requested ID, so the frame is unresolved: the page's range NEG fetches
// the deletion again and records it before the fence opens; the spool victim is never published.
fn a_frame_whose_exact_id_reply_fails_the_id_check_is_found_by_neg() {
  let (env, mut ingest, newer, victim) = corrupted_newer_deletion(
    |env, newer| {
      page_fault(env, newer.id, 1, changed_content);
      let id = newer.id.to_hex();
      env.a.proxy.fault(
        Response,
        move |f| {
          f[0] == "EVENT"
            && f[1].as_str().is_some_and(|s| s.starts_with("req-"))
            && f[2]["id"] == id.as_str()
        },
        Action::Replace(changed_content),
      );
    },
    "replaced",
  );
  ready(&mut ingest, A);
  ingest.barrier();
  assert!(!isolated_id(&env, newer.id));
  assert!(
    exact_id_requests(&env, newer.id) >= 2,
    "fetched again by the NEG"
  );
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "history_page_unresolved"),
    "the page's range was compared by NEG"
  );
  assert_never_published(&env, &[victim]);
}

#[test]
// A kind 5 the relay stores with content that never hashes to its ID, older than every other kind 5,
// so a page holds it alone with no accounted time. The walk still finishes: the copy's time only
// bounds a NEG, whose exact-ID fetch rejects it and completes. No row is recorded for it.
fn a_stored_kind5_that_never_hashes_to_its_id_does_not_stall_the_walk() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let valid = spread(&signer, env.now - 30 * DAY, DAY, 0, 3);
  let mut bad = burst(&signer, env.now - 40 * DAY, 10, 1).remove(0);
  bad.content = Sensitive::new("changed after signing".into());
  env.a.relay.import(&valid, true);
  env.a.relay.import(std::slice::from_ref(&bad), false);
  let mut ingest = env.relay_ingest();
  let done = finished(&mut ingest);
  ready(&mut ingest, A);
  ingest.barrier();
  assert_eq!(recorded(&env), ids(&valid));
  assert!(
    !isolated_id(&env, bad.id),
    "no row for a copy that does not hash"
  );
  assert!(done["unresolved"].as_u64().unwrap() >= 1, "{done}");
  assert!(
    progress(&ingest).iter().all(|line| line["isolated"] == 0),
    "the ID-bad copy is never accounted for as bad"
  );
}

/// A frame's `created_at` moved by `shift` seconds, its content changed so it no longer hashes to its
/// ID.
fn shifted(frame: &Value, shift: i64) -> Value {
  let mut frame = changed_content(frame);
  let at = frame[2]["created_at"].as_u64().unwrap();
  frame[2]["created_at"] = json!(at.checked_add_signed(shift).unwrap());
  frame
}

/// A change to one proxied frame.
type Shift = fn(&Value) -> Value;

fn five_days_newer(frame: &Value) -> Value {
  shifted(frame, 5 * DAY as i64)
}

fn five_days_older(frame: &Value) -> Value {
  shifted(frame, -(5 * DAY as i64))
}

/// Probes of the fallback bound on a page with no accounted time. The relay holds
/// only the deletions of the victims (one per `(days ago, shift)`), so the first page holds them
/// alone.
/// Each one's page frame and its exact-ID reply are changed once by `shift`: the reply fails the ID
/// check, nothing on the page is accounted for, and only the replies' oldest time bounds the page.
/// Every deletion is recorded before the fence opens, the walk finishes, and no victim is ever
/// published. Returns the first page's progress line and the fixture's `now`.
fn bound_only_page(cases: &[(u64, Shift)]) -> (Value, u64) {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let mut victims = Vec::new();
  let mut deletions = Vec::new();
  for (n, &(days, _)) in cases.iter().enumerate() {
    let victim = signer.event(1, env.now - 5 - n as u64, n, vec![]);
    deletions.push(delete_for(&signer, &victim, env.now - days * DAY, n + 1));
    victims.push(victim);
  }
  env.a.relay.import(&deletions, true);
  for (deletion, &(_, shift)) in deletions.iter().zip(cases) {
    page_fault(&env, deletion.id, 1, shift);
    let id = deletion.id.to_hex();
    env.a.proxy.fault(
      Response,
      move |f| {
        f[0] == "EVENT"
          && f[1].as_str().is_some_and(|s| s.starts_with("req-"))
          && f[2]["id"] == id.as_str()
      },
      Action::Replace(shift),
    );
  }
  let records: Vec<_> = victims
    .iter()
    .map(|victim| env.sourced(victim, "local-spool", env.now))
    .collect();
  env.spool(&records);
  let mut ingest = env.relay_ingest();
  let done = finished(&mut ingest);
  let changed: Vec<_> = env
    .a
    .proxy
    .frames()
    .into_iter()
    .filter(|f| {
      f.action == "replaced"
        && is(f, "EVENT", Response)
        && f.body[1].as_str().is_some_and(|s| s.starts_with("page-"))
    })
    .collect();
  assert_eq!(changed.len(), deletions.len(), "{changed:?}");
  assert!(
    changed.iter().all(|f| f.body[1] == changed[0].body[1]),
    "one page carried every changed deletion"
  );
  assert_eq!(
    recorded(&env),
    ids(&deletions),
    "every deletion is recorded before the fence opens"
  );
  for deletion in &deletions {
    assert!(!isolated_id(&env, deletion.id), "no row for an ID-bad copy");
  }
  assert!(done["unresolved"].as_u64().unwrap() >= 1, "{done}");
  ready(&mut ingest, A);
  ingest.barrier();
  assert_never_published(&env, &victims);
  let lines = progress(&ingest);
  let first = lines[0].clone();
  assert!(first.get("oldest").is_none(), "no accounted time: {first}");
  assert_eq!(first["unresolved"], deletions.len(), "{first}");
  assert!(
    lines.iter().all(|line| line["isolated"] == 0),
    "an ID-bad copy is never accounted for as bad"
  );
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "history_page_failed" && f["reason"] == "page_unreadable"),
    "the bound moves the walk without a retry"
  );
  (first, env.now)
}

#[test]
// The ID-bad copy's time is newer than the real deletion: the NEG of `[bound, ..]` misses it, and
// the cursor moves only to the bound, so the next page reads the real deletion below it.
fn a_fallback_bound_newer_than_the_real_deletion_leaves_it_to_the_next_page() {
  let (first, now) = bound_only_page(&[(20, five_days_newer)]);
  assert_eq!(first["next"], now - 15 * DAY, "{first}");
}

#[test]
// The ID-bad copy's time is older than the real deletion: the real deletion lies inside the NEG of
// `[bound, ..]`, whose exact-ID fetch records it.
fn a_fallback_bound_older_than_the_real_deletion_finds_it_by_neg() {
  let (first, now) = bound_only_page(&[(20, five_days_older)]);
  assert_eq!(first["next"], now - 25 * DAY, "{first}");
}

#[test]
// Two such frames on one page, one copy newer and one older than its deletion: the oldest copy's
// time bounds the page, and both deletions are recorded.
fn two_id_bad_frames_on_one_page_are_bounded_by_the_oldest_copy() {
  let (first, now) = bound_only_page(&[(20, five_days_newer), (25, five_days_older)]);
  assert_eq!(first["next"], now - 30 * DAY, "{first}");
}
