//! `argus meta-migrate`: schema 1 to schema 2, offline. The old file is opened read-only (it must
//! have been closed cleanly and hold no pending journal batch) and never written; the new file is
//! written from scratch, each table in key order so it is compact, then checked row by row
//! against the old one. Moving it into place is the caller's job (`argus_panoptes`).
//!
//! What changes (docs/history/schema2.md):
//!
//! * `id_tombstone` and `address_tombstone` become `tomb_id` and `tomb_addr` (binary keys);
//! * each stored kind 5 event becomes one `k5_seen` row per source in its `sources`, carrying
//!   that source's receipt of it; the event itself is dropped;
//! * the receipt of a kind 5 event by a source that holds it moves from `source_receipt` into the
//!   `k5_seen` row (any other receipt stays);
//! * a `kind5_bootstrap` marker becomes `k5_history.done`; an unfinished history stays unfinished
//!   with no cursor (its recorded part is paged again, at one lookup per event);
//! * the `excl_seen` index is built from the copied `exclusion` and `source_receipt` rows.
//!
//! Every other table is copied byte for byte.

use std::{
  collections::{BTreeMap, BTreeSet},
  path::Path,
};

use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::SourceId;
use redb::{
  Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableHandle,
};

use crate::{
  Counts, Error, HEADER, IDENTITY, JOURNAL, JSON_TABLES, K5_HISTORY, K5_SEEN, Kind5History,
  Kind5Receipt, MetaDb, RECEIPT, Receipt, SOURCE_NO, TOMB_ADDR, TOMB_ID, builder, decode,
  keys::{RECEIPT_BYTES, address_key, id_key, k5_key},
  legacy::{self, AddressKey, DeletionHead, IdKey},
};

/// Rows per write transaction.
const CHUNK: usize = 500_000;

/// What a migration read and wrote.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Migration {
  /// Stored kind 5 events of the old file (dropped; their rows follow).
  pub deletions: u64,
  /// Kind 5 receipts moved into a `k5_seen` row.
  pub kind5_receipts_moved: u64,
  /// The new file's row counts, checked against the old file's.
  pub counts: Counts,
}

/// Write a schema 2 file at `to` (which must not exist) from the schema 1 file at `from`.
pub fn migrate(from: &Path, to: &Path) -> Result<Migration, Error> {
  crate::guarded(|| migrate_unguarded(from, to))
}

