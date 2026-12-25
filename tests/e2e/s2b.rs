#![cfg(unix)]

mod bootstrap_rate;
mod bootstrap_throughput;
mod durability;
mod fixture;
mod invalid;
mod large_deletion;
mod large_event;
mod malformed;
mod persist;
mod proxy;
mod reactions;
mod recovery;
mod regression;
mod relay;
mod s2c;
mod search;
mod shutdown_scan;
mod vanish;
mod walk;
mod wire;
mod workload;

use std::{collections::BTreeSet, net::Shutdown};

use argus_nostr::{Event, EventId, Sensitive, Signature};
use argus_proto::ExclusionReason;
use serde_json::{Value, json};
use tungstenite::Message;

use fixture::{
  A, B, DAY, Fixture, Ingest, Signer, history_page, holds_kind5, ids, kind5_sources, wait,
};
use proxy::{Action, Frame, Request, Response};
use relay::{Relay, dial, recv, send};

fn is(frame: &Frame, verb: &str, direction: proxy::Direction) -> bool {
  frame.direction == direction && frame.body[0] == verb
}

fn lookup(frame: &Value) -> bool {
  frame[0] == "REQ" && frame[2]["ids"].is_array()
}

fn note_window(frame: &Value, verb: &str, since: u64, until: u64) -> bool {
  frame[0] == verb
    && frame[2]["since"] == since
    && frame[2]["until"] == until
    && includes_notes(frame)
}

fn includes_notes(frame: &Value) -> bool {
  frame[2]["kinds"]
    .as_array()
    .is_some_and(|kinds| kinds.contains(&json!(1)))
}

fn assert_complete(ingest: &mut Ingest, run: &Value) {
  assert_eq!(ingest.finished(run)["outcome"], "complete");
}

fn ready(ingest: &mut Ingest, source: &str) {
  ingest.logged(0, "source_ready", |fields| fields["source"] == source);
}

fn assert_gone(env: &Fixture, event: &Event) {
  assert!(env.snapshot().unwrap().document(event.id).is_none());
}

fn gap_set(env: &Fixture, time: u64, count: usize) -> Vec<Event> {
  assert!(time <= env.now);
  let signer = Signer::new(7);
  (0..count)
    .map(|n| signer.event(1, time, n, vec![]))
    .collect()
}

fn set_metric(env: &Fixture, metric: &str, source: &str, expected: u64) {
  let sample = format!("argus_reconcile_{metric}{{source=\"{source}\"}} {expected}");
  wait(&sample, || {
    env
      .metrics()
      .lines()
      .any(|line| line == sample)
      .then_some(())
  });
}

fn narrow_sync(fixture: &Fixture, ingest: &Ingest, time: u64) -> Value {
  assert!(time <= fixture.now);
  ingest.sync(A, time, time)
}

#[test]
// C5(b)(f), C15, C26(4), §3.5–3.6. Infrastructure with the current spool writer.
fn foundation_strfry_ingest_sets_and_faults() {
  let env = Fixture::new(2, 500, 520);
  let b = env.b.as_ref().unwrap();
  let events = gap_set(&env, env.now - 2, 2);
  let [first, second] = events.as_slice() else {
    unreachable!()
  };
  Relay::publish(&mut env.a.relay.socket(), first);
  Relay::publish(&mut b.relay.socket(), second);
  assert_eq!(env.a.relay.ids(&[1]), ids(&events[..1]));
  assert_eq!(b.relay.ids(&[1]), ids(&events[1..]));
  let sample = env.a.relay.lmdb();
  assert!(sample.bytes > 0);
  assert!(
    sample.unavailable < sample.bytes / 4096,
    "free pages are part of data.mdb"
  );

  let spool = env.spool(&[
    env.sourced(first, A, env.now),
    env.sourced(second, B, env.now),
  ]);
  let ingest = env.start(&[], json!({}));
  env.has(first, A);
  env.has(second, B);
  wait("spool acknowledged", || (!spool.exists()).then_some(()));
  env.matches(A, &env.a.relay, &[]);
  env.matches(B, &b.relay, &[]);
  ingest.kill();

  let mut reader = dial(env.a.proxy.addr).unwrap();
  send(
    &mut reader,
    json!(["REQ", "live", {"kinds": [1], "limit": 0}]),
  );
  assert_eq!(recv(&mut reader), json!(["EOSE", "live"]));

  // Read on the established socket after the Docker pause is acknowledged.
  let paused = env.a.relay.pause();
  send(
    &mut reader,
    json!(["COUNT", "while-paused", {"kinds": [1]}]),
  );
  env.a.proxy.seen(0, |f| {
    is(f, "COUNT", Request) && f.body[1] == "while-paused" && f.sent.is_some()
  });
  assert!(
    !env
      .a
      .proxy
      .frames()
      .iter()
      .any(|f| { is(f, "COUNT", Response) && f.body[1] == "while-paused" })
  );
  drop(paused);
  assert_eq!(
    recv(&mut reader),
    json!(["COUNT", "while-paused", {"count": 1}])
  );

  env.a.proxy.drop_live(true);
  Relay::publish(&mut env.a.relay.socket(), second);
  env
    .a
    .proxy
    .seen(0, |f| is(f, "EVENT", Response) && f.action == "dropped");
  reader.send(Message::Ping(vec![42].into())).unwrap();
  assert_eq!(reader.read().unwrap(), Message::Pong(vec![42].into()));

  reader
    .get_ref()
    .set_read_timeout(Some(std::time::Duration::from_millis(40)))
    .unwrap();
  let idle = reader.read().unwrap_err();
  assert!(relay::idle(&idle), "open route has an idle read deadline");
  reader
    .get_ref()
    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
    .unwrap();
  env.a.proxy.cut(true);
  let closed = match reader.read() {
    Ok(Message::Close(_))
    | Err(tungstenite::Error::ConnectionClosed)
    | Err(tungstenite::Error::Protocol(
      tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
    )) => true,
    Err(tungstenite::Error::Io(error)) => matches!(
      error.kind(),
      std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
    ),
    _ => false,
  };
  assert!(
    closed,
    "proxy must close the established route before its read deadline"
  );
  assert!(
    dial(env.a.proxy.addr).is_err(),
    "new ingress routes are blocked"
  );
  env.a.relay.delete(&[first.id]);
  assert_eq!(env.a.relay.ids(&[1]), ids(&events[1..]));
  env.a.proxy.cut(false);
  let mut restored = dial(env.a.proxy.addr).unwrap();
  send(
    &mut restored,
    json!(["REQ", "verify", {"ids": [second.id], "limit": 1}]),
  );
  assert_eq!(recv(&mut restored)[2]["id"], json!(second.id));
  assert_eq!(recv(&mut restored), json!(["EOSE", "verify"]));
  restored.get_ref().shutdown(Shutdown::Both).unwrap();
}

