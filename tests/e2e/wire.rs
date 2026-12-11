use argus_nostr::NegClient;

use super::*;

fn list(frame: &Frame) -> BTreeSet<EventId> {
  serde_json::from_value(frame.body[2]["ids"].clone()).unwrap()
}

pub(super) fn reply_to(frame: &Frame, request: &Frame, verb: &str) -> bool {
  is(frame, verb, Response)
    && frame.connection == request.connection
    && frame.body[1] == request.body[1]
}

#[test]
// C16 §3.6: neither absent EOSE nor another subscription's EOSE proves absence.
fn confirmation_timeout_keeps_source() {
  incomplete_confirmation(Action::Drop, "ids_timeout");
}

#[test]
// C16 §3.6: the only delivered EOSE belongs to another subscription.
fn confirmation_wrong_subscription_eose_keeps_source() {
  incomplete_confirmation(
    Action::Replace(|_| json!(["EOSE", "unrelated-subscription"])),
    "ids_wrong_eose",
  );
}

#[test]
fn exact_id_positive_fetch_reports_filter_mismatch_and_defers_absence() {
  exact_id_filter_mismatch(true);
}

#[test]
fn exact_id_absence_confirmation_reports_filter_mismatch_and_retains_source() {
  exact_id_filter_mismatch(false);
}

fn exact_id_filter_mismatch(positive: bool) {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let time = env.now - 10;
  let retained = signer.event(1, time, 0, vec![]);
  let needed = signer.event(1, time, 1, vec![]);
  let unrelated = signer.event(1, time, 2, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &retained);
  env.has(&retained, A);
  env.a.relay.delete(&[retained.id]);
  if positive {
    env.a.proxy.drop_live(true);
    env.a.relay.import(std::slice::from_ref(&needed), true);
  }

  let (requested_id, stage, reply_verb) = if positive {
    (needed.id, "positive_fetch", "EVENT")
  } else {
    (retained.id, "absence_confirmation", "EOSE")
  };
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |frame| id_query_has(frame, requested_id));
  let run = narrow_sync(&env, &ingest, time);
  let request = env.a.proxy.seen(mark, |frame| {
    is(frame, "REQ", Request) && frame.action == "held" && id_query_has(&frame.body, requested_id)
  });
  assert_eq!(list(&request), BTreeSet::from([requested_id]));
  env.a.proxy.fault_reply(
    &request,
    reply_verb,
    Action::Send(json!(["EVENT", request.body[1], unrelated])),
  );
  drop(gate);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |fields| {
    fields["run"] == run
      && fields["reason"] == "ids_protocol"
      && fields["ids_stage"] == stage
      && fields["ids_detail"] == "response_filter"
      && fields["consecutive_failures"] == 1
  });
  wait("legacy and detailed protocol counters", || {
    let metrics = env.metrics();
    let classified = metrics.lines().any(|line| {
      line.starts_with("argus_sync_ids_protocol_total{")
        && line.contains(r#"reason="response_filter""#)
        && line.contains(&format!(r#"source="{A}""#))
        && line.contains(&format!(r#"stage="{stage}""#))
        && line.ends_with("} 1")
    });
    let legacy = metrics.lines().any(|line| {
      line == format!(r#"argus_sync_incomplete_total{{reason="ids_protocol",source="{A}"}} 1"#)
    });
    (classified && legacy).then_some(())
  });
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    BTreeSet::from([retained.id])
  );
  if positive {
    assert!(
      !env.a.proxy.frames()[mark..]
        .iter()
        .any(|f| { is(f, "REQ", Request) && id_query_has(&f.body, retained.id) })
    );
  }

  let retry = narrow_sync(&env, &ingest, time);
  assert_complete(&mut ingest, &retry);
  let expected = if positive {
    BTreeSet::from([needed.id])
  } else {
    BTreeSet::new()
  };
  assert_eq!(env.snapshot().unwrap().ids(A), expected);
}

#[test]
// C11/C16 §3.6: compare COUNT==threshold and threshold+1. A held child
// response must preclude that exact child NEG even on a separate connection.
fn count_child_reply_gates_neg_and_split_covers_inclusive_window() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1])],
    Some(json!({"count_threshold": 2})),
    &[],
    None,
  );
  ready(&mut ingest, A);
  let start = env.now - 30;
  let end = start + 3;
  let mid = start + 1;
  let signer = Signer::new(7);
  let left = [
    signer.event(1, start, 0, vec![]),
    signer.event(1, mid, 1, vec![]),
  ];
  let right = signer.event(1, end, 2, vec![]);
  env.a.relay.import(&left, true);
  let exact = env.a.proxy.mark();
  let run = ingest.sync(A, start, mid);
  assert_complete(&mut ingest, &run);
  env.a.proxy.seen(exact, |f| {
    note_window(&f.body, "NEG-OPEN", start, mid) && f.sent.is_some()
  });
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "window_split" && f["run"] == run)
  );

  env.a.relay.import(std::slice::from_ref(&right), true);
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "COUNT", start, mid));
  let run = ingest.sync(A, start, end);
  let count = env.a.proxy.seen(mark, |f| {
    f.action == "held" && note_window(&f.body, "COUNT", start, mid)
  });
  let held = env.a.proxy.hold_reply(&count, "COUNT");
  drop(gate);
  env
    .a
    .proxy
    .seen(mark, |f| reply_to(f, &count, "COUNT") && f.action == "held");
  ingest.barrier();
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| note_window(&f.body, "NEG-OPEN", start, mid))
  );
  drop(held);
  let released = env
    .a
    .proxy
    .seen(mark, |f| reply_to(f, &count, "COUNT") && f.sent.is_some());
  assert_eq!(released.body[2]["count"], 2);
  assert_ne!(released.body[2]["limited"], true);
  assert_complete(&mut ingest, &run);

  let frames = env.a.proxy.frames();
  let negs: Vec<_> = frames[mark..]
    .iter()
    .filter(|f| is(f, "NEG-OPEN", Request) && includes_notes(&f.body))
    .collect();
  let windows: BTreeSet<_> = negs
    .iter()
    .map(|f| {
      (
        f.body[2]["since"].as_u64().unwrap(),
        f.body[2]["until"].as_u64().unwrap(),
      )
    })
    .collect();
  assert_eq!(negs.len(), 2);
  assert_eq!(windows, BTreeSet::from([(start, mid), (mid + 1, end)]));
  for neg in negs {
    assert!(frames[mark..].iter().any(|c| {
      is(c, "COUNT", Request)
        && c.body[2] == neg.body[2]
        && frames[mark..].iter().any(|reply| {
          reply_to(reply, c, "COUNT")
            && reply.sending.is_some_and(|sending| sending <= neg.at)
            && reply.body[2]["limited"] != true
        })
    }));
  }
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    ids(&[left[0].clone(), left[1].clone(), right])
  );
}

