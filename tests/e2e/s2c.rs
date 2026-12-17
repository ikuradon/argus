use super::fixture::HANG;
use super::*;
use std::{
  collections::BTreeSet,
  fs,
  time::{Duration, Instant},
};

#[test]
fn handoff_publishes_while_ordinary_events_fill_the_startup_buffer() {
  const CAPACITY: usize = 4;
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings(&format!("artemis_capacity = {CAPACITY}"));
  let events = gap_set(&env, env.now - 40 * DAY, CAPACITY * 4);
  let from_spool = Signer::new(8).event(1, env.now - 2, 0, vec![]);
  let spool = env.spool(&[env.sourced(&from_spool, "local-spool", env.now)]);

  let gate = env
    .a
    .proxy
    .hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let mut ingest = env.relay_ingest();
  let eose = env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && f.body[0] == "EOSE");
  let mut writer = env.a.relay.socket();
  for event in &events {
    Relay::publish(&mut writer, event);
  }
  env.a.proxy.seen(0, |f| {
    f.connection == eose.connection
      && f.action == "queued"
      && f.body[2]["id"] == json!(events.last().unwrap().id)
  });
  assert_gone(&env, &from_spool);
  assert!(spool.exists());
  // Release real EOSE and more than a full handoff buffer in one proxy turn.
  drop(gate);
  let event = json!(["EVENT", "live", events.last().unwrap()]);
  let deadline = Instant::now() + Duration::from_secs(8);
  let opened = wait(
    "spool release or loss of the startup connection during the burst",
    || {
      let closed = env
        .a
        .proxy
        .frames()
        .iter()
        .any(|f| f.connection == eose.connection && f.body[0] == "TRANSPORT-CLOSED");
      if closed {
        return Some(false);
      }
      if !spool.exists() {
        return Some(true);
      }
      assert!(
        Instant::now() < deadline,
        "spool remained gated throughout continuous input"
      );
      env.a.proxy.inject(eose.connection, event.clone());
      None
    },
  );
  assert!(
    opened,
    "the ordinary EVENT burst closed the healthy startup subscription"
  );
  ready(&mut ingest, A);
  for event in &events {
    env.has(event, A);
  }
  env.has(&from_spool, "local-spool");
  let next = Signer::new(8).event(1, env.now - 1, 1, vec![]);
  Relay::publish(&mut writer, &next);
  env.a.proxy.seen(0, |f| {
    f.connection == eose.connection && f.body[2]["id"] == json!(next.id) && f.sent.is_some()
  });
  env.has(&next, A);
  assert!(
    !env
      .a
      .proxy
      .frames()
      .iter()
      .any(|f| { f.direction == Request && events.iter().any(|e| id_query_has(&f.body, e.id)) })
  );
}

// Delay a real reply from the fork without changing the request or payload.
fn hold_window(
  env: &Fixture,
  verb: &'static str,
  kind: u16,
  since: u64,
  until: u64,
) -> super::proxy::Gate {
  env.a.proxy.hold(Request, move |f| {
    f[0] == verb
      && f[2]["kinds"] == json!([kind])
      && f[2]["since"] == since
      && f[2]["until"] == until
  })
}

fn delay_window_reply(
  env: &Fixture,
  mark: usize,
  request: super::proxy::Gate,
  verb: &str,
  reply: &'static str,
  until: u64,
) -> super::proxy::Gate {
  let frame = env.a.proxy.seen(mark, |f| {
    is(f, verb, Request) && f.action == "held" && f.body[2]["until"] == until
  });
  let response = env.a.proxy.hold_reply(&frame, reply);
  drop(request);
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &frame, reply) && f.action == "held"
  });
  response
}

fn timeout_window_outcome(ingest: &mut Ingest, since: u64, until: u64, reason: &str) -> Value {
  wait("timed-out reconciliation window", || {
    ingest.assert_running();
    ingest.logs().into_iter().find(|f| {
      matches!(
        f["phase"].as_str(),
        Some("window_split" | "window_incomplete")
      ) && f["since"] == since
        && f["until"] == until
        && f["reason"] == reason
    })
  })
}

#[test]
// A page of the history walk that times out is incomplete: the fence stays closed, the same page
// is asked again on the same startup subscription, and the walk then finishes. (Replaces the earlier
// timeout-split tests of the COUNT/NEG history: the walk has no window tree to split.)
fn a_timed_out_page_keeps_the_fence_and_is_asked_again() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let visible = signer.event(1, env.now - 10, 1, vec![]);
  let deletion = delete_for(&signer, &victim, env.now - 1, 2);
  let mut dense: Vec<_> = (3..67)
    .map(|i| signer.event(5, deletion.created_at, i, vec![]))
    .collect();
  dense.push(deletion.clone());
  env.a.relay.import(&dense, true);
  let spool = env.spool(&[
    env.sourced(&victim, "local-spool", env.now),
    env.sourced(&visible, "local-spool", env.now),
  ]);
  let first = env.a.proxy.hold(Request, history_page);
  let mut ingest = env.start(
    &[(A, &env.a, 100_000, 100)],
    json!({"query_timeout_seconds": 1}),
  );
  let held = env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  let eose = env.a.proxy.hold_reply(&held, "EOSE");
  drop(first);
  let failed = ingest.logged(0, "history_page_failed", |f| f["source"] == A);
  assert_eq!(failed["reason"], "page_timeout");
  assert!(failed["until"].is_null());
  assert!(spool.exists(), "spool fence opened during a timed-out page");
  drop(eose);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  env.has(&visible, "local-spool");
  assert_never_published(&env, &[victim]);
  let frames = env.a.proxy.frames();
  assert!(
    frames
      .iter()
      .filter(|f| f.direction == Request && history_page(&f.body))
      .take(2)
      .all(|f| f.body[2]["until"].is_null()),
    "the timed-out page was asked again"
  );
  assert_eq!(
    frames
      .iter()
      .filter(|f| is(f, "REQ", Request) && f.body[1] == "kind5-startup")
      .count(),
    1,
    "a failed page does not restart the startup subscription"
  );
  ingest.kill();
  let db = env.meta();
  let meta = db.read().unwrap();
  for event in &dense {
    assert!(holds_kind5(&meta, A, event));
  }
}