#[test]
// C11, C16, §3.6 and §10.2. Prove the fork supplies all three distinct errors.
fn foundation_fork_limits_and_protocol_errors() {
  let env = Fixture::new(1, 500, 520);
  let events = gap_set(&env, env.now - 2, 521);
  env.a.relay.import(&events, true);
  assert_eq!(env.a.relay.ids(&[1]), ids(&events));
  let mut socket = env.a.relay.socket();
  send(&mut socket, json!(["COUNT", "count", {"kinds": [1]}]));
  assert_eq!(
    recv(&mut socket),
    json!(["COUNT", "count", {"count": 500, "limited": true}])
  );

  send(
    &mut socket,
    json!(["NEG-OPEN", "bad", {"kinds": [1], "since": env.now}, "61ff"]),
  );
  assert_eq!(
    recv(&mut socket),
    json!(["NEG-ERR", "bad", "PROTOCOL-ERROR"])
  );
  send(
    &mut socket,
    json!(["NEG-OPEN", "cap", {"kinds": [1]}, "610000"]),
  );
  assert_eq!(
    recv(&mut socket),
    json!(["NEG-ERR", "cap", "blocked: too many query results", 520])
  );

  send(
    &mut socket,
    json!(["REQ", "cap", {"ids": ids(&events[..501]), "limit": 501}]),
  );
  let mut received = BTreeSet::new();
  loop {
    let response = recv(&mut socket);
    assert_eq!(response[1], "cap");
    if response[0] == "EOSE" {
      break;
    }
    assert_eq!(response[0], "EVENT");
    assert!(received.insert(serde_json::from_value::<EventId>(response[2]["id"].clone()).unwrap()));
  }
  assert_eq!(received.len(), 500);
  assert!(received.is_subset(&ids(&events[..501])));
}

#[test]
// C5(a), C18, §3.6. Logical 2-minute outage, then 30-day recovery.
fn reconnect_recovers_backdated_event_within_hour() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let first = signer.event(1, env.now - 1, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &first);
  env.has(&first, A);

  let log = ingest.logs().len();
  env.a.proxy.cut(true);
  ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
  let down_at = ingest.advance(0);
  let missed = signer.event(1, env.now - 2 * DAY, 1, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &missed);
  assert_gone(&env, &missed);
  assert_eq!(ingest.advance(120) - down_at, 120);
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, |f| f[0] == "NEG-OPEN" && includes_notes(f));
  env.a.proxy.cut(false);
  ingest.logged(log, "relay_connected", |f| f["source"] == A);
  let sweep = ingest.logged(log, "reconcile_started", |f| {
    f["trigger"] == "reconnect" && f["source"] == A
  });
  let open = env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-OPEN", Request) && f.action == "held");
  let reply = env.a.proxy.hold_reply(&open, "NEG-MSG");
  drop(gate);
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-MSG", Response) && f.action == "held");
  let live = env.a.proxy.seen(mark, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body) && f.sent.is_some()
  });
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &live, "EOSE") && f.sent.is_some()
  });
  let seam = signer.event(1, env.now - 1, 2, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &seam);
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &live, "EVENT") && f.body[2]["id"] == json!(seam.id) && f.sent.is_some()
  });
  drop(reply);
  assert_complete(&mut ingest, &sweep["run"]);
  env.has(&seam, A);
  env.matches(A, &env.a.relay, &[]);
}

fn id_query_has(frame: &Value, id: EventId) -> bool {
  lookup(frame) && frame[2]["ids"].as_array().unwrap().contains(&json!(id))
}

#[test]
// C5(f), C16, §3.6 deletion conditions 1–2. Reappear after NEG took its set.
fn late_relay_insert_after_neg_survives_confirmation() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let event = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.has(&event, A);
  env.a.relay.delete(&[event.id]);
  let mark = env.a.proxy.mark();
  let time = event.created_at;
  let request = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "NEG-OPEN", time, time));
  let run = narrow_sync(&env, &ingest, event.created_at);
  let opened = env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-OPEN", Request) && f.action == "held");
  let hold = env.a.proxy.hold_reply(&opened, "NEG-MSG");
  drop(request);
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-MSG", Response) && f.action == "held");
  // Eliminate the independent live path. Only an ids confirmation can save it.
  env.a.proxy.drop_live(true);
  Relay::publish(&mut env.a.relay.socket(), &event);
  drop(hold);
  env.a.proxy.seen(mark, |f| {
    f.direction == Request && id_query_has(&f.body, event.id)
  });
  assert_complete(&mut ingest, &run);
  env.matches(A, &env.a.relay, &[]);

  env.a.relay.delete(&[event.id]);
  let control = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &control);
  assert_gone(&env, &event);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C16, §3.6. Every candidate is verified in an ids-only bundle of at most 500.
