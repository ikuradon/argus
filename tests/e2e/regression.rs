use super::*;
use std::time::{Duration, Instant};

fn wait_for_large_publication<T>(
  env: &Fixture,
  ingest: &mut Ingest,
  after: usize,
  phase: &str,
  mut complete: impl FnMut(&[Value], u64) -> Option<T>,
) -> T {
  let started = Instant::now();
  let mut last_progress = started;
  let mut previous = None;
  loop {
    ingest.assert_running();
    let logs = ingest.logs();
    let logs = &logs[after..];
    let generation = env.current_generation().unwrap_or(0);
    if let Some(result) = complete(logs, generation) {
      eprintln!(
        "large NEG {phase}: published in {:.2}s",
        started.elapsed().as_secs_f64()
      );
      return result;
    }
    let splits = logs.iter().filter(|f| f["phase"] == "window_split").count();
    let progress = (generation, splits);
    if previous != Some(progress) {
      previous = Some(progress);
      last_progress = Instant::now();
    }
    assert!(
      last_progress.elapsed() < Duration::from_secs(120)
        && started.elapsed() < Duration::from_secs(900),
      "large NEG {phase} did not complete (generation {generation}, {splits} splits)"
    );
    std::thread::sleep(Duration::from_millis(100));
  }
}

fn large_sweep_generation(env: &Fixture, ingest: &mut Ingest, after: usize, trigger: &str) -> u64 {
  wait_for_large_publication(env, ingest, after, trigger, |logs, current| {
    let run = logs
      .iter()
      .find(|f| f["phase"] == "reconcile_started" && f["trigger"] == trigger && f["source"] == A)?;
    let done = logs
      .iter()
      .find(|f| f["phase"] == "reconcile_finished" && f["run"] == run["run"])?;
    assert_eq!(done["outcome"], "complete");
    let generation = done["generation"].as_u64().unwrap();
    assert!(generation >= run["basis_generation"].as_u64().unwrap());
    let ready = trigger != "initial"
      || logs
        .iter()
        .any(|f| f["phase"] == "source_ready" && f["source"] == A);
    (ready && current >= generation).then_some(generation)
  })
}

#[test]
fn large_neg_default_limit_recovers_on_boot_reconnect_and_backfill() {
  let env = Fixture::with_req_limits(1, 50_000, 50_000, 500, None);
  let t = env.now - 60;
  let first = gap_set(&env, t, 9000);
  env.a.relay.import(&first, true);
  let mut ingest = env.relay_ingest();
  let generation = large_sweep_generation(&env, &mut ingest, 0, "initial");
  assert_eq!(env.generation(generation).unwrap().ids(A), ids(&first));

  let mark = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  let second = gap_set(&env, t + 1, 9000);
  env.a.relay.import(&second, true);
  env.a.proxy.cut(false);
  let previous_generation = large_sweep_generation(&env, &mut ingest, mark, "reconnect");
  let mut all = ids(&first);
  all.extend(ids(&second));
  assert_eq!(env.generation(previous_generation).unwrap().ids(A), all);

  env.a.proxy.drop_live(true);
  let old = t - 40 * DAY;
  let third = gap_set(&env, old, 9000);
  env.a.relay.import(&third, true);
  let output = ingest.backfill(A, old, old);
  assert!(
    output.status.success(),
    "{}",
    String::from_utf8_lossy(&output.stdout)
  );
  let mut checked = previous_generation;
  let spool = Sensitive::new("local-spool".into());
  let published = wait_for_large_publication(
    &env,
    &mut ingest,
    mark,
    "backfill spool",
    |_, generation| {
      if generation <= checked {
        return None;
      }
      let snapshot = env.generation(generation)?;
      checked = generation;
      snapshot
        .payload
        .spool
        .get(&spool)?
        .complete
        .then_some(snapshot)
    },
  );
  all.extend(ids(&third));
  assert_eq!(published.ids(A), all);
  let large = env
    .a
    .proxy
    .frames()
    .into_iter()
    .filter(|f| {
      is(f, "NEG-MSG", Response)
        && f.sent.is_some()
        && f.body[2].as_str().is_some_and(|hex| hex.len() > 512 * 1024)
    })
    .count();
  assert!(
    large >= 3,
    "each operation must exercise a real large NEG response"
  );
}

