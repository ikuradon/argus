//! Scores and vectors of the scorer in events.redb (design §5.4–§5.5): `Annotate` is
//! applied part by part, a later `Put` of the same document keeps what it wrote, a removal takes the
//! vector with it, the score spool position is committed with it, and a copy plus the journal
//! archive replays all of it.

use std::{path::Path, time::Duration};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{
  Changes, Options, Recovery, Startup, Store, Writer, events_copy, store::EVENTS_SCHEMA,
  store::EVENTS_SCHEMA_FIRST,
};
use argus_proto::{
  EmbScore, Judged, MlScore, ScoreRecord, SourceId, SourcedEvent, SpoolPosition, Verdict, Version,
  Via,
};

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

fn judged(n: u64, kind: u16, tags: Vec<Vec<String>>, from: &str, judge_version: u64) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: author(n),
        created_at: if kind == 5 { NOW - 1 } else { NOW - 1000 + n },
        kind,
        tags,
        content: Sensitive::new(format!("note {n}")),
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
    judge_version,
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
    ..Changes::default()
  };
  writer.commit(changes, NOW, metrics).unwrap();
}

fn ml(n: u64, version: &str) -> ScoreRecord {
  ScoreRecord {
    id: id(n),
    ml: Some(MlScore {
      v: version.into(),
      spam: (n % 101) as u8,
      nsfw: 3,
    }),
    emb: None,
  }
}

fn emb(n: u64, version: &str, vector: bool) -> ScoreRecord {
  ScoreRecord {
    id: id(n),
    ml: None,
    emb: Some(EmbScore {
      v: version.into(),
      q: vector.then(|| vec![n as i8, -1, 0, 127]),
      s: vector.then_some(0.5),
    }),
  }
}

fn position(file: &str) -> SpoolPosition {
  SpoolPosition {
    file: file.into(),
    offset: 10,
    complete: true,
  }
}

fn annotated(metrics: &Metrics, result: &str) -> u64 {
  metrics
    .ingest_annotate_total
    .with_label_values(&[result])
    .get()
}

/// (seq, origin_seq, ml (version, spam), embedding version, vector values) of `n`.
type Row = (
  u64,
  u64,
  Option<(String, u8)>,
  Option<String>,
  Option<Vec<i8>>,
);

fn row(writer: &Writer, n: u64) -> Option<Row> {
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  let stored = reader.stored(id(n)).unwrap()?;
  let vector = reader.vector(id(n)).unwrap().map(|v| v.values);
  Some((
    stored.seq,
    stored.origin_seq,
    stored.ml.map(|ml| (ml.version, ml.spam)),
    stored.emb_v,
    vector,
  ))
}