fn deletion_confirmation_partitions_501_ids() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let time = env.now - 1;
  let events = gap_set(&env, time, 501);
  let expected = ids(&events);
  env.a.relay.import(&events, true);
  let seed = narrow_sync(&env, &ingest, time);
  assert_complete(&mut ingest, &seed);
  env.matches(A, &env.a.relay, &[]);
  env
    .a
    .relay
    .delete(&expected.iter().copied().collect::<Vec<_>>());

  let mark = env.a.proxy.mark();
  let log = ingest.logs().len();
  let final_eose = env
    .a
    .proxy
    .hold(Response, |f| f[0] == "EOSE" && f[1].is_string());
  let final_eose_gate = env
    .a
    .proxy
    .hold(Response, |f| f[0] == "EOSE" && f[1].is_string());
  let run = narrow_sync(&env, &ingest, time);
  // Release the first bundle and keep the next EOSE separately held.
  let first = env
    .a
    .proxy
    .seen(mark, |f| f.action == "held" && is(f, "EOSE", Response));
  drop(final_eose);
  env.a.proxy.seen(mark, |f| {
    f.action == "held" && is(f, "EOSE", Response) && f.body[1] != first.body[1]
  });
  ingest.barrier();
  assert!(!ingest.logs()[log..].iter().any(|f| {
    f["run"] == run
      && matches!(
        f["phase"].as_str(),
        Some("removal_deferred" | "reconcile_finished")
      )
  }));
  drop(final_eose_gate);
  assert_eq!(ingest.finished(&run)["outcome"], "approval_required");
  let mut checked = BTreeSet::new();
  let frames = env.a.proxy.frames();
  let batches: Vec<_> = frames[mark..]
    .iter()
    .filter(|f| f.direction == Request && lookup(&f.body))
    .collect();
  assert!(batches.len() >= 2);
  for frame in batches {
    let filter = &frame.body[2];
    assert_eq!(
      filter.as_object().unwrap().len(),
      2,
      "request uses only ids and limit"
    );
    let batch: Vec<EventId> = serde_json::from_value(filter["ids"].clone()).unwrap();
    assert!((1..=500).contains(&batch.len()));
    assert_eq!(filter["limit"], batch.len());
    assert!(
      frames[mark..]
        .iter()
        .any(|reply| is(reply, "EOSE", Response)
          && reply.connection == frame.connection
          && reply.body[1] == frame.body[1]
          && reply.sent.is_some())
    );
    for id in batch {
      assert!(checked.insert(id));
    }
  }
  assert_eq!(checked, expected);
  assert_eq!(env.snapshot().unwrap().ids(A), expected);
}

fn incomplete_confirmation(action: Action, expected: &str) {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"query_timeout_seconds": 3}),
  );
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
  let req = env.a.proxy.seen(mark, |f| {
    f.direction == Request && lookup(&f.body) && f.action == "held"
  });
  env.a.proxy.fault_reply(&req, "EOSE", action);

  drop(gate);
  let fault = env.a.proxy.seen(mark, |f| {
    f.connection == req.connection
      && f.body[1] == req.body[1]
      && is(f, "EOSE", Response)
      && f.action != "forwarded"
      && (f.action != "replaced" || f.sent.is_some())
  });
  if expected == "ids_closed" {
    assert_eq!(fault.delivered.unwrap()[0], "CLOSED");
  } else if expected == "ids_disconnected" {
    assert_eq!(fault.action, "disconnected");
  } else {
    if expected == "ids_wrong_eose" {
      assert_ne!(fault.delivered.unwrap()[1], req.body[1]);
    } else {
      assert_eq!(fault.action, "dropped");
    }
    ingest.barrier();
    assert!(
      !ingest
        .logs()
        .iter()
        .any(|f| f["run"] == run && f["phase"] == "reconcile_finished")
    );
    ingest.advance(3);
  }
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run
      && f["reason"]
        == if expected == "ids_wrong_eose" {
          "ids_timeout"
        } else {
          expected
        }
  });
  assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::from([event.id]));
  assert!(env.a.relay.ids(&[1]).is_empty());
}

#[test]
// C16, §3.6 deletion condition 2. CLOSED instead of EOSE cannot confirm absence.
fn confirmation_closed_keeps_source() {
  incomplete_confirmation(
    Action::Replace(|f| json!(["CLOSED", f[1], "blocked: fixture"])),
    "ids_closed",
  );
}

#[test]
// C16, §3.6 deletion condition 2. Break the connection before forwarding EOSE.
fn confirmation_disconnect_keeps_source() {
  incomplete_confirmation(Action::Disconnect, "ids_disconnected");
}

