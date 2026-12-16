//! One malformed upstream event must stay isolated to that event. It is
//! recorded and counted and never blocks a window, a backfill or the live
//! connection. It is never absence and never a deletion (C5(c), C16).

use argus_proto::Rejection;

use super::*;

const MALFORMED: &str = "argus_relay_malformed_events_total";

/// The shape the production relay served for a few stored kind 5 events:
/// well-formed NIP-01 except for `"content": null`. The pinned strfry refuses
/// to import it, so the proxy rewrites a stored event on delivery instead
/// (`Proxy::corrupt`); the relay's own negentropy set still lists the ID.
fn null_content(event: &Event) -> Value {
  let mut raw = serde_json::to_value(event).unwrap();
  raw["content"] = Value::Null;
  raw
}

/// A valid event whose `id` and `sig` are written in uppercase hex, as a relay
/// can hold. Its hash is right, so strfry accepts it and lists the binary ID in NEG, and
/// it serves the text as stored. NIP-01 requires lowercase, so the strict decoder rejects it.
fn uppercase_hex(event: &Event) -> Value {
  let mut raw = serde_json::to_value(event).unwrap();
  raw["id"] = json!(event.id.to_hex().to_ascii_uppercase());
  raw["sig"] = json!(event.sig.to_hex().to_ascii_uppercase());
  raw
}

/// Import `event` in uppercase hex, with strfry's verification, and check that the exact-ID
/// request for its lowercase ID is answered with the uppercase text.
fn import_uppercase_hex(env: &Fixture, event: &Event) {
  let raw = uppercase_hex(event);
  env.a.relay.import_raw(&raw, true);
  let mut socket = env.a.relay.socket();
  send(&mut socket, json!(["REQ", "stored", {"ids": [event.id]}]));
  let reply = recv(&mut socket);
  assert!(
    reply[0] == "EVENT" && reply[2] == raw,
    "strfry does not serve the event as stored"
  );
}

fn sample(stage: &str) -> String {
  format!(r#"{MALFORMED}{{source="{A}",stage="{stage}"}}"#)
}

fn counted(env: &Fixture, stage: &str, expected: u64) {
  let sample = format!("{} {expected}", sample(stage));
  wait(&sample.clone(), || {
    env
      .metrics()
      .lines()
      .any(|line| line == sample)
      .then_some(())
  });
}

fn not_counted(env: &Fixture, stage: &str) {
  assert!(
    !env
      .metrics()
      .lines()
      .any(|line| line.starts_with(&sample(stage))),
    "unexpected {stage} malformed count"
  );
}

fn recorded(env: &Fixture, id: EventId) -> Option<argus_rules::Invalid> {
  env
    .meta_copy()
    .read()
    .unwrap()
    .invalid(id, &Sensitive::new(A.into()), unix_now())
    .unwrap()
}

fn unix_now() -> u64 {
  fixture::unix_time()
}

/// `advanced` is how far the test moved the ingest calendar before the record
/// was written: the expiry counts from the ingest clock, not the wall clock.
fn assert_recorded(env: &Fixture, id: EventId, advanced: u64) {
  let invalid = wait("malformed id recorded as rejected", || recorded(env, id));
  assert_eq!(invalid.reason, Rejection::Other, "malformed reason");
  // Same recheck policy as an invalid id or signature.
  let remaining = invalid.until - unix_now() - advanced;
  assert!(
    remaining <= argus_rules::INVALID_TTL && remaining > argus_rules::INVALID_TTL - 3600,
    "expiry {remaining}s"
  );
}

#[test]
// A kind 5 with `content: null` in the startup history must not keep the
// fence closed forever (seen in a production night). The deletion it names is not applied.
fn startup_kind5_history_with_a_null_content_event_finishes() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let time = env.now - 10;
  let victim = signer.event(1, time, 0, vec![]);
  let valid = signer.event(
    5,
    env.now - 40 * DAY,
    1,
    vec![vec!["e".into(), "00".repeat(32)]],
  );
  let malformed = signer.event(
    5,
    env.now - 40 * DAY,
    2,
    vec![vec!["e".into(), victim.id.to_hex()]],
  );
  env
    .a
    .relay
    .import(&[valid.clone(), malformed.clone()], true);
  env.a.proxy.corrupt(malformed.id);

  let mut ingest = env.relay_ingest();
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  assert_recorded(&env, malformed.id, 0);
  counted(&env, "reconcile", 1);
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "window_incomplete" && f["ids_detail"] == "wire_decode"),
    "no window may fail on the malformed event"
  );
  // Never applied as a deletion: the valid kind 5 is tombstoned, the
  // malformed one names `victim` and leaves no tombstone and no record.
  let db = env.meta_copy();
  let meta = db.read().unwrap();
  assert!(
    meta
      .id_tombstone(EventId::from_bytes([0; 32]), valid.pubkey)
      .unwrap()
      .is_some()
  );
  assert!(
    meta
      .id_tombstone(victim.id, malformed.pubkey)
      .unwrap()
      .is_none()
  );
  assert!(kind5_sources(&meta, malformed.id).is_empty());
  assert!(holds_kind5(&meta, A, &valid));
  assert!(
    env
      .snapshot()
      .is_none_or(|s| s.document(malformed.id).is_none())
  );
}

