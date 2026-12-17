//! events.redb end to end (plan §3.1 R3): `argus events-migrate` turns the tantivy working index of
//! a store into an events.redb equal to the one the writer keeps itself, and a copy with the journal
//! archive after it gives the store back.

use std::{
  collections::{BTreeMap, BTreeSet},
  fs,
  path::Path,
  time::Duration,
};

use argus_index::Fields;
use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{
  Changes, CommitPayload, FirstCopyFailed, MigrateOptions, Options, Recovery, Startup, Store,
  Writer, events_copy, migrate_events,
};
use argus_proto::{Judged, SourceId, SourcePosition, SourcedEvent, Verdict, Version, Via};
use argus_rules::IndexedEvent;
use tantivy::{Index, IndexWriter, directory::MmapDirectory};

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
      // The working index before R3 kept u64::MAX as "no expiration".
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

/// The tantivy working index the writer before R3 kept for `contents`.
/// `twice` documents are added a second time: an index the conversion cannot match.
fn tantivy_index(dir: &Path, payload: &CommitPayload, contents: &Contents, twice: usize) {
  fs::create_dir_all(dir).unwrap();
  let fields = Fields::default();
  let index = Index::create(
    MmapDirectory::open(dir).unwrap(),
    fields.schema.clone(),
    Default::default(),
  )
  .unwrap();
  fields.register(&index).unwrap();
  let mut writer: IndexWriter<argus_index::IndexDocument> =
    index.writer_with_num_threads(1, 50_000_000).unwrap();
  for (doc, seq, origin) in contents
    .docs
    .values()
    .chain(contents.docs.values().take(twice))
  {
    writer
      .add_document(fields.document(doc, *seq, *origin).unwrap())
      .unwrap();
  }
  let old = argus_index::CommitPayload {
    schema_version: argus_index::SCHEMA_VERSION,
    batch: payload.batch,
    max_seq: payload.max_seq,
    positions: payload.positions.clone(),
    spool: payload.spool.clone(),
    store_id: payload.store_id.clone(),
  };
  let mut prepared = writer.prepare_commit().unwrap();
  prepared.set_payload(&serde_json::to_string(&old).unwrap());
  prepared.commit().unwrap();
}

#[test]
fn a_converted_store_equals_the_store_it_was_converted_from() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  let payload = writer.payload().clone();
  writer.close().unwrap();
  let data = root.path().join("data");
  let events = data.join("events.redb");
  let expected = contents(&events);
  assert!(expected.docs.len() > 50 && !expected.docs.contains_key(&id(6)));
  assert_eq!(expected.docs[&id(4)].0.sources.len(), 2);
  assert!(
    expected.docs[&id(4)].1 > expected.docs[&id(4)].2,
    "rewritten"
  );

  // The store as the release before R3 left it: the working index and meta.redb.
  tantivy_index(&data.join("index"), &payload, &expected, 0);
  fs::rename(&events, root.path().join("kept.redb")).unwrap();
  let options = MigrateOptions {
    root: data.clone(),
    backup: root.path().join("backup"),
    spill: None,
    readers: 2,
    copy_only: false,
  };
  migrate_events(&options).unwrap();
  assert!(contents(&events) == expected, "the converted store differs");
  assert!(
    !data.join(".events-migrate").exists(),
    "the spill is removed"
  );
  let copies = events_copy::copies(&root.path().join("backup/events")).unwrap();
  assert_eq!(copies.len(), 1, "the first copy");
  assert_eq!(copies[0].manifest.batch, payload.batch);
  assert_eq!(
    copies[0].manifest.store_id,
    payload.store_id.clone().unwrap()
  );

  // Converted once only; the store opens and goes on.
  assert!(migrate_events(&options).is_err());
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![judged(300, 1, vec![], "relay-a")],
    &metrics,
  );
  assert_eq!(writer.payload().batch, payload.batch + 1);
  writer.close().unwrap();
}

#[test]
fn a_failed_conversion_leaves_nothing_and_a_failed_first_copy_is_told_apart() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  let payload = writer.payload().clone();
  writer.close().unwrap();
  let data = root.path().join("data");
  let events = data.join("events.redb");
  let expected = contents(&events);
  fs::remove_file(&events).unwrap();
  let leftovers = |data: &Path| {
    fs::read_dir(data)
      .unwrap()
      .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
      .filter(|name| name.contains("events"))
      .collect::<Vec<_>>()
  };

  // Verification fails: no events.redb, no half-made store, no spill.
  tantivy_index(&data.join("index"), &payload, &expected, 3);
  let mut options = MigrateOptions {
    root: data.clone(),
    backup: root.path().join("backup"),
    spill: None,
    readers: 2,
    copy_only: false,
  };
  let error = migrate_events(&options).unwrap_err();
  assert!(
    error.downcast_ref::<FirstCopyFailed>().is_none(),
    "{error:#}"
  );
  assert!(leftovers(&data).is_empty(), "{:?}", leftovers(&data));

  // A spill directory that is not the tool's is not removed.
  fs::remove_dir_all(data.join("index")).unwrap();
  tantivy_index(&data.join("index"), &payload, &expected, 0);
  let foreign = root.path().join("foreign");
  fs::create_dir_all(&foreign).unwrap();
  fs::write(foreign.join("keep"), b"x").unwrap();
  options.spill = Some(foreign.clone());
  assert!(migrate_events(&options).is_err());
  assert!(foreign.join("keep").exists());
  options.spill = None;

  // The conversion succeeds and only the first copy fails: told apart, events.redb in place.
  fs::write(root.path().join("backup"), b"not a directory").unwrap();
  let error = migrate_events(&options).unwrap_err();
  assert!(
    error.downcast_ref::<FirstCopyFailed>().is_some(),
    "{error:#}"
  );
  assert!(contents(&events) == expected);
  assert_eq!(leftovers(&data), ["events.redb"]);
  fs::remove_file(root.path().join("backup")).unwrap();
  // What an earlier copy that failed (a full volume) or was killed left: the next copy removes it.
  let copies = root.path().join("backup/events");
  fs::create_dir_all(&copies).unwrap();
  let stale = copies.join(".events-00000001-00000000000000000001.redb.tmp");
  fs::write(&stale, vec![0u8; 4096]).unwrap();
  options.copy_only = true;
  migrate_events(&options).unwrap();
  assert_eq!(events_copy::copies(&copies).unwrap().len(), 1);
  assert!(!stale.exists());
}

#[test]
fn a_store_with_a_working_index_and_no_events_redb_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  stream(&mut writer, &metrics);
  let payload = writer.payload().clone();
  writer.close().unwrap();
  let data = root.path().join("data");
  let expected = contents(&data.join("events.redb"));
  tantivy_index(&data.join("index"), &payload, &expected, 0);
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
  assert!(format!("{error:#}").contains("argus events-migrate"));
  assert!(!data.join("SAFE_MODE").exists());

  // Without the working index either, a restore is what is left.
  fs::remove_dir_all(data.join("index")).unwrap();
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