#[test]
// C16, §3.6 deletion condition 2. Reach the requested cap with a repeated
// frame and a real EOSE. One candidate is still absent from the transcript.
fn confirmation_capped_keeps_source() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let time = env.now - 10;
  let events = gap_set(&env, time, 2);
  let all = ids(&events);
  let mut writer = env.a.relay.socket();
  for event in &events {
    Relay::publish(&mut writer, event);
    env.has(event, A);
  }
  env.a.relay.delete(&all.iter().copied().collect::<Vec<_>>());
  let mark = env.a.proxy.mark();
  let gate = env.a.proxy.hold(Request, lookup);
  let run = narrow_sync(&env, &ingest, time);
  let request = env.a.proxy.seen(mark, |f| {
    f.direction == Request && lookup(&f.body) && f.action == "held"
  });
  assert_eq!(request.body[2]["limit"], 2);
  assert_eq!(
    serde_json::from_value::<BTreeSet<EventId>>(request.body[2]["ids"].clone()).unwrap(),
    all
  );
  env.a.proxy.drop_live(true);
  Relay::publish(&mut writer, &events[0]);
  env.a.proxy.fault_reply(&request, "EVENT", Action::Repeat);
  drop(gate);
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "EVENT", Response) && f.action == "repeated");
  env.a.proxy.seen(mark, |f| {
    is(f, "EOSE", Response) && f.connection == request.connection && f.body[1] == request.body[1]
  });
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "ids_limit"
  });
  assert_eq!(env.snapshot().unwrap().ids(A), all);
  assert_eq!(env.a.relay.ids(&[1]), ids(&events[..1]));
}

#[test]
// C16, §3.6 deletion condition 3 and §3.9. A document changes seq after the basis.
fn confirmation_discards_stale_seq_even_if_original_source_has_not_received_it() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  let event = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.has(&event, A);
  let seq = env.snapshot().unwrap().seq(event.id);
  env.a.relay.delete(&[event.id]);

  let mark = env.a.proxy.mark();
  let req_gate = env
    .a
    .proxy
    .hold(Request, move |f| id_query_has(f, event.id));
  let run = narrow_sync(&env, &ingest, event.created_at);
  let req = env.a.proxy.seen(mark, |f| {
    f.direction == Request && lookup(&f.body) && f.action == "held"
  });
  let reply_gate = env.a.proxy.hold_reply(&req, "EOSE");
  drop(req_gate);
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "EOSE", Response) && f.action == "held");
  Relay::publish(&mut b.relay.socket(), &event);
  env.has(&event, B);
  assert!(env.snapshot().unwrap().seq(event.id) > seq);
  drop(reply_gate);
  assert_complete(&mut ingest, &run);
  assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::from([event.id]));

  let retry = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &retry);
  env.matches(A, &env.a.relay, &[]);
  env.matches(B, &b.relay, &[]);
}

#[test]
// C16, §3.6 deletion condition 3. An unchanged seq cannot hide a new receipt
// from the same source between the basis and the removal commit.
fn confirmation_discards_stale_receipt_even_if_seq_is_unchanged() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let source = Sensitive::new(A.into());
  let event = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  let mut writer = env.a.relay.socket();
  Relay::publish(&mut writer, &event);
  env.has(&event, A);
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body) && f.sent.is_some()
  });
  let original = env.a.proxy.seen(0, |f| {
    wire::reply_to(f, &live, "EVENT") && f.body[2]["id"] == json!(event.id) && f.sent.is_some()
  });
  let before = env.snapshot().unwrap();
  let seq = before.seq(event.id);
  let position = before.payload.positions[&source].live;
  env.a.relay.delete(&[event.id]);
  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| id_query_has(f, event.id));
  let run = narrow_sync(&env, &ingest, event.created_at);
  let request = env.a.proxy.seen(mark, |f| {
    f.direction == Request && lookup(&f.body) && f.action == "held"
  });
  let eose = env.a.proxy.hold_reply(&request, "EOSE");
  drop(gate);
  env
    .a
    .proxy
    .seen(mark, |f| is(f, "EOSE", Response) && f.action == "held");

  ingest.advance(1);
  // Re-deliver the genuine frame on the original live subscription.
  // strfry can acknowledge a duplicate publish without broadcasting it.
  env.a.proxy.replay(&original);
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &original, "EVENT") && f.action == "replayed" && f.sent.is_some()
  });
  let fetched = wait("new receipt committed by A", || {
    let snapshot = env.snapshot()?;
    (snapshot.payload.positions[&source].live > position).then_some(snapshot)
  });
  assert_eq!(fetched.seq(event.id), seq);
  env.a.relay.delete(&[event.id]);
  drop(eose);
  assert_complete(&mut ingest, &run);
  env.has(&event, A);

  let run = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &run);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C16, §3.6. Ceiling max(10, ceil(1%)) is inclusive. Exceed it by one.