#[test]
// A post with `content: null` in a window is isolated; the rest of the window
// is acquired, and a retry does not fetch the recorded id again.
fn post_window_with_a_null_content_event_completes_and_is_not_refetched() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let signer = Signer::new(7);
  let time = env.now - 10;
  let good = signer.event(1, time, 0, vec![]);
  let bad = signer.event(1, time, 1, vec![]);
  let also_good = signer.event(1, time, 2, vec![]);
  env
    .a
    .relay
    .import(&[good.clone(), bad.clone(), also_good.clone()], true);
  env.a.proxy.corrupt(bad.id);

  let run = narrow_sync(&env, &ingest, time);
  assert_complete(&mut ingest, &run);
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    ids(&[good.clone(), also_good.clone()])
  );
  assert_recorded(&env, bad.id, 0);
  counted(&env, "reconcile", 1);
  assert!(env.snapshot().unwrap().document(bad.id).is_none());

  let mark = env.a.proxy.mark();
  let retry = narrow_sync(&env, &ingest, time);
  assert_complete(&mut ingest, &retry);
  assert!(
    !env.a.proxy.frames()[mark..]
      .iter()
      .any(|f| is(f, "REQ", Request) && id_query_has(&f.body, bad.id)),
    "a recorded malformed id is not requested again"
  );
  wait("recorded malformed id is reported as excluded", || {
    env
      .metrics()
      .lines()
      .any(|line| {
        line.starts_with("argus_sync_excluded{")
          && line.contains(r#"reason="malformed""#)
          && line.contains(&format!(r#"source="{A}""#))
          && line.ends_with("} 1")
      })
      .then_some(())
  });
  counted(&env, "reconcile", 1);
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&[good, also_good]));
}

fn hostile(frame: fn(&Event, &Event) -> Value, expected: &'static str) {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let signer = Signer::new(7);
  let time = env.now - 10;
  let needed = signer.event(1, time, 0, vec![]);
  let other = signer.event(1, time, 1, vec![]);
  env.a.relay.import(std::slice::from_ref(&needed), true);

  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| id_query_has(f, needed.id));
  let run = narrow_sync(&env, &ingest, time);
  let request = env.a.proxy.seen(mark, |f| {
    is(f, "REQ", Request) && f.action == "held" && id_query_has(&f.body, needed.id)
  });
  env.a.proxy.fault_reply(
    &request,
    "EVENT",
    Action::Send(json!(["EVENT", request.body[1], frame(&needed, &other)])),
  );
  drop(gate);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete", "{expected}");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run
      && f["reason"] == "ids_protocol"
      && f["ids_stage"] == "positive_fetch"
      && f["ids_detail"] == "wire_decode"
  });
  assert!(recorded(&env, needed.id).is_none());
  assert!(recorded(&env, other.id).is_none());
  not_counted(&env, "reconcile");
  assert!(env.snapshot().unwrap().document(needed.id).is_none());
}

