//! The size policy does not apply to kind 5, so a deletion request the relay accepts is
//! honored whatever its size, also one an earlier build had rejected for it.

use argus_minos::SizeLimits;
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{Judged, Rejection, Verdict, Via};

use super::*;
use large_event::RAISED_LIMITS;

/// Just under the relay's `maxNumTags`.
const TAGS: usize = 9_900;

/// A deletion request of about 950 KB: `TAGS` tags that name `victims`, `addresses` and, for the
/// rest, events nobody has. The victims are spread from the first tag to the last.
fn large_deletion(signer: &Signer, time: u64, victims: &[&Event], addresses: &[String]) -> Event {
  let e = |id: String| vec!["e".into(), id, "wss://relay.example/".into()];
  let mut tags: Vec<_> = (0..TAGS - addresses.len())
    .map(|n| e(format!("{n:064x}")))
    .collect();
  let step = (tags.len() - 1) / victims.len().saturating_sub(1).max(1);
  for (n, victim) in victims.iter().enumerate() {
    tags[n * step] = e(victim.id.to_hex());
  }
  tags.extend(addresses.iter().map(|a| vec!["a".into(), a.clone()]));
  let mut event = signer.event(5, time, 0, vec![]);
  event.tags = tags;
  signer.sign(&mut event);

  let limits = SizeLimits::default();
  let bytes = serde_json::to_vec(&event).unwrap().len();
  assert!(bytes > 900_000 && bytes <= RAISED_LIMITS.max_event_bytes);
  assert!(bytes > limits.event_bytes && event.tags.len() > limits.tags);
  event
}

fn fixture() -> Fixture {
  let mut env = Fixture::with_relay_sizes(RAISED_LIMITS);
  // As the shipped configs set it. The size policy keeps its defaults.
  env.settings("absolute_input_bytes = 1310720");
  env
}

fn all_gone(env: &Fixture, events: &[&Event]) -> bool {
  env
    .snapshot()
    .is_some_and(|snapshot| events.iter().all(|e| snapshot.document(e.id).is_none()))
}

#[test]
fn a_deletion_request_of_about_a_megabyte_deletes_its_indexed_targets() {
  let env = fixture();
  let mut ingest = env.launch(
    &[(A, &env.a, 250_000, 250, &[0, 1, 30023])],
    Some(json!({})),
    &[],
    None,
  );
  ready(&mut ingest, A);
  let (author, other) = (Signer::new(7), Signer::new(8));
  let notes: Vec<_> = (0..40)
    .map(|n| author.event(1, env.now - 20, n, vec![]))
    .collect();
  let articles: Vec<_> = (0..3)
    .map(|n| {
      let d = vec!["d".into(), format!("article-{n}")];
      author.event(30023, env.now - 20, n, vec![d])
    })
    .collect();
  // Named by the request but another author's, and the author's own but not named.
  let foreign = other.event(1, env.now - 20, 100, vec![]);
  let unnamed = author.event(1, env.now - 20, 101, vec![]);
  let mut socket = env.a.relay.socket();
  for event in notes.iter().chain(&articles).chain([&foreign, &unnamed]) {
    Relay::publish(&mut socket, event);
    env.has(event, A);
  }

  let addresses: Vec<_> = (0..3)
    .map(|n| format!("30023:{}:article-{n}", articles[0].pubkey.to_hex()))
    .collect();
  let named: Vec<_> = notes.iter().chain([&foreign]).collect();
  let deletion = large_deletion(&author, env.now - 10, &named, &addresses);
  Relay::publish(&mut socket, &deletion);

  let deleted: Vec<_> = notes.iter().chain(&articles).collect();
  wait("every target of the large deletion removed", || {
    all_gone(&env, &deleted).then_some(())
  });
  env.has(&foreign, A);
  env.has(&unnamed, A);
  assert!(holds_kind5(&env.meta_copy().read().unwrap(), A, &deletion));
  assert!(!env.metrics().contains("result=\"rejected_size\""));
  assert!(
    !ingest
      .logs()
      .iter()
      .any(|f| f["phase"] == "relay_disconnected")
  );
}

/// What a build whose size policy covered kind 5 stored for `deletion`: a size exclusion under its
/// pipeline version, and the receipt. The ingest must be stopped.
fn reject_as_the_old_build_did(env: &Fixture, deletions: &[&Event]) {
  let metrics = Metrics::new([A.into()], []).unwrap();
  let Startup::Ready(mut writer) = Writer::open(
    Options {
      root: env.data.clone(),
      backup: env.root().join("backup"),
      signal: env.root().join("signal.sock"),
      retention: std::time::Duration::from_secs(600),
    },
    Recovery::Normal,
    &metrics,
  )
  .unwrap() else {
    panic!("the writer entered safe mode");
  };
  let events = deletions
    .iter()
    .map(|deletion| {
      let mut sourced = env.sourced(deletion, A, env.now);
      sourced.via = Via::Live;
      Judged {
        sourced,
        verdict: Verdict::Reject {
          reason: Rejection::Size,
          judge: Sensitive::new("size".into()),
          version: 1,
        },
        annotations: Default::default(),
        // The default pipeline of that build.
        judge_version: 0xf1f3_eb1f_9489_5df1,
      }
    })
    .collect();
  writer
    .commit(
      Changes {
        events,
        ..Changes::default()
      },
      env.now,
      &metrics,
    )
    .unwrap();
  writer.close().unwrap();
}

#[test]
fn a_deletion_rejected_for_its_size_is_applied_after_the_upgrade() {
  let env = fixture();
  let author = Signer::new(7);
  let recent = author.event(1, env.now - 20, 0, vec![]);
  // Older than the reconcile window of a start, as most of the history is.
  let old_time = env.now - 40 * DAY;
  let old = author.event(1, old_time, 1, vec![]);
  let mut socket = env.a.relay.socket();
  Relay::publish(&mut socket, &recent);
  Relay::publish(&mut socket, &old);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let run = ingest.sync(A, old_time, old_time);
  assert_complete(&mut ingest, &run);
  env.has(&recent, A);
  env.has(&old, A);
  assert!(ingest.stop().0.success());

  let delete_recent = large_deletion(&author, env.now - 10, &[&recent], &[]);
  let delete_old = large_deletion(&author, old_time + 1, &[&old], &[]);
  Relay::publish(&mut socket, &delete_recent);
  Relay::publish(&mut socket, &delete_old);
  reject_as_the_old_build_did(&env, &[&delete_recent, &delete_old]);
  {
    let meta = env.meta();
    let meta = meta.read().unwrap();
    for deletion in [&delete_recent, &delete_old] {
      assert_eq!(
        meta.exclusion(deletion.id).unwrap().map(|e| e.reason),
        Some(ExclusionReason::Size)
      );
      assert!(!holds_kind5(&meta, A, deletion));
    }
  }

  // The reconcile of the start fetches the rejected request of its window again and applies it.
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  wait("recent target removed", || {
    all_gone(&env, &[&recent]).then_some(())
  });
  assert!(holds_kind5(
    &env.meta_copy().read().unwrap(),
    A,
    &delete_recent
  ));
  env.has(&old, A);
  // An older one waits for a reconcile that covers it: the monthly scan of the whole history, or
  // here the same comparison of its second.
  let run = ingest.sync(A, old_time + 1, old_time + 1);
  assert_complete(&mut ingest, &run);
  wait("old target removed", || {
    all_gone(&env, &[&old]).then_some(())
  });
  assert!(holds_kind5(
    &env.meta_copy().read().unwrap(),
    A,
    &delete_old
  ));
}