fn window_removal_ceiling_defers_every_candidate_until_approval() {
  for (size, ceiling) in [(30, 10), (1001, 11)] {
    let env = Fixture::new(1, 10_000, 10_000);
    let mut ingest = env.relay_ingest();
    ready(&mut ingest, A);
    let time = env.now - 10;
    let events = gap_set(&env, time, size);
    let all = ids(&events);
    let within = events[..ceiling].iter().map(|e| e.id).collect::<Vec<_>>();
    let above = events[..=ceiling].iter().map(|e| e.id).collect::<Vec<_>>();
    env.a.relay.import(&events, true);
    let seed = narrow_sync(&env, &ingest, time);
    assert_complete(&mut ingest, &seed);

    env.a.relay.delete(&above);
    let run = narrow_sync(&env, &ingest, time);
    assert_eq!(ingest.finished(&run)["outcome"], "approval_required");
    ingest.logged(0, "removal_deferred", |f| {
      f["run"] == run && f["ceiling"] == ceiling && f["candidates"] == ceiling + 1
    });
    set_metric(&env, "deferred", A, (ceiling + 1) as u64);
    assert_eq!(
      env.snapshot().unwrap().ids(A),
      all,
      "hold the entire window"
    );
    env.approval(&run, time, time, &above);
    ingest.logged(0, "approval_applied", |f| f["run"] == run);
    env.matches(A, &env.a.relay, &[]);

    let mark = ingest.logs().len();
    ingest.advance(1);
    env.a.relay.import(&events[..=ceiling], true);
    assert_eq!(env.a.relay.ids(&[1]), all);
    let restore = narrow_sync(&env, &ingest, time);
    assert_complete(&mut ingest, &restore);
    assert_eq!(env.snapshot().unwrap().ids(A), all);
    env.a.relay.delete(&within);
    let run = narrow_sync(&env, &ingest, time);
    assert_complete(&mut ingest, &run);
    assert!(
      !ingest.logs()[mark..]
        .iter()
        .any(|f| f["phase"] == "removal_deferred" && f["run"] == run)
    );
    env.matches(A, &env.a.relay, &[]);
  }
}

#[test]
// C5(a), C11, C18, §3.6. Real 501 same-second events and another on either side.
fn catchup_fetches_501_same_second_and_inclusive_until() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let boundary = env.now - 2 * DAY;
  let mut events = gap_set(&env, boundary, 501);
  let signer = Signer::new(7);
  events.push(signer.event(1, boundary - 1, 505, vec![]));
  let outside = signer.event(1, boundary + 1, 506, vec![]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(&events, true);
  env.a.relay.import(std::slice::from_ref(&outside), true);
  let mark = env.a.proxy.mark();
  let run = ingest.sync(A, boundary - 1, boundary);
  assert_complete(&mut ingest, &run);
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&events));
  assert_gone(&env, &outside);
  let wire = env.a.proxy.frames();
  let requests: Vec<_> = wire[mark..]
    .iter()
    .filter(|f| f.direction == Request && lookup(&f.body))
    .collect();
  assert!(requests.len() >= 2);
  let mut requested = BTreeSet::new();
  for request in requests {
    let batch: Vec<EventId> = serde_json::from_value(request.body[2]["ids"].clone()).unwrap();
    assert!(!batch.is_empty() && batch.len() <= 500);
    requested.extend(batch);
  }
  assert_eq!(requested, ids(&events));
  let run = narrow_sync(&env, &ingest, boundary + 1);
  assert_complete(&mut ingest, &run);
  env.matches(A, &env.a.relay, &[]);
}

fn assert_count_split(cause: &str, count_cap: usize, number: usize, threshold: usize) {
  let env = Fixture::new(1, count_cap, 10_000);
  let mut ingest = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({"count_threshold": threshold, "query_timeout_seconds": 3}),
  );
  ready(&mut ingest, A);
  let since = env.now - 700;
  let until = since + number as u64 - 1;
  let signer = Signer::new(7);
  let events: Vec<_> = (0..number)
    .map(|i| signer.event(1, since + i as u64, i, vec![]))
    .collect();
  env.a.relay.import(&events, true);
  let mark = env.a.proxy.mark();
  let gate = (cause == "count_timeout").then(|| {
    env
      .a
      .proxy
      .hold(Request, move |f| note_window(f, "COUNT", since, until))
  });
  let run = ingest.sync(A, since, until);
  if let Some(gate) = gate {
    let request = env
      .a
      .proxy
      .seen(mark, |f| is(f, "COUNT", Request) && f.action == "held");
    env.a.proxy.fault_reply(&request, "COUNT", Action::Drop);
    drop(gate);
    env
      .a
      .proxy
      .seen(mark, |f| is(f, "COUNT", Response) && f.action == "dropped");
    ingest.advance(3);
  } else if cause == "count_limited" {
    env.a.proxy.seen(mark, |f| {
      is(f, "COUNT", Response) && f.body[2]["limited"] == true
    });
  } else {
    env.a.proxy.seen(mark, |f| {
      is(f, "COUNT", Response) && f.body[2]["count"] == number
    });
  }
  ingest.logged(0, "window_split", |f| {
    f["reason"] == cause && f["run"] == run && f["since"] == since && f["until"] == until
  });
  assert_complete(&mut ingest, &run);
  let wire = env.a.proxy.frames();
  let neg: Vec<_> = wire[mark..]
    .iter()
    .filter(|f| is(f, "NEG-OPEN", Request) && includes_notes(&f.body))
    .collect();
  assert!(neg.len() >= 2);
  for open in neg {
    let filter = &open.body[2];
    let start = filter["since"].as_u64().unwrap();
    let end = filter["until"].as_u64().unwrap();
    assert!(since <= start && start <= end && end <= until);
    assert!((start, end) != (since, until), "unsafe parent NEG");
    assert!(wire[mark..].iter().any(|p| {
      is(p, "COUNT", Request)
        && p.body[2] == *filter
        && wire[mark..].iter().any(|reply| {
          wire::reply_to(reply, p, "COUNT")
            && reply.body[2]["limited"] != true
            && reply.sending.is_some_and(|sent| sent <= open.at)
        })
    }));
  }
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C11, C16, §3.6. Real fork reports limited COUNT.
fn count_limited_splits_before_neg() {
  assert_count_split("count_limited", 500, 501, 250_000);
}

#[test]
// C11, C16, §3.6. Silence is a reason to divide, never permission to open the parent NEG.
fn count_timeout_splits_before_neg() {
  assert_count_split("count_timeout", 500, 8, 250_000);
}