#[test]
// `kill -9` in the middle of the walk; meanwhile the relay receives a deletion above the cursor
// (the part already walked). A new startup subscription does not inherit the walked part: it is
// compared by NEG before the walk goes on, so the victim is never published. (Replaces the earlier
// test that reused a timeout split after a restart and re-checked its prefix.)
fn a_killed_walk_rechecks_its_walked_part_after_restart() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let base = env.now - 20 * DAY;
  let history: Vec<_> = (0..1200u64)
    .map(|n| signer.event(5, base + n * 60, 100 + n as usize, vec![]))
    .collect();
  env.a.relay.import(&history, true);
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let visible = signer.event(1, env.now - 10, 1, vec![]);
  let spool = env.spool(&[
    env.sourced(&victim, "local-spool", env.now),
    env.sourced(&visible, "local-spool", env.now),
  ]);
  let middle = base + 600 * 60;
  let gate = env.a.proxy.hold(Request, move |f| {
    history_page(f) && f[2]["until"].as_u64().is_some_and(|until| until < middle)
  });
  let launch = || {
    env.start(
      &[(A, &env.a, 100_000, 100)],
      json!({"query_timeout_seconds": 5}),
    )
  };
  let ingest = launch();
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.barrier();
  ingest.kill();
  drop(gate);
  assert!(spool.exists());
  let low = env
    .meta_copy()
    .read()
    .unwrap()
    .kind5_history(&Sensitive::new(A.into()))
    .unwrap()
    .low
    .expect("part of the history was walked");

  let deletion = delete_for(&signer, &victim, low + 30, 2);
  env.a.relay.import(std::slice::from_ref(&deletion), true);
  let mark = env.a.proxy.mark();
  let mut ingest = launch();
  ingest.logged(0, "history_rechecked", |f| {
    f["source"] == A && f["since"] == low
  });
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  env.has(&visible, "local-spool");
  assert_never_published(&env, &[victim]);
  assert!(
    env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| is(f, "NEG-OPEN", Request) && f.body[2]["since"] == low),
    "the walked part was compared by NEG"
  );
}

#[test]
fn one_second_timeout_stays_incomplete_without_confirming_absence() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds": 1}),
  );
  ready(&mut ingest, A);
  let at = env.now - 10;
  let post = Signer::new(7).event(1, at, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &post);
  env.has(&post, A);
  env.a.relay.delete(&[post.id]);

  for (verb, reply, reason) in [
    ("COUNT", "COUNT", "count_timeout"),
    ("NEG-OPEN", "NEG-MSG", "neg_timeout"),
  ] {
    let mark = env.a.proxy.mark();
    let request = hold_window(&env, verb, 1, at, at);
    let run = ingest.sync(A, at, at);
    let response = delay_window_reply(&env, mark, request, verb, reply, at);
    let result = ingest.logged(0, "window_incomplete", |f| {
      f["run"] == run && f["reason"] == reason
    });
    assert_eq!(result["since"], at);
    assert_eq!(result["until"], at);
    assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
    assert!(
      !env.a.proxy.frames()[mark..]
        .iter()
        .any(|f| f.direction == Request && id_query_has(&f.body, post.id))
    );
    env.has(&post, A);
    drop(response);
  }
}

#[test]
// The history is read in pages of 500, newest first: no COUNT, NEG or exact-ID fetch except the
// one-second NEG of the oldest second, which the pages cannot get below, and the one COUNT below
// it that confirms the end (no window COUNT before a page). (Replaces the earlier test of
// full ID batches after one COUNT and one NEG of the whole history.) With ARGUS_WALK_MEASURE set it
// prints the rate of 50,000 events at 1,000 events/s and 2 requests/s.
fn bootstrap_pages_full_batches_without_count_or_neg() {
  let measure = std::env::var_os("ARGUS_WALK_MEASURE").is_some();
  let (size, eps, rps) = if measure {
    (50_000, 1_000, 2)
  } else {
    (2_501, 250_000, 250)
  };
  let env = Fixture::new(1, 100_000, 100_000);
  let signer = Signer::new(7);
  let start_date = (env.now / DAY - 40) * DAY;
  let deletions: Vec<_> = (0..size)
    .map(|n| signer.event(5, start_date + n as u64, n, vec![]))
    .collect();
  env.a.relay.import(&deletions, true);
  let post = signer.event(1, env.now - 2, size, vec![]);
  let spool = env.spool(&[env.sourced(&post, "local-spool", env.now)]);

  let started = Instant::now();
  let mut ingest = env.start(&[(A, &env.a, eps, rps)], json!({}));
  let deadline = started
    + if measure {
      Duration::from_secs(600)
    } else {
      HANG
    };
  let boot = loop {
    ingest.assert_running();
    if let Some(boot) = ingest
      .logs()
      .into_iter()
      .find(|entry| entry["phase"] == "kind5_bootstrap_finished" && entry["source"] == A)
    {
      break boot;
    }
    assert!(
      Instant::now() < deadline,
      "kind 5 bootstrap did not complete"
    );
    std::thread::sleep(Duration::from_millis(50));
  };
  let elapsed = started.elapsed();
  assert!(
    boot["generation"]
      .as_u64()
      .is_some_and(|generation| generation > 0)
  );
  ready(&mut ingest, A);
  env.has(&post, "local-spool");
  wait("post spool acknowledged after deletion bootstrap", || {
    (!spool.exists()).then_some(())
  });

  let logs = ingest.logs();
  let checked: Vec<_> = logs
    .iter()
    .filter(|f| f["phase"] == "window_checked" && f["trigger"] == "bootstrap")
    .collect();
  let pages: Vec<_> = env
    .a
    .proxy
    .frames()
    .into_iter()
    .filter(|f| f.direction == Request && f.sent.is_some() && history_page(&f.body))
    .collect();
  let fetched: u64 = checked.iter().map(|f| f["fetched"].as_u64().unwrap()).sum();
  eprintln!(
    "kind5 bootstrap: {size} events in {:.3}s ({:.1} events/s), pages={}, one-second NEG windows={}, fetched by ID={fetched}, duplicates={}",
    elapsed.as_secs_f64(),
    size as f64 / elapsed.as_secs_f64(),
    pages.len(),
    checked.len(),
    boot["duplicates"],
  );

  ingest.kill();
  let db = env.meta();
  let meta = db.read().unwrap();
  for event in &deletions {
    assert!(holds_kind5(&meta, A, event));
  }
  assert!(pages.iter().all(|f| f.body[2]["limit"] == 500));
  assert_eq!(
    checked
      .iter()
      .map(|f| (f["since"].as_u64().unwrap(), f["until"].as_u64().unwrap()))
      .collect::<Vec<_>>(),
    [(start_date, start_date)],
    "only the oldest second goes to NEG"
  );
  assert_eq!(fetched, 0, "nothing is fetched by ID");
  if !measure {
    // Pages of 500, 4 x 500 and 6 frames, each after the first re-reading the boundary second of
    // the one before (5 duplicates); then the oldest second alone (1 frame, a duplicate, no
    // progress: one-second NEG); then the empty answer below it.
    assert_eq!(pages.len(), 8);
    assert_eq!(boot["pages"], 8);
    assert_eq!(boot["duplicates"], 6);
  }
}

fn advance_calendar(ingest: &Ingest, seconds: u64) -> u64 {
  ingest.send(json!({"op": "advance_calendar", "seconds": seconds}))["now"]
    .as_u64()
    .unwrap()
}

fn monthly_completed(ingest: &Ingest, after: usize) -> Option<Value> {
  let logs = ingest.logs();
  let started: BTreeSet<_> = logs[after..]
    .iter()
    .filter(|f| f["phase"] == "reconcile_started" && f["trigger"] == "monthly")
    .map(|f| f["run"].as_u64().unwrap())
    .collect();
  logs
    .into_iter()
    .skip(after)
    .find(|f| f["phase"] == "reconcile_finished" && started.contains(&f["run"].as_u64().unwrap()))
}