#[test]
fn unadvertised_req_cap_does_not_prove_absence() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 1, None);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let t = env.now - 1;
  let events = gap_set(&env, t, 2);
  for event in &events {
    Relay::publish(&mut env.a.relay.socket(), event);
    env.has(event, A);
  }
  let expected = ids(&events);
  env
    .a
    .relay
    .delete(&expected.iter().copied().collect::<Vec<_>>());
  let mark = env.a.proxy.mark();
  let held = env.a.proxy.hold(Request, lookup);
  let run = narrow_sync(&env, &ingest, t);
  env
    .a
    .proxy
    .seen(mark, |f| f.action == "held" && lookup(&f.body));
  env.a.proxy.drop_live(true);
  env.a.relay.import(&events, true);

  let mut direct = env.a.relay.socket();
  send(
    &mut direct,
    json!(["REQ", "wide", {"ids":expected, "limit":2}]),
  );
  assert_eq!(recv(&mut direct)[0], "EVENT");
  assert_eq!(recv(&mut direct), json!(["EOSE", "wide"]));
  drop(held);

  assert_complete(&mut ingest, &run);
  let checked: BTreeSet<EventId> = env.a.proxy.frames()[mark..]
    .iter()
    .filter(|f| f.direction == Request && lookup(&f.body) && f.sent.is_some())
    .map(|f| {
      assert_eq!(f.body[2]["limit"], 1);
      serde_json::from_value(f.body[2]["ids"][0].clone()).unwrap()
    })
    .collect();
  assert_eq!(checked, expected);
  assert_eq!(env.snapshot().unwrap().ids(A), expected);
}

#[test]
fn relay_backfill_receipt_fences_an_earlier_absence_with_unchanged_seq() {
  let env = Fixture::new(1, 10_000, 10_000);
  let now = env.now - 100;
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"initial_unix_seconds":now}),
  );
  ready(&mut ingest, A);
  let event = Signer::new(7).event(1, now - 10, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.has(&event, A);
  let old = env.snapshot().unwrap();
  env.a.relay.delete(&[event.id]);
  let mark = env.a.proxy.mark();
  let request = env
    .a
    .proxy
    .hold(Request, move |body| id_query_has(body, event.id));
  let run = narrow_sync(&env, &ingest, event.created_at);
  let req = env.a.proxy.seen(mark, |f| {
    f.action == "held" && id_query_has(&f.body, event.id)
  });
  let eose = env.a.proxy.hold_reply(&req, "EOSE");
  drop(request);
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &req, "EOSE") && f.action == "held"
  });
  env.a.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&event), true);
  let output = ingest.backfill(A, event.created_at, event.created_at);
  assert!(
    output.status.success(),
    "{}",
    String::from_utf8_lossy(&output.stdout)
  );
  wait("relay backfill receipt committed", || {
    env
      .snapshot()?
      .payload
      .spool
      .values()
      .any(|p| p.complete)
      .then_some(())
  });
  assert_eq!(env.snapshot().unwrap().seq(event.id), old.seq(event.id));
  env.a.relay.delete(&[event.id]);
  drop(eose);
  assert_complete(&mut ingest, &run);
  env.has(&event, A);
  let control = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &control);
  assert_gone(&env, &event);
}