#[test]
// C11, C16, §3.6. Exercise the 250,000-event preflight via its configurable threshold.
fn count_threshold_splits_before_neg() {
  assert_count_split("count_threshold", 500, 8, 2);
}

fn incomplete_neg(reason: &str) {
  let cap = if reason == "neg_limit" { 2 } else { 10_000 };
  let env = Fixture::new(1, 10_000, cap);
  let mut ingest = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({"query_timeout_seconds": 3}),
  );
  ready(&mut ingest, A);
  let time = env.now - 10;
  let events = gap_set(&env, time, 4);
  let event = &events[0];
  Relay::publish(&mut env.a.relay.socket(), event);
  env.has(event, A);
  env.a.relay.delete(&[event.id]);
  if reason == "neg_limit" {
    env.a.proxy.drop_live(true);
    env.a.relay.import(&events[1..], true);
    assert_eq!(env.a.relay.ids(&[1]), ids(&events[1..]));
  }
  let mark = env.a.proxy.mark();
  if reason == "neg_protocol" {
    env.a.proxy.fault(
      Request,
      move |f| note_window(f, "NEG-OPEN", time, time),
      Action::Replace(|f| json!(["NEG-OPEN", f[1], f[2], "61ff"])),
    );
  }
  let gate = matches!(reason, "neg_timeout" | "neg_disconnected").then(|| {
    env
      .a
      .proxy
      .hold(Request, move |f| note_window(f, "NEG-OPEN", time, time))
  });
  let run = narrow_sync(&env, &ingest, time);
  if let Some(gate) = gate {
    let request = env
      .a
      .proxy
      .seen(mark, |f| is(f, "NEG-OPEN", Request) && f.action == "held");
    let action = if reason == "neg_timeout" {
      Action::Drop
    } else {
      Action::Disconnect
    };
    env.a.proxy.fault_reply(&request, "NEG-MSG", action);
    drop(gate);
  }
  if reason == "neg_timeout" {
    env.a.proxy.seen(mark, |f| {
      is(f, "NEG-MSG", Response) && f.action == "dropped"
    });
    ingest.advance(3);
  } else if reason == "neg_protocol" || reason == "neg_limit" {
    let err = env.a.proxy.seen(mark, |f| is(f, "NEG-ERR", Response));
    if reason == "neg_protocol" {
      assert_eq!(err.body[2], "PROTOCOL-ERROR");
    } else {
      assert_eq!(err.body[2], "blocked: too many query results");
      assert_eq!(err.body[3], cap);
    }
  } else {
    env.a.proxy.seen(mark, |f| {
      is(f, "NEG-MSG", Response) && f.action == "disconnected"
    });
  }
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["reason"] == reason && f["run"] == run && f["since"] == time && f["until"] == time
  });
  assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::from([event.id]));
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, event.id))
  );
}

#[test]
// C16, §3.6. Data grew beyond maxSyncEvents and the fork rejects NEG.
fn neg_limit_is_incomplete_and_preserves_source() {
  incomplete_neg("neg_limit");
}

#[test]
// C16, §3.6 and §10.2. Malformed open triggers the actual fork's PROTOCOL-ERROR.
fn neg_protocol_error_is_incomplete_and_preserves_source() {
  incomplete_neg("neg_protocol");
}

#[test]
// C16, §3.6. A transport break before the NEG reply cannot license deletion.
fn neg_disconnect_is_incomplete_and_preserves_source() {
  incomplete_neg("neg_disconnected");
}

#[test]
// C16, §3.6. A lost NEG reply crosses the query deadline on the logical clock.
fn neg_timeout_is_incomplete_and_preserves_source() {
  incomplete_neg("neg_timeout");
}

#[test]
// C5(b)(f), C16, §3.6. Positive equality from actual upstream IDs minus known exclusions.
fn quiet_sets_match_minus_expired_and_denied_and_admin_delete() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let time = env.now - 2 * DAY;
  let allowed = Signer::new(7);
  let expiration = env.now + 3600;
  let expired = allowed.event(
    1,
    time,
    1,
    vec![vec!["expiration".into(), expiration.to_string()]],
  );
  let denied = Signer::new(8).event(1, time, 2, vec![]);
  let removed = allowed.event(1, time, 3, vec![]);
  let added = allowed.event(1, time, 4, vec![]);
  let added_b = [
    allowed.event(1, time, 5, vec![]),
    allowed.event(1, time, 6, vec![]),
  ];
  env.deny(&[denied.pubkey]);
  env.a.relay.import(&[expired.clone(), denied.clone()], true);
  b.relay.import(std::slice::from_ref(&removed), true);
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  env.has(&expired, A);
  env.has(&removed, B);
  let now = ingest.advance(0);
  ingest.send(json!({"op":"advance_calendar","seconds":expiration-now}));
  ingest.barrier();
  assert_gone(&env, &expired);
  env.a.proxy.drop_live(true);
  b.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&added), true);
  b.relay.import(&added_b, true);
  b.relay.delete(&[removed.id]);
  let wa = env.a.proxy.mark();
  let wb = b.proxy.mark();
  let ga = env.a.proxy.hold(Request, lookup);
  let gb = b.proxy.hold(Request, lookup);
  let ra = ingest.sync(A, time, time);
  let rb = ingest.sync(B, time, time);
  env
    .a
    .proxy
    .seen(wa, |f| f.action == "held" && lookup(&f.body));
  b.proxy.seen(wb, |f| f.action == "held" && lookup(&f.body));
  for (source, missing, extra, excluded) in [(A, 1, 0, 2), (B, 2, 1, 0)] {
    set_metric(&env, "missing", source, missing);
    set_metric(&env, "extra", source, extra);
    set_metric(&env, "excluded", source, excluded);
  }
  drop(ga);
  drop(gb);
  assert_complete(&mut ingest, &ra);
  assert_complete(&mut ingest, &rb);
  env.matches(A, &env.a.relay, &[expired.id, denied.id]);
  env.matches(B, &b.relay, &[]);
  assert_gone(&env, &removed);
  for (source, excluded) in [(A, 2), (B, 0)] {
    set_metric(&env, "missing", source, 0);
    set_metric(&env, "extra", source, 0);
    set_metric(&env, "excluded", source, excluded);
  }
  ingest.kill();
  let db = env.meta();
  let meta = db.read().unwrap();
  for (event, reason, reversible) in [
    (expired, ExclusionReason::Expired, false),
    (denied, ExclusionReason::Denied, true),
  ] {
    let record = meta.exclusion(event.id).unwrap().unwrap();
    assert_eq!(record.reason, reason);
    assert_eq!(record.reversible, reversible);
    assert!(record.judge_version > 0);
    assert_eq!(record.until, None);
  }
}

