//! A reconcile snapshot with a local row limit stops as soon as the window holds more
//! rows than that, and asks for a split, instead of materializing the whole local slice first.
//! The rows read are counted through the `stop` callback, which both the index search and the
//! `k5_seen` range poll every 256 rows.

use std::{cell::Cell, path::Path, time::Duration};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{
  Judged, ReconcileRequest, ReconcileSnapshot, SourceId, SourcedEvent, Verdict, Version, Via,
  Window,
};

const NOW: u64 = 1_700_000_000;
/// Rows of each kind in the window: many polls' worth.
const ROWS: u64 = 2_000;

fn id(n: u64, salt: u8) -> EventId {
  let mut bytes = [salt; 32];
  bytes[..8].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn event(kind: u16, created_at: u64, id: EventId, tags: Vec<Vec<String>>) -> Event {
  Event {
    id,
    pubkey: Pubkey::from_bytes([7; 32]),
    created_at,
    kind,
    tags,
    content: Sensitive::new(String::new()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn accepted(event: Event, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event,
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

fn open(root: &Path, metrics: &Metrics) -> Box<Writer> {
  let options = Options {
    root: root.join("data"),
    backup: root.join("backup"),
    signal: root.join("generation.sock"),
    retention: Duration::from_secs(600),
  };
  let Startup::Ready(writer) = Writer::open(options, Recovery::Normal, metrics).unwrap() else {
    panic!("the writer entered safe mode");
  };
  writer
}

/// A store holding `ROWS` notes and `ROWS` kind 5 events (each deleting a target it does not hold)
/// of one source, all in `[1_000, 1_000 + ROWS)`.
fn store(root: &Path, source: &SourceId, metrics: &Metrics) -> Box<Writer> {
  let mut writer = open(root, metrics);
  let mut events = Vec::new();
  for n in 0..ROWS {
    events.push(accepted(event(1, 1_000 + n, id(n, 1), vec![]), source));
    let target = id(n, 9).to_hex();
    events.push(accepted(
      event(5, 1_000 + n, id(n, 5), vec![vec!["e".into(), target]]),
      source,
    ));
  }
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
  writer
}

/// The snapshot of the whole window for `kind` with `limit`, and how often `stop` was polled.
fn snapshot(
  writer: &Writer,
  source: &SourceId,
  kind: Option<u16>,
  limit: Option<usize>,
) -> (ReconcileSnapshot, usize) {
  let polls = Cell::new(0);
  let snapshot = writer
    .reconcile_snapshot(
      &ReconcileRequest {
        version: Version,
        source_id: source.clone(),
        window: Window {
          since: 1_000,
          until: 1_000 + ROWS - 1,
        },
        kind,
        limit,
      },
      NOW,
      &|| {
        polls.set(polls.get() + 1);
        false
      },
    )
    .unwrap()
    .unwrap();
  (snapshot, polls.get())
}

#[test]
fn a_snapshot_over_its_local_limit_stops_early_and_asks_for_a_split() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let writer = store(root.path(), &source, &metrics);
  for kind in [Some(1), Some(5), None] {
    let rows = if kind.is_none() { 2 * ROWS } else { ROWS } as usize;
    // Within the limit: every row, as before.
    let (full, full_polls) = snapshot(&writer, &source, kind, Some(rows));
    assert!(!full.over_limit, "{kind:?}");
    assert_eq!(full.items.len(), rows, "{kind:?}");
    assert!(full_polls >= rows / 256, "{kind:?}: {full_polls} polls");
    let (unlimited, _) = snapshot(&writer, &source, kind, None);
    assert_eq!(unlimited, full, "{kind:?}: no limit is no limit");
    // One row over: a split, with no rows, and the slice is not read to its end.
    let (over, polls) = snapshot(&writer, &source, kind, Some(rows - 1));
    assert!(over.over_limit, "{kind:?}");
    assert!(
      over.items.is_empty() && over.exclusions.is_empty(),
      "{kind:?}"
    );
    assert_eq!(over.basis, full.basis);
    // Far over: it stops long before the end.
    let (far, polls_far) = snapshot(&writer, &source, kind, Some(10));
    assert!(far.over_limit, "{kind:?}");
    assert!(far.items.is_empty(), "{kind:?}");
    assert!(
      polls_far <= 2,
      "{kind:?}: {polls_far} polls for 10 rows (whole slice: {full_polls}, one over: {polls})"
    );
  }
}