#[test]
fn reconnect_retries_the_original_thirty_day_boundary() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds":3, "max_window_splits":1}),
  );
  ready(&mut ingest, A);
  let log = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  let reconnect = ingest.advance(120);
  let boundary = reconnect - 30 * DAY;
  let event = Signer::new(7).event(1, boundary, 0, vec![]);
  env.a.relay.import(std::slice::from_ref(&event), true);
  let wire = env.a.proxy.mark();
  let mid = boundary + (reconnect - boundary) / 2;
  let held: Vec<_> = [reconnect, mid]
    .into_iter()
    .map(|until| {
      let gate = env.a.proxy.hold(Request, move |f| {
        note_window(f, "NEG-OPEN", boundary, until)
      });
      (until, gate)
    })
    .collect();
  env.a.proxy.cut(false);
  for (until, gate) in held {
    let open = env.a.proxy.seen(wire, |f| {
      f.action == "held" && note_window(&f.body, "NEG-OPEN", boundary, until)
    });
    env.a.proxy.fault_reply(&open, "NEG-MSG", Action::Drop);
    drop(gate);
    env.a.proxy.seen(wire, |f| {
      wire::reply_to(f, &open, "NEG-MSG") && f.action == "dropped"
    });
    ingest.advance(3);
  }
  let first = ingest.logged(log, "reconcile_finished", |f| f["outcome"] == "incomplete");
  ingest.logged(log, "window_split", |f| {
    f["run"] == first["run"]
      && f["reason"] == "neg_timeout"
      && f["since"] == boundary
      && f["until"] == reconnect
      && f["kind"] == 1
  });
  ingest.logged(log, "window_incomplete", |f| {
    f["run"] == first["run"]
      && f["reason"] == "split_budget"
      && f["since"] == boundary
      && f["until"] == mid
      && f["kind"] == 1
  });
  assert_gone(&env, &event);
  let wire = env.a.proxy.mark();
  let log = ingest.logs().len();
  ingest.send(json!({"op":"advance_calendar","seconds":60}));
  env.a.proxy.seen(wire, |f| {
    note_window(&f.body, "NEG-OPEN", boundary, mid) && f.sent.is_some()
  });
  ingest.logged(log, "reconcile_finished", |f| {
    f["run"] == first["run"] && f["outcome"] == "complete"
  });
  env.has(&event, A);
}

#[test]
fn monthly_due_survives_restart_and_does_not_block_reconnect() {
  let env = Fixture::new(1, 10_000, 10_000);
  let start = env.now / DAY * DAY + 16 * 3600;
  let options = |now| json!({"initial_unix_seconds":now, "monthly_period_days":1, "monthly_window_interval_seconds":6000});
  let mut first = env.start(&[(A, &env.a, 1000, 100)], options(start));
  ready(&mut first, A);
  first.kill();
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], options(start + 20 * 3600));
  ready(&mut ingest, A);
  ingest.send(json!({"op":"advance_calendar","seconds":5*3600}));
  let monthly = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly");
  let first_window = ingest.logged(0, "monthly_window_completed", |f| {
    f["run"] == monthly["run"]
  });
  assert_eq!(first_window["now"].as_u64().unwrap() % DAY, 17 * 3600);
  ingest.send(json!({"op":"advance_calendar","seconds":3*3600}));
  let log = ingest.logs().len();
  let wire = env.a.proxy.mark();
  env.a.proxy.cut(true);
  ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  let now = ingest.advance(0);
  let event = Signer::new(7).event(1, now - 7 * DAY, 0, vec![]);
  // Use ordinary live submission without advancing the host clock.
  env.a.relay.import(std::slice::from_ref(&event), true);
  env.a.proxy.cut(false);
  let run = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_complete(&mut ingest, &run["run"]);
  env.has(&event, A);
  assert!(
    !env.a.proxy.frames()[wire..]
      .iter()
      .any(|f| is(f, "COUNT", Request) && f.body[2]["since"] == 0)
  );
}