#[test]
// C5(b)(c), C16, §3.6 and §3.9. Refused author still controls their kind 5.
fn kind5_bootstrap_precedes_posts_and_reconcile_uses_redb_originals() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let historical = env.now - 60 * DAY;
  let post = signer.event(1, env.now - 10, 0, vec![]);
  let not_deleted = signer.event(1, env.now - 10, 1, vec![]);
  let delete = signer.event(5, historical, 2, vec![vec!["e".into(), post.id.to_hex()]]);
  env.deny(&[post.pubkey]);
  env
    .a
    .relay
    .import(&[post.clone(), not_deleted.clone()], true);
  b.relay.import(std::slice::from_ref(&delete), true);
  let sources = [(A, &env.a, 1000, 100), (B, b, 1000, 100)];
  let mut ingest = env.start(&sources, json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  let mark = ingest.logs().len();
  let boot = ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == B);
  assert_eq!(boot["since"], 0);
  // The history walk reads it from a page, not by exact ID.
  let paged_before = b.proxy.frames().iter().any(|f| {
    is(f, "EVENT", proxy::Direction::Response)
      && f.body[1].as_str().is_some_and(|id| id.starts_with("page-"))
      && f.body[2]["id"] == json!(delete.id)
      && f.sent.is_some()
  });
  assert!(
    paged_before,
    "historical delete must actually have been fetched"
  );
  let published = boot["generation"].as_u64().unwrap();
  let posts = ingest.logged(0, "reconcile_started", |f| {
    f["source"] == A && f["trigger"] == "initial"
  });
  assert!(posts["basis_generation"].as_u64().unwrap() >= published);
  assert_gone(&env, &post);
  assert_gone(&env, &delete);

  let wire = b.proxy.mark();
  let target = signer.event(1, historical, 3, vec![]);
  let missing_delete = signer.event(5, historical, 4, vec![vec!["e".into(), target.id.to_hex()]]);
  b.proxy.drop_live(true);
  b.relay.import(std::slice::from_ref(&missing_delete), true);
  let compare = ingest.sync(B, historical, historical);
  assert_complete(&mut ingest, &compare);
  b.proxy.seen(wire, |f| {
    f.direction == Request && id_query_has(&f.body, missing_delete.id)
  });
  assert!(
    !b.proxy.frames()[wire..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, delete.id)),
    "a recorded kind 5 must not be treated as missing because it is absent from events.redb"
  );

  let wire = env.a.proxy.mark();
  env.a.proxy.drop_live(true);
  env
    .a
    .relay
    .import(std::slice::from_ref(&missing_delete), true);
  let another = ingest.sync(A, historical, historical);
  assert_complete(&mut ingest, &another);
  env.a.proxy.seen(wire, |f| {
    is(f, "NEG-OPEN", Request) && f.body[2]["kinds"] == json!([5]) && f.sent.is_some()
  });
  // Schema 2 keeps no kind 5 original to replay: one that another source recorded is fetched
  // from this source by ID (docs/history/schema2.md, "known original").
  env.a.proxy.seen(wire, |f| {
    f.direction == Request && id_query_has(&f.body, missing_delete.id)
  });

  env.deny(&[]);
  ingest.advance(1);
  ingest.logged(mark, "denylist_reloaded", |_| true);
  let run = ingest.sync(A, post.created_at, post.created_at);
  assert_complete(&mut ingest, &run);
  env.has(&not_deleted, A);
  env.matches(A, &env.a.relay, &[post.id]);
  assert_gone(&env, &post);
  ingest.kill();
  let db = env.meta();
  let meta = db.read().unwrap();
  assert_eq!(
    kind5_sources(&meta, delete.id),
    BTreeSet::from([B.to_owned()])
  );
  assert_eq!(
    kind5_sources(&meta, missing_delete.id),
    BTreeSet::from([A.to_owned(), B.to_owned()])
  );
  assert_eq!(
    meta.id_tombstone(target.id, target.pubkey).unwrap(),
    Some(historical)
  );
  assert_eq!(
    meta.exclusion(post.id).unwrap().unwrap().reason,
    ExclusionReason::Tombstoned
  );
}

