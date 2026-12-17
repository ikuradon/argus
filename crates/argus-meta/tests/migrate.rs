//! `meta-migrate` round trip (docs/history/schema2.md). Random streams of posts and kind 5 events are run
//! twice: through the frozen schema 1 rules into a schema 1 file written as the last schema 1
//! revision wrote it, then migrated; and through the current rules straight into a schema 2
//! file. Both files must hold the same tombstones (blocked set), the same kind 5 IDs per source
//! with the same receipts, the same finished histories and the same rows in every other table.

#[path = "../../argus-rules/tests/legacy/mod.rs"]
mod legacy;
#[path = "../../argus-rules/tests/support/mod.rs"]
mod support;

use std::{collections::BTreeSet, path::Path};

use argus_meta::{BatchRecord, Error, MetaDb, Receipt, migrate};
use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::{Judged, SourceId, Via};
use argus_rules::{MetaOp, Operation, Replacement};
use redb::{
  Database, Durability, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Serialize, de::DeserializeOwned};

type Raw = TableDefinition<'static, &'static [u8], &'static [u8]>;
const HEADER: TableDefinition<&str, u64> = TableDefinition::new("header");
const IDENTITY: TableDefinition<&str, &str> = TableDefinition::new("identity");
const JOURNAL: TableDefinition<u64, &[u8]> = TableDefinition::new("journal");
const ID_TOMBSTONE: Raw = TableDefinition::new("id_tombstone");
const ADDRESS_TOMBSTONE: Raw = TableDefinition::new("address_tombstone");
const DELETION: Raw = TableDefinition::new("deletion");
const REPLACEMENT: Raw = TableDefinition::new("replacement");
const POSITION: Raw = TableDefinition::new("source_position");
const EXCLUSION: Raw = TableDefinition::new("exclusion");
const DENIED_AUTHOR: Raw = TableDefinition::new("denied_author");
const INVALID: Raw = TableDefinition::new("invalid");
const BOOTSTRAP: Raw = TableDefinition::new("kind5_bootstrap");
const RECEIPT: Raw = TableDefinition::new("source_receipt");
const REMOVAL: Raw = TableDefinition::new("source_removal");
/// The tables both schemas share, compared byte for byte (receipts separately).
const SHARED: [Raw; 6] = [
  REPLACEMENT,
  POSITION,
  EXCLUSION,
  DENIED_AUTHOR,
  INVALID,
  REMOVAL,
];

fn encode<T: Serialize>(value: &T) -> Vec<u8> {
  serde_json::to_vec(value).unwrap()
}

fn decode<T: DeserializeOwned>(value: &[u8]) -> T {
  serde_json::from_slice(value).unwrap()
}

/// A schema 1 file, written as the last schema 1 revision's `MetaDb` wrote it.
struct Schema1 {
  db: Database,
  batch: u64,
}

impl Schema1 {
  fn create(path: &Path) -> Self {
    let db = Database::create(path).unwrap();
    let tx = db.begin_write().unwrap();
    {
      let mut header = tx.open_table(HEADER).unwrap();
      header.insert("schema_version", 1).unwrap();
      header.insert("last_batch", 0).unwrap();
      tx.open_table(IDENTITY)
        .unwrap()
        .insert("store", "round-trip")
        .unwrap();
      tx.open_table(JOURNAL).unwrap();
      for table in [ID_TOMBSTONE, ADDRESS_TOMBSTONE, DELETION]
        .into_iter()
        .chain(SHARED)
      {
        tx.open_table(table).unwrap();
      }
    }
    tx.commit().unwrap();
    Self { db, batch: 0 }
  }

  fn set<K: Serialize, V: Serialize>(
    tx: &WriteTransaction,
    table: Raw,
    key: &K,
    value: Option<&V>,
  ) {
    let mut table = tx.open_table(table).unwrap();
    let key = encode(key);
    match value {
      Some(value) => table
        .insert(key.as_slice(), encode(value).as_slice())
        .unwrap(),
      None => table.remove(key.as_slice()).unwrap(),
    };
  }

  fn put_max<K: Serialize>(tx: &WriteTransaction, table: Raw, key: &K, value: u64) {
    let mut table = tx.open_table(table).unwrap();
    let key = encode(key);
    let old = table
      .get(key.as_slice())
      .unwrap()
      .map(|v| decode::<u64>(v.value()));
    if old.is_none_or(|old| value > old) {
      table
        .insert(key.as_slice(), encode(&value).as_slice())
        .unwrap();
    }
  }

