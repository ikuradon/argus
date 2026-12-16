//! A deletion request is limited only by the absolute input limit, so one can name about
//! 18,000 targets and a batch of them far more. The writer commits such a batch in bounded parts,
//! with the positions in the last one, and every target is deleted. Each part sees what the parts
//! before it wrote, and a stop between two parts is repaired by receiving the batch again, which
//! nothing the finished parts wrote prevents.

use std::{
  fs,
  path::Path,
  time::{Duration, Instant},
};

use argus_index::{CommitPayload, Fields};
use argus_meta::MetaDb;
use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{
  COMMIT_ADDRESS_BYTES, COMMIT_DELETION_TARGETS, Changes, Options, Recovery, Startup, Writer,
};
use argus_proto::{
  Exclusion, ExclusionReason, Judged, ReconcileRequest, ReconcileSnapshot, Rejection, SkipReason,
  SourceAction, SourceControl, SourceId, SourcePosition, SourcedEvent, SpoolPosition, Verdict,
  Version, Via, Window,
};

const NOW: u64 = 1_700_000_000;
/// About what 1.3 MB holds.
const TARGETS: usize = 18_000;
/// Indexed notes each deletion request names among its targets.
const NOTES: usize = 100;

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn author() -> Pubkey {
  Pubkey::from_bytes([7; 32])
}

fn accepted(n: u64, kind: u16, tags: Vec<Vec<String>>, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: author(),
        created_at: if kind == 5 { NOW - 10 } else { NOW - 100 },
        kind,
        tags,
        content: Sensitive::new(String::new()),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: source.clone(),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn open(root: &Path, metrics: &Metrics) -> Box<Writer> {
  let Startup::Ready(writer) = Writer::open(
    Options {
      root: root.join("data"),
      backup: root.join("backup"),
      signal: root.join("generation.sock"),
      retention: Duration::from_secs(600),
    },
    Recovery::Normal,
    metrics,
  )
  .unwrap() else {
    panic!("the writer entered safe mode");
  };
  writer
}

/// Everything `source` holds of `kind` (every kind when `None`), with the exclusions.
fn held(writer: &Writer, source: &SourceId, kind: Option<u16>) -> ReconcileSnapshot {
  writer
    .reconcile_snapshot(
      &ReconcileRequest {
        version: Version,
        source_id: source.clone(),
        window: Window {
          since: 0,
          until: u64::MAX,
        },
        kind,
        limit: None,
      },
      NOW,
      &|| false,
    )
    .unwrap()
    .unwrap()
}

fn count(writer: &Writer, source: &SourceId, kind: u16) -> usize {
  held(writer, source, Some(kind)).items.len()
}

#[test]
fn large_deletion_requests_are_committed_in_bounded_parts() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);

  // Two of them fit one commit, so five take three.
  assert_eq!(COMMIT_DELETION_TARGETS / TARGETS, 2);
  let deletions = 5;
  let notes = deletions * NOTES;
  let mut events: Vec<_> = (0..notes)
    .map(|n| accepted(n as u64, 1, vec![], &source))
    .collect();
  let article = 9_000_000;
  events.push(accepted(
    article,
    30023,
    vec![vec!["d".into(), "post".into()]],
    &source,
  ));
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
  assert_eq!(count(&writer, &source, 1), notes);
  assert_eq!(count(&writer, &source, 30023), 1);

  let requests: Vec<_> = (0..deletions)
    .map(|d| {
      let mut tags: Vec<Vec<String>> = (d * NOTES..(d + 1) * NOTES)
        .map(|n| vec!["e".into(), id(n as u64).to_hex()])
        .collect();
      // The rest name events the store never saw.
      tags.extend(
        (NOTES..TARGETS - 1).map(|n| vec!["e".into(), id(((d + 1) * 100_000 + n) as u64).to_hex()]),
      );
      tags.push(vec![
        "a".into(),
        format!("30023:{}:post", author().to_hex()),
      ]);
      accepted(10_000_000 + d as u64, 5, tags, &source)
    })
    .collect();
  let position = SourcePosition {
    live: Some(NOW),
    spool: None,
  };
  let before = writer.payload().batch;
  let started = Instant::now();
  writer
    .commit(
      Changes {
        events: requests,
        positions: [(source.clone(), position)].into(),
        ..Changes::default()
      },
      NOW,
      &metrics,
    )
    .unwrap();
  eprintln!(
    "{deletions} deletion requests of {TARGETS} targets: {:?}",
    started.elapsed()
  );

  assert_eq!(
    writer.payload().batch - before,
    3,
    "two full parts and the rest"
  );
  assert_eq!(writer.payload().positions[&source], position);
  assert_eq!(count(&writer, &source, 1), 0);
  assert_eq!(count(&writer, &source, 30023), 0);
  assert_eq!(count(&writer, &source, 5), deletions);
  writer.close().unwrap();
}