#[test]
fn kind5_live_before_bootstrap_fences_other_sources_first_post() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 3600");
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let survivor = signer.event(1, env.now - 10, 1, vec![]);
  let old = signer.event(
    5,
    env.now - 40 * DAY,
    2,
    vec![vec!["e".into(), victim.id.to_hex()]],
  );
  b.relay.import(&[victim.clone(), survivor.clone()], true);
  let hold = b.proxy.hold(Request, history_page);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  let sub = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request)
      && f.body[2]["limit"] == 0
      && f.body[2]["kinds"] == json!([5])
      && f.sent.is_some()
  });
  env
    .a
    .proxy
    .seen(0, |f| wire::reply_to(f, &sub, "EOSE") && f.sent.is_some());
  Relay::publish(&mut env.a.relay.socket(), &old);
  env.a.proxy.seen(0, |f| {
    wire::reply_to(f, &sub, "EVENT") && f.body[2]["id"] == json!(old.id) && f.sent.is_some()
  });
  drop(hold);
  ready(&mut ingest, B);
  env.has(&survivor, B);
  for generation in 0..=env.current_generation().unwrap() {
    assert!(
      env
        .generation(generation)
        .unwrap()
        .document(victim.id)
        .is_none()
    );
  }
}

#[test]
// SIGTERM while the kind 5 startup fence still holds (another source's kind 5 scan is held, so
// nothing may be published yet). The stop must be clean and prompt, the spool file must stay, and
// the restart must re-check the walked kind 5 history and finish the walk before it publishes
// the victim.
fn sigterm_while_the_kind5_startup_fence_holds_keeps_the_spool_and_the_fence() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 3600");
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let deletion = signer.event(
    5,
    env.now - 40 * DAY,
    1,
    vec![vec!["e".into(), victim.id.to_hex()]],
  );
  b.relay.import(std::slice::from_ref(&victim), true);
  Relay::publish(&mut env.a.relay.socket(), &deletion);
  let hold = b.proxy.hold(Request, history_page);
  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ingest.barrier();
  assert!(spool.exists(), "the fence keeps the spool gated");
  assert_gone(&env, &victim);

  let (status, took) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  assert!(took < std::time::Duration::from_secs(45), "{took:?}");
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "shutdown_finished")
  );
  assert!(
    spool.exists(),
    "an unacknowledged spool file survives the stop"
  );
  assert_gone(&env, &victim);
  drop(hold);

  let mut resumed = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut resumed, A);
  ready(&mut resumed, B);
  wait("startup spool acknowledged after the restart", || {
    (!spool.exists()).then_some(())
  });
  assert_gone(&env, &victim);
}

#[test]
fn latest_probe_skips_valid_size_exclusion_and_checks_an_older_window() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("[size_limits]\ncontent_bytes = 2048");
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let normal = signer.event(1, env.now - 5, 0, vec![]);
  let mut large = signer.event(1, env.now - 1, 1, vec![]);
  large.content = Sensitive::new("x".repeat(3000));
  signer.sign(&mut large);
  let mut writer = env.a.relay.socket();
  Relay::publish(&mut writer, &normal);
  Relay::publish(&mut writer, &large);
  env.has(&normal, A);
  wait("size rejection committed", || {
    env
      .metrics()
      .contains("result=\"rejected_size\",source=\"relay-a\"} 1")
      .then_some(())
  });
  let mark = env.a.proxy.mark();
  let log = ingest.logs().len();
  ingest.send(json!({"op":"advance_calendar","seconds":300}));
  env.a.proxy.seen(mark, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 1 && f.body[2]["until"] == large.created_at - 1
  });
  ingest.logged(log, "watchdog_checked", |f| {
    f["trigger"] == "latest" && f["eligible_gap"] == false
  });
  assert!(
    !ingest.logs()[log..]
      .iter()
      .any(|f| f["phase"] == "relay_disconnected")
  );

  let missing = signer.event(1, env.now - 3, 2, vec![]);
  env.a.proxy.drop_live(true);
  Relay::publish(&mut writer, &missing);
  let log = ingest.logs().len();
  ingest.send(json!({"op":"advance_calendar","seconds":300}));
  ingest.logged(log, "live_stalled", |f| f["trigger"] == "latest");
  let run = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_complete(&mut ingest, &run["run"]);
  env.has(&missing, A);
  assert_gone(&env, &large);
}