#[test]
// C5(b), C16, §3.6. An invalid signature records a 7-day (ID, source) rejection.
fn bad_signature_on_a_does_not_block_identical_id_from_b() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let event = Signer::new(7).event(1, env.now - 1, 0, vec![]);
  let mut bad = event.clone();
  bad.sig = Signature::from_bytes([0; 64]);
  env.a.relay.import(&[bad], false);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let run = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &run);
  assert_gone(&env, &event);
  let now = ingest.advance(0);
  ingest.kill();
  {
    let db = env.meta();
    let meta = db.read().unwrap();
    let on_a = Sensitive::new(A.into());
    let on_b = Sensitive::new(B.into());
    let record = meta.invalid(event.id, &on_a, now).unwrap().unwrap();
    assert_eq!(record.reason, argus_proto::Rejection::Signature);
    assert_eq!(record.until, now + 7 * DAY);
    assert!(
      meta
        .invalid(event.id, &on_a, record.until - 1)
        .unwrap()
        .is_some()
    );
    assert!(
      meta
        .invalid(event.id, &on_a, record.until)
        .unwrap()
        .is_none()
    );
    assert!(meta.invalid(event.id, &on_b, now).unwrap().is_none());
    assert!(meta.exclusion(event.id).unwrap().is_none());
  }

  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut ingest, B);
  Relay::publish(&mut b.relay.socket(), &event);
  env.has(&event, B);
  let doc = env.snapshot().unwrap().document(event.id).unwrap();
  assert_eq!(doc.sources, BTreeSet::from([Sensitive::new(B.into())]));
  assert_eq!(doc.event.sig, event.sig);
}

#[test]
// C5(b), C16, C27, §3.6. Future events become eligible at created_at minus 15 minutes.
fn future_exclusion_is_reversible_at_exact_boundary() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let baseline = ingest.advance(0);
  let time = baseline + 16 * 60;
  let event = Signer::new(7).event(1, time, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  wait("future rejection metric", || {
    env
      .metrics()
      .contains("result=\"rejected_future\",source=\"relay-a\"} 1")
      .then_some(())
  });
  ingest.kill();
  {
    let db = env.meta();
    let meta = db.read().unwrap();
    let rejected = meta.exclusion(event.id).unwrap().unwrap();
    assert_eq!(rejected.reason, ExclusionReason::Future);
    assert!(rejected.reversible && rejected.judge_version > 0);
    assert_eq!(rejected.until, Some(time - 15 * 60));
  }
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100)],
    json!({"initial_unix_seconds":time-15*60-1}),
  );
  ready(&mut ingest, A);
  let mark = env.a.proxy.mark();
  let before = ingest.sync(A, time, time);
  assert_complete(&mut ingest, &before);
  env.matches(A, &env.a.relay, &[event.id]);
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, event.id))
  );

  assert_eq!(ingest.advance(1), time - 15 * 60);
  let after = ingest.sync(A, time, time);
  assert_complete(&mut ingest, &after);
  env.a.proxy.seen(mark, |f| {
    f.direction == Request && id_query_has(&f.body, event.id) && f.sent.is_some()
  });
  env.matches(A, &env.a.relay, &[]);
  ingest.kill();
  assert!(
    env
      .meta()
      .read()
      .unwrap()
      .exclusion(event.id)
      .unwrap()
      .is_none()
  );
}

#[test]
// C5(b), C26(4), §3.6 and §3.9. Add B by changing only the configured sources.
fn second_source_merges_ids_keeps_shared_docs_and_excludes_losing_versions() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let signer = Signer::new(7);
  let time = env.now - 10;
  let shared = signer.event(1, time, 0, vec![]);
  let older = signer.event(0, time, 1, vec![]);
  let newer = signer.event(0, time + 1, 2, vec![]);
  env.a.relay.import(&[shared.clone(), older.clone()], true);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.has(&older, A);
  env.has(&shared, A);
  env.matches(A, &env.a.relay, &[]);
  ingest.kill();

  b.relay.import(&[shared.clone(), newer.clone()], true);
  let b_wire = b.proxy.mark();
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  env.has(&shared, B);
  env.has(&newer, B);
  b.proxy.seen(b_wire, |f| {
    f.direction == Request && id_query_has(&f.body, newer.id) && f.sent.is_some()
  });
  assert!(
    !b.proxy.frames()[b_wire..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, shared.id))
  );
  assert_gone(&env, &older);
  let docs = env.snapshot().unwrap().documents();
  assert_eq!(docs.len(), 2);
  assert_eq!(docs[&shared.id].sources.len(), 2);

  let mark = env.a.proxy.mark();
  let run = ingest.sync(A, time, time + 1);
  assert_complete(&mut ingest, &run);
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| f.direction == Request && id_query_has(&f.body, older.id))
  );
  env.matches(A, &env.a.relay, &[older.id]);
  set_metric(&env, "excluded", A, 1);
  set_metric(&env, "missing", A, 0);
  set_metric(&env, "extra", A, 0);
  env.matches(B, &b.relay, &[]);
  env.a.relay.delete(&[shared.id]);
  let run = ingest.sync(A, time, time + 1);
  assert_complete(&mut ingest, &run);
  env.matches(A, &env.a.relay, &[older.id]);
  env.matches(B, &b.relay, &[]);
  ingest.kill();

  let db = env.meta();
  let meta = db.read().unwrap();
  let excluded = meta.exclusion(older.id).unwrap().unwrap();
  assert_eq!(excluded.reason, ExclusionReason::Replaced);
  assert!(!excluded.reversible);
  assert_eq!(excluded.until, None);
  assert!(excluded.judge_version > 0);
}
