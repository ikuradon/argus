use std::collections::BTreeSet;

use argus_meta::{BatchRecord, Error, Kind5Receipt, MetaDb};
use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_proto::{Annotations, Rejection, SourceId, SourcePosition};
use argus_rules::{
  Exclusion, ExclusionReason, INVALID_TTL, IndexOp, IndexedEvent, Invalid, MetaOp, Operation,
  REMOVAL_TTL, Removal, Replacement,
};
use redb::{Database, TableDefinition};

#[test]
fn journal_and_metadata_commit_atomically_and_reopen() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("meta.redb");
  assert!(MetaDb::open(&path).is_err());
  let db = MetaDb::create(&path).unwrap();
  assert!(MetaDb::create(&path).is_err());

  let id = EventId::from_bytes([1; 32]);
  let signer = Pubkey::from_bytes([2; 32]);
  let other_signer = Pubkey::from_bytes([3; 32]);
  let source = SourceId::new("fixture".into());
  let other = SourceId::new("other".into());
  let addr = format!("0:{}:", signer.to_hex())
    .parse::<argus_nostr::Address>()
    .unwrap();
  let replacement = Replacement { id, created_at: 11 };
  let position = SourcePosition {
    live: Some(12),
    spool: Some(13),
  };
  let event = Event {
    id,
    pubkey: signer,
    created_at: 10,
    kind: 1,
    tags: vec![],
    content: Sensitive::new(String::new()),
    sig: Signature::from_bytes([0; 64]),
  };
  let exclusion = Exclusion {
    reason: ExclusionReason::Denied,
    judge_version: 456,
    reversible: true,
    until: None,
  };
  let invalid = Invalid {
    reason: Rejection::Signature,
    judge_version: 789,
    until: 10 + INVALID_TTL,
  };
  let removal = Removal {
    checked_at: 10,
    until: 10 + REMOVAL_TTL,
  };
  let ops = vec![
    MetaOp::IdTombstone {
      id,
      signer,
      created_at: 12,
    },
    MetaOp::IdTombstone {
      id,
      signer,
      created_at: 11,
    },
    MetaOp::IdTombstone {
      id,
      signer: other_signer,
      created_at: 13,
    },
    MetaOp::AddressTombstone {
      address: addr.clone(),
      signer,
      created_at: 20,
    },
    MetaOp::AddressTombstone {
      address: addr.clone(),
      signer,
      created_at: 19,
    },
    MetaOp::Replacement {
      address: addr.clone(),
      replacement,
    },
    MetaOp::Position {
      source: source.clone(),
      position,
    },
    MetaOp::Kind5 {
      id,
      source: source.clone(),
      created_at: 10,
      seen: true,
    },
    MetaOp::Exclusion {
      id,
      exclusion: Some(exclusion.clone()),
    },
    MetaOp::Invalid {
      id,
      source: source.clone(),
      invalid: Some(invalid),
    },
    MetaOp::Removal {
      id,
      source: source.clone(),
      removal: Some(removal),
    },
  ];
  let document = IndexedEvent {
    event,
    sources: BTreeSet::from([source.clone()]),
    judge_version: 456,
    annotations: Annotations::new(),
  };
  let mut operations: Vec<_> = ops.into_iter().map(Operation::Meta).collect();
  operations.extend([
    Operation::Index(IndexOp::Put(Box::new(document.clone()))),
    Operation::Index(IndexOp::Remove(id)),
  ]);
  let batch = BatchRecord {
    number: 1,
    base_seq: 0,
    operations,
  };

  let before = db.read().unwrap();
  db.record(&batch).unwrap();
  db.record(&batch).unwrap();
  let conflicting = BatchRecord {
    number: 1,
    base_seq: 42,
    operations: vec![],
  };
  assert!(matches!(db.record(&conflicting), Err(Error::BatchConflict)));
  assert!(before.pending_after(0).unwrap().is_empty());
  assert!(before.position(&source).unwrap().is_none());
  drop(before);
  drop(db);

  let db = MetaDb::open(&path).unwrap();
  {
    let after = db.read().unwrap();
    let restored = after.pending_after(0).unwrap();
    assert!(
      matches!(&restored[0].operations[restored[0].operations.len()-2..],
            [Operation::Index(IndexOp::Put(put)), Operation::Index(IndexOp::Remove(removed))]
                if **put == document && *removed == id)
    );
    assert!(restored == vec![batch]);
    assert!(after.pending_after(1).unwrap().is_empty());
    assert_eq!(after.last_batch().unwrap(), 1);
    assert_eq!(
      after.kind5_rows().unwrap().next().unwrap().unwrap(),
      (source.clone(), 10, id, Kind5Receipt::default())
    );
    assert_eq!(after.exclusions().unwrap().next().unwrap().unwrap().0, id);
    assert_eq!(after.id_tombstone(id, signer).unwrap(), Some(12));
    assert_eq!(after.id_tombstone(id, other_signer).unwrap(), Some(13));
    assert_eq!(after.address_tombstone(&addr, signer).unwrap(), Some(20));
    assert_eq!(after.position(&source).unwrap(), Some(position));
    assert_eq!(
      after.kind5(&source, 10, id).unwrap(),
      Some(Kind5Receipt::default())
    );
    assert_eq!(after.kind5(&other, 10, id).unwrap(), None);
    assert_eq!(after.replacement(&addr).unwrap(), Some(replacement));
    assert_eq!(after.exclusion(id).unwrap(), Some(exclusion));
    assert_eq!(
      after.invalid(id, &source, invalid.until - 1).unwrap(),
      Some(invalid)
    );
    assert_eq!(after.invalid(id, &source, invalid.until).unwrap(), None);
    assert_eq!(after.invalid(id, &other, 10).unwrap(), None);
    assert_eq!(
      after.removal(id, &source, removal.until - 1).unwrap(),
      Some(removal)
    );
    assert_eq!(after.removal(id, &source, removal.until).unwrap(), None);
    assert_eq!(after.removal(id, &other, 10).unwrap(), None);
  }
  assert!(matches!(db.prune_through(2), Err(Error::BatchConflict)));
  // A stop request drops nothing, however much had expired.
  assert!(!db.prune_expired(u64::MAX, &|| true).unwrap());
  let kept = db.read().unwrap();
  assert_eq!(kept.invalid(id, &source, 10).unwrap(), Some(invalid));
  assert_eq!(kept.removal(id, &source, 10).unwrap(), Some(removal));
  drop(kept);
  assert!(db.prune_expired(invalid.until, &|| false).unwrap());
  let after_prune = db.read().unwrap();
  assert_eq!(after_prune.invalid(id, &source, 10).unwrap(), None);
  assert_eq!(after_prune.removal(id, &source, 10).unwrap(), Some(removal));
  drop(after_prune);
  db.prune_through(1).unwrap();
  assert!(db.read().unwrap().pending_after(0).unwrap().is_empty());
  assert_eq!(
    db.read().unwrap().id_tombstone(id, signer).unwrap(),
    Some(12)
  );
  assert!(matches!(db.record(&conflicting), Err(Error::BatchConflict)));
  db.record(&BatchRecord {
    number: 2,
    base_seq: 15,
    operations: vec![],
  })
  .unwrap();
}