#[test]
// C11/C16 §3.6: count preflight cannot split a one-second over-cap window.
fn count_over_cap_single_second_is_incomplete() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], json!({"count_threshold": 2}));
  ready(&mut ingest, A);
  let t = env.now - 5;
  let events = gap_set(&env, t, 4);
  Relay::publish(&mut env.a.relay.socket(), &events[0]);
  env.has(&events[0], A);
  env.a.relay.delete(&[events[0].id]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(&events[1..], true);
  let mark = env.a.proxy.mark();
  let run = narrow_sync(&env, &ingest, t);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  env.a.proxy.seen(mark, |f| {
    is(f, "COUNT", Response) && f.body[2]["count"] == 3 && f.sent.is_some()
  });
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| note_window(&f.body, "NEG-OPEN", t, t))
  );
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&events[..1]));
}

#[test]
// C11/C16 §3.6. Grow a real upstream from 0 to > the Argus hard bound
// between successful COUNT and actual NEG. The fork can still answer.
fn count_then_growth_beyond_argus_neg_cap_preserves_document() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"count_threshold": 2, "max_neg_events": 4}),
  );
  ready(&mut ingest, A);
  let t = env.now - 5;
  let events = gap_set(&env, t, 6);
  Relay::publish(&mut env.a.relay.socket(), &events[0]);
  env.has(&events[0], A);
  env.a.relay.delete(&[events[0].id]);
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "COUNT", t, t));
  let run = narrow_sync(&env, &ingest, t);
  let count = env.a.proxy.seen(mark, |f| {
    f.action == "held" && note_window(&f.body, "COUNT", t, t)
  });
  let response = env.a.proxy.hold_reply(&count, "COUNT");
  drop(gate);
  env.a.proxy.seen(mark, |f| {
    reply_to(f, &count, "COUNT") && f.action == "held" && f.body[2]["count"] == 0
  });
  env.a.proxy.drop_live(true);
  env.a.relay.import(&events[1..], true);
  assert_eq!(env.a.relay.ids(&[1]), ids(&events[1..]));
  drop(response);
  let neg = env
    .a
    .proxy
    .seen(mark, |f| note_window(&f.body, "NEG-OPEN", t, t));
  env
    .a
    .proxy
    .seen(mark, |f| reply_to(f, &neg, "NEG-MSG") && f.sent.is_some());
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&events[..1]));
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, events[0].id))
  );
}