fn finish_monthly_attempt(ingest: &Ingest, after: usize) -> Value {
  wait("monthly attempt to finish within the night window", || {
    if let Some(finished) = monthly_completed(ingest, after) {
      return Some(finished);
    }
    advance_calendar(ingest, 1);
    std::thread::sleep(Duration::from_millis(40));
    None
  })
}

#[test]
fn monthly_fetches_full_id_batches_without_splitting() {
  let env = Fixture::new(1, 10_000, 10_000);
  let start = env.now / DAY * DAY + 2 * 3600;
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1])],
    Some(json!({
        "initial_unix_seconds": start,
        "monthly_period_days": 1,
        "monthly_night_utc": [2, 5],
        "monthly_window_interval_seconds": 1
    })),
    &[],
    None,
  );
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let time = start - 40 * DAY;
  let signer = Signer::new(7);
  let notes: Vec<_> = (0..502)
    .map(|n| signer.event(1, time + (n % 2) as u64, n, vec![]))
    .collect();
  env.a.relay.import(&notes, true);
  let wire = env.a.proxy.mark();
  let after = ingest.logs().len();
  advance_calendar(&ingest, DAY);
  let finished = finish_monthly_attempt(&ingest, after);
  assert_eq!(finished["outcome"], "complete");
  let generation = finished["generation"].as_u64().unwrap();
  assert_eq!(env.generation(generation).unwrap().ids(A), ids(&notes));
  assert!(
    !ingest.logs()[after..]
      .iter()
      .any(|entry| { entry["phase"] == "window_split" && entry["run"] == finished["run"] })
  );
  let limits: Vec<_> = env.a.proxy.frames()[wire..]
    .iter()
    .filter(|frame| frame.direction == Request && frame.sent.is_some() && lookup(&frame.body))
    .map(|frame| frame.body[2]["limit"].as_u64().unwrap())
    .collect();
  assert_eq!(limits, [500, 2]);
}

fn monthly_resumes_split_budget(restart: bool, timeout_parent: bool) {
  let env = Fixture::new(1, 10_000, 10_000);
  let start = env.now / DAY * DAY + 2 * 3600;
  let due = start + DAY;
  let launch = |now| {
    env.launch(
      &[(A, &env.a, 1000, 100, &[1])],
      Some(json!({
          "initial_unix_seconds": now,
          "monthly_period_days": 1,
          "monthly_night_utc": [2, 5],
          "monthly_window_interval_seconds": 1,
          "count_threshold": 2,
          "query_timeout_seconds": if timeout_parent { 1 } else { 15 },
          "max_window_splits": 1
      })),
      &[],
      None,
    )
  };

  let mut ingest = launch(start);
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let wire = env.a.proxy.mark();
  let early = gap_set(&env, due / 4, 2);
  let late = [
    Signer::new(8).event(1, due * 5 / 8, 0, vec![]),
    Signer::new(8).event(1, due * 7 / 8, 1, vec![]),
    Signer::new(8).event(1, due * 7 / 8 + 1, 2, vec![]),
  ];
  env.a.relay.import(&early, true);
  env.a.relay.import(&late, true);
  let mid = due / 2;
  let last_count = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "COUNT", mid + 1, due));
  let parent = timeout_parent.then(|| hold_window(&env, "COUNT", 1, 0, due));
  advance_calendar(&ingest, DAY);
  if let Some(request) = parent {
    ingest.logged(0, "monthly_window_completed", |f| f["kind"] == 5);
    advance_calendar(&ingest, 1);
    let response = delay_window_reply(&env, wire, request, "COUNT", "COUNT", due);
    let result = timeout_window_outcome(&mut ingest, 0, due, "count_timeout");
    assert_eq!(result["phase"], "window_split");
    drop(response);
  }
  wait("final COUNT of the first attempt held", || {
    if env.a.proxy.frames()[wire..]
      .iter()
      .any(|f| f.action == "held" && note_window(&f.body, "COUNT", mid + 1, due))
    {
      return Some(());
    }
    advance_calendar(&ingest, 1);
    std::thread::sleep(Duration::from_millis(40));
    None
  });
  drop(last_count);
  let first = wait(
    "first monthly attempt finished with calendar frozen",
    || monthly_completed(&ingest, 0),
  );
  assert_eq!(first["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == first["run"] && f["reason"] == "split_budget" && f["kind"] == 1
  });
  for event in &early {
    env.has(event, A);
  }
  for event in &late {
    assert_gone(&env, event);
  }
  // The next attempt must walk the remaining children, even without process memory.
  let now = advance_calendar(&ingest, 0);
  let after = if restart {
    ingest.kill();
    ingest = launch(now);
    ready(&mut ingest, A);
    0
  } else {
    ingest.logs().iter().position(|f| f == &first).unwrap() + 1
  };
  let second = finish_monthly_attempt(&ingest, after);
  assert_eq!(
    second["outcome"], "complete",
    "monthly retry exhausted its split budget again instead of continuing past the prefix"
  );
  let frames = env.a.proxy.frames();
  let child_mid = mid + 1 + (due - mid - 1) / 2;
  for (since, until) in [(mid + 1, child_mid), (child_mid + 1, due)] {
    assert!(
      frames[wire..]
        .iter()
        .any(|f| note_window(&f.body, "COUNT", since, until) && f.sent.is_some()),
      "missing resumed COUNT [{since}, {until}] within original cycle"
    );
  }
  let prefix_counts = env.a.proxy.frames()[wire..]
    .iter()
    .filter(|f| is(f, "COUNT", Request) && includes_notes(&f.body) && f.body[2]["since"] == 0)
    .count();
  assert_eq!(
    prefix_counts, 2,
    "only the first attempt should COUNT the parent and its completed prefix"
  );
  for event in &late {
    env.has(event, A);
  }

  // A new process must honor the new due date. Restart just short of the
  // next date, still in the night window, where the old due date would run.
  let completed_at = second["published_at"].as_u64().unwrap();
  ingest.kill();
  let next_due = completed_at + DAY;
  let mut ingest = launch(next_due - 2);
  ready(&mut ingest, A);
  ingest.barrier();
  assert!(
    !ingest.logs().iter().any(|f| f["trigger"] == "monthly"),
    "an already completed monthly scan was due again before the next date"
  );
  advance_calendar(&ingest, 4);
  ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly");
}

#[test]
fn monthly_resumes_the_unfinished_split_and_advances_due_after_completion() {
  monthly_resumes_split_budget(false, false);
}

#[test]
fn monthly_resumes_the_unfinished_split_after_restart() {
  monthly_resumes_split_budget(true, false);
}