#[test]
fn deletion_requests_with_long_addresses_are_committed_in_parts() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);
  // About 1 MB of address each, and one tag: far from the limit on targets.
  let identifier = |n: u64| format!("{n}{}", "x".repeat(1_000_000));
  let address = |n: u64| format!("30023:{}:{}", author().to_hex(), identifier(n));
  assert_eq!(COMMIT_ADDRESS_BYTES / address(0).len(), 8);
  let deletions: Vec<_> = (0..12)
    .map(|n| accepted(100 + n, 5, vec![vec!["a".into(), address(n)]], &source))
    .collect();
  let before = writer.payload().batch;
  writer.commit(events(deletions), NOW, &metrics).unwrap();
  assert_eq!(
    writer.payload().batch - before,
    2,
    "eight in the first part"
  );
  assert_eq!(count(&writer, &source, 5), 12);
  // The tombstones of both parts hold: neither article gets indexed.
  let article = |n: u64| {
    let tags = vec![vec!["d".into(), identifier(n)]];
    accepted(200 + n, 30023, tags, &source)
  };
  writer
    .commit(events(vec![article(0), article(11)]), NOW, &metrics)
    .unwrap();
  assert_eq!(count(&writer, &source, 30023), 0);
  writer.close().unwrap();
}

// The events of `batch`, by number.
const EARLY_NOTE: u64 = 1;
const EARLY_ARTICLE: u64 = 2;
const LATE_NOTE: u64 = 3;

/// One batch of three parts:
///
/// 1. a note, an article, and a deletion that names the late note;
/// 2. a deletion that names the early note, then the late note;
/// 3. a deletion that names the early article by its address.
///
/// Each deletion has tags enough to fill most of a commit, nearly all of them without a target.
fn batch(source: &SourceId) -> Changes {
  let deletion = |n: u64, target: Vec<String>| {
    let mut tags = vec![target];
    tags.resize(COMMIT_DELETION_TARGETS * 3 / 5, vec!["-".into()]);
    accepted(n, 5, tags, source)
  };
  let names = |n: u64| vec!["e".into(), id(n).to_hex()];
  let address = format!("30023:{}:post", author().to_hex());
  let spool = |file: &str| SpoolPosition {
    file: file.into(),
    offset: 10,
    complete: false,
  };
  Changes {
    events: vec![
      accepted(EARLY_NOTE, 1, vec![], source),
      accepted(
        EARLY_ARTICLE,
        30023,
        vec![vec!["d".into(), "post".into()]],
        source,
      ),
      deletion(11, names(LATE_NOTE)),
      deletion(12, names(EARLY_NOTE)),
      accepted(LATE_NOTE, 1, vec![], source),
      deletion(13, vec!["a".into(), address]),
    ],
    positions: [(
      source.clone(),
      SourcePosition {
        live: Some(NOW),
        spool: None,
      },
    )]
    .into(),
    spool: Some((Sensitive::new("backfill".into()), spool("a.jsonl"))),
    staged: [(Sensitive::new("staged".into()), spool("b.jsonl"))].into(),
    history: [(source.clone(), NOW - 1_000)].into(),
  }
}

/// What the store holds after `batch`, however it got there.
#[derive(Eq, PartialEq)]
struct Outcome {
  items: Vec<(u64, EventId)>,
  exclusions: Vec<(EventId, Exclusion)>,
  positions: Vec<(SourceId, SourcePosition)>,
  spool: Vec<(SourceId, SpoolPosition)>,
  history: Option<u64>,
}

fn outcome(writer: &Writer, source: &SourceId) -> Outcome {
  let snapshot = held(writer, source, None);
  let payload = writer.payload();
  Outcome {
    items: snapshot.items,
    exclusions: snapshot.exclusions,
    positions: payload.positions.clone().into_iter().collect(),
    spool: payload.spool.clone().into_iter().collect(),
    history: writer.history_cursor(source).unwrap(),
  }
}

fn published(root: &Path, generation: u64) -> CommitPayload {
  let path = root.join("data/snapshots").join(generation.to_string());
  CommitPayload::read(&Fields::default().open_snapshot(path).unwrap()).unwrap()
}