#[test]
fn neg_byte_overflow_splits_or_preserves_an_unsplittable_window() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("neg_control_bytes = 1024");
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let t = env.now - 20;
  let mut events = gap_set(&env, t, 12);
  events.extend(gap_set(&env, t + 1, 12));
  env.a.relay.import(&events, true);
  let run = ingest.sync(A, t, t + 1);
  ingest.logged(0, "window_split", |f| {
    f["run"] == run && f["reason"] == "neg_capacity"
  });
  assert_complete(&mut ingest, &run);
  env.matches(A, &env.a.relay, &[]);

  let t = t + 2;
  let original = Signer::new(7).event(1, t, 100, vec![]);
  env.a.proxy.drop_live(false);
  Relay::publish(&mut env.a.relay.socket(), &original);
  env.has(&original, A);
  env.a.proxy.drop_live(true);
  env.a.relay.delete(&[original.id]);
  env.a.relay.import(&gap_set(&env, t, 24), true);
  let run = narrow_sync(&env, &ingest, t);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "neg_capacity"
  });
  env.has(&original, A);
}

fn startup_fence_survives_loss(handoff_cut: bool) {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 3600");
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 10, 0, vec![]);
  let survivor = signer.event(1, env.now - 10, 1, vec![]);
  let deletion = signer.event(
    5,
    env.now - 40 * DAY,
    2,
    vec![vec!["e".into(), victim.id.to_hex()]],
  );
  b.relay.import(&[victim.clone(), survivor.clone()], true);
  let hold_b = b.proxy.hold(Request, history_page);
  let hold_live = handoff_cut.then(|| {
    env.a.proxy.hold(Request, |f| {
      f[0] == "REQ" && f[2]["limit"] == 0 && includes_notes(f)
    })
  });
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  b.proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  let startup = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request)
      && f.body[2]["limit"] == 0
      && f.body[2]["kinds"] == json!([5])
      && f.sent.is_some()
  });
  env.a.proxy.seen(0, |f| {
    wire::reply_to(f, &startup, "EOSE") && f.sent.is_some()
  });
  let mark = env.a.proxy.mark();
  let lost = if handoff_cut {
    drop(hold_b);
    let live = env
      .a
      .proxy
      .seen(mark, |f| f.action == "held" && includes_notes(&f.body));
    assert_eq!(live.connection, startup.connection);
    let eose = env.a.proxy.hold_reply(&live, "EOSE");
    drop(hold_live);
    env.a.proxy.seen(mark, |f| {
      wire::reply_to(f, &live, "EOSE") && f.action == "held"
    });
    env.a.proxy.cut(true);
    env.a.proxy.seen(mark, |f| {
      f.connection == live.connection && f.body[0] == "TRANSPORT-CLOSED"
    });
    drop(eose);
    None
  } else {
    let again = env.a.proxy.hold(Request, |f| {
      f[0] == "REQ" && f[2]["limit"] == 0 && f[2]["kinds"] == json!([5])
    });
    env.a.proxy.fault_reply(&startup, "EVENT", Action::Drop);
    env.a.proxy.inject(
      startup.connection,
      json!(["CLOSED", startup.body[1], "startup lease expired"]),
    );
    env.a.proxy.seen(mark, |f| {
      wire::reply_to(f, &startup, "CLOSED") && f.sent.is_some()
    });
    Some((again, hold_b))
  };

  let spool = env.spool(&[env.sourced(&victim, "local-spool", env.now)]);
  Relay::publish(&mut env.a.relay.socket(), &deletion);
  assert!(env.a.relay.ids(&[5]).contains(&deletion.id));
  if let Some((again, hold_b)) = lost {
    env.a.proxy.seen(mark, |f| {
      f.action == "held" && is(f, "REQ", Request) && f.body[1] == "kind5-startup"
    });
    ingest.barrier();
    assert!(
      spool.exists(),
      "CLOSED must keep the spool gated until re-bootstrap"
    );
    assert_gone(&env, &victim);
    assert_gone(&env, &survivor);
    drop(again);
    drop(hold_b);
  } else {
    env.a.proxy.cut(false);
  }

  ready(&mut ingest, A);
  ready(&mut ingest, B);
  env.has(&survivor, B);
  wait("startup spool acknowledged", || {
    (!spool.exists()).then_some(())
  });
  for generation in 0..=env.current_generation().unwrap() {
    let snapshot = env.generation(generation).unwrap();
    assert!(
      snapshot.document(victim.id).is_none(),
      "victim published in generation {generation} after startup fence loss"
    );
  }
  // The history was walked again from the top: A's relay was empty, so no cursor was left.
  env.a.proxy.seen(mark, |f| {
    f.direction == Request
      && history_page(&f.body)
      && f.body[2]["until"].is_null()
      && f.sent.is_some()
  });
}