#[test]
fn rejects_unknown_table_schema_version() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("meta.redb");
  drop(MetaDb::create(&path).unwrap());
  {
    let db = Database::open(&path).unwrap();
    let txn = db.begin_write().unwrap();
    txn
      .open_table(TableDefinition::<&str, u64>::new("header"))
      .unwrap()
      .insert("schema_version", 99)
      .unwrap();
    txn.commit().unwrap();
  }
  assert!(matches!(MetaDb::open(&path), Err(Error::Version(Some(99)))));
}

#[test]
// The local set of a kind 5 window is a range read of `k5_seen`. It must select exactly what a
// scan of every row selects, and stop when asked.
fn kind5_window_matches_a_full_scan_and_can_stop() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let (a, b) = (SourceId::new("a".into()), SourceId::new("b".into()));
  let mut operations = Vec::new();
  for n in 0..1000u32 {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&(n.wrapping_mul(2_654_435_761)).to_be_bytes());
    let sources = match n % 3 {
      0 => vec![a.clone()],
      1 => vec![a.clone(), b.clone()],
      _ => vec![],
    };
    for source in sources {
      operations.push(Operation::Meta(MetaOp::Kind5 {
        id: EventId::from_bytes(bytes),
        source,
        created_at: u64::from(n % 50),
        seen: true,
      }));
    }
  }
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations,
  })
  .unwrap();
  let read = db.read().unwrap();
  let unknown = SourceId::new("c".into());
  for (source, since, until) in [
    (&a, 0, 49),
    (&a, 10, 20),
    (&b, 7, 7),
    (&b, 30, 10),
    (&unknown, 0, 49),
    (&a, 0, u64::MAX),
  ] {
    let expected: Vec<_> = read
      .kind5_rows()
      .unwrap()
      .map(Result::unwrap)
      .filter(|(s, created_at, _, _)| s == source && (since..=until).contains(created_at))
      .map(|(_, created_at, id, receipt)| (created_at, id, receipt))
      .collect();
    let actual = read
      .kind5_window(source, since, until, &|| false)
      .unwrap()
      .unwrap();
    assert!(
      actual.is_sorted_by_key(|(created_at, id, _)| (*created_at, *id)),
      "already in NEG order"
    );
    assert_eq!(actual, expected);
  }
  assert!(
    read.kind5_window(&a, 0, 49, &|| true).unwrap().is_none(),
    "a stop request ends the read without a partial answer"
  );
  let polls = std::cell::Cell::new(0);
  let stopped = read
    .kind5_window(&a, 0, 49, &|| {
      polls.set(polls.get() + 1);
      polls.get() > 1
    })
    .unwrap();
  assert!(stopped.is_none(), "a stop part way gives no answer");
}

