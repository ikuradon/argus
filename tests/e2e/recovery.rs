use super::*;

fn live(env: &Fixture, mark: usize) -> Frame {
  env.a.proxy.seen(mark, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body) && f.sent.is_some()
  })
}

fn same_stream_pongs(env: &Fixture, ingest: &mut Ingest, connection: usize, ticks: usize) {
  for _ in 0..ticks {
    let wire = env.a.proxy.mark();
    let log = ingest.logs().len();
    ingest.advance(30);
    env.a.proxy.seen(wire, |f| {
      f.connection == connection && is(f, "PING", Request) && f.action == "pong_sent"
    });
    ingest.logged(log, "relay_pong_received", |f| f["source"] == A);
  }
}

fn no_reconnect(ingest: &Ingest, log: usize) {
  ingest.barrier();
  assert!(!ingest.logs()[log..].iter().any(|f| matches!(
    f["phase"].as_str(),
    Some("relay_connected" | "relay_disconnected" | "live_stalled")
  )));
}

#[test]
// C5(a)/C18, §3.6. The production window includes exactly 30 days, and all
// deadline observations use the same clock as the successful publication.
fn reconnect_uses_inclusive_thirty_day_window_and_production_budget() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let log = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  let reconnect_at = ingest.advance(0) + 120;
  let signer = Signer::new(7);
  let included = signer.event(1, reconnect_at - 30 * DAY, 1, vec![]);
  let excluded = signer.event(1, included.created_at - 1, 2, vec![]);
  let backdated = signer.event(1, reconnect_at - 2 * DAY, 3, vec![]);
  let events = [included.clone(), excluded.clone(), backdated.clone()];
  let mut writer = env.a.relay.socket();
  for event in &events {
    Relay::publish(&mut writer, event);
  }
  assert_eq!(ingest.advance(120), reconnect_at);
  let wire = env.a.proxy.mark();
  env.a.proxy.cut(false);
  let connection = ingest.logged(log, "relay_connected", |f| f["source"] == A);
  let started = ingest.logged(log, "reconcile_started", |f| {
    f["source"] == A && f["trigger"] == "reconnect"
  });
  assert_eq!(connection["now"], reconnect_at);
  assert_eq!(started["deadline_at"], reconnect_at + 3600);
  env.a.proxy.seen(wire, |f| {
    f.sent.is_some() && note_window(&f.body, "NEG-OPEN", included.created_at, reconnect_at)
  });
  let finished = ingest.finished(&started["run"]);
  assert_eq!(finished["outcome"], "complete");
  let completed = finished["published_at"].as_u64().unwrap();
  assert!((reconnect_at..=reconnect_at + 3600).contains(&completed));
  assert_eq!(
    env
      .generation(finished["generation"].as_u64().unwrap())
      .unwrap()
      .ids(A),
    ids(&[included, backdated])
  );
  assert_gone(&env, &excluded);
}

#[test]
// C18 §3.6. Control completion at a real boundary of a shortened policy.
fn recovery_budget_is_applied_before_and_after_deadline() {
  for delay in [9, 11] {
    let env = Fixture::new(1, 10_000, 10_000);
    let mut ingest = env.start(
      &[(A, &env.a, 250_000, 250)],
      json!({"recovery_deadline_seconds": 10, "query_timeout_seconds": 60}),
    );
    ready(&mut ingest, A);
    let mark = ingest.logs().len();
    env.a.proxy.cut(true);
    ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
    let event = Signer::new(7).event(1, env.now - 2 * DAY, 0, vec![]);
    Relay::publish(&mut env.a.relay.socket(), &event);
    let wire = env.a.proxy.mark();
    let gate = env.a.proxy.hold(Response, move |f| {
      f[0] == "EVENT" && f[2]["id"] == json!(event.id)
    });
    env.a.proxy.cut(false);
    let start = ingest.logged(mark, "reconcile_started", |f| {
      f["source"] == A && f["trigger"] == "reconnect"
    });
    let connected = ingest.logged(mark, "relay_connected", |f| f["source"] == A)["now"]
      .as_u64()
      .unwrap();
    assert_eq!(start["deadline_at"], connected + 10);
    env
      .a
      .proxy
      .seen(wire, |f| f.action == "held" && is(f, "EVENT", Response));
    assert_gone(&env, &event);
    assert_eq!(ingest.advance(delay), connected + delay);
    ingest.barrier();
    let late = |f: &Value| f["phase"] == "recovery_deadline_missed" && f["run"] == start["run"];
    assert_eq!(ingest.logs()[mark..].iter().any(late), delay > 10);
    drop(gate);
    let finish = ingest.finished(&start["run"]);
    assert_eq!(finish["outcome"], "complete");
    assert_eq!(finish["published_at"], connected + delay);
    env.matches(A, &env.a.relay, &[]);
  }
}