#[test]
fn annotations_apply_by_part_and_survive_a_later_put() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    (0..6).map(|n| judged(n, 1, vec![], "relay-a", 1)).collect(),
    &metrics,
  );
  assert_eq!(writer.payload().schema_version, EVENTS_SCHEMA_FIRST);
  let before = row(&writer, 1).unwrap();
  let max_seq = writer.payload().max_seq;

  writer
    .annotate(
      vec![
        ml(1, "laya-a"),
        emb(1, "ruri-a", true),
        emb(2, "ruri-a", false),
        // Never stored.
        ml(99, "laya-a"),
      ],
      position("00000000000000000001.jsonl"),
      &metrics,
    )
    .unwrap();
  assert_eq!(writer.payload().schema_version, 2);
  assert_eq!(
    writer.payload().score_spool,
    Some(position("00000000000000000001.jsonl"))
  );
  let one = row(&writer, 1).unwrap();
  // The two records of id 1 are two Annotates; the second moves it again. The origin stays.
  assert_eq!(one.0, max_seq + 2);
  assert_eq!(one.1, before.1);
  assert_eq!(one.2, Some(("laya-a".into(), 1)));
  assert_eq!(one.3.as_deref(), Some("ruri-a"));
  assert_eq!(one.4, Some(vec![1, -1, 0, 127]));
  let two = row(&writer, 2).unwrap();
  assert_eq!(
    (two.2, two.3.as_deref(), two.4),
    (None, Some("ruri-a"), None)
  );
  assert_eq!(annotated(&metrics, "applied"), 3);
  assert_eq!(annotated(&metrics, "skipped_gone"), 1);
  // The mirror's feed carries the moved documents.
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  let page = reader.page(max_seq, 1000, usize::MAX).unwrap().unwrap();
  let ids: Vec<EventId> = page.puts.iter().map(|(_, id)| *id).collect();
  assert_eq!(ids, vec![id(1), id(2)]);
  drop(reader);

  // The same versions again: nothing moves, the position still advances.
  let seq = row(&writer, 1).unwrap().0;
  writer
    .annotate(
      vec![ml(1, "laya-a"), emb(1, "ruri-a", true)],
      position("00000000000000000002.jsonl"),
      &metrics,
    )
    .unwrap();
  assert_eq!(row(&writer, 1).unwrap().0, seq);
  assert_eq!(annotated(&metrics, "skipped_same"), 2);
  assert_eq!(
    writer.payload().score_spool.as_ref().unwrap().file,
    "00000000000000000002.jsonl"
  );

  // One part new, one the same: only the new one applies.
  writer
    .annotate(
      vec![ScoreRecord {
        id: id(1),
        ml: Some(MlScore {
          v: "laya-a".into(),
          spam: 77,
          nsfw: 77,
        }),
        emb: Some(EmbScore {
          v: "ruri-b".into(),
          q: None,
          s: None,
        }),
      }],
      position("00000000000000000003.jsonl"),
      &metrics,
    )
    .unwrap();
  let one = row(&writer, 1).unwrap();
  assert_eq!(one.2, Some(("laya-a".into(), 1)), "same ml version kept");
  assert_eq!((one.3.as_deref(), one.4), (Some("ruri-b"), None));
  writer
    .annotate(
      vec![emb(1, "ruri-a", true), ml(1, "laya-b")],
      position("00000000000000000004.jsonl"),
      &metrics,
    )
    .unwrap();

  // A new source and a new judge version rewrite the documents with Put: the scores stay.
  let scored = row(&writer, 1).unwrap();
  commit(
    &mut writer,
    vec![
      judged(1, 1, vec![], "relay-b", 1),
      judged(2, 1, vec![], "relay-a", 2),
    ],
    &metrics,
  );
  let after = row(&writer, 1).unwrap();
  assert!(after.0 > scored.0, "the Put moved it");
  assert_eq!(after.1, scored.1);
  assert_eq!((after.2, after.3, after.4), (scored.2, scored.3, scored.4));
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  assert_eq!(
    reader.stored(id(1)).unwrap().unwrap().indexed.sources.len(),
    2
  );
  assert_eq!(
    reader.stored(id(2)).unwrap().unwrap().indexed.judge_version,
    2
  );
  drop(reader);
  assert_eq!(row(&writer, 2).unwrap().3.as_deref(), Some("ruri-a"));

  // A deletion takes the vector with the document.
  let tags = vec![vec!["e".into(), id(1).to_hex()]];
  commit(
    &mut writer,
    vec![judged(4, 5, tags, "relay-a", 1)],
    &metrics,
  );
  assert!(row(&writer, 1).is_none());
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  assert!(reader.vector(id(1)).unwrap().is_none());
  assert_eq!(reader.counts().unwrap()["vector"], 0);
  drop(reader);
  // An annotation of the deleted document is skipped.
  writer
    .annotate(
      vec![ml(1, "laya-c")],
      position("00000000000000000005.jsonl"),
      &metrics,
    )
    .unwrap();
  assert!(row(&writer, 1).is_none());
  writer.close().unwrap();
}