  fn receipt(&self, tx: &WriteTransaction, judged: &Judged) {
    let event = &judged.sourced.event;
    let mut table = tx.open_table(RECEIPT).unwrap();
    let receipt = Receipt {
      kind: event.kind,
      created_at: event.created_at,
      generation: self.batch,
      acquisition_started_at: judged.sourced.acquisition_started_at,
      relay_backfill: false,
    };
    table
      .insert(
        encode(&(event.id, judged.sourced.source_id.clone())).as_slice(),
        encode(&receipt).as_slice(),
      )
      .unwrap();
  }

  fn record(
    &mut self,
    ops: &[legacy::Operation],
    received: &[Judged],
    bootstrap: Option<&SourceId>,
  ) {
    use legacy::MetaOp as Op;
    self.batch += 1;
    let mut tx = self.db.begin_write().unwrap();
    tx.set_durability(Durability::Immediate).unwrap();
    tx.open_table(HEADER)
      .unwrap()
      .insert("last_batch", self.batch)
      .unwrap();
    for op in ops {
      let legacy::Operation::Meta(op) = op else {
        continue;
      };
      match op {
        Op::IdTombstone {
          id,
          signer,
          created_at,
        } => Self::put_max(&tx, ID_TOMBSTONE, &(*id, *signer), *created_at),
        Op::AddressTombstone {
          address,
          signer,
          created_at,
        } => Self::put_max(
          &tx,
          ADDRESS_TOMBSTONE,
          &(address.clone(), *signer),
          *created_at,
        ),
        Op::Deletion { id, deletion } => Self::set(
          &tx,
          DELETION,
          id,
          Some(&serde_json::json!({"event": deletion.event, "sources": deletion.sources})),
        ),
        Op::Replacement {
          address,
          replacement,
        } => {
          let mut table = tx.open_table(REPLACEMENT).unwrap();
          let key = encode(address);
          let current = table
            .get(key.as_slice())
            .unwrap()
            .map(|v| decode::<Replacement>(v.value()));
          if current.is_none_or(|current| replacement.wins_over(current)) {
            table
              .insert(key.as_slice(), encode(replacement).as_slice())
              .unwrap();
          }
        }
        Op::Position { source, position } => Self::set(&tx, POSITION, source, Some(position)),
        Op::Exclusion { id, exclusion } => {
          if exclusion
            .as_ref()
            .is_none_or(|e| e.reason != argus_proto::ExclusionReason::Denied)
          {
            Self::set::<_, Pubkey>(&tx, DENIED_AUTHOR, id, None);
          }
          Self::set(&tx, EXCLUSION, id, exclusion.as_ref());
        }
        Op::DeniedAuthor { id, author } => Self::set(&tx, DENIED_AUTHOR, id, Some(author)),
        Op::Invalid {
          id,
          source,
          invalid,
        } => Self::set(&tx, INVALID, &(*id, source.clone()), invalid.as_ref()),
        Op::Removal {
          id,
          source,
          removal,
        } => {
          let key = (*id, source.clone());
          if removal.is_some() {
            Self::set::<_, Receipt>(&tx, RECEIPT, &key, None);
          }
          Self::set(&tx, REMOVAL, &key, removal.as_ref());
        }
        Op::Spool { .. } | Op::Bootstrap { .. } | Op::Receipt { .. } => unreachable!(),
      }
    }
    for judged in received.iter().filter(|j| j.sourced.via != Via::Spool) {
      self.receipt(&tx, judged);
    }
    if let Some(source) = bootstrap {
      Self::set(&tx, BOOTSTRAP, source, Some(&true));
    }
    tx.commit().unwrap();
  }
}

/// The writer's receipts of a batch (`Writer::commit`): every accepted event not from the spool.
fn receipts(received: &[Judged]) -> impl Iterator<Item = Operation> + '_ {
  received
    .iter()
    .filter(|j| j.sourced.via != Via::Spool)
    .map(|judged| {
      let event = &judged.sourced.event;
      Operation::Meta(MetaOp::Receipt {
        id: event.id,
        source: judged.sourced.source_id.clone(),
        kind: event.kind,
        created_at: event.created_at,
        acquisition_started_at: judged.sourced.acquisition_started_at,
        relay_backfill: false,
      })
    })
}

/// Every row of a table of a closed file.
fn rows(path: &Path, table: Raw) -> Vec<(Vec<u8>, Vec<u8>)> {
  let raw = Database::open(path).unwrap();
  let tx = raw.begin_read().unwrap();
  tx.open_table(table)
    .unwrap()
    .iter()
    .unwrap()
    .map(|row| {
      let (k, v) = row.unwrap();
      (k.value().to_vec(), v.value().to_vec())
    })
    .collect()
}

/// xorshift64*: deterministic cases without another dependency.
struct Random(u64);

impl Random {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 >> 12;
    self.0 ^= self.0 << 25;
    self.0 ^= self.0 >> 27;
    self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
  }

  fn byte(&mut self) -> u8 {
    self.next() as u8
  }

  fn upto(&mut self, n: u64) -> usize {
    (self.next() % n) as usize
  }
}