#[test]
// C18 §3.6. Prove the 299/300-second probe boundary while Pong and live delivery vary.
fn watchdog_recovers_stalled_delivery_while_pong_flows() {
  for lose in [false, true] {
    let env = Fixture::new(1, 10_000, 10_000);
    let mut ingest = env.relay_ingest();
    ready(&mut ingest, A);
    let connection = live(&env, 0).connection;
    let t0 = ingest.advance(0);
    let event = Signer::new(7).event(1, env.now, 0, vec![]);
    let first = env.a.proxy.mark();
    env.a.proxy.drop_live(lose);
    Relay::publish(&mut env.a.relay.socket(), &event);
    if lose {
      env.a.proxy.seen(first, |f| {
        f.action == "dropped" && f.body[2]["id"] == json!(event.id)
      });
    } else {
      env.has(&event, A);
    }
    let log = ingest.logs().len();
    same_stream_pongs(&env, &mut ingest, connection, 9);
    let wire = env.a.proxy.mark();
    assert_eq!(ingest.advance(29), t0 + 299);
    no_reconnect(&ingest, log);
    assert!(
      !env.a.proxy.frames()[wire..]
        .iter()
        .any(|f| { is(f, "REQ", Request) && f.body[2]["limit"] == 1 })
    );
    ingest.advance(1);
    let probe = env.a.proxy.seen(wire, |f| {
      is(f, "REQ", Request) && f.body[2]["limit"] == 1 && includes_notes(&f.body)
    });
    env.a.proxy.seen(wire, |f| {
      is(f, "EVENT", Response)
        && f.connection == probe.connection
        && f.body[1] == probe.body[1]
        && f.body[2]["id"] == json!(event.id)
        && f.sent.is_some()
    });
    let check = ingest.logged(log, "watchdog_checked", |f| {
      f["source"] == A && f["trigger"] == "latest"
    });
    assert_eq!(check["now"], t0 + 300);
    assert_eq!(check["eligible_gap"], lose);
    if lose {
      ingest.logged(log, "live_stalled", |f| {
        f["source"] == A && f["trigger"] == "latest"
      });
      let run = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect");
      assert_complete(&mut ingest, &run["run"]);
      assert_ne!(live(&env, wire).connection, connection);
      env.matches(A, &env.a.relay, &[]);
    } else {
      no_reconnect(&ingest, log);
      assert_eq!(
        env.snapshot().unwrap().ids(A),
        if lose {
          BTreeSet::new()
        } else {
          BTreeSet::from([event.id])
        }
      );
    }
  }
}

#[test]
// C18 §3.6. A functioning delivery path does not hide a 60-second Pong loss.
fn missing_pong_reconnects_at_sixty_seconds() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let subscription = live(&env, 0);
  let connection = subscription.connection;
  same_stream_pongs(&env, &mut ingest, connection, 1);
  let last_pong = ingest.advance(0);
  env.a.proxy.drop_pong();
  let (wire, log) = (env.a.proxy.mark(), ingest.logs().len());
  ingest.advance(30);
  env.a.proxy.seen(wire, |f| {
    f.connection == connection && f.action == "pong_blocked"
  });
  let event = Signer::new(7).event(1, env.now - 1, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.a.proxy.seen(wire, |f| {
    wire::reply_to(f, &subscription, "EVENT")
      && f.body[2]["id"] == json!(event.id)
      && f.sent.is_some()
  });
  env.has(&event, A);
  assert_eq!(ingest.advance(29), last_pong + 59);
  no_reconnect(&ingest, log);
  ingest.advance(1);
  let disconnect = ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  assert_eq!(disconnect["reason"], "pong_timeout");
  assert_eq!(disconnect["now"], last_pong + 60);
  assert_ne!(live(&env, wire).connection, connection);
}