#[test]
// A window whose relay COUNT is low (under the threshold) but which holds more local
// rows than one NEG may take is split by `local_limit` without the writer building its whole local
// slice: the snapshot stops one row over the limit, so `local` is that and never the window's rows.
fn a_window_over_the_local_limit_splits_before_its_snapshot_is_built() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100)], json!({"max_neg_events": 4}));
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let t = env.now - 100;
  let events: Vec<_> = (0..12)
    .map(|n| signer.event(1, t + n as u64, n, vec![]))
    .collect();
  for event in &events {
    Relay::publish(&mut env.a.relay.socket(), event);
  }
  for event in &events {
    env.has(event, A);
  }
  let run = ingest.sync(A, t, t + 11);
  assert_eq!(ingest.finished(&run)["outcome"], "complete");
  let checked: Vec<_> = ingest
    .logs()
    .into_iter()
    .filter(|f| f["phase"] == "window_checked" && f["run"] == run)
    .collect();
  let over: Vec<_> = checked
    .iter()
    .filter(|f| f["result"] == "local_limit")
    .collect();
  assert!(!over.is_empty(), "{checked:?}");
  for line in &over {
    assert_eq!(line["local"], 5, "one row over the limit of 4: {line}");
  }
  assert!(
    checked
      .iter()
      .filter(|f| f["result"] == "done")
      .all(|f| f["local"].as_u64() <= Some(4))
  );
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&events));
}

#[test]
// C5(a)/C11/C18 §3.6. Each ID batch receives all requested IDs, in both
// manual reconciliation and the 30-day reconnect recovery.
fn catchup_fetches_full_id_batches_without_splitting() {
  for reconnect in [false, true] {
    let env = Fixture::new(1, 10_000, 10_000);
    let mut ingest = env.relay_ingest();
    ready(&mut ingest, A);
    let time = env.now - 10;
    let signer = Signer::new(7);
    let events: Vec<_> = (0..502)
      .map(|n| signer.event(1, time + (n % 2) as u64, n, vec![]))
      .collect();
    let event_ids = ids(&events);
    let log = ingest.logs().len();
    if reconnect {
      env.a.proxy.cut(true);
      ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
    }
    env.a.relay.import(&events, true);
    env.a.proxy.drop_live(true);
    let mark = env.a.proxy.mark();
    let run = if reconnect {
      env.a.proxy.cut(false);
      ingest.logged(log, "reconcile_started", |f| f["trigger"] == "reconnect")["run"].clone()
    } else {
      ingest.sync(A, time, time + 1)
    };
    let first = env.a.proxy.seen(mark, |f| {
      f.direction == Request && lookup(&f.body) && f.sent.is_some() && f.body[2]["limit"] == 500
    });
    let first_ids = list(&first);
    assert!(first_ids.is_subset(&event_ids));
    assert_eq!(first_ids.len(), 500);
    let eose = env
      .a
      .proxy
      .seen(mark, |f| reply_to(f, &first, "EOSE") && f.sent.is_some());
    let sent = env.a.proxy.frames()[mark..]
      .iter()
      .filter(|f| reply_to(f, &first, "EVENT") && f.at < eose.at)
      .map(|f| serde_json::from_value(f.body[2]["id"].clone()).unwrap())
      .collect::<BTreeSet<EventId>>();
    assert_eq!(sent, first_ids);
    let missing = event_ids
      .difference(&sent)
      .copied()
      .collect::<BTreeSet<_>>();
    assert_complete(&mut ingest, &run);
    assert!(
      !ingest.logs()[log..]
        .iter()
        .any(|entry| { entry["phase"] == "window_split" && entry["run"] == run })
    );
    let frames = env.a.proxy.frames();
    let mut served = sent;
    let mut remaining_requests = 0;
    for f in &frames[mark..] {
      if f.direction == Request && lookup(&f.body) && f.at > eose.at {
        remaining_requests += 1;
        assert_eq!(list(f), missing);
        assert_eq!(f.body[2]["limit"], missing.len());
        served.extend(
          frames[mark..]
            .iter()
            .filter(|reply| reply_to(reply, f, "EVENT") && reply.sent.is_some())
            .map(|reply| serde_json::from_value::<EventId>(reply.body[2]["id"].clone()).unwrap()),
        );
      }
    }
    assert_eq!(remaining_requests, 1);
    assert!(missing.is_subset(&served));
    env.matches(A, &env.a.relay, &[]);
  }
}

