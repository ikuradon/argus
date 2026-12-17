//! The `excl_seen` index (docs/history/schema2.md): the exclusions of a reconciliation window are read
//! from it and from the `k5_seen` receipts instead of a scan of every exclusion. It must give what
//! schema 1's scan gave (every excluded event the source has a receipt of, in the window, of the
//! kind, while the exclusion lasts), whatever the order of writes, and the full check must notice
//! an index that disagrees with its tables.

use std::collections::BTreeMap;

use argus_meta::{BatchRecord, Error, MetaDb};
use argus_nostr::EventId;
use argus_proto::SourceId;
use argus_rules::{Exclusion, ExclusionReason, MetaOp, Operation, REMOVAL_TTL, Removal};
use redb::{Database, ReadableTable, TableDefinition};

const INDEX: TableDefinition<&[u8], &[u8]> = TableDefinition::new("excl_seen");

struct Random(u64);

impl Random {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 << 13;
    self.0 ^= self.0 >> 7;
    self.0 ^= self.0 << 17;
    self.0
  }

  fn below(&mut self, n: u64) -> u64 {
    self.next() % n
  }
}

fn id(n: u64) -> EventId {
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  EventId::from_bytes(bytes)
}

/// Event `n`: a kind 5 for every third, else a post of kind 1 or 30023; its time is fixed.
fn kind(n: u64) -> u16 {
  match n % 3 {
    0 => 5,
    1 => 1,
    _ => 30023,
  }
}

fn created_at(n: u64) -> u64 {
  100 + n * 7
}

fn source(n: u64) -> SourceId {
  SourceId::new(["a", "b", "c"][n as usize % 3].into())
}

/// Schema 1's view: the exclusions and every receipt (kind 5 receipts included) in one table.
#[derive(Default)]
struct Model {
  exclusions: BTreeMap<EventId, Exclusion>,
  receipts: BTreeMap<(EventId, SourceId), (u64, u16)>,
}

impl Model {
  fn window(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    kind: Option<u16>,
    now: u64,
  ) -> Vec<(EventId, Exclusion)> {
    self
      .exclusions
      .iter()
      .filter(|(id, exclusion)| {
        exclusion.until.is_none_or(|until| now < until)
          && self
            .receipts
            .get(&(**id, source.clone()))
            .is_some_and(|(at, receipt_kind)| {
              (since..=until).contains(at) && kind.is_none_or(|kind| kind == *receipt_kind)
            })
      })
      .map(|(id, exclusion)| (*id, exclusion.clone()))
      .collect()
  }
}

/// The operations of one step, as the rules and the writer emit them, and the model after them.
fn step(random: &mut Random, model: &mut Model) -> Vec<Operation> {
  let n = random.below(15);
  let (id, kind, created_at) = (id(n), kind(n), created_at(n));
  let source = source(random.below(3));
  let ops = match random.below(6) {
    // An exclusion, sometimes temporary (refused as from the future).
    0 => {
      let exclusion = Exclusion {
        reason: ExclusionReason::Future,
        judge_version: random.below(3),
        reversible: true,
        until: (random.below(2) == 0).then(|| 150 + random.below(100)),
      };
      model.exclusions.insert(id, exclusion.clone());
      vec![MetaOp::Exclusion {
        id,
        exclusion: Some(exclusion),
      }]
    }
    1 => {
      model.exclusions.remove(&id);
      vec![MetaOp::Exclusion {
        id,
        exclusion: None,
      }]
    }
    // A receipt. A kind 5 may be recorded first (`k5_seen`; its receipt then lives in the row).
    2 | 3 => {
      model
        .receipts
        .insert((id, source.clone()), (created_at, kind));
      let mut ops = Vec::new();
      if kind == 5 && random.below(2) == 0 {
        ops.push(MetaOp::Kind5 {
          id,
          source: source.clone(),
          created_at,
          seen: true,
        });
      }
      ops.push(MetaOp::Receipt {
        id,
        source,
        kind,
        created_at,
        acquisition_started_at: Some(random.below(3)),
        relay_backfill: random.below(2) == 0,
      });
      ops
    }
    // A kind 5 recorded from the spool: no receipt.
    4 if kind == 5 => vec![MetaOp::Kind5 {
      id,
      source,
      created_at,
      seen: true,
    }],
    // A confirmed removal: the receipt goes, and a kind 5 row of the source with it.
    _ => {
      model.receipts.remove(&(id, source.clone()));
      let mut ops = vec![MetaOp::Removal {
        id,
        source: source.clone(),
        removal: Some(Removal {
          checked_at: 10,
          until: 10 + REMOVAL_TTL,
        }),
      }];
      if kind == 5 {
        ops.push(MetaOp::Kind5 {
          id,
          source,
          created_at,
          seen: false,
        });
      }
      ops
    }
  };
  ops.into_iter().map(Operation::Meta).collect()
}