#[test]
fn monthly_resumes_children_of_a_timed_out_window_after_restart() {
  monthly_resumes_split_budget(true, true);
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

#[test]
fn unconfirmed_extra_kind5_allows_startup_and_retains_original_and_tombstone() {
  let mut env = Fixture::with_req_limits(1, 10_000, 10_000, 500, None);
  env.settings("snapshot_retention_seconds = 3600");
  let signer = Signer::new(7);
  let historical = env.now - 40 * DAY;
  let victims = gap_set(&env, env.now - 2, 2);
  let old = delete_for(&signer, &victims[0], historical, 0);
  let missing = delete_for(&signer, &victims[1], historical, 1);

  // Seed redb through real ingest without a relay startup marker, as on restore.
  env.a.relay.import(std::slice::from_ref(&old), true);
  let seed = env.spool(&[env.sourced(&old, A, env.now)]);
  let seed_ingest = env.start(&[], json!({}));
  wait("seed kind 5 spool acknowledged", || {
    (!seed.exists()).then_some(())
  });
  seed_ingest.kill();
  env.a.relay.delete(&[old.id]);
  env.a.relay.import(std::slice::from_ref(&missing), true);
  assert_eq!(env.a.relay.ids(&[5]), ids(std::slice::from_ref(&missing)));

  let survivor = signer.event(1, env.now - 2, 2, vec![]);
  let from_spool = signer.event(1, env.now - 2, 3, vec![]);
  env
    .a
    .relay
    .import(&[victims[0].clone(), survivor.clone()], true);
  let spool = env.spool(&[
    env.sourced(&victims[1], "local-spool", env.now),
    env.sourced(&from_spool, "local-spool", env.now),
  ]);
  let mut ingest = env.relay_ingest();
  let confirmation = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[2]["ids"] == json!([old.id]) && f.sent.is_some()
  });
  env.a.proxy.seen(0, |f| {
    wire::reply_to(f, &confirmation, "EOSE") && f.sent.is_some()
  });
  let started = wait(
    "spool release or a second full-history startup attempt",
    || {
      if !spool.exists() {
        return Some(true);
      }
      let retries = ingest
        .logs()
        .iter()
        .filter(|f| f["phase"] == "reconcile_started" && f["trigger"] == "bootstrap")
        .count();
      (retries >= 2).then_some(false)
    },
  );
  assert!(
    started,
    "kind 5 history restarted after EOSE without a positive REQ limit; ordinary and spool inputs remained gated"
  );
  ready(&mut ingest, A);
  env.has(&survivor, A);
  env.has(&from_spool, "local-spool");
  assert_never_published(&env, &victims);
  ingest.kill();
  let db = env.meta();
  let meta = db.read().unwrap();
  for (deletion, victim) in [&old, &missing].into_iter().zip(&victims) {
    assert_eq!(
      kind5_sources(&meta, deletion.id),
      BTreeSet::from([A.to_owned()])
    );
    assert!(
      meta
        .id_tombstone(victim.id, victim.pubkey)
        .unwrap()
        .is_some()
    );
  }
}

fn incomplete_kind5_keeps_bootstrap_closed(neg_failure: bool) {
  let mut env = Fixture::with_req_limits(1, 10_000, 10_000, 500, None);
  env.settings("snapshot_retention_seconds = 3600");
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 2, 0, vec![]);
  let survivor = signer.event(1, env.now - 2, 1, vec![]);
  let deletion = delete_for(&signer, &victim, env.now - 40 * DAY, 2);
  let retained = delete_for(
    &signer,
    &signer.event(1, env.now - 2, 3, vec![]),
    env.now - 40 * DAY,
    4,
  );
  seed_local_deletion(&env, &retained);
  // Another kind 5 in the same second keeps the pages non-empty. The deletion's frame is dropped
  // from every page, so only the one-second NEG at the end of the walk can find it: that
  // NEG, or the exact-ID fetch after it, is what fails here.
  let other = signer.event(5, deletion.created_at, 5, vec![]);
  env
    .a
    .relay
    .import(&[deletion.clone(), other, survivor.clone()], true);
  let hidden = deletion.id;
  // A proxy rule drops one frame: one per page that reads the second (the first page and the page
  // at its cursor), and spares for pages asked again.
  for _ in 0..4 {
    env.a.proxy.fault(
      Response,
      move |f| {
        f[0] == "EVENT"
          && f[1].as_str().is_some_and(|id| id.starts_with("page-"))
          && f[2]["id"] == json!(hidden)
      },
      Action::Drop,
    );
  }
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let history = |f: &Value| f[0] == "NEG-OPEN" && f[2]["kinds"] == json!([5]);
  let first = env.a.proxy.hold(Request, history);
  let mut ingest = env.relay_ingest();
  let neg = env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history(&f.body));
  let retry = env.a.proxy.hold(Request, history);
  let reason = if neg_failure {
    env.a.proxy.fault_reply(
      &neg,
      "NEG-MSG",
      Action::Replace(|f| json!(["NEG-ERR", f[1], "PROTOCOL-ERROR"])),
    );
    drop(first);
    env.a.proxy.seen(0, |f| {
      wire::reply_to(f, &neg, "NEG-MSG")
        && f
          .delivered
          .as_ref()
          .is_some_and(|sent| sent[0] == "NEG-ERR")
    });
    "neg_protocol"
  } else {
    let id = deletion.id;
    let fetch = env
      .a
      .proxy
      .hold(Request, move |f| lookup(f) && f[2]["ids"] == json!([id]));
    drop(first);
    let req = env
      .a
      .proxy
      .seen(0, |f| f.action == "held" && lookup(&f.body));
    env.a.proxy.fault_reply(&req, "EVENT", Action::Drop);
    drop(fetch);
    env.a.proxy.seen(0, |f| {
      wire::reply_to(f, &req, "EVENT") && f.action == "dropped" && f.body[2]["id"] == json!(id)
    });
    env
      .a
      .proxy
      .seen(0, |f| wire::reply_to(f, &req, "EOSE") && f.sent.is_some());
    "ids_missing"
  };
  let incomplete = ingest.logged(0, "window_incomplete", |f| {
    f["kind"] == 5 && f["reason"] == reason
  });
  assert_eq!(ingest.finished(&incomplete["run"])["outcome"], "incomplete");
  env.a.proxy.seen(0, |f| {
    f.connection != neg.connection && f.action == "held" && history(&f.body)
  });
  ingest.barrier();
  assert!(
    spool.exists(),
    "incomplete kind 5 coverage released the spool"
  );
  assert_gone(&env, &victim);
  assert_gone(&env, &survivor);
  drop(retry);

  assert_never_published(&env, &[victim]);
}

fn seed_local_deletion(env: &Fixture, deletion: &Event) {
  let spool = env.spool(&[env.sourced(deletion, A, env.now)]);
  let ingest = env.start(&[], json!({}));
  wait("local deletion committed", || {
    (!spool.exists()).then_some(())
  });
  ingest.kill();
}

#[test]
fn incomplete_kind5_neg_keeps_startup_closed() {
  incomplete_kind5_keeps_bootstrap_closed(true);
}

#[test]
fn missing_positive_kind5_keeps_startup_closed_even_after_eose() {
  incomplete_kind5_keeps_bootstrap_closed(false);
}