#[test]
fn closed_startup_subscription_restarts_kind5_fence() {
  startup_fence_survives_loss(false);
}

#[test]
fn disconnected_startup_handoff_restarts_kind5_fence() {
  startup_fence_survives_loss(true);
}

#[test]
fn zero_req_cap_never_proves_absence() {
  let env = Fixture::with_req_limits(1, 10_000, 10_000, 0, None);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let event = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.has(&event, A);
  env.a.relay.delete(&[event.id]);

  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| id_query_has(f, event.id));
  let run = narrow_sync(&env, &ingest, event.created_at);
  let check = env.a.proxy.seen(mark, |f| {
    f.action == "held" && id_query_has(&f.body, event.id)
  });
  env.a.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&event), true);
  assert!(env.a.relay.ids(&[1]).contains(&event.id));
  drop(gate);

  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &check, "EOSE") && f.sent.is_some()
  });
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| wire::reply_to(f, &check, "EVENT"))
  );
  let result = ingest.finished(&run);
  assert!(
    env.snapshot().unwrap().document(event.id).is_some(),
    "zero-cap REQ and normal EOSE removed an ID that exists upstream"
  );
  assert_eq!(result["outcome"], "incomplete");
}

#[test]
fn incomplete_recovery_keeps_progress_and_allows_hourly_reconciliation() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], json!({"count_threshold": 2}));
  ready(&mut ingest, A);
  let note = Signer::new(7).event(1, env.now - 5, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &note);
  env.has(&note, A);
  let mark = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  let stuck = env.now - 2 * DAY;
  let profiles: Vec<_> = (7..10)
    .map(|key| Signer::new(key).event(0, stuck, 0, vec![]))
    .collect();
  env.a.relay.import(&profiles, true);
  env.a.proxy.cut(false);
  let recovery = ingest.logged(mark, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_eq!(ingest.finished(&recovery["run"])["outcome"], "incomplete");
  ingest.logged(mark, "window_incomplete", |f| {
    f["run"] == recovery["run"] && f["since"] == stuck && f["until"] == stuck
  });

  env.a.relay.delete(&[note.id]);
  let wire = env.a.proxy.mark();
  let mark = ingest.logs().len();
  ingest.send(json!({"op":"advance_calendar","seconds":3600}));
  let hourly = ingest.logged(mark, "reconcile_started", |f| f["trigger"] == "hourly");
  ingest.logged(mark, "reconcile_finished", |f| {
    f["run"] == hourly["run"] && f["outcome"] == "complete"
  });
  assert_gone(&env, &note);
  assert!(!env.a.proxy.frames()[wire..].iter().any(|f| {
    note_window(
      &f.body,
      "COUNT",
      recovery["since"].as_u64().unwrap(),
      recovery["until"].as_u64().unwrap(),
    )
  }));
}

