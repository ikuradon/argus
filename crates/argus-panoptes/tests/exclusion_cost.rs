//! P12 for exclusions (docs/history/schema2.md): a reconciliation snapshot of one window must not read the
//! whole exclusion table. The store holds 250,000 exclusions with receipts of the source (events
//! refused as from the future); 900 of them lie in the window. Before the exclusion index every
//! snapshot scanned all exclusions with a receipt lookup each (0.75 s at 250,000 in release, more
//! in a debug build); with it the snapshot reads the window's range. The bound is generous (a
//! debug build on a loaded machine) and still below a scan of the table.

use std::time::{Duration, Instant};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{
  Judged, ReconcileRequest, Rejection, SourceId, SourcedEvent, Verdict, Version, Via, Window,
};

const STORED: u64 = 250_000;
const BASE: u64 = 3_000_000_000;
/// Events refused as from the future stay excluded until shortly before their `created_at`; the
/// snapshot lists an exclusion only while it lasts, so `NOW` is well before them.
const NOW: u64 = 2_000_000_000;
const SINCE: u64 = BASE + 100_000;
const UNTIL: u64 = SINCE + 899;
const BOUND: Duration = Duration::from_secs(1);

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn refused(n: u64, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: Pubkey::from_bytes([7; 32]),
        created_at: BASE + n,
        kind: 1,
        tags: vec![],
        content: Sensitive::new("synthetic future note".into()),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: source.clone(),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Catchup,
      exact_id: false,
    },
    verdict: Verdict::Reject {
      reason: Rejection::Future,
      judge: Sensitive::new("future".into()),
      version: 1,
    },
    annotations: Default::default(),
    judge_version: 1,
  }
}

#[test]
fn a_window_snapshot_costs_the_window_not_the_exclusion_table() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let Startup::Ready(mut writer) = Writer::open(
    Options {
      root: root.path().join("data"),
      backup: root.path().join("backup"),
      signal: root.path().join("generation.sock"),
      retention: Duration::from_secs(600),
    },
    Recovery::Normal,
    &metrics,
  )
  .unwrap() else {
    panic!("fresh writer entered safe mode");
  };
  let batch = 10_000;
  for start in (0..STORED).step_by(batch) {
    let events = (start..(start + batch as u64).min(STORED))
      .map(|n| refused(n, &source))
      .collect();
    writer
      .commit(
        Changes {
          events,
          ..Changes::default()
        },
        NOW,
        &metrics,
      )
      .unwrap();
  }
  for kind in [Some(1), None] {
    let mut best = Duration::MAX;
    for _ in 0..3 {
      let started = Instant::now();
      let snapshot = writer
        .reconcile_snapshot(
          &ReconcileRequest {
            version: Version,
            source_id: source.clone(),
            window: Window {
              since: SINCE,
              until: UNTIL,
            },
            kind,
            limit: None,
          },
          NOW,
          &|| false,
        )
        .unwrap()
        .unwrap();
      best = best.min(started.elapsed());
      assert!(snapshot.items.is_empty());
      assert_eq!(snapshot.exclusions.len(), 900);
      let mut ids: Vec<_> = (100_000..100_900).map(id).collect();
      ids.sort_unstable();
      assert_eq!(
        snapshot
          .exclusions
          .iter()
          .map(|(id, _)| *id)
          .collect::<Vec<_>>(),
        ids,
        "the exclusions of the window, in ID order"
      );
    }
    eprintln!("window snapshot ({kind:?}) over {STORED} exclusions: {best:?}");
    assert!(best < BOUND, "a window snapshot took {best:?}");
  }
  writer.close().unwrap();
}
