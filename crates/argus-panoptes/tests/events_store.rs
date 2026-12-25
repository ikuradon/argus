//! events.redb end to end: its copies, and a copy with the journal archive after it gives the store
//! back.

use std::{
  collections::{BTreeMap, BTreeSet},
  fs,
  path::Path,
  time::Duration,
};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Store, Writer, events_copy};
use argus_proto::{Judged, SourceId, SourcePosition, SourcedEvent, Verdict, Version, Via};
use argus_rules::IndexedEvent;

const NOW: u64 = 1_700_000_000;

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn author(n: u64) -> Pubkey {
  Pubkey::from_bytes([1 + (n % 3) as u8; 32])
}

fn source(name: &str) -> SourceId {
  Sensitive::new(name.into())
}

fn judged(n: u64, kind: u16, tags: Vec<Vec<String>>, from: &str) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: author(n),
        created_at: if kind == 5 { NOW - 1 } else { NOW - 1000 + n },
        kind,
        tags,
        // Some long enough to be compressed.
        content: Sensitive::new(format!("note {n} ").repeat(1 + (n as usize % 4) * 40)),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: source(from),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1 + n % 2,
  }
}

fn open(root: &Path, recovery: Recovery<'_>, metrics: &Metrics) -> Box<Writer> {
  let Startup::Ready(writer) = Writer::open(
    Options {
      root: root.join("data"),
      backup: root.join("backup"),
    },
    recovery,
    metrics,
  )
  .unwrap() else {
    panic!("the writer entered safe mode");
  };
  writer
}

fn commit(writer: &mut Writer, events: Vec<Judged>, metrics: &Metrics) {
  let changes = Changes {
    events,
    positions: [(
      source("relay-a"),
      SourcePosition {
        live: Some(writer.payload().batch + 1),
        spool: None,
      },
    )]
    .into(),
    ..Changes::default()
  };
  writer.commit(changes, NOW, metrics).unwrap();
}

/// A mixed stream: notes of three authors from two sources, a rewrite, deletions, a profile
/// replaced, an article, and an expiring note.
fn stream(writer: &mut Writer, metrics: &Metrics) {
  commit(
    writer,
    (0..60)
      .map(|n| judged(n, 1, vec![], if n % 2 == 0 { "relay-a" } else { "relay-b" }))
      .collect(),
    metrics,
  );
  commit(
    writer,
    vec![
      judged(4, 1, vec![], "relay-b"),
      judged(100, 0, vec![], "relay-a"),
      judged(101, 30023, vec![vec!["d".into(), "post".into()]], "relay-a"),
      judged(
        102,
        1,
        vec![vec!["expiration".into(), (NOW + 10_000).to_string()]],
        "relay-b",
      ),
      // Stored as no expiration.
      judged(
        104,
        1,
        vec![vec!["expiration".into(), u64::MAX.to_string()]],
        "relay-a",
      ),
    ],
    metrics,
  );
  // Authors of 6 and 9 are author(0): the deletion of that author removes both.
  let mut deletion = judged(200, 5, vec![], "relay-a");
  deletion.sourced.event.pubkey = author(0);
  deletion.sourced.event.tags = [6, 9].map(|n| vec!["e".into(), id(n).to_hex()]).into();
  commit(writer, vec![deletion], metrics);
  let mut newer = judged(103, 0, vec![], "relay-b");
  newer.sourced.event.pubkey = author(100);
  newer.sourced.event.created_at = NOW;
  commit(writer, vec![newer], metrics);
}

/// Everything a reader of events.redb can tell about the store.
#[derive(PartialEq)]
struct Contents {
  payload: (u64, u64, Option<String>, String),
  docs: BTreeMap<EventId, (IndexedEvent, u64, u64)>,
  kinds: BTreeMap<u16, u64>,
  authors: BTreeMap<Pubkey, BTreeSet<EventId>>,
  windows: BTreeMap<String, Vec<(u64, EventId)>>,
}

fn contents(path: &Path) -> Contents {
  let store = Store::open(path, |_| true).unwrap();
  let payload = store.payload().unwrap();
  let reader = store.read().unwrap();
  let mut docs = BTreeMap::new();
  for id in reader.sorted_ids().unwrap() {
    let id = EventId::from_bytes(id);
    let stored = reader.stored(id).unwrap().unwrap();
    docs.insert(id, (stored.indexed, stored.seq, stored.origin_seq));
  }
  let mut authors = BTreeMap::new();
  for n in 0..3 {
    let mut ids = BTreeSet::new();
    reader
      .by_author(&author(n), |id| {
        ids.insert(id);
        Ok(true)
      })
      .unwrap();
    authors.insert(author(n), ids);
  }
  let mut windows = BTreeMap::new();
  for name in ["relay-a", "relay-b"] {
    let mut held = Vec::new();
    reader
      .source_window(&source(name), 0, u64::MAX, None, |created_at, id| {
        held.push((created_at, id));
        Ok(true)
      })
      .unwrap();
    windows.insert(name.to_owned(), held);
  }
  let kinds = reader.kind_counts().unwrap();
  drop(reader);
  store.close().unwrap();
  Contents {
    payload: (
      payload.batch,
      payload.max_seq,
      payload.store_id.clone(),
      serde_json::to_string(&(&payload.positions, &payload.spool)).unwrap(),
    ),
    docs,
    kinds,
    authors,
    windows,
  }
}