fn migrate_unguarded(from: &Path, to: &Path) -> Result<Migration, Error> {
  let old = match builder().open_read_only(from) {
    Ok(db) => db,
    Err(redb::DatabaseError::RepairAborted) => return Err(Error::NeedsRepair),
    Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Err(Error::InUse),
    Err(error) => return Err(error.into()),
  };
  let read = old.begin_read()?;
  let header = read.open_table(HEADER)?;
  let version = header.get("schema_version")?.map(|v| v.value());
  if version != Some(legacy::SCHEMA_VERSION) {
    return Err(Error::Version(version));
  }
  let last_batch = header.get("last_batch")?.ok_or(Error::Encoding)?.value();
  if !read.open_table(JOURNAL)?.is_empty()? {
    return Err(Error::Pending);
  }
  let identity = read
    .open_table(IDENTITY)?
    .get("store")?
    .map(|v| v.value().to_owned());
  let optional = |definition| match read.open_table(definition) {
    Ok(table) => Ok(Some(table)),
    Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
    Err(error) => Err(Error::from(error)),
  };
  let deletions = optional(legacy::DELETION)?;
  let bootstrap = optional(legacy::BOOTSTRAP)?;
  let old_receipts = optional(RECEIPT.definition)?;

  // Source numbers, in source order: every source a deletion lists or a marker names.
  let mut sources = BTreeSet::<SourceId>::new();
  if let Some(table) = &deletions {
    for row in table.iter()? {
      sources.extend(decode::<DeletionHead>(row?.1.value())?.sources);
    }
  }
  if let Some(table) = &bootstrap {
    for row in table.iter()? {
      let (key, value) = row?;
      if decode::<bool>(value.value())? {
        sources.insert(decode(key.value())?);
      }
    }
  }
  if sources.len() >= usize::from(u16::MAX) {
    return Err(Error::Encoding);
  }
  let numbers: BTreeMap<SourceId, u16> = sources.into_iter().zip(1..).collect();

  let new = MetaDb::create(to)?;
  let db = &new.0;
  let mut migration = Migration::default();
  let mut expected = Counts {
    sources: numbers.len() as u64,
    ..Counts::default()
  };

  // The header, the identity and the numbers.
  write(db, |tx| {
    tx.open_table(HEADER)?.insert("last_batch", last_batch)?;
    if let Some(identity) = &identity {
      tx.open_table(IDENTITY)?
        .insert("store", identity.as_str())?;
    }
    let mut table = tx.open_table(SOURCE_NO)?;
    for (source, number) in &numbers {
      table.insert(source.expose().as_str(), *number)?;
    }
    Ok(())
  })?;

  // Whether a `source_receipt` row is the receipt of a kind 5 event its source holds: it moves into
  // the `k5_seen` row.
  let moved = |key: &[u8], value: &[u8]| -> Result<bool, Error> {
    if decode::<Receipt>(value)?.kind != 5 {
      return Ok(false);
    }
    let Some(table) = &deletions else {
      return Ok(false);
    };
    let (id, source): (EventId, SourceId) = decode(key)?;
    Ok(match table.get(crate::encode(&id)?.as_slice())? {
      Some(row) => decode::<DeletionHead>(row.value())?
        .sources
        .contains(&source),
      None => false,
    })
  };

  // The JSON tables, byte for byte, but for the receipts that move.
  for definition in JSON_TABLES {
    let Some(table) = optional(definition)? else {
      expected.json.push((definition.name().to_owned(), 0));
      continue;
    };
    let mut rows = Vec::new();
    let mut copied = 0;
    for row in table.iter()? {
      let (key, value) = row?;
      if definition.name() == RECEIPT.definition.name() && moved(key.value(), value.value())? {
        continue;
      }
      rows.push((key.value().to_vec(), value.value().to_vec()));
      copied += 1;
      if rows.len() == CHUNK {
        insert_raw(db, definition, &mut rows)?;
      }
    }
    insert_raw(db, definition, &mut rows)?;
    expected.json.push((definition.name().to_owned(), copied));
  }

  // ID tombstones. Schema 1 keys are `["<id hex>","<signer hex>"]`, which sort like the binary
  // key, so this is written in key order too.
  if let Some(table) = optional(legacy::ID_TOMBSTONE)? {
    let mut rows = Vec::new();
    for row in table.iter()? {
      let (key, value) = row?;
      let (id, signer): IdKey = decode(key.value())?;
      rows.push((id_key(id, signer), decode::<u64>(value.value())?));
      expected.id_tombstones += 1;
      if rows.len() == CHUNK {
        insert_tombstones(db, &mut rows)?;
      }
    }
    insert_tombstones(db, &mut rows)?;
  }

  // Address tombstones (few): sorted by the binary key first.
  if let Some(table) = optional(legacy::ADDRESS_TOMBSTONE)? {
    let mut rows = BTreeMap::new();
    for row in table.iter()? {
      let (key, value) = row?;
      let (address, signer): AddressKey = decode(key.value())?;
      if address.pubkey() != signer {
        return Err(Error::Mismatch("address_tombstone_signer"));
      }
      rows.insert(address_key(&address), decode::<u64>(value.value())?);
    }
    expected.address_tombstones = rows.len() as u64;
    write(db, |tx| {
      let mut table = tx.open_table(TOMB_ADDR)?;
      for (key, cutoff) in &rows {
        table.insert(key.as_slice(), *cutoff)?;
      }
      Ok(())
    })?;
  }

  // One `k5_seen` row per stored kind 5 event and source, with that source's receipt of it.
  if let Some(table) = &deletions {
    let mut rows = Vec::<([u8; crate::keys::K5_KEY], [u8; RECEIPT_BYTES])>::new();
    for row in table.iter()? {
      let (key, value) = row?;
      let id: EventId = decode(key.value())?;
      let head: DeletionHead = decode(value.value())?;
      migration.deletions += 1;
      for source in &head.sources {
        let receipt = match &old_receipts {
          Some(receipts) => receipts
            .get(crate::encode(&(id, source.clone()))?.as_slice())?
            .map(|value| decode::<Receipt>(value.value()))
            .transpose()?,
          None => None,
        };
        let receipt = receipt.map_or_else(Kind5Receipt::default, |receipt| {
          migration.kind5_receipts_moved += 1;
          Kind5Receipt {
            generation: receipt.generation,
            acquisition_started_at: receipt.acquisition_started_at,
            relay_backfill: receipt.relay_backfill,
          }
        });
        rows.push((
          k5_key(numbers[source], head.event.created_at, id),
          receipt.encode(),
        ));
      }
    }
    rows.sort_unstable();
    expected.kind5 = rows.len() as u64;
    for chunk in rows.chunks(CHUNK) {
      write(db, |tx| {
        let mut table = tx.open_table(K5_SEEN)?;
        for (key, value) in chunk {
          table.insert(key.as_slice(), value.as_slice())?;
        }
        Ok(())
      })?;
    }
  }

  // Finished histories.
  if let Some(table) = &bootstrap {
    write(db, |tx| {
      let mut history = tx.open_table(K5_HISTORY)?;
      for row in table.iter()? {
        let (key, value) = row?;
        if decode::<bool>(value.value())? {
          let source: SourceId = decode(key.value())?;
          let done = Kind5History {
            low: None,
            done: true,
          };
          history.insert(numbers[&source], done.encode().as_slice())?;
          expected.histories_done += 1;
        }
      }
      Ok(())
    })?;
  }

  // The exclusion index: one row for every receipt (left in `source_receipt`) of an excluded
  // event, written in key order. A source that only has such receipts gets the next free number,
  // in source ID order.
  write(db, |tx| {
    let ids = tx
      .open_table(crate::EXCLUSION.definition)?
      .iter()?
      .map(|row| decode::<EventId>(row?.0.value()))
      .collect::<Result<Vec<_>, Error>>()?;
    let mut rows = Vec::new();
    {
      let receipts = tx.open_table(RECEIPT.definition)?;
      for id in ids {
        for (source, receipt) in crate::receipts_of(&receipts, id)? {
          rows.push((source, receipt.created_at, id, receipt.kind));
        }
      }
    }
    let mut apply = crate::Apply::new(tx, last_batch);
    let mut sources: BTreeSet<SourceId> = numbers.keys().cloned().collect();
    sources.extend(rows.iter().map(|(source, ..)| source.clone()));
    let mut keys = BTreeMap::new();
    for source in &sources {
      keys.insert(source, apply.source(source, true)?.ok_or(Error::Encoding)?);
    }
    let mut keyed: Vec<_> = rows
      .iter()
      .map(|(source, created_at, id, kind)| (keys[source], *created_at, *id, *kind, source))
      .collect();
    keyed.sort_unstable_by_key(|&(number, created_at, id, ..)| (number, created_at, id));
    for (_, created_at, id, kind, source) in keyed {
      apply.index(source, created_at, id, kind)?;
      expected.exclusion_index += 1;
    }
    expected.sources = sources.len() as u64;
    apply.finish()
  })?;

  // Check the new file against the old one, row by row.
  let snapshot = new.read()?;
  let counts = snapshot.counts()?;
  if counts != expected {
    return Err(Error::Mismatch("counts"));
  }
  if snapshot.identity()? != identity || snapshot.last_batch()? != last_batch {
    return Err(Error::Mismatch("header"));
  }
  if let Some(table) = optional(legacy::ID_TOMBSTONE)? {
    for (old, new) in table.iter()?.zip(snapshot.id_tombstones()?) {
      let (key, value) = old?;
      let (id, signer): IdKey = decode(key.value())?;
      if new? != (id, signer, decode::<u64>(value.value())?) {
        return Err(Error::Mismatch("tomb_id"));
      }
    }
  }
  if let Some(table) = optional(legacy::ADDRESS_TOMBSTONE)? {
    for row in table.iter()? {
      let (key, value) = row?;
      let (address, signer): (Address, Pubkey) = decode(key.value())?;
      if snapshot.address_tombstone(&address, signer)? != Some(decode(value.value())?) {
        return Err(Error::Mismatch("tomb_addr"));
      }
    }
  }
  if let Some(table) = &deletions {
    for row in table.iter()? {
      let (key, value) = row?;
      let id: EventId = decode(key.value())?;
      let head: DeletionHead = decode(value.value())?;
      for source in &head.sources {
        if snapshot.kind5(source, head.event.created_at, id)?.is_none() {
          return Err(Error::Mismatch("k5_seen"));
        }
      }
    }
  }
  for definition in JSON_TABLES {
    let Some(table) = optional(definition)? else {
      continue;
    };
    let copy = snapshot.0.open_table(definition)?;
    for row in table.iter()? {
      let (key, value) = row?;
      let moved =
        definition.name() == RECEIPT.definition.name() && moved(key.value(), value.value())?;
      let stored = copy.get(key.value())?;
      if moved != stored.is_none() || stored.is_some_and(|stored| stored.value() != value.value()) {
        return Err(Error::Mismatch("json"));
      }
    }
  }
  snapshot.verify_exclusion_index()?;
  drop(snapshot);
  migration.counts = counts;
  new.close()?;
  Ok(migration)
}

/// One durable write transaction.
fn write(
  db: &Database,
  body: impl FnOnce(&redb::WriteTransaction) -> Result<(), Error>,
) -> Result<(), Error> {
  let mut tx = db.begin_write()?;
  tx.set_durability(Durability::Immediate)?;
  body(&tx)?;
  tx.commit()?;
  Ok(())
}

fn insert_raw(
  db: &Database,
  definition: redb::TableDefinition<&[u8], &[u8]>,
  rows: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), Error> {
  write(db, |tx| {
    let mut table = tx.open_table(definition)?;
    for (key, value) in rows.drain(..) {
      table.insert(key.as_slice(), value.as_slice())?;
    }
    Ok(())
  })
}

fn insert_tombstones(db: &Database, rows: &mut Vec<([u8; 64], u64)>) -> Result<(), Error> {
  write(db, |tx| {
    let mut table = tx.open_table(TOMB_ID)?;
    for (key, cutoff) in rows.drain(..) {
      table.insert(key.as_slice(), cutoff)?;
    }
    Ok(())
  })
}