#[test]
fn startup_staging_survives_subscription_loss_and_sigkill() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("artemis_capacity = 4\nsnapshot_retention_seconds = 3600");
  let b = env.b.as_ref().unwrap();
  let hold_b = b.proxy.hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let sources = [(A, &env.a, 1000, 100), (B, b, 1000, 100)];
  let ingest = env.start(&sources, json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && f.body[1] == "live");
  let a_live = env.a.proxy.seen(0, |f| {
    is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
  });
  let notes = gap_set(&env, env.now - 40 * DAY, 12);
  let mut writer = env.a.relay.socket();
  for event in &notes {
    Relay::publish(&mut writer, event);
  }
  let signer = Signer::new(7);
  let first = delete_for(&signer, &notes[0], env.now - 40 * DAY, 99);
  Relay::publish(&mut writer, &first);
  let received = wait(
    "priority EVENT after full buffer or premature transport close",
    || {
      env.a.proxy.frames().iter().find_map(|f| {
        if f.connection != a_live.connection {
          return None;
        }
        if f.body[0] == "TRANSPORT-CLOSED" {
          return Some(false);
        }
        (f.body[2]["id"] == json!(first.id) && f.sent.is_some()).then_some(true)
      })
    },
  );
  assert!(received, "A closed while B was still waiting at EOSE");
  wait("priority request committed during startup staging", || {
    let mark = env.a.proxy.frames();
    assert!(
      !mark
        .iter()
        .any(|f| f.connection == a_live.connection && f.body[0] == "TRANSPORT-CLOSED"),
      "A closed before priority input could commit"
    );
    let snapshot =
      ingest.send(json!({"op":"snapshot","source":A,"kind":5,"since":0,"until":u64::MAX}));
    snapshot["snapshot"]["items"]
      .as_array()
      .is_some_and(|items| items.iter().any(|item| item[1] == json!(first.id)))
      .then_some(())
  });
  assert_gone(&env, &notes[1]);
  let after = env.a.proxy.mark();
  env.a.proxy.cut(true);
  env.a.proxy.seen(after, |f| {
    f.connection == a_live.connection && f.body[0] == "TRANSPORT-CLOSED"
  });
  let staged_last = fs::read_dir(env.data.join("startup-staging"))
    .unwrap()
    .flat_map(|entry| fs::read_dir(entry.unwrap().path()).unwrap())
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .max()
    .expect("durably staged records while B was held");
  let second = delete_for(&signer, &notes[2], env.now - 40 * DAY, 100);
  env.a.relay.import(&[second], true);
  ingest.kill();
  drop(hold_b);
  env.launch(&[], None, &["--once"], None).wait_success();
  assert_gone(&env, &notes[1]);
  env.a.proxy.cut(false);
  let mut ingest = env.start(&sources, json!({}));
  ready(&mut ingest, A);
  let remaining: Vec<_> = notes
    .iter()
    .enumerate()
    .filter(|(i, _)| ![0, 2].contains(i))
    .map(|(_, event)| event)
    .collect();
  for event in &remaining {
    env.has(event, A);
  }
  let snapshot = env.snapshot().unwrap();
  assert!(
    remaining
      .windows(2)
      .all(|pair| snapshot.seq(pair[0].id) < snapshot.seq(pair[1].id))
  );
  assert!(
    snapshot.payload.positions[&Sensitive::new(A.into())]
      .live
      .is_some()
  );
  assert!(snapshot.payload.spool.iter().any(|(source, cursor)| {
    source.expose().starts_with(":handoff:") && cursor.complete && cursor.file == staged_last
  }));
  assert_never_published(&env, &[notes[0].clone(), notes[2].clone()]);
}

#[test]
fn startup_staging_limit_fails_closed_with_durable_prefix() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let hold_b = b.proxy.hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let sources = [(A, &env.a, 1000, 100), (B, b, 1000, 100)];
  let notes = gap_set(&env, env.now - 40 * DAY, 3);
  let spool = env.spool(&[env.sourced(&notes[2], "local-spool", env.now)]);
  let ingest = env.start(
    &sources,
    json!({"startup_source_bytes":4096,"startup_total_bytes":4096}),
  );
  b.proxy
    .seen(0, |f| f.action == "held" && f.body[1] == "live");
  let a_live = env.a.proxy.seen(0, |f| {
    is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
  });
  let mut writer = env.a.relay.socket();
  for event in &notes[..2] {
    Relay::publish(&mut writer, event);
  }
  let deadline = Instant::now() + Duration::from_secs(4);
  let blocked = || {
    ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "startup_staging_blocked" && f["reason"] == "capacity")
  };
  let full = wait("staging overflow or transport close", || {
    if blocked() {
      return Some(true);
    }
    let closed = env
      .a
      .proxy
      .frames()
      .iter()
      .any(|f| f.connection == a_live.connection && f.body[0] == "TRANSPORT-CLOSED");
    // The ingest logs the exhaustion before it closes the transport: read the logs again once the
    // close is seen, as the first read may predate both.
    (Instant::now() >= deadline || closed).then(blocked)
  });
  assert!(full, "bounded staging did not report exhaustion");
  assert!(spool.exists());
  assert_gone(&env, &notes[0]);
  drop(ingest);
  drop(hold_b);
  let mut ingest = env.start(&sources, json!({}));
  ready(&mut ingest, A);
  env.has(&notes[0], A);
  env.has(&notes[2], "local-spool");
}

#[test]
fn replacing_metadata_invalidates_monthly_checkpoint_with_same_index_identity() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let prefix = format!("meta-{:010}-", env.now / DAY);
  // The manifest is written last, so the generation it names is complete.
  let backup = wait("initial metadata export", || {
    let entries = fs::read_dir(env.root().join("backup")).ok()?;
    entries.filter_map(Result::ok).find_map(|entry| {
      let name = entry.file_name().into_string().ok()?;
      let stem = name.strip_prefix(&prefix)?.strip_suffix(".manifest.json")?;
      Some(
        env
          .root()
          .join("backup")
          .join(format!("{prefix}{stem}.jsonl.zst")),
      )
    })
  });
  let checkpoint = env.data.join("reconcile-schedule").join(A);
  assert!(checkpoint.exists());
  let signer = Signer::new(7);
  let original = signer.event(5, env.now - 40 * DAY, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &original);
  wait("original written after the export", || {
    let result =
      ingest.send(json!({"op":"snapshot","source":A,"kind":5,"since":0,"until":u64::MAX}));
    result["snapshot"]["items"]
      .as_array()
      .is_some_and(|items| items.iter().any(|item| item[1] == json!(original.id)))
      .then_some(())
  });
  ingest.kill();
  let before = env.working_payload();
  assert!(!kind5_sources(&env.meta().read().unwrap(), original.id).is_empty());
  let mut record =
    serde_json::from_slice::<Value>(&fs::read(&checkpoint).unwrap()).unwrap_or_else(|_| json!({}));
  if !record.is_object() {
    record = json!({});
  }
  record["generation"] = json!(before.batch);
  record["cycle"] =
    json!({"range":{"since":0,"until":env.now},"pending":[[1,{"since":0,"until":env.now}]]});
  fs::write(&checkpoint, record.to_string()).unwrap();
  fs::remove_file(env.data.join("meta.redb")).unwrap();
  env
    .launch(
      &[],
      None,
      &["--once", "--restore-meta", backup.to_str().unwrap()],
      None,
    )
    .wait_success();
  let after = env.working_payload();
  assert_eq!(before.store_id, after.store_id);
  assert_eq!(before.batch, after.batch);
  assert!(kind5_sources(&env.meta().read().unwrap(), original.id).is_empty());
  assert!(
    !checkpoint.exists(),
    "metadata restoration kept a checkpoint with unrecoverable coverage"
  );
  let start = env.now / DAY * DAY + 2 * 3600;
  let mut ingest = env.start(
        &[(A, &env.a, 1000, 100)],
        json!({"initial_unix_seconds":start,"monthly_night_utc":[2,5],"monthly_window_interval_seconds":1}),
    );
  ready(&mut ingest, A);
  let first = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly");
  assert_eq!(first["until"], start);
}

