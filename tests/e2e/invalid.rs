//! plan §10.12, docs/history/invalid-rule.md: a durable `Invalid` (ID, source) row is written only
//! from an exact-ID reply, the relay asked for that ID by `ids` and delivering a copy that hashes to
//! it and fails the signature check (or that is malformed). A copy from the live, startup or
//! staging lane, or a copy whose content does not hash to its claimed ID, never hides that ID from
//! the next NEG: it leaves at most the in-memory hint, and the next NEG fetches the ID by exact ID
//! and decides.

use super::*;
use argus_proto::Rejection;

fn delete_for(signer: &Signer, victim: &Event, time: u64, nonce: usize) -> Event {
  signer.event(5, time, nonce, vec![vec!["e".into(), victim.id.to_hex()]])
}

fn invalid(env: &Fixture, id: EventId) -> Option<argus_rules::Invalid> {
  env
    .meta_copy()
    .read()
    .unwrap()
    .invalid(id, &Sensitive::new(A.into()), env.now)
    .unwrap()
}

fn deletion_applied(env: &Fixture, deletion: &Event, victim: &Event) -> bool {
  let db = env.meta_copy();
  let meta = db.read().unwrap();
  holds_kind5(&meta, A, deletion)
    && meta
      .id_tombstone(victim.id, deletion.pubkey)
      .unwrap()
      .is_some()
}

/// Wait until the judge has rejected `count` copies from A for their ID or signature, and the
/// batch that held them is committed (the metrics file is written after the commit).
fn rejected(env: &Fixture, count: u64) {
  let sample =
    format!(r#"argus_ingest_events_total{{result="rejected_sig",source="{A}"}} {count}"#);
  wait(&sample.clone(), || {
    env
      .metrics()
      .lines()
      .any(|line| line == sample)
      .then_some(())
  });
}

/// The copy of `id` delivered on a subscription whose name starts with `lane` is changed once by
/// `action`.
fn tamper(env: &Fixture, lane: &'static str, id: EventId, action: fn(&Value) -> Value) {
  let id = id.to_hex();
  env.a.proxy.fault(
    Response,
    move |f| {
      f[0] == "EVENT"
        && f[1].as_str().is_some_and(|s| s.starts_with(lane))
        && f[2]["id"] == id.as_str()
    },
    Action::Replace(action),
  );
}

/// The content changed after signing: the copy decodes but fails the ID check.
fn changed_content(frame: &Value) -> Value {
  let mut frame = frame.clone();
  frame[2]["content"] = json!("tampered");
  frame
}

/// A zero signature: the copy hashes to its ID but fails the signature check.
fn zero_signature(frame: &Value) -> Value {
  let mut frame = frame.clone();
  frame[2]["sig"] = json!("00".repeat(64));
  frame
}

/// Publish `event` while the live lane drops it, so only a NEG can bring it in.
fn publish_missed_live(env: &Fixture, event: &Event) {
  let mark = env.a.proxy.mark();
  env.a.proxy.drop_live(true);
  Relay::publish(&mut env.a.relay.socket(), event);
  env.a.proxy.seen(mark, |f| {
    f.action == "dropped" && f.body[0] == "EVENT" && f.body[2]["id"] == json!(event.id)
  });
  env.a.proxy.drop_live(false);
}

fn exact_id_requests(env: &Fixture, after: usize, id: EventId) -> usize {
  env.a.proxy.frames()[after..]
    .iter()
    .filter(|f| f.direction == Request && id_query_has(&f.body, id) && f.sent.is_some())
    .count()
}

/// One hourly pass (the ingest calendar moves forward one hour). It completes and, as with a live
/// malformed frame, never reconnects for an ID a live copy of which the judge rejected.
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
// P10: after the fence opens, a deletion's live delivery has its content changed
// (it decodes, then fails the ID check). The judge records nothing durable under the claimed ID,
// and the next hourly NEG fetches the deletion by exact ID and applies it, without a reconnect.
fn a_live_copy_failing_its_id_check_does_not_hide_the_deletion() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 100, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &victim);
  env.has(&victim, A);
  let deletion = delete_for(&signer, &victim, env.now - 50, 1);
  tamper(&env, "live", deletion.id, changed_content);
  Relay::publish(&mut env.a.relay.socket(), &deletion);
  rejected(&env, 1);
  assert!(
    invalid(&env, deletion.id).is_none(),
    "a live copy wrote a durable record"
  );
  assert!(!deletion_applied(&env, &deletion, &victim));
  run_hourly(&mut ingest);
  assert!(deletion_applied(&env, &deletion, &victim));
  assert!(invalid(&env, deletion.id).is_none());
}

#[test]
// The same on the live lane for a post whose signature is changed on the way: the copy hashes to
// its ID, but it is not an exact-ID reply, so it says nothing about the relay's stored copy.
fn a_live_copy_failing_its_signature_check_does_not_hide_the_post() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let post = Signer::new(7).event(1, env.now - 5, 0, vec![]);
  tamper(&env, "live", post.id, zero_signature);
  Relay::publish(&mut env.a.relay.socket(), &post);
  rejected(&env, 1);
  assert!(
    invalid(&env, post.id).is_none(),
    "a live copy wrote a durable record"
  );
  run_hourly(&mut ingest);
  env.has(&post, A);
}