#[test]
fn retried_recovery_manifest_can_still_be_approved() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let candidates = gap_set(&env, env.now - 10, 11);
  let mut writer = env.a.relay.socket();
  for event in &candidates {
    Relay::publish(&mut writer, event);
  }
  env.has(candidates.last().unwrap(), A);
  let mark = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  env
    .a
    .relay
    .delete(&ids(&candidates).into_iter().collect::<Vec<_>>());

  // Hold the profile NEG-OPEN to interrupt exactly that subscription.
  let gate = env.a.proxy.hold(Request, |f| {
    f[0] == "NEG-OPEN" && f[2]["kinds"] == json!([0])
  });
  let wire = env.a.proxy.mark();
  env.a.proxy.cut(false);
  let open = env.a.proxy.seen(wire, |f| {
    f.action == "held" && f.body[2]["kinds"] == json!([0])
  });
  env.a.proxy.fault_reply(
    &open,
    "NEG-MSG",
    Action::Send(json!(["NEG-ERR", open.body[1], "test incomplete window"])),
  );
  drop(gate);
  let start = ingest.logged(mark, "reconcile_started", |f| f["trigger"] == "reconnect");
  let run = &start["run"];
  assert_eq!(ingest.finished(run)["outcome"], "incomplete");
  let directory = env.data.join("reconcile-pending");
  let manifests = || {
    std::fs::read_dir(&directory)
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .collect::<Vec<_>>()
  };
  let initial = manifests();
  assert_eq!(initial.len(), 1);

  let mark = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  env.a.proxy.cut(false);
  ingest.logged(mark, "removal_deferred", |f| {
    f["run"] == *run && f["candidates"] == 11
  });
  ingest.logged(mark, "reconcile_finished", |f| {
    f["run"] == *run && f["outcome"] == "approval_required"
  });
  let replacement = manifests();
  assert_eq!(
    replacement.len(),
    1,
    "exactly one manifest must be available"
  );
  assert_ne!(
    initial, replacement,
    "each manifest publication has its own path"
  );

  for event in &candidates {
    env.has(event, A);
  }
  let approvals = env.data.join("reconcile-approvals");
  std::fs::create_dir_all(&approvals).unwrap();
  let stage = approvals.join(".stage");
  std::fs::copy(&replacement[0], &stage).unwrap();
  std::fs::rename(stage, approvals.join(format!("{run}.json"))).unwrap();
  ingest.logged(mark, "approval_applied", |f| f["run"] == *run);
  for event in &candidates {
    assert_gone(&env, event);
  }
}

#[test]
fn exhausted_split_budget_preserves_unverified_origins() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"count_threshold": 2, "max_window_splits": 1}),
  );
  ready(&mut ingest, A);
  let since = env.now - 10;
  let original = Signer::new(7).event(1, since + 1, 99, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &original);
  env.has(&original, A);
  env.a.relay.delete(&[original.id]);
  env.a.proxy.drop_live(true);
  let missing = gap_set(&env, since, 3);
  env.a.relay.import(&missing, true);
  let mark = env.a.proxy.mark();
  let run = ingest.sync(A, since, since + 3);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run
      && f["reason"] == "split_budget"
      && f["since"] == since
      && f["until"] == since + 1
  });
  assert!(!env.a.proxy.frames()[mark..].iter().any(|f| {
    note_window(&f.body, "NEG-OPEN", since, since + 1)
      || note_window(&f.body, "NEG-OPEN", since + 1, since + 1)
  }));
  env.has(&original, A);
  for event in &missing {
    assert_gone(&env, event);
  }
}

