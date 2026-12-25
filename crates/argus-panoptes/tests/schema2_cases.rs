//! Schema 2 cases that no other test reached: each of these kills one mutation
//! that survived the earlier suites.
//!
//! * An address tombstone committed in one batch blocks an older version of the post delivered
//!   in a later batch (late arrival, P1/P5): the writer must load the tombstone of a post.
//! * The race check of a source removal reads the receipt of a kind 5 event from its `k5_seen`
//!   row: a kind 5 received again after the snapshot is not removed.
//! * A restore of a version 1 export turns each `Deletion` row into the kind 5 IDs its sources
//!   hold.

use std::{fs, path::Path};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{
  Judged, ReconcileRequest, SourceControl, SourceId, SourcedEvent, Verdict, Version, Via, Window,
};

const NOW: u64 = 1_700_000_000;

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn author() -> Pubkey {
  Pubkey::from_bytes([7; 32])
}

fn event(n: u64, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
  Event {
    id: id(n),
    pubkey: author(),
    created_at,
    kind,
    tags,
    content: Sensitive::new(String::new()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn accepted(event: Event, source: &SourceId, via: Via) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event,
      source_id: source.clone(),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn options(root: &Path) -> Options {
  Options {
    root: root.join("data"),
    backup: root.join("backup"),
  }
}

fn open(root: &Path, recovery: Recovery, metrics: &Metrics) -> Box<Writer> {
  let Startup::Ready(writer) = Writer::open(options(root), recovery, metrics).unwrap() else {
    panic!("the writer entered safe mode");
  };
  writer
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

/// What `source` holds of `kind`, as a whole-history snapshot lists it.
fn held(writer: &Writer, source: &SourceId, kind: u16) -> Vec<(u64, EventId)> {
  writer
    .reconcile_snapshot(
      &ReconcileRequest {
        version: Version,
        source_id: source.clone(),
        window: Window {
          since: 0,
          until: u64::MAX,
        },
        kind: Some(kind),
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
fn an_address_tombstone_blocks_an_older_version_delivered_in_a_later_batch() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  let address = format!("30023:{}:post", author().to_hex());
  let deletion = event(1, 5, NOW - 100, vec![vec!["a".into(), address]]);
  commit(
    &mut writer,
    vec![accepted(deletion, &source, Via::Live)],
    &metrics,
  );
  // Later batches: a version older than the deletion, then one newer than it.
  let older = event(2, 30023, NOW - 200, vec![vec!["d".into(), "post".into()]]);
  commit(
    &mut writer,
    vec![accepted(older, &source, Via::Live)],
    &metrics,
  );
  assert_eq!(
    held(&writer, &source, 30023),
    vec![],
    "the deleted version arrived late"
  );
  let newer = event(3, 30023, NOW - 50, vec![vec!["d".into(), "post".into()]]);
  commit(
    &mut writer,
    vec![accepted(newer, &source, Via::Live)],
    &metrics,
  );
  assert_eq!(held(&writer, &source, 30023), vec![(NOW - 50, id(3))]);
  writer.close().unwrap();
}

#[test]
fn feeds_and_lists_are_replaced_and_deleted_by_their_address() {
  for kind in [31890, 30000, 39089] {
    replaced_and_deleted(kind);
  }
}

fn replaced_and_deleted(kind: u16) {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  let feed = |n, d: &str, at| event(n, kind, at, vec![vec!["d".into(), d.into()]]);
  for (event, left) in [
    (feed(1, "a", NOW - 90), vec![(NOW - 90, id(1))]),
    (
      feed(2, "b", NOW - 80),
      vec![(NOW - 90, id(1)), (NOW - 80, id(2))],
    ),
    (
      feed(3, "a", NOW - 70),
      vec![(NOW - 80, id(2)), (NOW - 70, id(3))],
    ),
    (
      event(
        4,
        5,
        NOW - 60,
        vec![vec!["a".into(), format!("{kind}:{}:a", author().to_hex())]],
      ),
      vec![(NOW - 80, id(2))],
    ),
  ] {
    commit(
      &mut writer,
      vec![accepted(event, &source, Via::Live)],
      &metrics,
    );
    let mut held = held(&writer, &source, kind);
    held.sort_unstable();
    assert_eq!(held, left);
  }
  writer.close().unwrap();
}

/// A removal of `absent` against a snapshot taken at `basis` (batch, max_seq).
fn removal(source: &SourceId, basis: (u64, u64), absent: &[EventId]) -> SourceControl {
  serde_json::from_value(serde_json::json!({
    "version": 1,
    "source_id": source.expose(),
    "action": "reconcile",
    "window": {"since": 0, "until": u64::MAX},
    "kind": 5,
    "basis": {"generation": basis.0, "position": {"live": null, "spool": null}},
    "max_seq": basis.1,
    "basis_at": NOW,
    "absent": absent,
    "checked_at": NOW + 1,
  }))
  .unwrap()
}

#[test]
fn a_kind5_received_again_after_the_snapshot_is_not_removed() {
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![accepted(event(9, 1, NOW - 500, vec![]), &source, Via::Live)],
    &metrics,
  );
  // The snapshot is taken here; the kind 5 arrives from the source after it.
  let basis = (writer.payload().batch, writer.payload().max_seq);
  let deletion = event(1, 5, NOW - 100, vec![]);
  commit(
    &mut writer,
    vec![accepted(deletion, &source, Via::Live)],
    &metrics,
  );
  assert_eq!(held(&writer, &source, 5), vec![(NOW - 100, id(1))]);

  let control = removal(&source, basis, &[id(1)]);
  assert!(
    writer
      .reconcile_removal(control, &|| false, &metrics)
      .unwrap()
  );
  assert_eq!(
    held(&writer, &source, 5),
    vec![(NOW - 100, id(1))],
    "received after the basis: the source still has it"
  );

  // Confirmed absent against a later snapshot, it is removed.
  let basis = (writer.payload().batch, writer.payload().max_seq);
  let control = removal(&source, basis, &[id(1)]);
  assert!(
    writer
      .reconcile_removal(control, &|| false, &metrics)
      .unwrap()
  );
  assert_eq!(held(&writer, &source, 5), vec![]);
  writer.close().unwrap();
}

#[test]
fn a_version_1_deletion_row_restores_the_kind5_ids_of_its_sources() {
  let root = tempfile::tempdir().unwrap();
  let a: SourceId = Sensitive::new("relay-a".into());
  let b: SourceId = Sensitive::new("relay-b".into());
  let metrics = Metrics::new([a.expose().clone(), b.expose().clone()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![accepted(event(9, 1, NOW - 500, vec![]), &a, Via::Live)],
    &metrics,
  );
  let store_id = writer.payload().store_id.clone().unwrap();
  let batch = writer.payload().batch;
  writer.close().unwrap();

  // A version 1 export, as the schema 1 release wrote it: the whole kind 5 event and who holds it.
  let deletion = event(1, 5, NOW - 100, vec![vec!["e".into(), id(42).to_hex()]]);
  let rows = [serde_json::json!({
    "Deletion": {
      "id": deletion.id,
      "deletion": {"event": deletion, "sources": [a.expose(), b.expose()]},
    }
  })];
  let mut export =
    serde_json::json!({"version": 1, "store_id": store_id, "batch": batch}).to_string() + "\n";
  for row in &rows {
    export += &format!("{row}\n");
  }
  export += &format!("{{\"rows\":{}}}\n", rows.len());
  let path = root.path().join("meta-v1.jsonl");
  fs::write(&path, export).unwrap();

  fs::remove_file(root.path().join("data/meta.redb")).unwrap();
  let writer = open(root.path(), Recovery::Restore(&path), &metrics);
  for source in [&a, &b] {
    assert_eq!(
      held(&writer, source, 5),
      vec![(NOW - 100, id(1))],
      "{}",
      source.expose()
    );
  }
  writer.close().unwrap();
}