#[test]
// C18 §3.6. A gap outside the newest two eligible windows is found by the hourly pass.
fn hourly_reconcile_detects_gap_at_one_day_boundary() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let t0 = ingest.advance(0);
  let at = t0 + 3600;
  let signer = Signer::new(7);
  let latest = signer.event(1, t0, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &latest);
  env.has(&latest, A);
  let prior = signer.event(1, t0 - 1, 90, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &prior);
  env.has(&prior, A);
  let old = signer.event(1, at - DAY, 1, vec![]);
  let older = signer.event(1, at - DAY - 1, 2, vec![]);
  env.a.proxy.drop_live(true);
  for event in [&old, &older] {
    Relay::publish(&mut env.a.relay.socket(), event);
  }
  let (wire, log) = (env.a.proxy.mark(), ingest.logs().len());
  ingest.send(json!({"op": "advance_calendar", "seconds": 3599}));
  let probe = env
    .a
    .proxy
    .seen(wire, |f| is(f, "REQ", Request) && f.body[2]["limit"] == 1);
  env.a.proxy.seen(wire, |f| {
    is(f, "EVENT", Response)
      && f.body[1] == probe.body[1]
      && f.connection == probe.connection
      && f.body[2]["id"] == json!(latest.id)
  });
  no_reconnect(&ingest, log);
  assert_gone(&env, &old);
  ingest.send(json!({"op": "advance_calendar", "seconds": 1}));
  env.a.proxy.seen(wire, |f| {
    note_window(&f.body, "NEG-OPEN", at - DAY, at) && f.sent.is_some()
  });
  ingest.logged(log, "live_stalled", |f| {
    f["trigger"] == "hourly" && f["source"] == A
  });
  let run = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_complete(&mut ingest, &run["run"]);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C18 §3.6. Daily inclusion and monthly deadline are independent of reconnect.