/// Take a copy of the running store, as ingest does once a day.
fn copy(writer: &mut Writer, metrics: &Metrics) {
  let copy = writer.start_events_copy(|| false).unwrap();
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  assert_eq!(copy.finish(metrics), Some(Some(writer.payload().batch)));
}

#[test]
fn a_copy_removes_what_a_failed_one_left() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  // A copy that failed (a full volume) or was killed leaves its temporary file.
  let copies = root.path().join("backup/events");
  fs::create_dir_all(&copies).unwrap();
  let stale = copies.join(".events-00000001-00000000000000000001.redb.tmp");
  fs::write(&stale, vec![0u8; 4096]).unwrap();
  copy(&mut writer, &metrics);
  let payload = writer.payload().clone();
  writer.close().unwrap();
  assert!(!stale.exists());
  let held = events_copy::copies(&copies).unwrap();
  assert_eq!(held.len(), 1);
  assert_eq!(held[0].manifest.batch, payload.batch);
  assert_eq!(held[0].manifest.store_id, payload.store_id.unwrap());
  assert!(
    contents(&held[0].path) == contents(&root.path().join("data/events.redb")),
    "the copy differs"
  );
}

#[test]
fn a_copy_that_cannot_be_written_is_a_failure() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  fs::create_dir_all(root.path().join("backup")).unwrap();
  fs::write(root.path().join("backup/events"), "not a directory").unwrap();
  let copy = writer.start_events_copy(|| false).unwrap();
  assert_eq!(copy.finish(&metrics), None);
  assert_eq!(metrics.events_copy_failures_total.get(), 1);
  writer.close().unwrap();
}

#[test]
fn a_store_without_its_events_redb_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  writer.close().unwrap();
  let data = root.path().join("data");
  fs::remove_file(data.join("events.redb")).unwrap();
  let Err(error) = Writer::open(
    Options {
      root: data.clone(),
      backup: root.path().join("backup"),
    },
    Recovery::Normal,
    &metrics,
  ) else {
    panic!("opened without events.redb");
  };
  assert!(format!("{error:#}").contains("--restore-events"));
  assert!(!data.join("SAFE_MODE").exists());
  assert!(!data.join("events.redb").exists());
}

#[test]
fn a_copy_and_the_journal_archive_after_it_give_the_store_back() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    (0..20).map(|n| judged(n, 1, vec![], "relay-a")).collect(),
    &metrics,
  );
  // The daily copy, on its thread, while the writer goes on.
  let copy = writer.start_events_copy(|| false).unwrap();
  commit(
    &mut writer,
    vec![judged(20, 1, vec![], "relay-b")],
    &metrics,
  );
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  // The only copy is the oldest kept: the archive below it can go.
  assert_eq!(copy.finish(&metrics), Some(Some(1)));
  let copied = writer.newest_events_copy().unwrap().0;
  // What comes after the copy is in the journal archive only.
  stream(&mut writer, &metrics);
  writer.close().unwrap();
  let data = root.path().join("data");
  let events = data.join("events.redb");
  let expected = contents(&events);
  assert!(expected.payload.0 > copied);
  fs::remove_file(&events).unwrap();

  let copies = events_copy::copies(&root.path().join("backup/events")).unwrap();
  let writer = open(
    root.path(),
    Recovery::RestoreEvents(&copies[0].path),
    &metrics,
  );
  writer.close().unwrap();
  assert!(contents(&events) == expected, "the restored store differs");

  // A copy of another store is refused, and leaves the store alone.
  let other = tempfile::tempdir().unwrap();
  let mut foreign = open(other.path(), Recovery::Normal, &metrics);
  commit(
    &mut foreign,
    vec![judged(1, 1, vec![], "relay-a")],
    &metrics,
  );
  let copy = foreign.start_events_copy(|| false).unwrap();
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  assert_eq!(copy.finish(&metrics), Some(Some(1)));
  foreign.close().unwrap();
  let copy = events_copy::copies(&other.path().join("backup/events"))
    .unwrap()
    .remove(0);
  let refused = Writer::open(
    Options {
      root: data.clone(),
      backup: root.path().join("backup"),
    },
    Recovery::RestoreEvents(&copy.path),
    &metrics,
  );
  assert!(refused.is_err());
  assert!(
    contents(&events) == expected,
    "a refused restore changed the store"
  );
}