// One finite ID-list range (empty remotely: yields a local-only ID) followed
// by an infinite fingerprint range deliberately mismatching the local set.
fn partial(time: u64, boundary: EventId) -> Vec<u8> {
  let mut bound = time + 1; // finite-bound encoding is timestamp delta + 1
  let mut digits = vec![(bound & 127) as u8];
  bound >>= 7;
  while bound != 0 {
    digits.push(128 | (bound & 127) as u8);
    bound >>= 7;
  }
  let mut bytes = vec![0x61];
  bytes.extend(digits.into_iter().rev());
  bytes.push(32);
  bytes.extend(boundary.as_bytes());
  bytes.extend([2, 0, 0, 0, 1]);
  bytes.extend([0; 16]);
  bytes
}

fn verify_partial(time: u64, ghost: EventId, later: EventId) -> Vec<u8> {
  assert!(ghost < later);
  let payload = partial(time, later);
  let mut proof = NegClient::new([(time, ghost), (time, later)], 4096).unwrap();
  proof.start().unwrap();
  let round = proof.receive(&payload).unwrap();
  assert_eq!(round.local_only, vec![ghost]);
  assert!(round.next.is_some());
  assert!(proof.receive(&[0x61, 0, 0, 2, 0x80]).is_err());
  payload
}

#[test]
// C16 §3.6/§10.2. Validate the partial response with the existing S1 codec.
fn foundation_partial_neg_transcript_has_candidate_and_continuation() {
  verify_partial(
    1_780_000_000,
    EventId::from_bytes([1; 32]),
    EventId::from_bytes([2; 32]),
  );
}

#[test]
// C16 §3.6/§10.2. All failure modes happen after a proven local-only
// candidate and an actual second-round request, before a complete negotiation.
fn partial_neg_does_not_authorize_removal() {
  for (action, reason) in [
    (Action::Disconnect, "neg_disconnected"),
    (Action::Drop, "neg_timeout"),
    (
      Action::Replace(|f| json!(["NEG-MSG", f[1], "6100000280"])),
      "neg_protocol",
    ),
  ] {
    let env = Fixture::new(1, 10_000, 10_000);
    let mut ingest = env.start(
      &[(A, &env.a, 1000, 100)],
      json!({"query_timeout_seconds":3}),
    );
    ready(&mut ingest, A);
    let low = env.now - 10;
    let mut events = gap_set(&env, low, 2);
    events.sort_by_key(|event| event.id);
    let [ghost, later]: [Event; 2] = events.try_into().unwrap();
    let mut writer = env.a.relay.socket();
    for event in [&ghost, &later] {
      Relay::publish(&mut writer, event);
      env.has(event, A);
    }
    env.a.relay.delete(&[ghost.id]);
    let payload = verify_partial(low, ghost.id, later.id);
    let hex = payload
      .iter()
      .map(|n| format!("{n:02x}"))
      .collect::<Vec<_>>()
      .join("");
    let mark = env.a.proxy.mark();
    let gate = env
      .a
      .proxy
      .hold(Request, move |f| note_window(f, "NEG-OPEN", low, low));
    let follow = env.a.proxy.hold(Request, |f| f[0] == "NEG-MSG");
    let run = ingest.sync(A, low, low);
    let open = env.a.proxy.seen(mark, |f| {
      f.action == "held" && note_window(&f.body, "NEG-OPEN", low, low)
    });
    env.a.proxy.fault_reply(
      &open,
      "NEG-MSG",
      Action::Send(json!(["NEG-MSG", open.body[1], hex])),
    );
    drop(gate);
    env.a.proxy.seen(mark, |f| {
      reply_to(f, &open, "NEG-MSG") && f.action == "replaced" && f.sent.is_some()
    });
    let continuation = env.a.proxy.seen(mark, |f| {
      is(f, "NEG-MSG", Request)
        && f.action == "held"
        && f.connection == open.connection
        && f.body[1] == open.body[1]
    });
    env.a.proxy.fault_reply(&continuation, "NEG-MSG", action);
    drop(follow);
    env.a.proxy.seen(mark, |f| {
      reply_to(f, &continuation, "NEG-MSG")
        && matches!(f.action, "dropped" | "disconnected" | "replaced")
        && f.at > continuation.at
    });
    if reason == "neg_timeout" {
      ingest.advance(3);
    }
    assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
    ingest.logged(0, "window_incomplete", |f| {
      f["run"] == run && f["reason"] == reason && f["since"] == low && f["until"] == low
    });
    assert!(
      !env.a.proxy.frames()[mark..]
        .iter()
        .any(|f| f.direction == Request && id_query_has(&f.body, ghost.id))
    );
    assert_eq!(
      env.snapshot().unwrap().ids(A),
      BTreeSet::from([ghost.id, later.id])
    );
  }
}