fn daily_and_monthly_respect_deadlines_night_and_window_spacing() {
  let env = Fixture::new(1, 10_000, 10_000);
  let midnight = env.now / DAY * DAY;
  let start = midnight + 12 * 3600;
  let mut ingest = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({
        "initial_unix_seconds": start, "monthly_night_utc": [2, 5],
        "monthly_window_interval_seconds": 60, "monthly_period_days": 30, "count_threshold": 3,
    }),
  );
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let latest = signer.event(1, start - 1, 0, vec![]);
  let prior = signer.event(1, start - 2, 10, vec![]);
  env.a.relay.import(&[latest.clone(), prior.clone()], true);
  let seed = ingest.sync(A, prior.created_at, latest.created_at);
  assert_complete(&mut ingest, &seed);
  let daily_boundary = start + DAY - 30 * DAY;
  let daily = signer.event(1, daily_boundary, 1, vec![]);
  let outside = signer.event(1, daily_boundary - 1, 2, vec![]);
  let old = signer.event(1, start - 60 * DAY, 3, vec![]);
  let older = signer.event(1, start - 61 * DAY, 4, vec![]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(
    &[daily.clone(), outside.clone(), old.clone(), older.clone()],
    true,
  );
  let (wire, log) = (env.a.proxy.mark(), ingest.logs().len());
  ingest.send(json!({"op": "advance_calendar", "seconds": DAY - 1}));
  no_reconnect(&ingest, log);
  assert_gone(&env, &daily);
  ingest.send(json!({"op": "advance_calendar", "seconds": 1}));
  let day = ingest.logged(log, "reconcile_started", |f| {
    f["trigger"] == "daily" && f["source"] == A
  });
  env.a.proxy.seen(wire, |f| {
    note_window(&f.body, "NEG-OPEN", daily_boundary, start + DAY) && f.sent.is_some()
  });
  let done = ingest.finished(&day["run"]);
  assert_eq!(done["outcome"], "complete");
  assert_eq!(done["published_at"], start + DAY);
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&[latest, prior, daily]));
  ingest.send(json!({"op": "advance_calendar", "seconds": 29 * DAY}));
  no_reconnect(&ingest, log);
  assert_gone(&env, &old);
  assert!(
    !ingest.logs()[log..]
      .iter()
      .any(|f| f["trigger"] == "monthly")
  );
  ingest.send(json!({"op": "advance_calendar", "seconds": 14 * 3600}));
  let monthly = ingest.logged(log, "reconcile_started", |f| {
    f["trigger"] == "monthly" && f["source"] == A
  });
  assert_eq!(monthly["since"], 0);
  let first = ingest.logged(log, "monthly_window_completed", |f| {
    f["run"] == monthly["run"]
  });
  assert_eq!(first["now"].as_u64().unwrap() % DAY, 2 * 3600);
  ingest.send(json!({"op": "advance_calendar", "seconds": 59}));
  ingest.barrier();
  let windows = || {
    ingest
      .logs()
      .into_iter()
      .filter(|f| f["phase"] == "monthly_window_started" && f["run"] == monthly["run"])
      .collect::<Vec<_>>()
  };
  assert_eq!(windows().len(), 1);
  ingest.send(json!({"op": "advance_calendar", "seconds": 1}));
  ingest.logged(log, "monthly_window_started", |f| {
    f["run"] == monthly["run"] && f["now"] == json!(first["now"].as_u64().unwrap() + 60)
  });
  while !ingest
    .logs()
    .iter()
    .any(|f| f["phase"] == "reconcile_finished" && f["run"] == monthly["run"])
  {
    let now = ingest.send(json!({"op":"advance_calendar","seconds":60}))["now"]
      .as_u64()
      .unwrap();
    ingest.barrier();
    assert!(
      now <= start + 31 * DAY,
      "monthly reconciliation exceeded its logical deadline"
    );
  }
  let frames = env.a.proxy.frames();
  let monthly_windows = ingest
    .logs()
    .into_iter()
    .filter(|f| f["phase"] == "monthly_window_started" && f["run"] == monthly["run"])
    .collect::<Vec<_>>();
  assert!(monthly_windows.len() >= 2);
  let mut previous = None;
  for window in monthly_windows {
    let at = window["now"].as_u64().unwrap();
    assert!((2 * 3600..5 * 3600).contains(&(at % DAY)));
    assert!(previous.is_none_or(|earlier| at >= earlier + 60));
    previous = Some(at);
    assert!(frames[wire..].iter().any(|f| is(f, "NEG-OPEN", Request)
      && f.sent.is_some()
      && f.body[2]["since"] == window["since"]
      && f.body[2]["until"] == window["until"]));
  }
  let done = ingest.finished(&monthly["run"]);
  assert_eq!(done["outcome"], "complete");
  assert!(done["published_at"].as_u64().unwrap() <= start + 31 * DAY);
  env.matches(A, &env.a.relay, &[]);
  no_reconnect(&ingest, log);
}
#[test]
fn monthly_night_cutoff_stops_active_io_and_resumes_the_checkpoint_next_night() {
  monthly_night_cutoff_resumes_in_order(true);
}

#[test]
fn monthly_night_cutoff_before_attempt_preserves_unvisited_order() {
  monthly_night_cutoff_resumes_in_order(false);
}