#[test]
fn legacy_monthly_due_survives_and_unrecognized_checkpoint_runs_next_night() {
  for entry in ["legacy", "unknown", "corrupt"] {
    let legacy = entry == "legacy";
    let env = Fixture::new(1, 10_000, 10_000);
    let start = env.now / DAY * DAY + 2 * 3600;
    let options = json!({"initial_unix_seconds":start,"monthly_night_utc":[2,5],"monthly_window_interval_seconds":1});
    let sources = [(A, &env.a, 1000, 100)];
    let mut ingest = env.start(&sources, options.clone());
    ready(&mut ingest, A);
    ingest.kill();
    let checkpoint = env.data.join("reconcile-schedule").join(A);
    let record = match entry {
      "legacy" => (start + 120).to_string(),
      "unknown" => format!("{{\"version\":99,\"due\":{}}}", start + 7 * DAY),
      _ => "{\"version\":1,\"due\":".to_owned(),
    };
    fs::write(&checkpoint, record).unwrap();
    let mut ingest = env.start(&sources, options);
    ready(&mut ingest, A);
    if legacy {
      ingest.barrier();
      assert!(!ingest.logs().iter().any(|f| f["trigger"] == "monthly"));
      advance_calendar(&ingest, 120);
    }
    let started = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly");
    assert_eq!(started["since"], 0);
    assert_eq!(started["until"], start + if legacy { 120 } else { 0 });
  }
}

#[test]
fn completed_monthly_rechecks_deferred_windows_after_restart() {
  let env = Fixture::new(1, 10_000, 10_000);
  let start = env.now / DAY * DAY + 2 * 3600;
  let sources = [(A, &env.a, 1000, 100)];
  let launch = |now| {
    env.start(&sources, json!({"initial_unix_seconds":now,"monthly_period_days":1,"monthly_night_utc":[2,5],"monthly_window_interval_seconds":1}))
  };
  let mut ingest = launch(start);
  ready(&mut ingest, A);
  let events = gap_set(&env, start - 40 * DAY, 12);
  let mut writer = env.a.relay.socket();
  for event in &events {
    Relay::publish(&mut writer, event);
  }
  env.has(events.last().unwrap(), A);
  env
    .a
    .relay
    .delete(&events.iter().map(|e| e.id).collect::<Vec<_>>());
  advance_calendar(&ingest, DAY);
  let attempt = finish_monthly_attempt(&ingest, 0);
  assert_eq!(attempt["outcome"], "approval_required");
  let original = ingest.logged(0, "removal_deferred", |f| f["run"] == attempt["run"]);
  let now = advance_calendar(&ingest, 0);
  ingest.kill();
  env.a.relay.import(&events[..1], true);
  let mut ingest = launch(now);
  ready(&mut ingest, A);
  advance_calendar(&ingest, 1);
  ingest.barrier();
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["trigger"] == "monthly_approval"),
    "completed monthly run lost the approval window on restart"
  );
  let fresh = ingest.logged(0, "removal_deferred", |f| f["run"] != original["run"]);
  assert_eq!(fresh["candidates"], 11);
  env.approval(
    &original["run"],
    original["since"].as_u64().unwrap(),
    original["until"].as_u64().unwrap(),
    &events.iter().map(|e| e.id).collect::<Vec<_>>(),
  );
  ingest.send(json!({"op":"poll_approvals"}));
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&events));
  let since = fresh["since"].as_u64().unwrap();
  let until = fresh["until"].as_u64().unwrap();
  let absent: Vec<_> = events[1..].iter().map(|e| e.id).collect();
  env.approval(&fresh["run"], since, until, &absent);
  wait("new approval applied", || {
    env.snapshot().filter(|s| s.ids(A) == ids(&events[..1]))
  });
  ingest.logged(0, "approval_applied", |f| f["run"] == fresh["run"]);
  let checkpoint: Value =
    serde_json::from_slice(&fs::read(env.data.join("reconcile-schedule").join(A)).unwrap())
      .unwrap();
  assert_eq!(checkpoint["approvals"], json!([]));
}

#[test]
fn monthly_scan_time_budget_yields_to_unvisited_windows_without_removal() {
  let env = Fixture::new(1, 10_000, 10_000);
  let start = env.now / DAY * DAY + 2 * 3600;
  let due = start + DAY;
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 2, 0, vec![]);
  let old = delete_for(&signer, &victim, env.now - 40 * DAY, 1);
  seed_local_deletion(&env, &old);
  let mut ingest = env.launch(&[(A, &env.a, 1000, 100, &[1])], Some(json!({
        "initial_unix_seconds":start,"monthly_period_days":1,"monthly_night_utc":[2,5],"monthly_window_interval_seconds":1,
        "monthly_scan_budget_millis":750,"query_timeout_seconds":2
    })), &[], None);
  ready(&mut ingest, A);
  let late = signer.event(1, env.now - 40 * DAY, 2, vec![]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&late), true);
  let blocked = |f: &Value| f[0] == "NEG-OPEN" && f[2]["kinds"] == json!([5]) && f[2]["since"] == 0;
  let gate = env.a.proxy.hold(Request, blocked);
  let again = env.a.proxy.hold(Request, blocked);
  let mark = env.a.proxy.mark();
  advance_calendar(&ingest, DAY);
  let first = finish_monthly_attempt(&ingest, 0);
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["run"] == first["run"] && f["reason"] == "scan_budget"),
    "short real scan budget was not reported"
  );
  let after = ingest.logs().iter().position(|f| f == &first).unwrap() + 1;
  advance_calendar(&ingest, 1);
  let retry = ingest.logged(after, "reconcile_started", |f| f["trigger"] == "monthly");
  let first_count = ingest.logged(after, "source_wire_request", |f| {
    f["run"] == retry["run"] && f["verb"] == "COUNT"
  });
  let next = env.a.proxy.seen(mark, |f| {
    is(f, "COUNT", Request) && f.body[1] == first_count["wire_id"] && f.sent.is_some()
  });
  assert!(
    note_window(&next.body, "COUNT", 0, due),
    "the first COUNT on the retry must examine unvisited kind 1: {:?}",
    next.body
  );
  let first_window = ingest.logged(after, "monthly_window_started", |f| {
    f["run"] == retry["run"]
  });
  assert_eq!(
    first_window["kind"], 1,
    "the retry must examine the unvisited kind first"
  );
  finish_monthly_attempt(&ingest, after);
  env.has(&late, A);
  let frames = env.a.proxy.frames();
  let confirms_old = |f: &Frame| f.direction == Request && id_query_has(&f.body, old.id);
  assert!(
    !frames[mark..]
      .iter()
      .filter(|f| f.at < next.at)
      .any(confirms_old),
    "the aborted attempt must skip its absence check"
  );
  assert!(
    !frames[mark..]
      .iter()
      .filter(|f| f.at > next.at)
      .any(confirms_old),
    "the retry must skip absence confirmation for its interrupted kind 5 window"
  );
  assert!(
    frames[mark..].iter().any(|f| f.at > next.at
      && f.sent.is_some()
      && f.direction == Request
      && id_query_has(&f.body, late.id)),
    "the retry must fetch the unvisited kind after its first COUNT"
  );
  drop((gate, again));
  ingest.kill();
  // The startup history check confirmed `old` absent from A (before `mark`) and removed A's
  // record of it; the effect of the kind 5 stays. Schema 1 asserted that the stored original was
  // still there (a row with no sources left); schema 2 keeps no original, so this checks what it
  // stood for: the tombstone with its cutoff (docs/history/schema2.md, P10).
  assert_eq!(
    env
      .meta()
      .read()
      .unwrap()
      .id_tombstone(victim.id, victim.pubkey)
      .unwrap(),
    Some(old.created_at)
  );
}