#[test]
// C5(a)/C18 §3.6: the actual reconnect route retrieves all 501 notes in one second.
fn reconnect_recovers_all_501_same_second_ids() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let log = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  let t = env.now - 2 * DAY;
  let events = gap_set(&env, t, 501);
  env.a.relay.import(&events, true);
  let mark = env.a.proxy.mark();
  env.a.proxy.cut(false);
  let run = ingest.logged(log, "reconcile_started", |f| {
    f["trigger"] == "reconnect" && f["source"] == A
  });
  assert_complete(&mut ingest, &run["run"]);
  let frames = env.a.proxy.frames();
  let reqs = frames[mark..]
    .iter()
    .filter(|f| f.direction == Request && lookup(&f.body))
    .collect::<Vec<_>>();
  assert!(reqs.len() >= 2);
  let mut fetched = BTreeSet::new();
  for req in reqs {
    let batch = list(req);
    assert!((1..=500).contains(&batch.len()));
    assert!(
      frames[mark..]
        .iter()
        .any(|f| reply_to(f, req, "EOSE") && f.sent.is_some())
    );
    fetched.extend(batch);
  }
  assert_eq!(fetched, ids(&events));
  env.matches(A, &env.a.relay, &[]);
}

#[test]
fn neg_repetition_with_no_progress_never_confirms_removal() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let t = env.now - 10;
  let mut events = gap_set(&env, t, 2);
  events.sort_by_key(|event| event.id);
  let [ghost, later]: [Event; 2] = events.try_into().unwrap();
  for event in [&ghost, &later] {
    Relay::publish(&mut env.a.relay.socket(), event);
    env.has(event, A);
  }
  env.a.relay.delete(&[ghost.id]);

  let payload = verify_partial(t, ghost.id, later.id);
  let mut proof = NegClient::new([(t, ghost.id), (t, later.id)], 4096).unwrap();
  proof.start().unwrap();
  for _ in 0..33 {
    assert!(proof.receive(&payload).unwrap().next.is_some());
  }
  let hex = payload
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect::<String>();
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "NEG-OPEN", t, t));
  let run = narrow_sync(&env, &ingest, t);
  let open = env.a.proxy.seen(mark, |f| {
    note_window(&f.body, "NEG-OPEN", t, t) && f.action == "held"
  });
  for _ in 0..40 {
    let id = open.body[1].clone();
    env.a.proxy.fault(
      Response,
      move |frame| frame[1] == id && matches!(frame[0].as_str(), Some("NEG-MSG" | "NEG-ERR")),
      Action::Send(json!(["NEG-MSG", open.body[1], hex])),
    );
  }
  drop(gate);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "neg_protocol"
  });
  let frames = env.a.proxy.frames();
  assert_eq!(
    frames[mark..]
      .iter()
      .filter(|frame| reply_to(frame, &open, "NEG-MSG")
        && frame.action == "replaced"
        && frame.sent.is_some())
      .count(),
    33
  );
  assert!(
    !frames[mark..]
      .iter()
      .any(|f| id_query_has(&f.body, ghost.id))
  );
  env.has(&ghost, A);
}