#[test]
// The re-check of a walked kind 5 history is cut into windows from the local `k5_seen` rows,
// so no window tree has to be discovered by COUNT. The windows are contiguous, cover the range and
// never split one second; a window is closed at the first new second after it reached `rows` rows.
fn kind5_windows_cut_the_local_rows_into_contiguous_windows() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let (a, b) = (SourceId::new("a".into()), SourceId::new("b".into()));
  // a: 10 rows in second 100, one row in each of 101..=119, 7 rows in second 200; b: 50 rows.
  let mut times: Vec<u64> = vec![100; 10];
  times.extend(101..120);
  times.extend([200; 7]);
  let mut operations = Vec::new();
  for (n, created_at) in times.iter().enumerate() {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&(n as u32).wrapping_mul(2_654_435_761).to_be_bytes());
    operations.push(Operation::Meta(MetaOp::Kind5 {
      id: EventId::from_bytes(bytes),
      source: a.clone(),
      created_at: *created_at,
      seen: true,
    }));
    bytes[31] = 1;
    operations.push(Operation::Meta(MetaOp::Kind5 {
      id: EventId::from_bytes(bytes),
      source: b.clone(),
      created_at: 150,
      seen: true,
    }));
  }
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations,
  })
  .unwrap();
  let read = db.read().unwrap();
  let windows = |source, since, until, rows| {
    read
      .kind5_windows(source, since, until, rows, &|| false)
      .unwrap()
      .unwrap()
  };
  assert_eq!(
    windows(&a, 50, u64::MAX, 5),
    [
      (50, 100),
      (101, 105),
      (106, 110),
      (111, 115),
      (116, u64::MAX)
    ],
    "second 100 (10 rows) stays whole; a cut is made only at a new second"
  );
  assert_eq!(
    windows(&a, 0, 1000, 1000),
    [(0, 1000)],
    "one window when it fits"
  );
  assert_eq!(
    windows(&a, 102, 104, 1),
    [(102, 102), (103, 103), (104, 104)]
  );
  let unknown = SourceId::new("c".into());
  assert_eq!(
    windows(&unknown, 7, 9, 1),
    [(7, 9)],
    "a source with no rows is one window"
  );
  assert_eq!(windows(&b, 0, 10, 1), [(0, 10)], "no row of b in range");
  assert_eq!(windows(&a, 9, 8, 1), [] as [(u64, u64); 0]);
  // Every row of a lands in exactly one window, as many per window as asked.
  let cut = windows(&a, 0, u64::MAX, 4);
  for pair in cut.windows(2) {
    assert_eq!(pair[0].1 + 1, pair[1].0, "contiguous");
  }
  let total: usize = cut
    .iter()
    .map(|&(since, until)| {
      let rows = read
        .kind5_window(&a, since, until, &|| false)
        .unwrap()
        .unwrap()
        .len();
      assert!(rows <= 10, "{since}..={until} holds {rows}");
      rows
    })
    .sum();
  assert_eq!(total, times.len());
  assert!(
    read
      .kind5_windows(&a, 0, u64::MAX, 4, &|| true)
      .unwrap()
      .is_none(),
    "a stop request gives no answer"
  );
}