fn monthly_night_cutoff_resumes_in_order(attempted: bool) {
  use std::time::{Duration, Instant};

  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("monthly_night_utc = [19, 20]");
  let start = env.now / DAY * DAY + 20 * 3600 - 120;
  let due = start + DAY;
  let closing = due + 120;
  let next_night = closing / DAY * DAY + DAY + 19 * 3600;
  let launch = |now| {
    env.launch(
      &[(A, &env.a, 1000, 100, &[1, 42, 1111])],
      Some(json!({
          "initial_unix_seconds": now,
          "monthly_period_days": 1,
          "monthly_window_interval_seconds": 1,
          "query_timeout_seconds": 20
      })),
      &[],
      None,
    )
  };
  let mut ingest = launch(start);
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let historical = Signer::new(7).event(1, start - 40 * DAY, 1, vec![]);
  env.a.relay.import(std::slice::from_ref(&historical), true);
  let mark = env.a.proxy.mark();
  let held = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "NEG-OPEN", 0, due));
  assert_eq!(
    ingest.send(json!({"op":"advance_calendar","seconds":DAY}))["now"],
    due
  );
  let run = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  ingest.logged(0, "monthly_window_completed", |f| {
    f["run"] == run && f["kind"] == 5
  });
  if attempted {
    ingest.send(json!({"op":"advance_calendar","seconds":1}));
    env.a.proxy.seen(mark, |f| {
      f.action == "held" && note_window(&f.body, "NEG-OPEN", 0, due)
    });
  }
  assert_eq!(
    ingest.send(json!({"op":"advance_calendar","seconds":120 - u64::from(attempted)}))["now"],
    closing
  );
  let began = Instant::now();
  let cutoff = wait("monthly cutoff persists an incomplete checkpoint", || {
    assert!(
      began.elapsed() < Duration::from_secs(4),
      "active scan did not stop at the night cutoff"
    );
    ingest
      .logs()
      .into_iter()
      .find(|f| f["run"] == run && f["phase"] == "reconcile_finished")
  });
  assert_eq!(cutoff["outcome"], "incomplete");
  assert_eq!(cutoff["published_at"], closing);
  assert!(
    ingest
      .logs()
      .iter()
      .any(|f| f["run"] == run && f["reason"] == "night_end")
  );
  let checkpoint: Value =
    serde_json::from_slice(&std::fs::read(env.data.join("reconcile-schedule").join(A)).unwrap())
      .unwrap();
  let order = if attempted {
    [42, 1111, 1]
  } else {
    [1, 42, 1111]
  };
  assert_eq!(checkpoint["cycle"]["pending"], window_stack(order, due));
  assert_gone(&env, &historical);
  drop(held);
  ingest.kill();

  let mut resumed = launch(closing);
  ready(&mut resumed, A);
  resumed.send(json!({"op":"advance_calendar","seconds":next_night - closing - 1}));
  resumed.barrier();
  assert!(!resumed.logs().iter().any(|f| f["trigger"] == "monthly"));
  let mark = env.a.proxy.mark();
  resumed.send(json!({"op":"advance_calendar","seconds":1}));
  let run = resumed.logged(0, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  assert_monthly_wire_order(&env, &mut resumed, mark, &run, order, due);
  assert_eq!(resumed.finished(&run)["outcome"], "complete");
  assert!(
    !resumed
      .logs()
      .iter()
      .any(|f| f["run"] == run && f["phase"] == "monthly_window_started" && f["kind"] == 5)
  );
  env.has(&historical, A);
}

#[test]
// SIGTERM while a recovery window is being scanned. The window must not be
// reported complete, and the next process must run it again to completion.
fn sigterm_during_a_recovery_window_leaves_it_incomplete_and_resumable() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({"recovery_deadline_seconds": 3600, "query_timeout_seconds": 60}),
  );
  ready(&mut ingest, A);
  let mark = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  let event = Signer::new(7).event(1, env.now - 2 * DAY, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  let wire = env.a.proxy.mark();
  let gate = env.a.proxy.hold(Response, move |f| {
    f[0] == "EVENT" && f[2]["id"] == json!(event.id)
  });
  env.a.proxy.cut(false);
  let started = ingest.logged(mark, "reconcile_started", |f| {
    f["source"] == A && f["trigger"] == "reconnect"
  });
  env
    .a
    .proxy
    .seen(wire, |f| f.action == "held" && is(f, "EVENT", Response));
  assert_gone(&env, &event);

  let (status, took) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  assert!(took < std::time::Duration::from_secs(45), "{took:?}");
  let logs = ingest.logs();
  assert!(logs.iter().any(|f| f["phase"] == "shutdown_finished"));
  assert!(
    !logs.iter().any(|f| f["phase"] == "reconcile_finished"
      && f["run"] == started["run"]
      && f["outcome"] == "complete"),
    "an interrupted window is never reported complete"
  );
  assert_gone(&env, &event);
  drop(gate);

  let mut resumed = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({"recovery_deadline_seconds": 3600, "query_timeout_seconds": 60}),
  );
  ready(&mut resumed, A);
  let again = resumed.logged(0, "reconcile_started", |f| {
    f["source"] == A && f["trigger"] == "initial"
  });
  assert_eq!(resumed.finished(&again["run"])["outcome"], "complete");
  env.has(&event, A);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// SIGTERM in the middle of a monthly window. The persisted checkpoint is not