#[test]
// The startup subscription is lost in the middle of the walk; while it is down the relay loses
// some walked kind 5 and receives an old deletion inside the walked range. The walk on the new
// subscription compares the walked range by NEG before it goes on (P8 on a reconnect), so the
// victim is never published. (Replaces the earlier test that discarded completed child windows.)
fn bootstrap_subscription_loss_rechecks_the_walked_range() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 3600");
  let signer = Signer::new(7);
  let base = env.now - 20 * DAY;
  let history: Vec<_> = (0..1200u64)
    .map(|n| signer.event(5, base + n * 60, 100 + n as usize, vec![]))
    .collect();
  env.a.relay.import(&history, true);
  let victim = signer.event(1, env.now - 2, 5, vec![]);
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let middle = base + 600 * 60;
  let gate = env.a.proxy.hold(Request, move |f| {
    history_page(f) && f[2]["until"].as_u64().is_some_and(|until| until < middle)
  });
  let mut ingest = env.start(&[(A, &env.a, 100_000, 100)], json!({}));
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.barrier();
  let low = env
    .meta_copy()
    .read()
    .unwrap()
    .kind5_history(&Sensitive::new(A.into()))
    .unwrap()
    .low
    .expect("part of the history was walked");
  let sub = env
    .a
    .proxy
    .seen(0, |f| is(f, "REQ", Request) && f.body[1] == "kind5-startup");
  let mark = env.a.proxy.mark();
  env.a.proxy.cut(true);
  env.a.proxy.seen(mark, |f| {
    f.connection == sub.connection && f.body[0] == "TRANSPORT-CLOSED"
  });
  drop(gate);
  let deletion = delete_for(&signer, &victim, low + 30, 6);
  let lost: Vec<_> = history
    .iter()
    .filter(|e| e.created_at > middle)
    .take(3)
    .map(|e| e.id)
    .collect();
  env.a.relay.delete(&lost);
  env.a.relay.import(std::slice::from_ref(&deletion), true);
  env.a.proxy.cut(false);
  ingest.logged(0, "history_rechecked", |f| {
    f["source"] == A && f["since"] == low
  });
  ready(&mut ingest, A);
  wait("spool after the re-checked history", || {
    (!spool.exists()).then_some(())
  });
  assert_never_published(&env, &[victim]);
  assert!(
    env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| is(f, "NEG-OPEN", Request) && f.body[2]["since"] == low),
    "the walked range was compared by NEG"
  );
}

fn staged_records(env: &Fixture) -> usize {
  fs::read_dir(env.data.join("startup-staging"))
    .unwrap()
    .flat_map(|entry| fs::read_dir(entry.unwrap().path()).unwrap())
    .filter(|entry| {
      entry
        .as_ref()
        .unwrap()
        .path()
        .extension()
        .is_some_and(|ext| ext == "json")
    })
    .count()
}

#[test]
fn restarted_ingest_replays_staged_profile_before_spool() {
  let mut published_old = Vec::new();
  let mut inverted_seq = Vec::new();
  for attempt in 1..=5 {
    let single = attempt == 5;
    let mut env = Fixture::new(if single { 1 } else { 2 }, 10_000, 10_000);
    env.settings("snapshot_retention_seconds = 3600");
    let mut sources = vec![(A, &env.a, 1000, 100, &[0, 1][..])];
    if let Some(b) = &env.b {
      sources.push((B, b, 1000, 100, &[0, 1][..]));
    }
    let held = env.b.as_ref().unwrap_or(&env.a);
    let gate = held
      .proxy
      .hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
    let ingest = env.launch(&sources, Some(json!({})), &[], None);
    let held_eose = held
      .proxy
      .seen(0, |f| f.action == "held" && f.body[1] == "live");
    if !single {
      env.a.proxy.seen(0, |f| {
        is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
      });
    }
    let signer = Signer::new(7);
    let time = env.now - 40 * DAY;
    let old = signer.event(0, time, 0, vec![]);
    let new = signer.event(0, time + 1, 1, vec![]);
    let spool_note = signer.event(1, time + 2, 2, vec![]);
    Relay::publish(&mut env.a.relay.socket(), &new);
    if single {
      let queued = env.a.proxy.seen(0, |f| {
        f.connection == held_eose.connection
          && f.action == "queued"
          && f.body[2]["id"] == json!(new.id)
      });
      // Pass the relay's actual EVENT while still withholding its EOSE.
      env.a.proxy.inject(queued.connection, queued.body);
    }
    wait("new profile staged before restart", || {
      (staged_records(&env) == 1).then_some(())
    });
    assert_gone(&env, &new);

    // Preserve the CLI config long enough to run real file backfill after SIGKILL.
    let input = env.root().join("old-profile.jsonl");
    fs::write(&input, format!("{}\n{}\n", json!(old), json!(spool_note))).unwrap();
    let backfill = ingest.kill_then_backfill_file(&input);
    assert!(
      backfill.status.success(),
      "file backfill failed: {}",
      String::from_utf8_lossy(&backfill.stderr)
    );
    drop(gate);

    let mut ingest = env.launch(&sources, Some(json!({})), &[], None);
    ready(&mut ingest, A);
    env.has(&new, A);
    env.has(&spool_note, "backfill");
    let latest = env.snapshot().unwrap();
    for generation in 0..=latest.payload.batch {
      if env
        .generation(generation)
        .unwrap()
        .document(old.id)
        .is_some()
      {
        published_old.push((attempt, generation));
      }
    }
    if latest.seq(new.id) >= latest.seq(spool_note.id) {
      inverted_seq.push(attempt);
    }
    assert_eq!(staged_records(&env), 0);
  }
  assert!(
    published_old.is_empty() && inverted_seq.is_empty(),
    "old profile published (attempt, generation): {published_old:?}; inverted seq on attempts {inverted_seq:?}"
  );
}