#[test]
// A kind 5 receipt lives in its `k5_seen` row: it follows every later receipt of the same source
// (the race check of a source removal compares its generation), with the relay backfill rule of a
// post's receipt, and leaves with the row.
fn kind5_receipts_follow_the_row() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let source = SourceId::new("a".into());
  let id = EventId::from_bytes([5; 32]);
  let receipt = |started, backfill| {
    Operation::Meta(MetaOp::Receipt {
      id,
      source: source.clone(),
      kind: 5,
      created_at: 30,
      acquisition_started_at: started,
      relay_backfill: backfill,
    })
  };
  let seen = |seen| {
    Operation::Meta(MetaOp::Kind5 {
      id,
      source: source.clone(),
      created_at: 30,
      seen,
    })
  };
  let mut number = 0;
  let mut record = |operations| {
    number += 1;
    db.record(&BatchRecord {
      number,
      base_seq: 0,
      operations,
    })
    .unwrap();
    db.read().unwrap().kind5(&source, 30, id).unwrap()
  };
  // A receipt of a kind 5 that was not recorded (refused or rejected) stays a receipt row, as in
  // schema 1: the exclusions of a snapshot read it.
  assert_eq!(record(vec![receipt(Some(1), false)]), None);
  assert_eq!(
    db.read()
      .unwrap()
      .receipt(id, &source)
      .unwrap()
      .map(|r| (r.kind, r.generation)),
    Some((5, 1))
  );
  assert_eq!(
    record(vec![seen(true), receipt(Some(5), true)]),
    Some(Kind5Receipt {
      generation: 2,
      acquisition_started_at: Some(5),
      relay_backfill: true,
    })
  );
  // An older relay backfill acquisition does not replace a newer receipt.
  assert_eq!(record(vec![receipt(Some(4), true)]).unwrap().generation, 2);
  assert_eq!(
    record(vec![receipt(None, false)]),
    Some(Kind5Receipt {
      generation: 4,
      acquisition_started_at: None,
      relay_backfill: false,
    })
  );
  // Recording it again keeps the receipt; removing the source removes both.
  assert_eq!(record(vec![seen(true)]).unwrap().generation, 4);
  assert_eq!(record(vec![seen(false)]), None);
  assert!(db.read().unwrap().kind5_rows().unwrap().next().is_none());
}

#[test]
fn kind5_history_keeps_the_cursor_and_the_fence() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let (a, b) = (SourceId::new("a".into()), SourceId::new("b".into()));
  assert!(!db.read().unwrap().bootstrapped(&a).unwrap());
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations: vec![
      Operation::Meta(MetaOp::History {
        source: a.clone(),
        low: 1_700_000_000,
      }),
      Operation::Meta(MetaOp::Bootstrap { source: b.clone() }),
    ],
  })
  .unwrap();
  let read = db.read().unwrap();
  assert_eq!(
    read.kind5_history(&a).unwrap(),
    argus_meta::Kind5History {
      low: Some(1_700_000_000),
      done: false
    }
  );
  assert!(!read.bootstrapped(&a).unwrap());
  assert!(read.bootstrapped(&b).unwrap());
  assert_eq!(read.sources().unwrap().len(), 2);
}