#[test]
fn a_store_without_scores_stays_schema_one_and_a_copy_replays_annotations() {
  let root = tempfile::tempdir().unwrap();
  let metrics = Metrics::new(["relay-a".into()], []).unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    (0..10)
      .map(|n| judged(n, 1, vec![], "relay-a", 1))
      .collect(),
    &metrics,
  );
  // The copy is taken before any annotation (as a schema 1 store).
  let copy = writer.start_events_copy(|| false).unwrap();
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(copy.finish(&metrics).is_some());
  assert_eq!(writer.payload().schema_version, EVENTS_SCHEMA_FIRST);
  // After the copy: annotations, a Put of an annotated document, a removal.
  writer
    .annotate(
      (0..10)
        .flat_map(|n| [ml(n, "laya-a"), emb(n, "ruri-a", n % 3 != 0)])
        .collect(),
      position("00000000000000000001.jsonl"),
      &metrics,
    )
    .unwrap();
  commit(
    &mut writer,
    vec![
      judged(3, 1, vec![], "relay-b", 1),
      judged(12, 5, vec![vec!["e".into(), id(6).to_hex()]], "relay-a", 1),
    ],
    &metrics,
  );
  writer
    .annotate(
      vec![emb(4, "ruri-b", true)],
      position("00000000000000000002.jsonl"),
      &metrics,
    )
    .unwrap();
  let expected: Vec<_> = (0..13).map(|n| row(&writer, n)).collect();
  let payload = writer.payload().clone();
  writer.close().unwrap();
  let data = root.path().join("data");
  std::fs::remove_file(data.join("events.redb")).unwrap();

  let copies = events_copy::copies(&root.path().join("backup/events")).unwrap();
  let writer = open(
    root.path(),
    Recovery::RestoreEvents(&copies[0].path),
    &metrics,
  );
  let restored: Vec<_> = (0..13).map(|n| row(&writer, n)).collect();
  assert_eq!(restored, expected);
  assert_eq!(writer.payload(), &payload);
  assert_eq!(writer.payload().schema_version, 2);
  assert!(restored[6].is_none());
  assert_eq!(restored[3].as_ref().unwrap().3.as_deref(), Some("ruri-a"));
  writer.close().unwrap();

  // The observer (tests and tools) reads the same scores from the stopped store.
  let observed = argus_panoptes::observe::observe(&data, &root.path().join("backup"))
    .unwrap()
    .unwrap();
  assert_eq!(observed.payload.schema_version, 2);
  let scores = &observed.scores[&id(4)];
  assert_eq!(scores.emb_v.as_deref(), Some("ruri-b"));
  assert_eq!(scores.ml.as_ref().unwrap().version, "laya-a");
  assert!(!observed.scores.contains_key(&id(6)));
}

#[test]
fn a_store_of_a_newer_format_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("events.redb");
  let payload = argus_panoptes::CommitPayload {
    schema_version: EVENTS_SCHEMA + 1,
    ..Default::default()
  };
  Store::create(&path, &payload).unwrap().close().unwrap();
  let error = Store::open(&path, |_| true).err().unwrap();
  assert!(format!("{error:#}").contains("format 4"), "{error:#}");
}

#[test]
fn a_file_without_the_vector_tables_gets_them_and_a_no_op_annotate_takes_a_seq() {
  use redb::{ReadableDatabase, TableHandle};
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("events.redb");
  Store::create(&path, &Default::default())
    .unwrap()
    .close()
    .unwrap();
  // As written before the vectors: no `emb_version`, no `vector`.
  {
    let db = redb::Database::open(&path).unwrap();
    let tx = db.begin_write().unwrap();
    assert!(
      tx.delete_table(redb::TableDefinition::<u16, &str>::new("emb_version"))
        .unwrap()
    );
    assert!(
      tx.delete_table(redb::TableDefinition::<&[u8], &[u8]>::new("vector"))
        .unwrap()
    );
    tx.commit().unwrap();
    let tx = db.begin_read().unwrap();
    let names: Vec<String> = tx
      .list_tables()
      .unwrap()
      .map(|t| t.name().to_owned())
      .collect();
    assert!(
      !names
        .iter()
        .any(|name| name == "vector" || name == "emb_version")
    );
  }
  let store = Store::open(&path, |_| true).unwrap();
  let payload = store.payload().unwrap();
  assert_eq!(payload.schema_version, EVENTS_SCHEMA_FIRST);
  {
    let tx = store.database().begin_read().unwrap();
    let names: Vec<String> = tx
      .list_tables()
      .unwrap()
      .map(|t| t.name().to_owned())
      .collect();
    assert!(names.iter().any(|name| name == "vector"));
    assert!(names.iter().any(|name| name == "emb_version"));
  }
  // An Annotate that reaches apply but changes nothing (the document is not there) still takes a
  // seq: a journal's seqs count its index operations.
  let record = argus_meta::BatchRecord {
    number: payload.batch + 1,
    base_seq: payload.max_seq,
    operations: vec![argus_rules::Operation::Index(
      argus_rules::IndexOp::Annotate(Box::new(ml(1, "laya-a"))),
    )],
  };
  let next = store.apply(&payload, &record, NOW).unwrap();
  assert_eq!(next.max_seq, payload.max_seq + 1);
  assert_eq!(next.schema_version, 2);
  assert!(store.read().unwrap().doc(id(1)).unwrap().is_none());
}