#[test]
fn the_exclusion_index_answers_as_a_scan_of_the_tables() {
  let mut windows = 0;
  for seed in 1..=40u64 {
    let dir = tempfile::tempdir().unwrap();
    let mut db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
    let mut random = Random(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
    let mut model = Model::default();
    for number in 1..=60 {
      let operations = (0..1 + random.below(5))
        .flat_map(|_| step(&mut random, &mut model))
        .collect();
      db.record(&BatchRecord {
        number,
        base_seq: 0,
        operations,
      })
      .unwrap();
      db.prune_through(number).unwrap();
      db.verify().unwrap();
      let read = db.read().unwrap();
      for _ in 0..4 {
        let source = source(random.below(4));
        let since = 90 + random.below(120);
        let until = since + random.below(120);
        let kind = [None, Some(1), Some(5), Some(30023)][random.below(4) as usize];
        let now = 100 + random.below(200);
        let expected = model.window(&source, since, until, kind, now);
        windows += usize::from(!expected.is_empty());
        assert_eq!(
          read
            .window_exclusions(&source, since, until, kind, now, &|| false)
            .unwrap()
            .unwrap(),
          expected,
          "seed {seed}, batch {number}"
        );
      }
    }
  }
  assert!(windows > 500, "the cases list exclusions ({windows})");
}

#[test]
fn a_window_read_can_stop() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let source = source(0);
  let mut operations = Vec::new();
  for n in 0..1000 {
    operations.push(Operation::Meta(MetaOp::Receipt {
      id: id(n),
      source: source.clone(),
      kind: 1,
      created_at: n,
      acquisition_started_at: None,
      relay_backfill: false,
    }));
    operations.push(Operation::Meta(MetaOp::Exclusion {
      id: id(n),
      exclusion: Some(Exclusion {
        reason: ExclusionReason::Tombstoned,
        judge_version: 1,
        reversible: false,
        until: None,
      }),
    }));
  }
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations,
  })
  .unwrap();
  let read = db.read().unwrap();
  let all = read
    .window_exclusions(&source, 0, 999, None, 0, &|| false)
    .unwrap()
    .unwrap();
  assert_eq!(all.len(), 1000);
  assert!(all.is_sorted_by_key(|(id, _)| *id), "in ID order");
  assert!(
    read
      .window_exclusions(&source, 0, 999, None, 0, &|| true)
      .unwrap()
      .is_none()
  );
  let polls = std::cell::Cell::new(0);
  let stopped = read
    .window_exclusions(&source, 0, 999, None, 0, &|| {
      polls.set(polls.get() + 1);
      polls.get() > 1
    })
    .unwrap();
  assert!(stopped.is_none(), "a stop part way gives no answer");
}

/// A store with excluded posts that have receipts, closed.
fn excluded_store(path: &std::path::Path) {
  let db = MetaDb::create(path).unwrap();
  let mut operations = Vec::new();
  for n in 0..10 {
    operations.push(Operation::Meta(MetaOp::Receipt {
      id: id(n),
      source: source(n),
      kind: 1,
      created_at: created_at(n),
      acquisition_started_at: None,
      relay_backfill: false,
    }));
    if n % 2 == 0 {
      operations.push(Operation::Meta(MetaOp::Exclusion {
        id: id(n),
        exclusion: Some(Exclusion {
          reason: ExclusionReason::Tombstoned,
          judge_version: 1,
          reversible: false,
          until: None,
        }),
      }));
    }
  }
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations,
  })
  .unwrap();
  db.prune_through(1).unwrap();
  assert_eq!(db.read().unwrap().counts().unwrap().exclusion_index, 5);
}