#[test]
// The startup lane: a copy of a deletion that fails the ID check arrives on the kind 5 startup
// subscription while the history walk waits. The deletion reaches the relay only later and is
// missed live; the next NEG must still fetch and apply it.
fn a_startup_copy_failing_its_id_check_does_not_hide_the_deletion() {
  let env = Fixture::new(1, 10_000, 10_000);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 100, 0, vec![]);
  env.a.relay.import(std::slice::from_ref(&victim), true);
  let deletion = delete_for(&signer, &victim, env.now - 50, 1);
  let hold = env.a.proxy.hold(Request, history_page);
  let mut ingest = env.relay_ingest();
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  let startup = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[1] == "kind5-startup" && f.sent.is_some()
  });
  let mut copy = serde_json::to_value(&deletion).unwrap();
  copy["content"] = json!("tampered");
  env
    .a
    .proxy
    .inject(startup.connection, json!(["EVENT", "kind5-startup", copy]));
  rejected(&env, 1);
  assert!(
    invalid(&env, deletion.id).is_none(),
    "a startup copy wrote a durable record"
  );
  drop(hold);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  env.has(&victim, A);
  publish_missed_live(&env, &deletion);
  let run = narrow_sync(&env, &ingest, deletion.created_at);
  assert_complete(&mut ingest, &run);
  assert!(deletion_applied(&env, &deletion, &victim));
  assert!(invalid(&env, deletion.id).is_none());
}

#[test]
// The reconcile lane: the exact-ID reply for a deletion fails the ID check once. Its content does
// not hash to the requested ID, so nothing is recorded under that ID and the next pass fetches the
// deletion again and applies it.
fn an_exact_id_copy_failing_its_id_check_records_nothing_under_the_claimed_id() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 100, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &victim);
  env.has(&victim, A);
  let deletion = delete_for(&signer, &victim, env.now - 50, 1);
  publish_missed_live(&env, &deletion);
  tamper(&env, "req-", deletion.id, changed_content);
  let wire = env.a.proxy.mark();
  let run = narrow_sync(&env, &ingest, deletion.created_at);
  assert_complete(&mut ingest, &run);
  assert_eq!(exact_id_requests(&env, wire, deletion.id), 1);
  assert!(
    invalid(&env, deletion.id).is_none(),
    "a copy that does not hash to the requested ID wrote a durable record"
  );
  assert!(!deletion_applied(&env, &deletion, &victim));
  let wire = env.a.proxy.mark();
  let run = narrow_sync(&env, &ingest, deletion.created_at);
  assert_complete(&mut ingest, &run);
  assert_eq!(exact_id_requests(&env, wire, deletion.id), 1);
  assert!(deletion_applied(&env, &deletion, &victim));
}

#[test]
// A forged frame on the live subscription claims the ID of a real deletion the relay holds (the
// live lane missed the real one). It hashes to another ID, so it must not block the deletion: the
// hourly NEG fetches the real deletion by exact ID, without a reconnect.
fn a_forged_copy_claiming_a_deletion_id_does_not_block_the_deletion() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 100, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &victim);
  env.has(&victim, A);
  let deletion = delete_for(&signer, &victim, env.now - 50, 1);
  publish_missed_live(&env, &deletion);
  let mut forged = Signer::new(9).event(5, env.now - 40, 0, vec![]);
  forged.id = deletion.id;
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[1] == "live" && f.sent.is_some()
  });
  env
    .a
    .proxy
    .inject(live.connection, json!(["EVENT", "live", forged]));
  rejected(&env, 1);
  assert!(
    invalid(&env, deletion.id).is_none(),
    "a forged copy wrote a durable record"
  );
  run_hourly(&mut ingest);
  assert!(deletion_applied(&env, &deletion, &victim));
}

#[test]
// A relay copy that is stored with content that does not hash to its ID: every pass fetches it by
// exact ID once, records nothing and completes; the hourly pass never reconnects for it.
fn a_stored_copy_failing_its_id_check_is_fetched_each_pass_and_never_recorded() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let mut bad = Signer::new(7).event(1, env.now - 5, 0, vec![]);
  bad.content = Sensitive::new("changed after signing".into());
  env.a.relay.import(std::slice::from_ref(&bad), false);
  let run = narrow_sync(&env, &ingest, bad.created_at);
  assert_complete(&mut ingest, &run);
  assert!(
    invalid(&env, bad.id).is_none(),
    "a copy that does not hash to the requested ID wrote a durable record"
  );
  for _ in 0..2 {
    let wire = env.a.proxy.mark();
    run_hourly(&mut ingest);
    assert_eq!(exact_id_requests(&env, wire, bad.id), 1);
    assert!(invalid(&env, bad.id).is_none());
  }
  assert!(env.snapshot().unwrap().document(bad.id).is_none());
}

#[test]
// Malformed isolation is unchanged for a copy that is bad on the exact-ID reply itself: a kind 5 the relay stores
// with a bad signature hashes to the requested ID, so the reply records `Invalid` for this source.
// The window completes, the deletion is never applied, and the hourly pass neither fetches it
// again nor reconnects.
fn an_exact_id_copy_failing_its_signature_check_is_still_isolated() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let signer = Signer::new(7);
  let victim = signer.event(1, env.now - 100, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &victim);
  env.has(&victim, A);
  let mut deletion = delete_for(&signer, &victim, env.now - 50, 1);
  deletion.sig = Signature::from_bytes([0; 64]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&deletion), false);
  env.a.proxy.drop_live(false);
  let run = narrow_sync(&env, &ingest, deletion.created_at);
  assert_complete(&mut ingest, &run);
  let record = invalid(&env, deletion.id).expect("isolated for this source");
  assert_eq!(record.reason, Rejection::Signature);
  let wire = env.a.proxy.mark();
  run_hourly(&mut ingest);
  assert_eq!(exact_id_requests(&env, wire, deletion.id), 0);
  let db = env.meta_copy();
  let meta = db.read().unwrap();
  assert!(!holds_kind5(&meta, A, &deletion));
  assert!(
    meta
      .id_tombstone(victim.id, deletion.pubkey)
      .unwrap()
      .is_none()
  );
}