#[test]
// A hostile relay must not make Argus skip ids it did not ask for.
fn malformed_frame_for_an_unrequested_id_keeps_the_window_incomplete() {
  hostile(|_, other| null_content(other), "unrequested id");
}

#[test]
fn malformed_frame_without_an_id_keeps_the_window_incomplete() {
  hostile(
    |needed, _| {
      let mut raw = null_content(needed);
      raw.as_object_mut().unwrap().remove("id");
      raw
    },
    "no id",
  );
}

#[test]
fn malformed_frame_with_an_unreadable_id_keeps_the_window_incomplete() {
  hostile(
    |needed, _| {
      let mut raw = null_content(needed);
      raw["id"] = json!(7);
      raw
    },
    "unreadable id",
  );
}

#[test]
// Absence confirmation never reads "malformed" as present or as absent: the
// local original stays, and the window stays incomplete.
fn malformed_reply_during_absence_confirmation_keeps_the_local_original() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let time = env.now - 10;
  let retained = signer.event(1, time, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &retained);
  env.has(&retained, A);
  env.a.relay.delete(&[retained.id]);

  let mark = env.a.proxy.mark();
  let gate = env
    .a
    .proxy
    .hold(Request, move |f| id_query_has(f, retained.id));
  let run = narrow_sync(&env, &ingest, time);
  let request = env.a.proxy.seen(mark, |f| {
    is(f, "REQ", Request) && f.action == "held" && id_query_has(&f.body, retained.id)
  });
  env.a.proxy.fault_reply(
    &request,
    "EOSE",
    Action::Send(json!(["EVENT", request.body[1], null_content(&retained)])),
  );
  drop(gate);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["ids_stage"] == "absence_confirmation" && f["ids_detail"] == "wire_decode"
  });
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    ids(std::slice::from_ref(&retained))
  );
  assert!(recorded(&env, retained.id).is_none());
  not_counted(&env, "reconcile");
}

#[test]
// Relay backfill skips a malformed id, counts it and does not fail the run.
fn relay_backfill_skips_a_null_content_event() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let signer = Signer::new(7);
  let since = env.now - 45 * DAY;
  let until = since + 1;
  let first = signer.event(1, since, 0, vec![]);
  let bad = signer.event(1, since, 1, vec![]);
  let last = signer.event(1, until, 2, vec![]);
  env
    .a
    .relay
    .import(&[first.clone(), bad.clone(), last.clone()], true);
  env.a.proxy.corrupt(bad.id);

  let output = ingest.backfill(A, since, until);
  let stdout = String::from_utf8_lossy(&output.stdout);
  assert!(output.status.success(), "{stdout}");
  let published = stdout
    .lines()
    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    .find(|line| line["fields"]["message"] == "backfill spool published")
    .unwrap_or_else(|| panic!("no backfill report in {stdout}"));
  assert_eq!(published["fields"]["written"], 2);
  assert_eq!(published["fields"]["malformed"], 1);
  assert_eq!(published["fields"]["rejected"], 0);
  for event in [&first, &last] {
    env.has(event, A);
  }
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&[first, last]));
  assert!(env.snapshot().unwrap().document(bad.id).is_none());
}

#[test]
// A malformed EVENT on the live subscription is dropped and counted. The
// connection stays up and the next live event still arrives on it.
fn malformed_live_frame_does_not_drop_the_connection() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[1] == "live" && f.sent.is_some()
  });
  let log = ingest.logs().len();
  let signer = Signer::new(7);
  let bad = signer.event(1, env.now - 5, 0, vec![]);
  let good = signer.event(1, env.now - 4, 1, vec![]);
  env.a.proxy.inject(
    live.connection,
    json!(["EVENT", "live", null_content(&bad)]),
  );
  // A frame with no readable id is dropped the same way on live.
  env
    .a
    .proxy
    .inject(live.connection, json!(["EVENT", "live", {"content": null}]));
  counted(&env, "live", 2);
  Relay::publish(&mut env.a.relay.socket(), &good);
  env.has(&good, A);
  assert!(
    !ingest.logs()[log..]
      .iter()
      .any(|f| f["phase"] == "relay_disconnected"),
    "the live connection must stay up"
  );
  assert!(env.snapshot().unwrap().document(bad.id).is_none());
  // A live drop is counted only; a readable ID is at most an in-memory hint,
  // never the durable record (see the hourly tests below).
  assert!(recorded(&env, bad.id).is_none(), "live drop wrote a record");
}