fn assert_complete(writer: &Writer, source: &SourceId) {
  let reached = outcome(writer, source);
  // The three deletion requests are all that is left to list.
  let mut items: Vec<_> = [11, 12, 13].map(|n| (NOW - 10, id(n))).into();
  items.sort_unstable();
  assert!(reached.items == items, "a deleted post is still held");
  for (what, n) in [
    // Named by a part before its own: it never gets indexed.
    ("the late note", LATE_NOTE),
    // Indexed by a part before the deletion's: removed.
    ("the early note", EARLY_NOTE),
    ("the early article", EARLY_ARTICLE),
  ] {
    assert!(
      reached
        .exclusions
        .iter()
        .any(|(event, e)| *event == id(n) && e.reason == ExclusionReason::Tombstoned),
      "{what} is not tombstoned"
    );
  }
  assert_eq!(reached.positions.len(), 1);
  assert_eq!(reached.spool.len(), 2, "the spool and the staged position");
  assert_eq!(reached.history, Some(NOW - 1_000));
}

#[test]
fn parts_see_earlier_parts_and_only_the_last_one_moves_the_cursors() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);
  let before = writer.payload().batch;
  writer.commit(batch(&source), NOW, &metrics).unwrap();
  assert_eq!(writer.payload().batch - before, 3);
  for part in [1, 2] {
    let payload = published(root.path(), before + part);
    assert!(
      payload.positions.is_empty() && payload.spool.is_empty(),
      "part {part} moved a position"
    );
  }
  assert_complete(&writer, &source);
  writer.close().unwrap();
}

#[test]
fn a_stop_between_parts_converges_when_the_batch_is_received_again() {
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let reference = {
    let root = tempfile::tempdir().unwrap();
    let mut writer = open(root.path(), &metrics);
    writer.commit(batch(&source), NOW, &metrics).unwrap();
    outcome(&writer, &source)
  };
  for parts in [1, 2] {
    let root = tempfile::tempdir().unwrap();
    let mut writer = open(root.path(), &metrics);
    let before = writer.payload().batch;
    // A file where the snapshot of that part goes: the commit stops there, with the part durable
    // and nothing after it.
    let blocker = root
      .path()
      .join("data/snapshots")
      .join((before + parts).to_string());
    fs::write(&blocker, []).unwrap();
    assert!(writer.commit(batch(&source), NOW, &metrics).is_err());
    drop(writer);
    fs::remove_file(blocker).unwrap();

    let mut writer = open(root.path(), &metrics);
    assert_eq!(writer.payload().batch - before, parts);
    let stopped = outcome(&writer, &source);
    assert!(
      stopped.positions.is_empty() && stopped.spool.is_empty() && stopped.history.is_none(),
      "a cursor moved before the last part"
    );
    writer.commit(batch(&source), NOW, &metrics).unwrap();
    assert_complete(&writer, &source);
    assert!(
      outcome(&writer, &source) == reference,
      "not the store of an uninterrupted commit, after {parts} parts"
    );
    writer.close().unwrap();
  }
}

/// Commit `changes` and stop after `parts` of them: a file where the snapshot of that part goes
/// makes the commit fail there, with the part durable and nothing after it. Returns the writer
/// opened again.
fn stop_after(
  root: &Path,
  mut writer: Box<Writer>,
  changes: Changes,
  parts: u64,
  metrics: &Metrics,
) -> Box<Writer> {
  let before = writer.payload().batch;
  let blocker = root
    .join("data/snapshots")
    .join((before + parts).to_string());
  fs::write(&blocker, []).unwrap();
  assert!(writer.commit(changes, NOW, metrics).is_err());
  drop(writer);
  fs::remove_file(blocker).unwrap();
  let writer = open(root, metrics);
  assert_eq!(writer.payload().batch - before, parts);
  writer
}

fn events(events: Vec<Judged>) -> Changes {
  Changes {
    events,
    ..Changes::default()
  }
}

/// A deletion request with `targets` and tags enough to fill most of a commit.
fn most_of_a_commit(n: u64, targets: &[u64], source: &SourceId) -> Judged {
  let mut tags: Vec<_> = targets
    .iter()
    .map(|&n| vec!["e".into(), id(n).to_hex()])
    .collect();
  tags.resize(COMMIT_DELETION_TARGETS * 3 / 5, vec!["-".into()]);
  accepted(n, 5, tags, source)
}

/// The copy of event `n` that an exact-ID reply carried with a signature that does not verify.
fn bad_signature(n: u64, source: &SourceId) -> Judged {
  let mut judged = accepted(n, 5, vec![], source);
  judged.sourced.via = Via::Reconcile;
  judged.sourced.exact_id = true;
  judged.verdict = Verdict::Reject {
    reason: Rejection::Signature,
    judge: Sensitive::new("authenticity".into()),
    version: 1,
  };
  judged
}