// advanced past work that was not committed, so the cycle resumes and completes.
fn sigterm_during_a_monthly_window_keeps_the_checkpoint_and_resumes() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("monthly_night_utc = [19, 20]");
  let start = env.now / DAY * DAY + 19 * 3600 + 60;
  let due = start + DAY;
  let launch = |now| {
    env.launch(
      &[(A, &env.a, 1000, 100, &[1, 42, 1111])],
      Some(json!({
          "initial_unix_seconds": now,
          "monthly_period_days": 1,
          "monthly_window_interval_seconds": 1,
          "query_timeout_seconds": 20
      })),
      &[],
      None,
    )
  };
  let mut ingest = launch(start);
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let historical = Signer::new(7).event(1, start - 40 * DAY, 1, vec![]);
  env.a.relay.import(std::slice::from_ref(&historical), true);
  let mark = env.a.proxy.mark();
  let held = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "NEG-OPEN", 0, due));
  assert_eq!(
    ingest.send(json!({"op":"advance_calendar","seconds":DAY}))["now"],
    due
  );
  let run = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  ingest.logged(0, "monthly_window_completed", |f| {
    f["run"] == run && f["kind"] == 5
  });
  ingest.send(json!({"op":"advance_calendar","seconds":1}));
  env.a.proxy.seen(mark, |f| {
    f.action == "held" && note_window(&f.body, "NEG-OPEN", 0, due)
  });
  let checkpoint = env.data.join("reconcile-schedule").join(A);
  let before = std::fs::read(&checkpoint).unwrap();

  let (status, took) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  assert!(took < std::time::Duration::from_secs(45), "{took:?}");
  let logs = ingest.logs();
  assert!(logs.iter().any(|f| f["phase"] == "shutdown_finished"));
  assert!(
    !logs
      .iter()
      .any(|f| f["run"] == run && f["phase"] == "reconcile_finished"),
    "the interrupted monthly run is not finished"
  );
  assert_eq!(
    logs
      .iter()
      .filter(|f| f["run"] == run && f["phase"] == "monthly_window_completed")
      .map(|f| f["kind"].clone())
      .collect::<Vec<_>>(),
    [json!(5)],
    "only the window that finished before the signal is complete"
  );
  assert_eq!(
    std::fs::read(&checkpoint).unwrap(),
    before,
    "the checkpoint does not move without durable work"
  );
  assert_gone(&env, &historical);
  drop(held);

  let mut resumed = launch(due + 30);
  ready(&mut resumed, A);
  let run = resumed.logged(0, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  // The test clock is manual: each completed window needs one second before the next starts.
  let mut advanced = 0;
  let finished = wait("the resumed monthly run to finish", || {
    let logs = resumed.logs();
    let completed = logs
      .iter()
      .filter(|f| f["run"] == run && f["phase"] == "monthly_window_completed")
      .count();
    if completed > advanced {
      advanced = completed;
      resumed.send(json!({"op":"advance_calendar","seconds":1}));
    }
    logs
      .into_iter()
      .find(|f| f["run"] == run && f["phase"] == "reconcile_finished")
  });
  assert_eq!(finished["outcome"], "complete");
  env.has(&historical, A);
}

fn window_stack(order: [u16; 3], until: u64) -> Value {
  Value::Array(
    order
      .into_iter()
      .rev()
      .map(|kind| json!([kind, {"since":0,"until":until}]))
      .collect(),
  )
}

fn assert_monthly_wire_order(
  env: &Fixture,
  ingest: &mut Ingest,
  mark: usize,
  run: &Value,
  order: [u16; 3],
  until: u64,
) {
  let mut after = 0;
  for kind in order {
    let request = ingest.logged(after, "source_wire_request", |f| {
      f["run"] == *run && f["verb"] == "COUNT"
    });
    let count = env.a.proxy.seen(mark, |f| {
      is(f, "COUNT", Request) && f.body[1] == request["wire_id"] && f.sent.is_some()
    });
    assert_eq!(count.body[2]["kinds"], json!([kind]));
    assert_eq!(count.body[2]["since"], 0);
    assert_eq!(count.body[2]["until"], until);
    ingest.logged(after, "monthly_window_completed", |f| {
      f["run"] == *run && f["kind"] == kind
    });
    after = ingest.logs().iter().position(|f| *f == request).unwrap() + 1;
    ingest.send(json!({"op":"advance_calendar","seconds":1}));
  }
}