#[test]
// Another subscription's malformed EVENT is not isolated: protocol failure
// and reconnect, as before.
fn malformed_frame_for_another_subscription_still_drops_the_connection() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[1] == "live" && f.sent.is_some()
  });
  let signer = Signer::new(7);
  let bad = signer.event(1, env.now - 5, 0, vec![]);
  env.a.proxy.inject(
    live.connection,
    json!(["EVENT", "someone-else", null_content(&bad)]),
  );
  ingest.logged(0, "relay_disconnected", |f| f["source"] == A);
  not_counted(&env, "live");
}

/// Publish `bad`, whose live delivery is corrupted on the `live` lane only (or
/// on every lane), and return the log position before the hourly pass.
fn hourly_after_malformed_live_frame(lanes: &'static [&'static str]) -> (Fixture, Ingest, Event) {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let t0 = ingest.advance(0);
  let signer = Signer::new(7);
  let bad = signer.event(1, t0 - 5, 0, vec![]);
  let good = signer.event(1, t0 - 4, 1, vec![]);
  env.a.proxy.corrupt_on(bad.id, lanes);
  Relay::publish(&mut env.a.relay.socket(), &bad);
  Relay::publish(&mut env.a.relay.socket(), &good);
  env.has(&good, A);
  counted(&env, "live", 1);
  // A live decode failure is only a hint: it never writes the durable record.
  assert!(recorded(&env, bad.id).is_none(), "live drop wrote a record");
  (env, ingest, bad)
}

fn run_hourly(ingest: &mut Ingest) {
  let log = ingest.logs().len();
  ingest.send(json!({"op": "advance_calendar", "seconds": 3600}));
  let hourly = ingest.logged(log, "reconcile_started", |f| f["trigger"] == "hourly");
  assert_complete(ingest, &hourly["run"]);
  assert!(
    !ingest.logs()[log..]
      .iter()
      .any(|f| f["phase"] == "live_stalled" || f["phase"] == "relay_disconnected"),
    "the hourly pass must not reconnect"
  );
}

#[test]
// The hourly pass treats a listed ID Argus lacks as a live gap and reconnects.
// A hint from the dropped live frame stops that, but the ID is still fetched
// by exact ID: valid there, it is ingested and nothing is recorded.
fn live_malformed_hint_does_not_stop_the_exact_id_fetch() {
  let (env, mut ingest, bad) = hourly_after_malformed_live_frame(&["live"]);
  run_hourly(&mut ingest);
  env.has(&bad, A);
  assert!(recorded(&env, bad.id).is_none());
}

#[test]
// If the exact-ID fetch itself returns the ID as malformed, that fetch writes
// the durable record, and only then.
fn exact_id_fetch_records_what_the_live_hint_only_suggested() {
  let (env, mut ingest, bad) = hourly_after_malformed_live_frame(&[]);
  run_hourly(&mut ingest);
  // run_hourly moves the ingest calendar forward one hour.
  assert_recorded(&env, bad.id, 3600);
  counted(&env, "reconcile", 1);
  assert!(env.snapshot().unwrap().document(bad.id).is_none());
}