#[test]
fn staging_replays_as_a_group_before_recovery_with_default_batch_time() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.use_default_batch_time();
  let b = env.b.as_ref().unwrap();
  let hold_b = b.proxy.hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && f.body[1] == "live");
  env.a.proxy.seen(0, |f| {
    is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
  });

  let notes = gap_set(&env, env.now - 40 * DAY, 24);
  let mut writer = env.a.relay.socket();
  for event in &notes {
    Relay::publish(&mut writer, event);
  }
  wait("all 24 records staged", || {
    (staged_records(&env) == notes.len()).then_some(())
  });
  assert_gone(&env, &notes[0]);
  let release = Instant::now();
  drop(hold_b);
  let started = wait("initial recovery after grouped replay", || {
    assert!(
      release.elapsed() < Duration::from_secs(8),
      "initial recovery still waiting on staged records with the default batch interval"
    );
    ingest
      .logs()
      .into_iter()
      .find(|f| f["phase"] == "reconcile_started" && f["trigger"] == "initial" && f["source"] == A)
  });
  println!(
    "S2c staged replay: {} records, EOSE release to recovery {:.3}s",
    notes.len(),
    release.elapsed().as_secs_f64()
  );
  let generation = started["basis_generation"].as_u64().unwrap();
  let published = env.generation(generation).unwrap();
  assert_eq!(published.ids(A), ids(&notes));
  let first_publication = (0..=generation)
    .map(|generation| env.generation(generation).unwrap())
    .find(|snapshot| snapshot.document(notes[0].id).is_some())
    .unwrap();
  assert_eq!(first_publication.ids(A), ids(&notes));
  assert!(
    first_publication
      .payload
      .spool
      .keys()
      .any(|source| source.expose().starts_with(":handoff:"))
  );
  assert!(
    notes
      .windows(2)
      .all(|pair| published.seq(pair[0].id) < published.seq(pair[1].id))
  );
  assert_eq!(staged_records(&env), 0);
  assert_eq!(ingest.finished(&started["run"])["outcome"], "complete");
}

#[test]
fn staging_archives_excluded_kind_after_source_is_narrowed() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 3600");
  let b = env.b.as_ref().unwrap();
  let hold_b = b.proxy.hold(Response, |f| f[0] == "EOSE" && f[1] == "live");
  let launch = |kinds: &[u16]| {
    env.launch(
      &[(A, &env.a, 1000, 100, kinds), (B, b, 1000, 100, &[1])],
      Some(json!({})),
      &[],
      None,
    )
  };
  let ingest = launch(&[20, 1]);
  b.proxy
    .seen(0, |f| f.action == "held" && f.body[1] == "live");
  env.a.proxy.seen(0, |f| {
    is(f, "EOSE", Response) && f.body[1] == "live" && f.sent.is_some()
  });

  let signer = Signer::new(7);
  let kept = signer.event(1, env.now - 40 * DAY, 0, vec![]);
  let excluded = signer.event(20, env.now - 40 * DAY, 1, vec![]);
  let mut writer = env.a.relay.socket();
  for event in [&kept, &excluded] {
    Relay::publish(&mut writer, event);
  }
  wait("both kinds staged before config change", || {
    (staged_records(&env) == 2).then_some(())
  });
  ingest.kill();
  drop(hold_b);

  let mut ingest = launch(&[1]);
  ready(&mut ingest, A);
  env.has(&kept, A);
  assert_never_published(&env, std::slice::from_ref(&excluded));
  assert_eq!(staged_records(&env), 0);
  let archived: Vec<_> = fs::read_dir(env.data.join("startup-staging-retired"))
    .unwrap()
    .flat_map(|entry| fs::read_dir(entry.unwrap().path()).unwrap())
    .map(|record| {
      serde_json::from_slice::<Value>(&fs::read(record.unwrap().path()).unwrap()).unwrap()
    })
    .collect();
  assert_eq!(archived.len(), 1);
  assert_eq!(archived[0]["event"]["id"], json!(excluded.id));
}

#[test]
fn incomplete_monthly_retries_allow_daily_and_hourly_across_three_nights() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 500, None);
  let start = env.now / DAY * DAY + 2 * 3600;
  let deletion = Signer::new(7).event(5, env.now - 60 * DAY, 0, vec![]);
  seed_local_deletion(&env, &deletion);
  let mut ingest = env.launch(
        &[(A, &env.a, 1000, 100, &[1])],
        Some(json!({"initial_unix_seconds":start,"monthly_period_days":1,"monthly_night_utc":[2,5],"monthly_window_interval_seconds":1})),
        &[],
        None,
    );
  ready(&mut ingest, A);
  for night in 1..=3 {
    let after = ingest.logs().len();
    let at = start + night * DAY;
    let now = advance_calendar(&ingest, 0);
    advance_calendar(&ingest, at - now);
    // Keep the calendar fixed at the daily deadline until the scheduler
    // has dispatched it. Advancing for monthly window spacing comes next.
    let daily = ingest.logged(after, "reconcile_started", |f| f["trigger"] == "daily");
    assert_eq!(
      daily["until"], at,
      "daily missed its deadline on night {night}"
    );
    assert_eq!(ingest.finished(&daily["run"])["outcome"], "complete");

    // A retry from the previous night can still be exiting at cutoff.
    // Wait for the attempt whose deadline belongs to this night's window.
    let tonight = wait("monthly attempt for the current night", || {
      if let Some((offset, _)) = ingest.logs().iter().enumerate().skip(after).find(|(_, f)| {
        f["phase"] == "reconcile_started"
          && f["trigger"] == "monthly"
          && f["deadline_at"] == at + 3 * 3600
      }) {
        return Some(offset);
      }
      advance_calendar(&ingest, 1);
      std::thread::sleep(Duration::from_millis(40));
      None
    });
    let monthly = finish_monthly_attempt(&ingest, tonight);
    assert_eq!(monthly["outcome"], "incomplete");
    assert!(
      ingest.logs()[after..]
        .iter()
        .any(|f| f["run"] == monthly["run"] && f["reason"] == "ids_unconfirmed")
    );

    let now = advance_calendar(&ingest, 0);
    advance_calendar(&ingest, at + 3600 - now);
    let hourly = ingest.logged(after, "reconcile_started", |f| {
      f["trigger"] == "hourly" && f["until"] == at + 3600
    });
    assert_eq!(ingest.finished(&hourly["run"])["outcome"], "complete");
  }
}