#[test]
// `meta-check` (and a start on the full path) runs the full check on a copy: an index row missing,
// one too many, or one with the wrong kind is a damaged file.
fn a_damaged_exclusion_index_fails_the_full_check() {
  type Damage = fn(&mut redb::Table<&[u8], &[u8]>);
  let damages: [(&str, Damage); 3] = [
    ("missing", |table| {
      let key = table.first().unwrap().unwrap().0.value().to_vec();
      table.remove(key.as_slice()).unwrap();
    }),
    ("extra", |table| {
      let mut key = table.first().unwrap().unwrap().0.value().to_vec();
      key[2..10].copy_from_slice(&1u64.to_be_bytes());
      table
        .insert(key.as_slice(), 1u16.to_be_bytes().as_slice())
        .unwrap();
    }),
    ("wrong kind", |table| {
      let key = table.first().unwrap().unwrap().0.value().to_vec();
      table
        .insert(key.as_slice(), 30023u16.to_be_bytes().as_slice())
        .unwrap();
    }),
  ];
  for (what, damage) in damages {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta.redb");
    excluded_store(&path);
    MetaDb::open(&path).unwrap().verify().unwrap();
    {
      let raw = Database::open(&path).unwrap();
      let tx = raw.begin_write().unwrap();
      damage(&mut tx.open_table(INDEX).unwrap());
      tx.commit().unwrap();
    }
    assert!(
      matches!(
        MetaDb::open(&path).unwrap().verify(),
        Err(Error::Mismatch("exclusion_index"))
      ),
      "{what}"
    );
    assert!(
      matches!(
        MetaDb::validate_copy({
          // `meta-check` checks a private read-write copy.
          let mut copy = tempfile::tempfile_in(dir.path()).unwrap();
          std::io::copy(&mut std::fs::File::open(&path).unwrap(), &mut copy).unwrap();
          copy
        }),
        Err(Error::Mismatch("exclusion_index"))
      ),
      "{what}: the copy check of meta-check"
    );
  }
}

#[test]
// A restore applies the export through the same apply, so the index is built as the rows arrive.
// Receipts are not exported, as in schema 1, so a restored store lists no window exclusions until
// the sources send the events again.
fn a_restore_keeps_the_index_in_step() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("meta.redb");
  excluded_store(&path);
  let source_db = MetaDb::open(&path).unwrap();
  let mut rows = Vec::new();
  source_db
    .read()
    .unwrap()
    .export(|op| {
      rows.push(op);
      Ok(())
    })
    .unwrap();
  assert_eq!(
    rows
      .iter()
      .filter(|op| matches!(op, MetaOp::Exclusion { .. }))
      .count(),
    5
  );
  let mut restored = MetaDb::create(dir.path().join("restored.redb")).unwrap();
  restored
    .initialize("restored", 1, rows.into_iter().map(Ok))
    .unwrap();
  restored.verify().unwrap();
  // The source sends an excluded post again: its receipt enters the index.
  restored
    .record(&BatchRecord {
      number: 2,
      base_seq: 0,
      operations: vec![Operation::Meta(MetaOp::Receipt {
        id: id(0),
        source: source(0),
        kind: 1,
        created_at: created_at(0),
        acquisition_started_at: None,
        relay_backfill: false,
      })],
    })
    .unwrap();
  restored.verify().unwrap();
  let read = restored.read().unwrap();
  assert_eq!(read.counts().unwrap().exclusion_index, 1);
  assert_eq!(
    read
      .window_exclusions(&source(0), 0, u64::MAX, Some(1), 0, &|| false)
      .unwrap()
      .unwrap()
      .into_iter()
      .map(|(id, _)| id)
      .collect::<Vec<_>>(),
    vec![id(0)]
  );
}