#[test]
// Tombstones of one batch are written in key order with put-max; a later batch raises a cutoff
// only when its deletion is later.
fn tombstones_keep_the_latest_cutoff() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let signer = Pubkey::from_bytes([2; 32]);
  let target = |n: u32| {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&n.wrapping_mul(2_654_435_761).to_be_bytes());
    EventId::from_bytes(bytes)
  };
  let tombstone = |n, created_at| {
    Operation::Meta(MetaOp::IdTombstone {
      id: target(n),
      signer,
      created_at,
    })
  };
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations: (0..1000).map(|n| tombstone(n, 50)).collect(),
  })
  .unwrap();
  db.record(&BatchRecord {
    number: 2,
    base_seq: 0,
    operations: (0..1000)
      .map(|n| tombstone(n, if n % 2 == 0 { 40 } else { 60 }))
      .collect(),
  })
  .unwrap();
  let read = db.read().unwrap();
  for n in 0..1000 {
    let expected = if n % 2 == 0 { 50 } else { 60 };
    assert_eq!(
      read.id_tombstone(target(n), signer).unwrap(),
      Some(expected)
    );
  }
  let rows: Vec<_> = read.id_tombstones().unwrap().map(Result::unwrap).collect();
  assert_eq!(rows.len(), 1000);
  assert!(rows.is_sorted());
  let addr = format!("0:{}:", signer.to_hex())
    .parse::<argus_nostr::Address>()
    .unwrap();
  // An address of another pubkey is never recorded by the rules; the store refuses it.
  assert!(matches!(
    db.record(&BatchRecord {
      number: 3,
      base_seq: 0,
      operations: vec![Operation::Meta(MetaOp::AddressTombstone {
        address: addr.clone(),
        signer: Pubkey::from_bytes([3; 32]),
        created_at: 1,
      })],
    }),
    Err(Error::Encoding)
  ));
  assert_eq!(
    read
      .address_tombstone(&addr, Pubkey::from_bytes([3; 32]))
      .unwrap(),
    None
  );
}

#[test]
fn a_schema_one_file_is_refused_and_identified() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("meta.redb");
  drop(MetaDb::create(&path).unwrap());
  {
    let db = Database::open(&path).unwrap();
    let txn = db.begin_write().unwrap();
    txn
      .open_table(TableDefinition::<&str, u64>::new("header"))
      .unwrap()
      .insert("schema_version", 1)
      .unwrap();
    txn.commit().unwrap();
  }
  assert!(matches!(MetaDb::open(&path), Err(Error::Version(Some(1)))));
  assert_eq!(MetaDb::schema_version(&path).unwrap(), Some(1));
}

#[test]
// docs/history/invalid-rule.md: an `invalid` row of reason `id` was written only by the earlier rule,
// under an ID its copy did not hash to. It is never returned, and the next prune deletes it;
// a `signature` or `malformed` row stays until it expires.
fn an_invalid_row_of_reason_id_is_ignored_and_pruned() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let source = SourceId::new("fixture".into());
  let row = |n: u8, reason| {
    Operation::Meta(MetaOp::Invalid {
      id: EventId::from_bytes([n; 32]),
      source: source.clone(),
      invalid: Some(Invalid {
        reason,
        judge_version: 1,
        until: 10 + INVALID_TTL,
      }),
    })
  };
  db.record(&BatchRecord {
    number: 1,
    base_seq: 0,
    operations: vec![
      row(1, Rejection::Id),
      row(2, Rejection::Signature),
      row(3, Rejection::MALFORMED),
    ],
  })
  .unwrap();
  let reasons = |db: &MetaDb| {
    let read = db.read().unwrap();
    [1, 2, 3].map(|n| {
      read
        .invalid(EventId::from_bytes([n; 32]), &source, 10)
        .unwrap()
        .map(|invalid| invalid.reason)
    })
  };
  let expected = [None, Some(Rejection::Signature), Some(Rejection::MALFORMED)];
  assert_eq!(reasons(&db), expected);
  assert!(db.prune_expired(10, &|| false).unwrap());
  assert_eq!(reasons(&db), expected);
  // The `id` row is gone from the table, not only hidden: a raw read finds two rows.
  drop(db);
  let raw = Database::open(dir.path().join("meta.redb")).unwrap();
  let read = redb::ReadableDatabase::begin_read(&raw).unwrap();
  let table: TableDefinition<&[u8], &[u8]> = TableDefinition::new("invalid");
  let table = read.open_table(table).unwrap();
  assert_eq!(redb::ReadableTableMetadata::len(&table).unwrap(), 2);
}