#[test]
fn monthly_approval_cutoff_resumes_unvisited_windows_before_attempted_window() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("monthly_night_utc = [19, 20]");
  let closing = env.now / DAY * DAY + 20 * 3600;
  let start = closing - 120;
  let next_night = closing + DAY - 3600;
  let until = start - DAY;
  let launch = |now| {
    env.launch(
      &[(A, &env.a, 1000, 100, &[1, 42, 1111])],
      Some(json!({"initial_unix_seconds":now,"monthly_window_interval_seconds":1})),
      &[],
      None,
    )
  };
  let mut ingest = launch(start);
  ready(&mut ingest, A);
  ingest.kill();
  let path = env.data.join("reconcile-schedule").join(A);
  let mut checkpoint: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  let due = checkpoint["due"].clone();
  checkpoint["approvals"] = window_stack([1, 42, 1111], until);
  std::fs::write(&path, checkpoint.to_string()).unwrap();
  let held = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "NEG-OPEN", 0, until));
  let mut ingest = launch(start);
  ready(&mut ingest, A);
  let run = ingest.logged(0, "reconcile_started", |f| {
    f["trigger"] == "monthly_approval"
  })["run"]
    .clone();
  env.a.proxy.seen(0, |f| {
    f.action == "held" && note_window(&f.body, "NEG-OPEN", 0, until)
  });
  ingest.send(json!({"op":"advance_calendar","seconds":120}));
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  let checkpoint: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  let order = [42, 1111, 1];
  assert_eq!(checkpoint["approvals"], window_stack(order, until));
  assert_eq!(checkpoint["due"], due);
  assert!(checkpoint["cycle"].is_null());
  drop(held);
  ingest.kill();

  let mut ingest = launch(closing);
  ready(&mut ingest, A);
  ingest.send(json!({"op":"advance_calendar","seconds":next_night - closing - 1}));
  ingest.barrier();
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["trigger"] == "monthly_approval")
  );
  let mark = env.a.proxy.mark();
  ingest.send(json!({"op":"advance_calendar","seconds":1}));
  let run = ingest.logged(0, "reconcile_started", |f| {
    f["trigger"] == "monthly_approval"
  })["run"]
    .clone();
  assert_monthly_wire_order(&env, &mut ingest, mark, &run, order, until);
  assert_eq!(ingest.finished(&run)["outcome"], "complete");
  let checkpoint: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  assert_eq!(checkpoint["approvals"], json!([]));
  assert_eq!(checkpoint["due"], due);
}