/// Whether a reconciliation would leave out each of `ids` when it asks the source for what is
/// missing. The only reason here is a recorded bad signature.
fn skipped(writer: &Writer, source: &SourceId, ids: &[u64]) -> Vec<bool> {
  let wanted: Vec<_> = ids.iter().map(|&n| id(n)).collect();
  let resolution = writer
    .resolve(source, &wanted, false, NOW, 1, &|| false)
    .unwrap()
    .unwrap();
  assert!(resolution.known.is_empty());
  assert!(
    resolution
      .excluded
      .iter()
      .all(|(_, reason)| matches!(reason, SkipReason::Invalid(Rejection::Signature)))
  );
  wanted
    .iter()
    .map(|wanted| resolution.excluded.iter().any(|(id, _)| id == wanted))
    .collect()
}

#[test]
fn a_stop_between_parts_does_not_hide_a_deletion_from_recovery() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);
  writer
    .commit(
      events(vec![accepted(EARLY_NOTE, 1, vec![], &source)]),
      NOW,
      &metrics,
    )
    .unwrap();
  // The bad copy in the first part, the valid one in the second.
  let deletion = most_of_a_commit(20, &[EARLY_NOTE], &source);
  let batch = events(vec![
    bad_signature(20, &source),
    most_of_a_commit(21, &[], &source),
    deletion.clone(),
  ]);
  let mut writer = stop_after(root.path(), writer, batch, 1, &metrics);
  assert_eq!(count(&writer, &source, 1), 1, "the second part was lost");

  // The reconciliation after the restart finds the request missing and has to fetch it.
  assert!(
    skipped(&writer, &source, &[20]) == [false],
    "the lost deletion request is not fetched again"
  );
  writer
    .commit(events(vec![deletion]), NOW, &metrics)
    .unwrap();
  assert_eq!(count(&writer, &source, 1), 0);
  writer.close().unwrap();
}

#[test]
fn a_split_batch_leaves_the_invalid_rows_one_commit_would_leave() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);
  // Four parts: [30 bad, 31 bad, 32], [31, 33 bad], [34], [35, 32 bad].
  let batch = || {
    events(vec![
      bad_signature(30, &source),
      bad_signature(31, &source),
      most_of_a_commit(32, &[], &source),
      most_of_a_commit(31, &[], &source),
      bad_signature(33, &source),
      most_of_a_commit(34, &[], &source),
      most_of_a_commit(35, &[], &source),
      bad_signature(32, &source),
    ])
  };
  for parts in [1, 2, 3] {
    let root = tempfile::tempdir().unwrap();
    let writer = open(root.path(), &metrics);
    let writer = stop_after(root.path(), writer, batch(), parts, &metrics);
    assert!(
      skipped(&writer, &source, &[30, 31, 33]) == [false; 3],
      "a part before the last one recorded an invalid copy, after {parts} parts"
    );
    writer.close().unwrap();
  }
  let before = writer.payload().batch;
  writer.commit(batch(), NOW, &metrics).unwrap();
  assert_eq!(writer.payload().batch - before, 4);
  // A valid copy after the bad one clears it; a bad copy after the valid one stays.
  assert_eq!(
    skipped(&writer, &source, &[30, 31, 32, 33]),
    [true, false, true, true]
  );
  writer.close().unwrap();
}

#[test]
fn a_split_batch_records_its_receipts_as_one_commit_would() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), &metrics);
  let deletion = |acquired: u64| {
    let mut judged = accepted(40, 5, vec![], &source);
    judged.sourced.acquisition_started_at = Some(acquired);
    judged
  };
  writer
    .commit(events(vec![deletion(NOW - 5)]), NOW, &metrics)
    .unwrap();
  // The source is found not to hold it any more.
  let snapshot = held(&writer, &source, Some(5));
  let removed = writer
    .reconcile_removal(
      SourceControl {
        version: Version,
        source_id: source.clone(),
        action: SourceAction::Reconcile {
          window: Window {
            since: 0,
            until: u64::MAX,
          },
          kind: Some(5),
          basis: snapshot.basis,
          max_seq: snapshot.max_seq,
          basis_at: NOW,
          absent: vec![id(40)],
          checked_at: NOW,
        },
      },
      &|| false,
      &metrics,
    )
    .unwrap();
  assert!(removed);
  assert_eq!(count(&writer, &source, 5), 0);

  // A copy requested before that check is refused and one requested after it is recorded, in
  // different parts. Both receipts belong to the record.
  writer
    .commit(
      events(vec![
        deletion(NOW - 1),
        most_of_a_commit(41, &[], &source),
        most_of_a_commit(42, &[], &source),
        deletion(NOW + 1),
      ]),
      NOW,
      &metrics,
    )
    .unwrap();
  assert_eq!(count(&writer, &source, 5), 3);
  writer.close().unwrap();
  let db = MetaDb::open(root.path().join("data/meta.redb")).unwrap();
  assert!(
    db.read()
      .unwrap()
      .receipt(id(40), &source)
      .unwrap()
      .is_none(),
    "a receipt row was left beside the record of the deletion request"
  );
}
