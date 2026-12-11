//! A reconcile `Resolve` can name up to `count_threshold` IDs (250,000), each
//! with several lookups and a full decode for a stored document. A stop
//! request must end it between IDs, like the snapshot, with no partial answer.
//! (Schema 1 stored kind 5 originals and resolved them as known; schema 2 has no
//! original to resolve, so the known IDs here are posts.)

use std::{cell::Cell, time::Duration};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{Judged, SourceId, SourcedEvent, Verdict, Version, Via};

const NOW: u64 = 2_000_000_000;
const POSTS: u64 = 3_000;

fn id(n: u64, salt: u8) -> EventId {
  let mut bytes = [salt; 32];
  bytes[..8].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn post(n: u64, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n, 5),
        pubkey: Pubkey::from_bytes([7; 32]),
        created_at: 2_000 + n,
        kind: 1,
        tags: vec![],
        content: Sensitive::new("synthetic post".into()),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: source.clone(),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Catchup,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn writer_with_posts(root: &std::path::Path, source: &SourceId) -> (Box<Writer>, Metrics) {
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let Startup::Ready(mut writer) = Writer::open(
    Options {
      root: root.join("data"),
      backup: root.join("backup"),
      signal: root.join("generation.sock"),
      retention: Duration::from_secs(600),
    },
    Recovery::Normal,
    &metrics,
  )
  .unwrap() else {
    panic!("fresh writer entered safe mode");
  };
  writer
    .commit(
      Changes {
        events: (0..POSTS).map(|n| post(n, source)).collect(),
        ..Changes::default()
      },
      NOW,
      &metrics,
    )
    .unwrap();
  (writer, metrics)
}

#[test]
fn a_stop_ends_a_large_resolve_between_ids_without_a_partial_answer() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let (writer, _metrics) = writer_with_posts(root.path(), &source);
  // Every stored post, then as many IDs the store does not know.
  let ids: Vec<_> = (0..POSTS)
    .map(|n| id(n, 5))
    .chain((0..POSTS).map(|n| id(n, 9)))
    .collect();

  // Without a stop the answer is whole: every stored post is known, with its original.
  let polls = Cell::new(0);
  let whole = writer
    .resolve(&source, &ids, true, NOW, 1, &|| {
      polls.set(polls.get() + 1);
      false
    })
    .unwrap()
    .expect("nothing asked to stop");
  assert_eq!(whole.known, ids[..POSTS as usize]);
  assert_eq!(whole.originals.len(), POSTS as usize);
  assert!(whole.excluded.is_empty());
  // It looked at the stop condition all along, not only at the start or the end.
  let checked = polls.get();
  assert!(checked >= 2 * POSTS as usize / 256, "{checked} polls");

  // A stop already requested: nothing is looked up.
  let polls = Cell::new(0);
  let stopped = writer
    .resolve(&source, &ids, true, NOW, 1, &|| {
      polls.set(polls.get() + 1);
      true
    })
    .unwrap();
  assert!(stopped.is_none(), "a stopped resolve gives no answer");
  assert_eq!(polls.get(), 1);

  // A stop that arrives part way: the resolve ends at its next poll, with no answer.
  let polls = Cell::new(0);
  let stopped = writer
    .resolve(&source, &ids, false, NOW, 1, &|| {
      polls.set(polls.get() + 1);
      polls.get() > 3
    })
    .unwrap();
  assert!(stopped.is_none(), "a stopped resolve gives no answer");
  assert_eq!(polls.get(), 4, "it ended at the first poll after the stop");
  writer.close().unwrap();
}

#[test]
fn a_stopped_maintenance_step_changes_nothing() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let (mut writer, metrics) = writer_with_posts(root.path(), &source);
  let denylist = argus_rules::Denylist::parse(
    format!(
      "{{\"source\":\"test\",\"pubkeys\":[\"{}\"]}}",
      Pubkey::from_bytes([7; 32]).to_hex()
    )
    .as_bytes(),
  )
  .unwrap();
  let limit = std::num::NonZeroUsize::new(1_000).unwrap();
  let batch = writer.payload().batch;

  // The stop arrives while the documents of the denied author are read.
  let polls = Cell::new(0);
  let more = writer
    .maintain(
      &denylist,
      1,
      NOW,
      limit,
      &|| {
        polls.set(polls.get() + 1);
        polls.get() > 2
      },
      &metrics,
    )
    .unwrap();
  assert!(!more);
  assert_eq!(polls.get(), 3, "it ended at the first poll after the stop");
  assert_eq!(writer.payload().batch, batch, "nothing was committed");

  assert!(
    writer
      .maintain(&denylist, 1, NOW, limit, &|| false, &metrics)
      .unwrap()
  );
  assert_eq!(writer.payload().batch, batch + 1);
  writer.close().unwrap();
}
