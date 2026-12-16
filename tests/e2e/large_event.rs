//! One event between `absolute_input_bytes` and the relay's own size limits (seen on a relay
//! with raised limits). At the default input limit it blocks every acquisition that includes it. With the input
//! limit at the relay's payload cap it is received and then rejected by the size policy.

use super::*;
use relay::RelaySizes;

/// Example raised relay limits: `maxEventSize`, `maxNumTags` and `maxWebsocketPayloadSize`.
pub(super) const RAISED_LIMITS: RelaySizes = RelaySizes {
  max_event_bytes: 1_024_000,
  max_tags: 10_000,
  max_payload_bytes: 1_310_720,
};
const CAPACITY_ERROR: &str = "relay control message reached its byte limit";

struct LargeWindow {
  since: u64,
  until: u64,
  small: Vec<Event>,
  large: Event,
}

fn large_note(signer: &Signer, time: u64, nonce: usize) -> Event {
  let mut event = signer.event(1, time, nonce, vec![]);
  event.content = Sensitive::new("x".repeat(800_000));
  signer.sign(&mut event);
  event
}

/// Publish six small notes and one note of about 800 KB within three seconds.
fn publish_window(env: &Fixture, since: u64) -> LargeWindow {
  let signer = Signer::new(7);
  let small: Vec<_> = (0..6)
    .map(|n| signer.event(1, since + (n % 3) as u64, n, vec![]))
    .collect();
  let large = large_note(&signer, since + 1, 6);
  let mut socket = env.a.relay.socket();
  for event in small.iter().chain([&large]) {
    Relay::publish(&mut socket, event);
  }
  LargeWindow {
    since,
    until: since + 2,
    small,
    large,
  }
}

fn spool_is_empty(env: &Fixture) -> bool {
  std::fs::read_dir(env.data.join("spool"))
    .unwrap()
    .all(|entry| {
      entry
        .unwrap()
        .path()
        .extension()
        .is_none_or(|e| e != "jsonl")
    })
}

fn exclusion(env: &Fixture, event: &Event) -> Option<ExclusionReason> {
  env
    .meta_copy()
    .read()
    .unwrap()
    .exclusion(event.id)
    .unwrap()
    .map(|exclusion| exclusion.reason)
}

fn assert_size_rejected(env: &Fixture, event: &Event) {
  wait("size exclusion committed", || {
    (exclusion(env, event) == Some(ExclusionReason::Size)).then_some(())
  });
  if let Some(snapshot) = env.snapshot() {
    assert!(snapshot.document(event.id).is_none());
  }
}

fn assert_not_safe_mode(env: &Fixture) {
  assert!(
    env
      .metrics()
      .lines()
      .any(|line| line == "argus_ingest_safe_mode 0")
  );
}

#[test]
fn an_event_above_the_input_limit_blocks_its_window_until_the_limit_matches_the_relay() {
  let mut env = Fixture::with_relay_sizes(RAISED_LIMITS);
  // Older than the reconcile window of a start, so only the operations below acquire them.
  let backfilled = publish_window(&env, env.now - 40 * DAY);

  // The default `absolute_input_bytes` (512 KiB).
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);

  // (a) Backfill fails, and publishes nothing, not even the small events.
  let output = ingest.backfill(A, backfilled.since, backfilled.until);
  assert!(!output.status.success(), "backfill must fail at 512 KiB");
  assert!(
    String::from_utf8_lossy(&output.stdout).contains(CAPACITY_ERROR),
    "backfill must fail with the capacity error"
  );
  assert!(spool_is_empty(&env));

  // Reconcile of the same window cannot complete either.
  let run = ingest.sync(A, backfilled.since, backfilled.until);
  assert_eq!(ingest.finished(&run)["outcome"], "incomplete");
  ingest.logged(0, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "ids_limit"
  });

  // A live one drops the connection, and the reconcile after the reconnect cannot complete.
  let live_large = large_note(&Signer::new(7), env.now - 5, 7);
  let mark = ingest.logs().len();
  Relay::publish(&mut env.a.relay.socket(), &live_large);
  ingest.logged(mark, "relay_disconnected", |f| f["source"] == A);
  let run =
    ingest.logged(mark, "reconcile_started", |f| f["trigger"] == "reconnect")["run"].clone();
  ingest.logged(mark, "window_incomplete", |f| {
    f["run"] == run && f["reason"] == "ids_limit"
  });
  assert_eq!(exclusion(&env, &live_large), None);
  ingest.kill();

  // The relay's payload cap, as in the shipped configs.
  env.settings("absolute_input_bytes = 1310720");
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  // The start's own reconcile now gets past the event that was stuck.
  assert_size_rejected(&env, &live_large);

  // (b) Backfill spools everything; ingest admits the small events and rejects the large one.
  assert_eq!(exclusion(&env, &backfilled.large), None);
  let output = ingest.backfill(A, backfilled.since, backfilled.until);
  let log = String::from_utf8_lossy(&output.stdout);
  assert!(output.status.success(), "{log}");
  assert!(log.contains(r#""written":7,"rejected":0"#), "{log}");
  for event in &backfilled.small {
    env.has(event, A);
  }
  assert_size_rejected(&env, &backfilled.large);
  wait("spool acknowledged", || spool_is_empty(&env).then_some(()));
  assert!(
    env
      .metrics()
      .lines()
      .any(|line| line.starts_with(r#"argus_ingest_events_total{result="rejected_size""#))
  );
  assert_not_safe_mode(&env);

  // (c) Reconcile fetches such a window itself and completes.
  env.a.proxy.drop_live(true);
  let reconciled = publish_window(&env, env.now - 41 * DAY);
  let run = ingest.sync(A, reconciled.since, reconciled.until);
  assert_complete(&mut ingest, &run);
  for event in &reconciled.small {
    env.has(event, A);
  }
  assert_size_rejected(&env, &reconciled.large);
  assert_not_safe_mode(&env);

  // The live connection stays up.
  env.a.proxy.drop_live(false);
  let live_large = large_note(&Signer::new(7), env.now - 4, 8);
  let after = Signer::new(7).event(1, env.now - 3, 9, vec![]);
  let mark = ingest.logs().len();
  let mut socket = env.a.relay.socket();
  Relay::publish(&mut socket, &live_large);
  Relay::publish(&mut socket, &after);
  env.has(&after, A);
  assert_size_rejected(&env, &live_large);
  assert!(
    !ingest.logs()[mark..]
      .iter()
      .any(|f| f["phase"] == "relay_disconnected")
  );
}