#[test]
fn monthly_dns_at_cutoff_releases_short_reconciliation_and_recovery() {
  use std::time::{Duration, Instant};

  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("monthly_night_utc = [19, 20]");
  let start = env.now / DAY * DAY + 20 * 3600 - 120;
  let due = start + DAY;
  let closing = due + 120;
  let gate = env.root().join("monthly-dns");
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1])],
    Some(json!({
        "initial_unix_seconds": start,
        "monthly_period_days": 1,
        "monthly_window_interval_seconds": 1,
        "monthly_dns_gate": gate,
    })),
    &[],
    None,
  );
  ready(&mut ingest, A);
  let mark = env.a.proxy.mark();
  std::fs::write(&gate, []).unwrap();
  ingest.send(json!({"op":"advance_calendar","seconds":DAY}));
  let run = ingest.logged(0, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  ingest.logged(0, "monthly_dns_waiting", |f| f["run"] == run);
  let after = ingest.logs().len();
  ingest.send(json!({"op":"advance_calendar","seconds":120}));
  let began = Instant::now();
  let cutoff = wait("monthly cutoff during name resolution", || {
    assert!(began.elapsed() < Duration::from_secs(4));
    ingest
      .logs()
      .into_iter()
      .find(|f| f["run"] == run && f["phase"] == "reconcile_finished")
  });
  assert_eq!(cutoff["outcome"], "incomplete");
  assert_eq!(cutoff["published_at"], closing);
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "night_end"
  });
  let checkpoint: Value =
    serde_json::from_slice(&std::fs::read(env.data.join("reconcile-schedule").join(A)).unwrap())
      .unwrap();
  assert_eq!(
    checkpoint["cycle"]["pending"],
    json!([[5, {"since":0,"until":due}], [1, {"since":0,"until":due}]])
  );

  ingest.send(json!({"op":"advance_calendar","seconds":3600}));
  let hourly = ingest.logged(after, "reconcile_started", |f| f["trigger"] == "hourly");
  assert_complete(&mut ingest, &hourly["run"]);
  let after = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(after, "relay_disconnected", |f| f["source"] == A);
  let event = Signer::new(7).event(1, due - 2 * DAY, 1, vec![]);
  env.a.relay.import(std::slice::from_ref(&event), true);
  env.a.proxy.cut(false);
  let reconnect = ingest.logged(after, "reconcile_started", |f| f["trigger"] == "reconnect");
  assert_complete(&mut ingest, &reconnect["run"]);
  env.has(&event, A);
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["run"] == run && f["phase"] == "source_wire_request")
  );
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| { is(f, "COUNT", Request) && f.body[2]["since"] == 0 && f.body[2]["until"] == due })
  );
  std::fs::remove_file(gate).unwrap();

  let mark = env.a.proxy.mark();
  let after = ingest.logs().len();
  let next_night = closing + DAY - 3600;
  ingest.send(json!({"op":"advance_calendar","seconds":next_night - closing - 3600}));
  let retry =
    ingest.logged(after, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  let first = ingest.logged(after, "source_wire_request", |f| {
    f["run"] == retry && f["verb"] == "COUNT"
  });
  let frame = env.a.proxy.seen(mark, |f| {
    is(f, "COUNT", Request) && f.body[1] == first["wire_id"] && f.sent.is_some()
  });
  assert!(note_window(&frame.body, "COUNT", 0, due));
  ingest.logged(after, "monthly_window_completed", |f| {
    f["run"] == retry && f["kind"] == 1
  });
  ingest.send(json!({"op":"advance_calendar","seconds":1}));
  assert_complete(&mut ingest, &retry);
}

#[test]
fn monthly_snapshot_wait_ends_at_cutoff_before_checkpoint_becomes_durable() {
  use std::time::{Duration, Instant};

  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("monthly_night_utc = [19, 20]");
  let start = env.now / DAY * DAY + 20 * 3600 - 120;
  let due = start + DAY;
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1])],
    Some(json!({"initial_unix_seconds":start,"monthly_period_days":1})),
    &[],
    None,
  );
  ready(&mut ingest, A);
  let path = env.data.join("reconcile-schedule").join(A);
  let before = std::fs::read(&path).unwrap();
  let after = ingest.logs().len();
  let mark = env.a.proxy.mark();
  let held = env.a.proxy.hold(Request, move |f| {
    f[0] == "COUNT" && f[2]["since"] == 0 && f[2]["until"] == due
  });
  ingest.send(json!({"op":"advance_calendar","seconds":DAY}));
  let run = ingest.logged(after, "reconcile_started", |f| f["trigger"] == "monthly")["run"].clone();
  env
    .a
    .proxy
    .seen(mark, |f| f.action == "held" && is(f, "COUNT", Request));
  ingest.send(json!({"op":"hold_writer"}));
  drop(held);
  ingest.logged(after, "monthly_window_started", |f| f["run"] == run);
  ingest.send(json!({"op":"advance_calendar","seconds":120}));
  let began = Instant::now();
  wait(
    "monthly snapshot waiter leaves the gate before the writer resumes",
    || {
      assert!(began.elapsed() < Duration::from_secs(4));
      ingest.logs().into_iter().find(|f| {
        f["run"] == run && f["phase"] == "window_incomplete" && f["reason"] == "night_end"
      })
    },
  );
  assert_eq!(std::fs::read(&path).unwrap(), before);
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["run"] == run && f["phase"] == "reconcile_finished")
  );
  ingest.send(json!({"op":"release_writer"}));
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  assert_ne!(std::fs::read(&path).unwrap(), before);
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["run"] == run && f["verb"] == "NEG-OPEN")
  );
}