#[test]
// C5(c): a kind 5 that fails to decode on the startup subscription but is
// valid on the exact-ID history fetch must still install its tombstone before
// the startup fence opens, and must leave no durable record.
fn startup_lane_decode_failure_does_not_skip_the_history_deletion() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let target = EventId::from_bytes([0; 32]);
  let deletion = signer.event(
    5,
    env.now - 40 * DAY,
    1,
    vec![vec!["e".into(), target.to_hex()]],
  );
  env.a.relay.import(std::slice::from_ref(&deletion), true);
  let hold = env.a.proxy.hold(Request, history_page);
  let mut ingest = env.relay_ingest();
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  let startup = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[1] == "kind5-startup" && f.sent.is_some()
  });
  env.a.proxy.inject(
    startup.connection,
    json!(["EVENT", "kind5-startup", null_content(&deletion)]),
  );
  counted(&env, "live", 1);
  assert!(recorded(&env, deletion.id).is_none());
  drop(hold);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  let db = env.meta_copy();
  let meta = db.read().unwrap();
  assert!(
    meta
      .id_tombstone(target, deletion.pubkey)
      .unwrap()
      .is_some()
  );
  assert!(holds_kind5(&meta, A, &deletion));
  assert!(recorded(&env, deletion.id).is_none());
}

#[test]
// One stored event with uppercase hex failed its whole backfill window with "relay
// protocol error". Only that event is skipped: the backfill succeeds, and the reconcile of the
// window completes and records it as Invalid. It is never indexed.
fn a_window_with_an_uppercase_hex_event_backfills_and_records_it_invalid() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let signer = Signer::new(7);
  // Older than the reconcile window of a start, so only the operations below acquire them.
  let since = env.now - 45 * DAY;
  let until = since + 1;
  let first = signer.event(1, since, 0, vec![]);
  let bad = Signer::new(8).event(0, since, 1, vec![]);
  let last = signer.event(1, until, 2, vec![]);
  env.a.relay.import(&[first.clone(), last.clone()], true);
  import_uppercase_hex(&env, &bad);

  let output = ingest.backfill(A, since, until);
  let stdout = String::from_utf8_lossy(&output.stdout);
  assert!(output.status.success(), "{stdout}");
  let published = stdout
    .lines()
    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    .find(|line| line["fields"]["message"] == "backfill spool published")
    .unwrap_or_else(|| panic!("no backfill report in {stdout}"));
  assert_eq!(published["fields"]["written"], 2);
  assert_eq!(published["fields"]["malformed"], 1);
  assert_eq!(published["fields"]["rejected"], 0);
  for event in [&first, &last] {
    env.has(event, A);
  }
  // The backfill only skips it; the exact-ID reply of a reconcile writes the record.
  assert!(recorded(&env, bad.id).is_none());

  let run = ingest.sync(A, since, until);
  assert_complete(&mut ingest, &run);
  assert_recorded(&env, bad.id, 0);
  counted(&env, "reconcile", 1);
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&[first, last]));
  assert!(env.snapshot().unwrap().document(bad.id).is_none());
}

#[test]
// The same event in the kind 5 history of a start. The page names it, its exact-ID fetch
// isolates it, and the startup fence opens without applying the deletion.
fn startup_kind5_history_with_an_uppercase_hex_event_finishes() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let time = env.now - 40 * DAY;
  let kept = EventId::from_bytes([0; 32]);
  let skipped = EventId::from_bytes([0x11; 32]);
  let valid = signer.event(5, time, 1, vec![vec!["e".into(), kept.to_hex()]]);
  let bad = signer.event(5, time, 2, vec![vec!["e".into(), skipped.to_hex()]]);
  env.a.relay.import(std::slice::from_ref(&valid), true);
  import_uppercase_hex(&env, &bad);

  let mut ingest = env.relay_ingest();
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  assert_recorded(&env, bad.id, 0);
  counted(&env, "reconcile", 1);
  let db = env.meta_copy();
  let meta = db.read().unwrap();
  assert!(meta.id_tombstone(kept, valid.pubkey).unwrap().is_some());
  assert!(meta.id_tombstone(skipped, bad.pubkey).unwrap().is_none());
  assert!(kind5_sources(&meta, bad.id).is_empty());
  assert!(holds_kind5(&meta, A, &valid));
}