#[test]
fn latest_probe_does_not_reconnect_for_history_outside_recovery() {
  let env = Fixture::new(1, 10_000, 10_000);
  let old = Signer::new(7).event(1, env.now - 40 * DAY, 0, vec![]);
  env.a.relay.import(std::slice::from_ref(&old), true);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"initial_unix_seconds": env.now}),
  );
  ready(&mut ingest, A);
  let recent = Signer::new(7).event(1, env.now - 3, 1, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &recent);
  env.has(&recent, A);
  let from = ingest.logs().len();
  for step in 1..=2 {
    let wire = env.a.proxy.mark();
    ingest.send(json!({"op":"advance_calendar","seconds":300}));
    let now = env.now + step * 300;
    let req = env.a.proxy.seen(wire, |f| {
      is(f, "REQ", Request) && f.body[2]["limit"] == 1 && f.sent.is_some()
    });
    assert_eq!(req.body[2]["since"], now - 30 * DAY);
    assert_eq!(req.body[2]["until"], now);
    let older = env.a.proxy.seen(wire, |f| {
      is(f, "REQ", Request)
        && f.body[2]["limit"] == 1
        && f.body[2]["until"] == recent.created_at - 1
        && f.sent.is_some()
    });
    assert_eq!(older.body[2]["since"], now - 30 * DAY);
    env.a.proxy.seen(wire, |f| {
      wire::reply_to(f, &older, "EOSE") && f.sent.is_some()
    });
    ingest.logged(from, "watchdog_checked", |f| {
      f["trigger"] == "latest" && f["now"] == now && f["eligible_gap"] == false
    });
  }
  assert!(
    !ingest.logs()[from..]
      .iter()
      .any(|f| { f["phase"] == "relay_disconnected" || f["phase"] == "live_stalled" })
  );
  assert_gone(&env, &old);
}

fn assert_fragment_read_times_out(proxy: &super::proxy::Proxy, mark: usize, connection: usize) {
  let fragment = proxy.seen(mark, |f| {
    f.connection == connection && f.body[0] == "FRAGMENT"
  });
  let closed = proxy.seen(mark, |f| {
    f.connection == connection && f.body[0] == "TRANSPORT-CLOSED"
  });
  let elapsed = closed.at.duration_since(fragment.at);
  let count = proxy.frames()[mark..]
    .iter()
    .filter(|f| f.connection == connection && f.body[0] == "FRAGMENT")
    .count();
  assert!(count >= 20, "only {count} response fragments were sent");
  assert!(
    elapsed >= std::time::Duration::from_millis(300) && elapsed < std::time::Duration::from_secs(5),
    "fragment stream was read for {elapsed:?}"
  );
}

#[test]
fn startup_fragment_stream_hits_absolute_read_deadline() {
  let env = Fixture::new(1, 10_000, 10_000);
  env.a.proxy.fault(
    Response,
    |f| f[0] == "EOSE" && f[1] == "kind5-startup",
    Action::Fragment,
  );
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds": 1}),
  );
  let broken = env.a.proxy.seen(0, |f| f.action == "fragmented");
  assert_fragment_read_times_out(&env.a.proxy, 0, broken.connection);
  env.a.proxy.seen(0, |f| {
    f.connection != broken.connection
      && is(f, "EOSE", Response)
      && f.body[1] == "kind5-startup"
      && f.sent.is_some()
  });
  ready(&mut ingest, A);
}

#[test]
fn live_fragment_stream_hits_absolute_read_deadline_and_recovers() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds": 1}),
  );
  ready(&mut ingest, A);
  let event = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  let mark = env.a.proxy.mark();
  let log = ingest.logs().len();
  env.a.proxy.fault(
    Response,
    move |f| f[0] == "EVENT" && f[1] == "live" && f[2]["id"] == json!(event.id),
    Action::Fragment,
  );
  Relay::publish(&mut env.a.relay.socket(), &event);
  let broken = env.a.proxy.seen(mark, |f| f.action == "fragmented");
  assert_fragment_read_times_out(&env.a.proxy, mark, broken.connection);
  ingest.logged(log, "relay_disconnected", |f| f["reason"] == "transport");
  let run = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_complete(&mut ingest, &run["run"]);
  env.has(&event, A);
}