fn random_case(random: &mut Random) -> support::Case {
  let posts = (0..1 + random.upto(6))
    .map(|_| {
      (
        random.byte(),
        random.byte(),
        random.byte(),
        random.next().is_multiple_of(2),
        random.byte(),
      )
    })
    .collect();
  let deletions = (0..random.upto(6))
    .map(|_| {
      (
        random.byte(),
        random.byte(),
        (0..random.upto(4))
          .map(|_| {
            (
              random.byte(),
              random.byte(),
              random.next().is_multiple_of(2),
            )
          })
          .collect(),
      )
    })
    .collect();
  let steps = (0..1 + random.upto(39))
    .map(|_| (random.byte(), random.byte(), random.byte()))
    .collect();
  support::build(posts, deletions, steps, random.next())
}

#[test]
fn a_migrated_store_equals_one_built_by_the_schema_two_rules() {
  let mut random = Random(0x5eed_0f5c_4e3a_2001);
  let mut migrated_kind5 = 0;
  let mut window_exclusions = 0;
  for case_number in 0..150 {
    let case = random_case(&mut random);
    let dir = tempfile::tempdir().unwrap();
    let (old_path, migrated_path, direct_path) = (
      dir.path().join("schema1.redb"),
      dir.path().join("migrated.redb"),
      dir.path().join("direct.redb"),
    );
    let bootstrap = (case_number % 2 == 0).then(|| SourceId::new("a".into()));

    let mut old = Schema1::create(&old_path);
    let batches = std::cell::RefCell::new(Vec::new());
    support::run_with::<support::Old>(&case, |ops, received| {
      if !ops.is_empty() || !received.is_empty() {
        batches.borrow_mut().push((ops.to_vec(), received.to_vec()));
      }
    });
    let count = batches.borrow().len();
    for (n, (ops, received)) in batches.into_inner().into_iter().enumerate() {
      old.record(
        &ops,
        &received,
        bootstrap.as_ref().filter(|_| n + 1 == count),
      );
    }
    drop(old);

    let mut direct = MetaDb::create(&direct_path).unwrap();
    direct.initialize("round-trip", 0, []).unwrap();
    let batches = std::cell::RefCell::new(Vec::new());
    support::run_with::<support::New>(&case, |ops, received| {
      if !ops.is_empty() || !received.is_empty() {
        batches.borrow_mut().push((ops.to_vec(), received.to_vec()));
      }
    });
    let count = batches.borrow().len();
    for (n, (ops, received)) in batches.into_inner().into_iter().enumerate() {
      let mut operations: Vec<_> = ops.into_iter().chain(receipts(&received)).collect();
      if n + 1 == count
        && let Some(source) = &bootstrap
      {
        operations.push(Operation::Meta(MetaOp::Bootstrap {
          source: source.clone(),
        }));
      }
      let number = n as u64 + 1;
      direct
        .record(&BatchRecord {
          number,
          base_seq: 0,
          operations,
        })
        .unwrap();
      direct.prune_through(number).unwrap();
    }

    let migration = migrate(&old_path, &migrated_path).unwrap();
    migrated_kind5 += migration.counts.kind5;
    let mut migrated = MetaDb::open(&migrated_path).unwrap();
    let (a, b) = (migrated.read().unwrap(), direct.read().unwrap());
    assert_eq!(a.last_batch().unwrap(), b.last_batch().unwrap());
    assert_eq!(a.identity().unwrap(), b.identity().unwrap());

    // The blocked set: every tombstone but the inert ones schema 1 skipped for a target it knew as
    // a kind 5 event.
    let kind5_ids = case.kind5_ids();
    let ids = |snapshot: &argus_meta::Snapshot| -> Vec<(EventId, Pubkey, u64)> {
      snapshot
        .id_tombstones()
        .unwrap()
        .map(Result::unwrap)
        .filter(|(id, _, _)| !kind5_ids.contains(id))
        .collect()
    };
    assert_eq!(ids(&a), ids(&b), "case {case_number}");
    let addresses = |snapshot: &argus_meta::Snapshot| -> Vec<(Address, u64)> {
      snapshot
        .address_tombstones()
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(addresses(&a), addresses(&b), "case {case_number}");
    // Rows come in source-number order; migrate numbers sources in name order, live ingest in
    // arrival order. The number is internal, so compare the rows as a set.
    let kind5 = |snapshot: &argus_meta::Snapshot| -> Vec<argus_meta::Kind5Row> {
      let mut rows: Vec<_> = snapshot.kind5_rows().unwrap().map(Result::unwrap).collect();
      rows.sort_by(|x, y| (&x.0, x.1, x.2).cmp(&(&y.0, y.1, y.2)));
      rows
    };
    let rows_a = kind5(&a);
    assert_eq!(rows_a, kind5(&b), "case {case_number}");
    for source in ["a", "b"].map(|s| SourceId::new(s.into())) {
      assert_eq!(
        a.kind5_history(&source).unwrap(),
        b.kind5_history(&source).unwrap()
      );
    }
    // The exclusions of a reconciliation window: schema 1 scanned every exclusion and looked up
    // the source's receipt; schema 2 reads the `excl_seen` index and the `k5_seen` receipts.
    let old_exclusions: Vec<(EventId, argus_rules::Exclusion)> = rows(&old_path, EXCLUSION)
      .into_iter()
      .map(|(key, value)| (decode(&key), decode(&value)))
      .collect();
    let old_receipts: std::collections::BTreeMap<(EventId, SourceId), Receipt> =
      rows(&old_path, RECEIPT)
        .into_iter()
        .map(|(key, value)| (decode(&key), decode(&value)))
        .collect();
    let now = support::now(0);
    for source in ["a", "b"].map(|s| SourceId::new(s.into())) {
      for (since, until) in [(0, u64::MAX), (0, 9), (10, 19), (20, u64::MAX)] {
        for kind in [None, Some(0), Some(1), Some(5), Some(30023)] {
          let expected: Vec<_> = old_exclusions
            .iter()
            .filter(|(id, exclusion)| {
              exclusion.until.is_none_or(|until| now < until)
                && old_receipts
                  .get(&(*id, source.clone()))
                  .is_some_and(|receipt| {
                    (since..=until).contains(&receipt.created_at)
                      && kind.is_none_or(|kind| receipt.kind == kind)
                  })
            })
            .cloned()
            .collect();
          window_exclusions += expected.len();
          for snapshot in [&a, &b] {
            assert_eq!(
              snapshot
                .window_exclusions(&source, since, until, kind, now, &|| false)
                .unwrap()
                .unwrap(),
              expected,
              "case {case_number}"
            );
          }
        }
      }
    }
    assert_eq!(
      a.counts().unwrap().exclusion_index,
      b.counts().unwrap().exclusion_index,
      "case {case_number}"
    );
    drop((a, b));
    migrated.verify().unwrap();
    direct.verify().unwrap();
    drop((migrated, direct));

    for table in SHARED {
      assert_eq!(
        rows(&migrated_path, table),
        rows(&direct_path, table),
        "case {case_number}"
      );
    }
    // Receipts: the same rows, but for a kind 5 receipt of a source that also holds the event (a
    // receipt written while a removal refused it, then the event recorded later): schema 1 replaced
    // it, schema 2 keeps the newer one in the `k5_seen` row and leaves the stale row, unread.
    let held: BTreeSet<_> = rows_a
      .iter()
      .map(|(source, _, id, _)| encode(&(*id, source.clone())))
      .collect();
    let receipts = |path: &Path| -> Vec<(Vec<u8>, Vec<u8>)> {
      rows(path, RECEIPT)
        .into_iter()
        .filter(|(key, value)| decode::<Receipt>(value).kind != 5 || !held.contains(key))
        .collect()
    };
    let (left, right) = (receipts(&migrated_path), receipts(&direct_path));
    assert_eq!(left, right, "case {case_number}");
  }
  assert!(migrated_kind5 > 100, "the cases carry kind 5 rows");
  assert!(
    window_exclusions > 100,
    "the cases carry exclusions with receipts"
  );
}

#[test]
fn migrate_refuses_what_it_must_not_convert() {
  let dir = tempfile::tempdir().unwrap();
  // A schema 2 file.
  let current = dir.path().join("current.redb");
  drop(MetaDb::create(&current).unwrap());
  assert!(matches!(
    migrate(&current, &dir.path().join("out.redb")),
    Err(Error::Version(Some(2)))
  ));
  // A schema 1 file with a batch that was journaled and never pruned.
  let pending = dir.path().join("pending.redb");
  let old = Schema1::create(&pending);
  let tx = old.db.begin_write().unwrap();
  tx.open_table(JOURNAL)
    .unwrap()
    .insert(1, b"{}".as_slice())
    .unwrap();
  tx.commit().unwrap();
  drop(old);
  assert!(matches!(
    migrate(&pending, &dir.path().join("out.redb")),
    Err(Error::Pending)
  ));
  assert!(!dir.path().join("out.redb").exists());
  // An existing destination is never overwritten.
  let source = dir.path().join("schema1.redb");
  drop(Schema1::create(&source));
  std::fs::write(dir.path().join("taken.redb"), b"keep").unwrap();
  assert!(migrate(&source, &dir.path().join("taken.redb")).is_err());
  assert_eq!(
    std::fs::read(dir.path().join("taken.redb")).unwrap(),
    b"keep"
  );
}
