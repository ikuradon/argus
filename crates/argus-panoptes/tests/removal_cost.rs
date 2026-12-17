//! P12 for source removal and kind 5 snapshots (docs/history/schema2.md): next to 250,000 kind 5 events
//! the source holds, the removal of a replaced post must not read the source's kind 5 rows, and a
//! kind 5 snapshot of one window reads only that window. Before the fix a removal whose ID was no
//! longer a document read every kind 5 row of the window into memory, whatever the kind of the
//! window (3.26 s at 1,000,000 rows in a debug build). The bounds are generous (a
//! debug build on a loaded machine) and still well below a read of the kind 5 rows.

use std::time::{Duration, Instant};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{
  Judged, ReconcileRequest, SourceControl, SourceId, SourcedEvent, Verdict, Version, Via, Window,
};

const STORED: u64 = 250_000;
const BASE: u64 = 1_700_000_000;
const NOW: u64 = BASE + 10_000_000;
const SINCE: u64 = BASE + 100_000;
const UNTIL: u64 = SINCE + 899;
const REMOVAL_BOUND: Duration = Duration::from_millis(200);
const SNAPSHOT_BOUND: Duration = Duration::from_secs(1);

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn accepted(id: EventId, kind: u16, created_at: u64, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id,
        pubkey: Pubkey::from_bytes([7; 32]),
        created_at,
        kind,
        tags: vec![],
        content: Sensitive::new(String::new()),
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

fn commit(writer: &mut Writer, events: Vec<Judged>, metrics: &Metrics) {
  writer
    .commit(
      Changes {
        events,
        ..Changes::default()
      },
      NOW,
      metrics,
    )
    .unwrap();
}

/// A removal of `absent` from `source`, as the relay worker sends it, with the kind of the window
/// (a field older senders leave out).
fn removal(writer: &Writer, source: &SourceId, kind: u16, absent: &[EventId]) -> SourceControl {
  let payload = writer.payload();
  serde_json::from_value(serde_json::json!({
    "version": 1,
    "source_id": source.expose(),
    "action": "reconcile",
    "window": {"since": 0, "until": u64::MAX},
    "kind": kind,
    "basis": {"generation": payload.batch, "position": {"live": null, "spool": null}},
    "max_seq": payload.max_seq,
    "basis_at": NOW,
    "absent": absent,
    "checked_at": NOW + 1,
  }))
  .unwrap()
}

#[test]
fn a_post_removal_and_a_kind5_snapshot_cost_the_window_not_the_kind5_rows() {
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
      .map(|n| accepted(id(n), 5, BASE + n, &source))
      .collect();
    commit(&mut writer, events, &metrics);
  }
  // A profile the source later replaced: the old version is no longer a document when the daily
  // pass confirms it absent and sends its removal.
  let old = id(STORED + 1);
  let new = id(STORED + 2);
  commit(
    &mut writer,
    vec![accepted(old, 0, BASE + 10, &source)],
    &metrics,
  );
  commit(
    &mut writer,
    vec![accepted(new, 0, BASE + 20, &source)],
    &metrics,
  );

  let mut best = Duration::MAX;
  for _ in 0..3 {
    let control = removal(&writer, &source, 0, &[old]);
    let started = Instant::now();
    assert!(
      writer
        .reconcile_removal(control, &|| false, &metrics)
        .unwrap()
    );
    best = best.min(started.elapsed());
  }
  eprintln!("removal of a replaced post next to {STORED} kind 5 rows: {best:?}");
  assert!(best < REMOVAL_BOUND, "the removal took {best:?}");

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
          kind: Some(5),
          limit: None,
        },
        NOW,
        &|| false,
      )
      .unwrap()
      .unwrap();
    best = best.min(started.elapsed());
    let expected: Vec<_> = (100_000..100_900).map(|n| (BASE + n, id(n))).collect();
    assert_eq!(snapshot.items, expected, "the kind 5 rows of the window");
    assert!(snapshot.exclusions.is_empty());
  }
  eprintln!("kind 5 window snapshot over {STORED} kind 5 rows: {best:?}");
  assert!(best < SNAPSHOT_BOUND, "the kind 5 snapshot took {best:?}");
  writer.close().unwrap();
}

fn kind5_items(writer: &Writer, source: &SourceId) -> Vec<(u64, EventId)> {
  writer
    .reconcile_snapshot(
      &ReconcileRequest {
        version: Version,
        source_id: source.clone(),
        window: Window {
          since: 0,
          until: u64::MAX,
        },
        kind: Some(5),
        limit: None,
      },
      NOW,
      &|| false,
    )
    .unwrap()
    .unwrap()
    .items
}

#[test]
fn a_removal_reads_kind5_rows_only_for_a_kind5_window_and_can_stop() {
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
  // More rows than one poll of the stop condition covers.
  let events = (0..1_000)
    .map(|n| accepted(id(n), 5, BASE + n, &source))
    .collect();
  commit(&mut writer, events, &metrics);
  let all: Vec<_> = (0..1_000).map(|n| (BASE + n, id(n))).collect();
  assert_eq!(kind5_items(&writer, &source), all);

  // A post window lists posts only: a kind 5 ID in it is not removed.
  let control = removal(&writer, &source, 1, &[id(999)]);
  assert!(
    writer
      .reconcile_removal(control, &|| false, &metrics)
      .unwrap()
  );
  assert_eq!(kind5_items(&writer, &source), all);

  // A stop requested while the rows are read: nothing is applied.
  let control = removal(&writer, &source, 5, &[id(999)]);
  assert!(
    !writer
      .reconcile_removal(control, &|| true, &metrics)
      .unwrap()
  );
  assert_eq!(kind5_items(&writer, &source), all);

  // A kind 5 window, and a removal from a sender that leaves the kind out.
  let control = removal(&writer, &source, 5, &[id(999), id(3)]);
  assert!(
    writer
      .reconcile_removal(control, &|| false, &metrics)
      .unwrap()
  );
  let mut older = removal(&writer, &source, 5, &[id(500)]);
  let argus_proto::SourceAction::Reconcile { kind, .. } = &mut older.action else {
    unreachable!();
  };
  *kind = None;
  assert!(
    writer
      .reconcile_removal(older, &|| false, &metrics)
      .unwrap()
  );
  let left: Vec<_> = all
    .iter()
    .copied()
    .filter(|(_, event)| ![id(999), id(3), id(500)].contains(event))
    .collect();
  assert_eq!(kind5_items(&writer, &source), left);
  writer.close().unwrap();
}
