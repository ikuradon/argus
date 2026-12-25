//! The ingest metadata store (`meta.redb`).
//!
//! Schema 2 (docs/history/schema2.md) keeps a kind 5 event as facts about its targets and as the set of
//! kind 5 IDs each source holds, in fixed binary keys:
//!
//! * `tomb_id`: target ID + signer -> cutoff (the latest `created_at` of a deletion of it);
//! * `tomb_addr`: kind + pubkey + `d` -> cutoff;
//! * `k5_seen`: source number + `created_at` + kind 5 ID -> the last receipt of it, so the local
//!   set of a reconciliation window is a range read in the order NEG wants;
//! * `k5_history`: source number -> the history cursor and whether the history is done;
//! * `source_no`: source ID -> its number;
//! * `excl_seen`: source number + `created_at` + ID -> kind, one row for every `source_receipt` row
//!   of an excluded event, so the exclusions of a reconciliation window are a range read too. It is
//!   an index: kept in step by every write of `exclusion` and `source_receipt` (one function for
//!   every lane), built by `meta-migrate`, and checked against both tables by the full check.
//!
//! * `vanished`: pubkey -> cutoff (`created_at` of its latest honoured request to vanish, NIP-62) and
//!   whether the rows that name that pubkey were dropped since. Written first by the first such
//!   request, so a file without one has no such table and an earlier release reads it as before.
//!
//! The kind 5 events themselves are not stored. Every other table keeps its schema 1 form.

mod cache;
mod keys;
pub mod legacy;
mod migrate;

use std::{
  cell::Cell,
  collections::{BTreeMap, BTreeSet},
  fs::{self, File, OpenOptions},
  marker::PhantomData,
  os::{fd::AsRawFd, unix::fs::MetadataExt},
  panic::{AssertUnwindSafe, catch_unwind},
  path::Path,
};

use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::{Rejection, SourceId, SourcePosition};
use argus_rules::{Exclusion, Invalid, MetaOp, Operation, Removal, Replacement};
pub use cache::{cache_bytes, memory_limit};
pub use keys::{Kind5History, Kind5Receipt};
use keys::{
  address_key, decode_address_key, decode_id_key, decode_k5_key, id_key, k5_bounds, k5_key,
};
pub use migrate::{Migration, migrate};
use redb::{
  Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
  TableDefinition, TableHandle, WriteTransaction,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const SCHEMA_VERSION: u64 = 2;
const HEADER: TableDefinition<&str, u64> = TableDefinition::new("header");
const IDENTITY: TableDefinition<&str, &str> = TableDefinition::new("identity");
const JOURNAL: TableDefinition<u64, &[u8]> = TableDefinition::new("journal");
const TOMB_ID: TableDefinition<&[u8], u64> = TableDefinition::new("tomb_id");
const TOMB_ADDR: TableDefinition<&[u8], u64> = TableDefinition::new("tomb_addr");
const K5_SEEN: TableDefinition<&[u8], &[u8]> = TableDefinition::new("k5_seen");
const K5_HISTORY: TableDefinition<u16, &[u8]> = TableDefinition::new("k5_history");
const SOURCE_NO: TableDefinition<&str, u16> = TableDefinition::new("source_no");
const EXCL_SEEN: TableDefinition<&[u8], &[u8]> = TableDefinition::new("excl_seen");
const VANISHED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("vanished");
const REPLACEMENT: JsonTable<Address, Replacement> = JsonTable::new("replacement");
const POSITION: JsonTable<SourceId, SourcePosition> = JsonTable::new("source_position");
const EXCLUSION: JsonTable<EventId, Exclusion> = JsonTable::new("exclusion");
const DENIED_AUTHOR: JsonTable<EventId, Pubkey> = JsonTable::new("denied_author");
const INVALID: JsonTable<(EventId, SourceId), Invalid> = JsonTable::new("invalid");
const RECEIPT: JsonTable<(EventId, SourceId), Receipt> = JsonTable::new("source_receipt");
const REMOVAL: JsonTable<(EventId, SourceId), Removal> = JsonTable::new("source_removal");

/// The JSON tables, unchanged since schema 1 (`meta-migrate` copies them byte for byte).
const JSON_TABLES: [TableDefinition<'static, &'static [u8], &'static [u8]>; 7] = [
  REPLACEMENT.definition,
  POSITION.definition,
  EXCLUSION.definition,
  DENIED_AUTHOR.definition,
  INVALID.definition,
  RECEIPT.definition,
  REMOVAL.definition,
];

/// The receipt of an event from a source (`source_receipt`). The receipt of a kind 5 event that
/// the source holds is kept in its `k5_seen` row instead ([`Kind5Receipt`]).
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Receipt {
  pub kind: u16,
  pub created_at: u64,
  pub generation: u64,
  #[serde(default)]
  pub acquisition_started_at: Option<u64>,
  #[serde(default)]
  pub relay_backfill: bool,
}

/// How many rows a cancellable scan reads between two polls of its stop condition.
const STOP_POLL_ROWS: usize = 256;

/// How many tombstones a batch buffers before it writes them in key order. Bounds the memory of a
/// restore, which applies every exported tombstone in one transaction.
const TOMBSTONE_FLUSH: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("cannot create metadata file")]
  Create(#[from] std::io::Error),
  #[error("cannot open redb metadata")]
  Database(#[from] redb::DatabaseError),
  #[error("cannot begin metadata transaction")]
  Transaction(#[from] redb::TransactionError),
  #[error("cannot open metadata table")]
  Table(#[from] redb::TableError),
  #[error("metadata storage failure")]
  Storage(#[from] redb::StorageError),
  #[error("cannot set durable metadata transaction")]
  Durability(#[from] redb::SetDurabilityError),
  #[error("cannot commit metadata transaction")]
  Commit(#[from] redb::CommitError),
  #[error("unsupported metadata schema version {0:?}")]
  Version(Option<u64>),
  #[error("metadata file is open in another process")]
  InUse,
  #[error("metadata file was not closed cleanly and needs a repair")]
  NeedsRepair,
  #[error("metadata integrity check found corruption")]
  Corrupt,
  #[error("metadata file is not a plain single-link regular file")]
  Unusual,
  #[error("metadata path no longer names the file that was validated")]
  Replaced,
  #[error("invalid metadata encoding")]
  Encoding,
  #[error("journal batch conflicts with the durable position")]
  BatchConflict,
  #[error("metadata journal holds a batch that was not applied; start and stop ingest once")]
  Pending,
  #[error("migrated metadata does not match the original ({0})")]
  Mismatch(&'static str),
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct BatchRecord {
  pub number: u64,
  /// Maximum index sequence in the index commit preceding this record.
  pub base_seq: u64,
  pub operations: Vec<Operation>,
}

/// Run a step that reads a possibly damaged file. redb can panic instead of returning an error on
/// a damaged allocator or page; that is corruption too, and must not take the process down.
fn guarded<T>(step: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
  catch_unwind(AssertUnwindSafe(step)).unwrap_or(Err(Error::Corrupt))
}

/// What a path names compared with a pinned file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Named {
  /// The same file, still as a start may use it.
  Same,
  /// Another file, or nothing.
  Replaced,
  /// The same file, but no longer a plain single-link regular file (a hard link was added).
  Unusual,
}

/// A metadata file held open by descriptor. Every check and every open goes through the held file,
/// never through the path again, so what was validated is what is opened. A path can change
/// between two steps (a replacement, a symlink, a hard link); `named_by` tells whether the path
/// still names the held file once the steps are done.
///
/// `strict` refuses anything but a regular file with one link and never follows a symlink (the
/// fast start and the full check, whose record names an inode). A non-strict pin follows a
/// symlink, as the copy-and-check start always did.
pub struct PinnedFile {
  file: File,
  dev: u64,
  ino: u64,
  strict: bool,
}

impl PinnedFile {
  pub fn open(path: impl AsRef<Path>, strict: bool) -> Result<Self, Error> {
    let path = path.as_ref();
    let plain = |stat: &fs::Metadata| stat.file_type().is_file() && stat.nlink() == 1;
    let before = if strict {
      let stat = fs::symlink_metadata(path)?;
      if !plain(&stat) {
        return Err(Error::Unusual);
      }
      Some((stat.dev(), stat.ino()))
    } else {
      None
    };
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let stat = file.metadata()?;
    if !stat.file_type().is_file() || (strict && !plain(&stat)) {
      return Err(Error::Unusual);
    }
    if let Some(before) = before {
      // The path was a plain file when we looked and must be the file we hold now.
      let after = fs::symlink_metadata(path)?;
      if before != (stat.dev(), stat.ino()) || (after.dev(), after.ino()) != before {
        return Err(Error::Replaced);
      }
    }
    Ok(Self {
      file,
      dev: stat.dev(),
      ino: stat.ino(),
      strict,
    })
  }

  pub fn inode(&self) -> u64 {
    self.ino
  }

  /// The inode when the held file is a regular file with one link: the only kind a check record
  /// can vouch for.
  pub fn plain_inode(&self) -> Option<u64> {
    let stat = self.file.metadata().ok()?;
    (stat.file_type().is_file() && stat.nlink() == 1).then_some(self.ino)
  }

  pub fn len(&self) -> std::io::Result<u64> {
    Ok(self.file.metadata()?.len())
  }

  pub fn is_empty(&self) -> std::io::Result<bool> {
    Ok(self.len()? == 0)
  }

  /// Whether the held file has more than one link now (a hard link was added). A file that was
  /// replaced and unlinked has none, which is not a link.
  pub fn has_extra_links(&self) -> bool {
    self.file.metadata().is_ok_and(|stat| stat.nlink() > 1)
  }

  /// Whether `path` still names the held file.
  pub fn named_by(&self, path: impl AsRef<Path>) -> Named {
    let stat = if self.strict {
      fs::symlink_metadata(path)
    } else {
      fs::metadata(path)
    };
    let Ok(stat) = stat else {
      return Named::Replaced;
    };
    if (stat.dev(), stat.ino()) != (self.dev, self.ino) {
      Named::Replaced
    } else if self.strict && !(stat.file_type().is_file() && stat.nlink() == 1) {
      Named::Unusual
    } else {
      Named::Same
    }
  }

  /// A new open file description of the held file. It is opened through the descriptor, not the
  /// path, so it cannot name another file.
  fn reopen(&self, write: bool) -> Result<File, Error> {
    let link = format!("/proc/self/fd/{}", self.file.as_raw_fd());
    let file = OpenOptions::new().read(true).write(write).open(link)?;
    let stat = file.metadata()?;
    if (stat.dev(), stat.ino()) != (self.dev, self.ino) {
      return Err(Error::Replaced);
    }
    Ok(file)
  }

  /// A read handle at offset 0 of the held file, for copying it.
  pub fn reader(&self) -> Result<File, Error> {
    self.reopen(false)
  }

  /// A read-only snapshot of the held file, taken without writing anything (not even the header).
  /// `Ok(None)` means the file was not closed cleanly.
  pub fn snapshot(&self) -> Result<Option<Snapshot>, Error> {
    guarded(|| self.snapshot_unguarded())
  }

  fn snapshot_unguarded(&self) -> Result<Option<Snapshot>, Error> {
    let backend = redb::backends::FileBackend::new(self.reopen(false)?)?;
    let db = match builder().open_read_only_with_backend(backend) {
      Ok(db) => db,
      Err(redb::DatabaseError::RepairAborted) => return Ok(None),
      Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Err(Error::InUse),
      Err(error) => return Err(error.into()),
    };
    let tx = db.begin_read()?;
    let version = tx
      .open_table(HEADER)?
      .get("schema_version")?
      .map(|value| value.value());
    if version != Some(SCHEMA_VERSION) {
      return Err(Error::Version(version));
    }
    Ok(Some(Snapshot(tx)))
  }
}

pub struct MetaDb(Database);

/// A redb builder with this process's cache size ([`cache_bytes`]).
fn builder() -> redb::Builder {
  let mut builder = Database::builder();
  builder.set_cache_size(cache_bytes());
  builder
}

impl MetaDb {
  /// Explicit bootstrap. An existing file is opened using `open`.
  pub fn create(path: impl AsRef<Path>) -> Result<Self, Error> {
    let file = OpenOptions::new()
      .read(true)
      .write(true)
      .create_new(true)
      .open(path)?;
    let db = builder().create_with_backend(redb::backends::FileBackend::new(file)?)?;
    let mut tx = db.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    {
      let mut header = tx.open_table(HEADER)?;
      header.insert("schema_version", SCHEMA_VERSION)?;
      header.insert("last_batch", 0)?;
    }
    tx.open_table(JOURNAL)?;
    tx.open_table(IDENTITY)?;
    create_tables(&tx)?;
    tx.commit()?;
    Ok(Self(db))
  }

  pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
    Self::from_database(builder().open(path)?)
  }

  /// Open the held file like `open`, reporting a repair. redb repairs a file that was not closed
  /// cleanly (a kill, a crash or a power loss) by scanning all of it. It calls `on_repair` with the
  /// repair progress in `[0.0, 1.0)` when the repair starts and at each of its later stages, on the
  /// calling thread. The callback is never called when no repair is needed.
  pub fn open_pinned_observed(
    file: &PinnedFile,
    on_repair: impl Fn(f64) + 'static,
  ) -> Result<Self, Error> {
    guarded(|| {
      let mut builder = builder();
      builder.set_repair_callback(move |session| on_repair(session.progress()));
      Self::from_database(builder.create_with_backend(Self::writable(file)?)?)
    })
  }

  /// Open a held file that is believed to be cleanly closed and never repair it. If redb finds
  /// that it would have to repair (the file was not closed cleanly after all) the open fails with
  /// `Error::NeedsRepair` before anything is repaired.
  pub fn open_pinned_without_repair(file: &PinnedFile) -> Result<Self, Error> {
    guarded(|| {
      let mut builder = builder();
      builder.set_repair_callback(|session| session.abort());
      match builder.create_with_backend(Self::writable(file)?) {
        Ok(db) => Self::from_database(db),
        Err(redb::DatabaseError::RepairAborted) => Err(Error::NeedsRepair),
        Err(error) => Err(error.into()),
      }
    })
  }

  fn writable(file: &PinnedFile) -> Result<redb::backends::FileBackend, Error> {
    // `create_with_backend` would initialize an empty file; a metadata file is never empty.
    if file.is_empty()? {
      return Err(Error::Version(None));
    }
    Ok(redb::backends::FileBackend::new(file.reopen(true)?)?)
  }

  /// Whether the file was closed cleanly, found without writing anything: redb opens a file that
  /// needs a repair read-only only by refusing it. `Ok(false)` means "not cleanly closed"; an error
  /// means the answer could not be established (a damaged header, a lock, a permission), which
  /// callers must treat as "not proven clean".
  pub fn cleanly_closed(path: impl AsRef<Path>) -> Result<bool, Error> {
    guarded(|| match builder().open_read_only(path) {
      Ok(db) => {
        db.close().map_err(Error::Database)?;
        Ok(true)
      }
      Err(redb::DatabaseError::RepairAborted) => Ok(false),
      Err(redb::DatabaseError::DatabaseAlreadyOpen) => Err(Error::InUse),
      Err(error) => Err(error.into()),
    })
  }

  /// The schema version of a cleanly closed file, read without writing anything. `Ok(None)` when
  /// the file has no header (not a metadata file).
  pub fn schema_version(path: impl AsRef<Path>) -> Result<Option<u64>, Error> {
    guarded(|| {
      let db = match builder().open_read_only(path) {
        Ok(db) => db,
        Err(redb::DatabaseError::RepairAborted) => return Err(Error::NeedsRepair),
        Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Err(Error::InUse),
        Err(error) => return Err(error.into()),
      };
      let version = {
        let tx = db.begin_read()?;
        match tx.open_table(HEADER) {
          Ok(header) => header.get("schema_version")?.map(|value| value.value()),
          Err(redb::TableError::TableDoesNotExist(_)) => None,
          Err(error) => return Err(error.into()),
        }
      };
      db.close()?;
      Ok(version)
    })
  }

  /// Close the file cleanly so that the next open does not have to repair it. Dropping a
  /// `MetaDb` does the same but ignores a failure.
  pub fn close(self) -> Result<(), Error> {
    Ok(self.0.close()?)
  }

  /// Validate an isolated copy. redb may repair a database or rewrite its
  /// allocator metadata even when the caller only intends to inspect it.
  ///
  /// A damaged file can make redb panic instead of returning an error; that is corruption too, so
  /// it is reported as `Error::Corrupt` and never takes the caller down with it.
  pub fn validate_copy(file: File) -> Result<Self, Error> {
    guarded(|| {
      let db = builder()
        .set_check_integrity_on_open(true)
        .create_with_backend(redb::backends::FileBackend::new(file)?)?;
      let db = Self::from_database(db)?;
      db.verify_tables()?;
      Ok(db)
    })
  }

  fn from_database(db: Database) -> Result<Self, Error> {
    {
      let tx = db.begin_read()?;
      let header = tx.open_table(HEADER)?;
      let version = header.get("schema_version")?.map(|v| v.value());
      match version {
        Some(SCHEMA_VERSION) => (),
        // Schema 1 is migrated offline by `argus meta-migrate` (`migrate`), never on open.
        _ => return Err(Error::Version(version)),
      }
    }
    Ok(Self(db))
  }

  pub fn verify(&mut self) -> Result<(), Error> {
    if !self.0.check_integrity()? {
      return Err(Error::Corrupt);
    }
    self.verify_tables()
  }

  fn verify_tables(&self) -> Result<(), Error> {
    let tx = self.0.begin_read()?;
    tx.open_table(TOMB_ID)?;
    tx.open_table(TOMB_ADDR)?;
    tx.open_table(K5_SEEN)?;
    tx.open_table(K5_HISTORY)?;
    tx.open_table(SOURCE_NO)?;
    tx.open_table(EXCL_SEEN)?;
    for table in JSON_TABLES {
      tx.open_table(table)?;
    }
    let snapshot = Snapshot(tx);
    snapshot.vanished()?;
    snapshot.verify_exclusion_index()
  }

  pub fn read(&self) -> Result<Snapshot, Error> {
    Ok(Snapshot(self.0.begin_read()?))
  }

  /// Initialize a fresh store before making it visible to ingest.
  pub fn initialize(
    &self,
    identity: &str,
    batch: u64,
    operations: impl IntoIterator<Item = Result<MetaOp, Error>>,
  ) -> Result<(), Error> {
    let mut tx = self.0.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    {
      let mut ids = tx.open_table(IDENTITY)?;
      let mut header = tx.open_table(HEADER)?;
      if ids.get("store")?.is_some()
        || header.get("last_batch")?.ok_or(Error::Encoding)?.value() != 0
      {
        return Err(Error::BatchConflict);
      }
      ids.insert("store", identity)?;
      header.insert("last_batch", batch)?;
    }
    let mut apply = Apply::new(&tx, batch);
    for op in operations {
      apply.op(&op?)?;
    }
    apply.finish()?;
    tx.commit()?;
    Ok(())
  }

  /// Record index ops and update the metadata in one durable transaction.
  /// A byte-identical retry of a pending batch is harmless.
  pub fn record(&self, batch: &BatchRecord) -> Result<(), Error> {
    let data = encode(batch)?;
    let mut tx = self.0.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    {
      let mut header = tx.open_table(HEADER)?;
      let mut journal = tx.open_table(JOURNAL)?;
      if let Some(stored) = journal.get(batch.number)? {
        return if stored.value() == data {
          Ok(())
        } else {
          Err(Error::BatchConflict)
        };
      }
      let last = header.get("last_batch")?.ok_or(Error::Encoding)?.value();
      if last.checked_add(1) != Some(batch.number) {
        return Err(Error::BatchConflict);
      }
      journal.insert(batch.number, data.as_slice())?;
      header.insert("last_batch", batch.number)?;
    }
    let mut apply = Apply::new(&tx, batch.number);
    for op in &batch.operations {
      if let Operation::Meta(op) = op {
        apply.op(op)?;
      }
    }
    apply.finish()?;
    tx.commit()?;
    Ok(())
  }

  /// Call with the index's committed batch number after recovering/publishing.
  pub fn prune_through(&self, committed: u64) -> Result<(), Error> {
    let mut tx = self.0.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    {
      let header = tx.open_table(HEADER)?;
      let last = header.get("last_batch")?.ok_or(Error::Encoding)?.value();
      if committed > last {
        return Err(Error::BatchConflict);
      }
    }
    tx.open_table(JOURNAL)?
      .retain_in(..=committed, |_, _| false)?;
    tx.commit()?;
    Ok(())
  }

  /// Drop the expired invalid and removal records, and every `invalid` row of reason `id`: only the
  /// earlier rule wrote one (docs/history/invalid-rule.md), so this is its one-time cleanup, and a no-op
  /// afterwards. `stop` is polled every [`STOP_POLL_ROWS`] rows of the two tables; `Ok(false)` means
  /// it asked to give up, and then nothing is dropped.
  pub fn prune_expired(&self, now: u64, stop: &dyn Fn() -> bool) -> Result<bool, Error> {
    let mut tx = self.0.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    let mut walked = 0;
    let complete = INVALID.retain_live(&tx, &mut walked, stop, |v: Invalid| {
      v.until > now && v.reason != Rejection::Id
    })?
      && REMOVAL.retain_live(&tx, &mut walked, stop, |v: Removal| v.until > now)?;
    if !complete {
      tx.abort()?;
      return Ok(false);
    }
    tx.commit()?;
    Ok(true)
  }

  /// Drop the rows that name an author who vanished and are not needed any more: tombstones and
  /// replacement winners up to the cutoff (the cutoff itself refuses those events now). The
  /// tables are keyed by target, so this reads both once, for every request since the last run.
  /// Not journaled: a restore finds the cutoffs in the export and does it again. `Ok(None)` means
  /// `stop` asked to give up and nothing was dropped.
  pub fn purge_vanished(&self, stop: &dyn Fn() -> bool) -> Result<Option<u64>, Error> {
    let snapshot = self.read()?;
    let due: BTreeMap<Pubkey, u64> = snapshot
      .vanished()?
      .into_iter()
      .filter(|(_, (_, purged))| !purged)
      .map(|(pubkey, (cutoff, _))| (pubkey, cutoff))
      .collect();
    if due.is_empty() {
      return Ok(Some(0));
    }
    let covers = |pubkey: &Pubkey, at: u64| due.get(pubkey).is_some_and(|cutoff| at <= *cutoff);
    let mut rows = 0usize;
    let mut stopped = || {
      rows += 1;
      (rows - 1).is_multiple_of(STOP_POLL_ROWS) && stop()
    };
    let (mut ids, mut addresses, mut winners) = (Vec::new(), Vec::new(), Vec::new());
    for row in snapshot.id_tombstones()? {
      if stopped() {
        return Ok(None);
      }
      let (id, signer, cutoff) = row?;
      // A target may be dated a little after its deletion, and then the cutoff does not keep it out.
      if covers(
        &signer,
        cutoff.saturating_add(argus_proto::FUTURE_TOLERANCE_SECONDS),
      ) {
        ids.push(id_key(id, signer));
      }
    }
    for row in snapshot.address_tombstones()? {
      if stopped() {
        return Ok(None);
      }
      let (address, cutoff) = row?;
      if covers(&address.pubkey(), cutoff) {
        addresses.push(address_key(&address));
      }
    }
    for row in REPLACEMENT.scan(&snapshot.0)? {
      if stopped() {
        return Ok(None);
      }
      let (address, winner) = row?;
      if covers(&address.pubkey(), winner.created_at) {
        winners.push(address);
      }
    }
    drop(snapshot);
    let dropped = (ids.len() + addresses.len() + winners.len()) as u64;
    let mut tx = self.0.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    {
      let mut table = tx.open_table(TOMB_ID)?;
      for key in ids {
        table.remove(key.as_slice())?;
      }
      let mut table = tx.open_table(TOMB_ADDR)?;
      for key in addresses {
        table.remove(key.as_slice())?;
      }
      let mut table = tx.open_table(VANISHED)?;
      for (pubkey, cutoff) in due {
        table.insert(
          pubkey.as_bytes().as_slice(),
          encode_vanished(cutoff, true).as_slice(),
        )?;
      }
    }
    for address in winners {
      REPLACEMENT.set(&tx, &address, None)?;
    }
    tx.commit()?;
    Ok(Some(dropped))
  }
}

/// A `vanished` row: the cutoff (8) and whether [`MetaDb::purge_vanished`] ran for it (1).
fn encode_vanished(cutoff: u64, purged: bool) -> [u8; 9] {
  let mut value = [0; 9];
  value[..8].copy_from_slice(&cutoff.to_be_bytes());
  value[8] = u8::from(purged);
  value
}

fn decode_vanished(value: &[u8]) -> Result<(u64, bool), Error> {
  let value: &[u8; 9] = value.try_into().map_err(|_| Error::Encoding)?;
  if value[8] > 1 {
    return Err(Error::Encoding);
  }
  Ok((
    u64::from_be_bytes(value[..8].try_into().expect("8 bytes")),
    value[8] == 1,
  ))
}

fn create_tables(tx: &WriteTransaction) -> Result<(), Error> {
  tx.open_table(TOMB_ID)?;
  tx.open_table(TOMB_ADDR)?;
  tx.open_table(K5_SEEN)?;
  tx.open_table(K5_HISTORY)?;
  tx.open_table(SOURCE_NO)?;
  tx.open_table(EXCL_SEEN)?;
  for table in JSON_TABLES {
    tx.open_table(table)?;
  }
  Ok(())
}

/// Apply the metadata operations of one batch: one function for every lane. Tombstones are
/// buffered and written in key order at the end (each B-tree leaf is visited once); a put-max does
/// not depend on the order, and nothing else in a batch reads a tombstone table.
struct Apply<'tx> {
  tx: &'tx WriteTransaction,
  generation: u64,
  sources: BTreeMap<SourceId, u16>,
  ids: BTreeMap<[u8; 64], u64>,
  addresses: BTreeMap<Vec<u8>, u64>,
  kind5: Option<redb::Table<'tx, &'static [u8], &'static [u8]>>,
}

impl<'tx> Apply<'tx> {
  fn new(tx: &'tx WriteTransaction, generation: u64) -> Self {
    Self {
      tx,
      generation,
      sources: BTreeMap::new(),
      ids: BTreeMap::new(),
      addresses: BTreeMap::new(),
      kind5: None,
    }
  }

  /// The number of `source`, assigned on first use when `assign`.
  fn source(&mut self, source: &SourceId, assign: bool) -> Result<Option<u16>, Error> {
    if let Some(number) = self.sources.get(source) {
      return Ok(Some(*number));
    }
    let mut table = self.tx.open_table(SOURCE_NO)?;
    let stored = table.get(source.expose().as_str())?.map(|v| v.value());
    let number = match stored {
      Some(number) => number,
      None if assign => {
        let mut next = 1u16;
        for entry in table.iter()? {
          next = next.max(entry?.1.value().checked_add(1).ok_or(Error::Encoding)?);
        }
        table.insert(source.expose().as_str(), next)?;
        next
      }
      None => return Ok(None),
    };
    self.sources.insert(source.clone(), number);
    Ok(Some(number))
  }

  fn kind5_table(&mut self) -> Result<&mut redb::Table<'tx, &'static [u8], &'static [u8]>, Error> {
    if self.kind5.is_none() {
      self.kind5 = Some(self.tx.open_table(K5_SEEN)?);
    }
    Ok(self.kind5.as_mut().expect("opened above"))
  }

  fn history(
    &mut self,
    source: &SourceId,
    update: impl FnOnce(&mut Kind5History),
  ) -> Result<(), Error> {
    let number = self.source(source, true)?.ok_or(Error::Encoding)?;
    let mut table = self.tx.open_table(K5_HISTORY)?;
    let mut history = table
      .get(number)?
      .map(|value| Kind5History::decode(value.value()))
      .transpose()?
      .unwrap_or_default();
    update(&mut history);
    table.insert(number, history.encode().as_slice())?;
    Ok(())
  }

  fn op(&mut self, op: &MetaOp) -> Result<(), Error> {
    match op {
      MetaOp::IdTombstone {
        id,
        signer,
        created_at,
      } => {
        let cutoff = self.ids.entry(id_key(*id, *signer)).or_insert(0);
        *cutoff = (*cutoff).max(*created_at);
        if self.ids.len() >= TOMBSTONE_FLUSH {
          self.flush()?;
        }
      }
      MetaOp::AddressTombstone {
        address,
        signer,
        created_at,
      } => {
        // The rules record only a signer's own addresses; the key holds that pubkey once.
        if address.pubkey() != *signer {
          return Err(Error::Encoding);
        }
        let cutoff = self.addresses.entry(address_key(address)).or_insert(0);
        *cutoff = (*cutoff).max(*created_at);
        if self.addresses.len() >= TOMBSTONE_FLUSH {
          self.flush()?;
        }
      }
      MetaOp::Kind5 {
        id,
        source,
        created_at,
        seen,
      } => {
        let Some(number) = self.source(source, *seen)? else {
          return Ok(());
        };
        let key = k5_key(number, *created_at, *id);
        let table = self.kind5_table()?;
        if !*seen {
          table.remove(key.as_slice())?;
        } else if table.get(key.as_slice())?.is_none() {
          table.insert(key.as_slice(), Kind5Receipt::default().encode().as_slice())?;
        }
      }
      MetaOp::Receipt {
        id,
        source,
        kind: 5,
        created_at,
        acquisition_started_at,
        relay_backfill,
      } => {
        // The receipt of a recorded kind 5 lives in its `k5_seen` row. One that was not recorded
        // (refused by a pending source removal, or rejected) keeps a `source_receipt` row, as in
        // schema 1: the exclusions of a reconciliation snapshot read it.
        let generation = self.generation;
        let previous = match self.source(source, false)? {
          Some(number) => {
            let key = k5_key(number, *created_at, *id);
            self
              .kind5_table()?
              .get(key.as_slice())?
              .map(|value| Kind5Receipt::decode(value.value()).map(|receipt| (key, receipt)))
              .transpose()?
          }
          None => None,
        };
        let Some((key, previous)) = previous else {
          return self.receipt(
            *id,
            source,
            5,
            *created_at,
            *acquisition_started_at,
            *relay_backfill,
          );
        };
        if *relay_backfill && previous.acquisition_started_at > *acquisition_started_at {
          return Ok(());
        }
        let receipt = Kind5Receipt {
          generation,
          acquisition_started_at: *acquisition_started_at,
          relay_backfill: *relay_backfill,
        };
        self
          .kind5_table()?
          .insert(key.as_slice(), receipt.encode().as_slice())?;
      }
      MetaOp::Bootstrap { source } => self.history(source, |history| history.done = true)?,
      MetaOp::History { source, low } => {
        self.history(source, |history| history.low = Some(*low))?
      }
      MetaOp::Replacement {
        address,
        replacement,
      } => {
        let key = encode(address)?;
        let mut table = self.tx.open_table(REPLACEMENT.definition)?;
        let current = table
          .get(key.as_slice())?
          .map(|value| decode::<Replacement>(value.value()))
          .transpose()?;
        if current.is_none_or(|current| replacement.wins_over(current)) {
          table.insert(key.as_slice(), encode(replacement)?.as_slice())?;
        }
      }
      MetaOp::Position { source, position } => POSITION.set(self.tx, source, Some(position))?,
      MetaOp::Exclusion { id, exclusion } => {
        if exclusion
          .as_ref()
          .is_none_or(|exclusion| exclusion.reason != argus_proto::ExclusionReason::Denied)
        {
          DENIED_AUTHOR.set(self.tx, id, None)?;
        }
        let had = self
          .tx
          .open_table(EXCLUSION.definition)?
          .get(encode(id)?.as_slice())?
          .is_some();
        EXCLUSION.set(self.tx, id, exclusion.as_ref())?;
        // The index holds the receipts of excluded events: they enter with the first exclusion and
        // leave with the last.
        if had != exclusion.is_some() {
          let receipts = receipts_of(&self.tx.open_table(RECEIPT.definition)?, *id)?;
          for (source, receipt) in receipts {
            if had {
              self.unindex(&source, receipt.created_at, *id)?;
            } else {
              self.index(&source, receipt.created_at, *id, receipt.kind)?;
            }
          }
        }
      }
      MetaOp::DeniedAuthor { id, author } => DENIED_AUTHOR.set(self.tx, id, Some(author))?,
      MetaOp::Vanish { pubkey, created_at } => {
        let mut table = self.tx.open_table(VANISHED)?;
        let old = table
          .get(pubkey.as_bytes().as_slice())?
          .map(|value| decode_vanished(value.value()))
          .transpose()?;
        if old.is_none_or(|(cutoff, _)| *created_at > cutoff) {
          table.insert(
            pubkey.as_bytes().as_slice(),
            encode_vanished(*created_at, false).as_slice(),
          )?;
        }
      }
      MetaOp::Spool { .. } | MetaOp::ScoreSpool { .. } => (),
      MetaOp::Invalid {
        id,
        source,
        invalid,
      } => INVALID.set(self.tx, &(*id, source.clone()), invalid.as_ref())?,
      MetaOp::Receipt {
        id,
        source,
        kind,
        created_at,
        acquisition_started_at,
        relay_backfill,
      } => self.receipt(
        *id,
        source,
        *kind,
        *created_at,
        *acquisition_started_at,
        *relay_backfill,
      )?,
      MetaOp::Removal {
        id,
        source,
        removal,
      } => {
        let key = (*id, source.clone());
        if removal.is_some() {
          let previous = self
            .tx
            .open_table(RECEIPT.definition)?
            .get(encode(&key)?.as_slice())?
            .map(|value| decode::<Receipt>(value.value()))
            .transpose()?;
          RECEIPT.set(self.tx, &key, None)?;
          if let Some(previous) = previous {
            self.unindex(source, previous.created_at, *id)?;
          }
        }
        REMOVAL.set(self.tx, &key, removal.as_ref())?
      }
    }
    Ok(())
  }

  /// A `source_receipt` row, as in schema 1.
  fn receipt(
    &mut self,
    id: EventId,
    source: &SourceId,
    kind: u16,
    created_at: u64,
    acquisition_started_at: Option<u64>,
    relay_backfill: bool,
  ) -> Result<(), Error> {
    let key = encode(&(id, source.clone()))?;
    let mut table = self.tx.open_table(RECEIPT.definition)?;
    let previous = table
      .get(key.as_slice())?
      .map(|value| decode::<Receipt>(value.value()))
      .transpose()?;
    if relay_backfill
      && previous.is_some_and(|previous| previous.acquisition_started_at > acquisition_started_at)
    {
      return Ok(());
    }
    let receipt = Receipt {
      kind,
      created_at,
      generation: self.generation,
      acquisition_started_at,
      relay_backfill,
    };
    table.insert(key.as_slice(), encode(&receipt)?.as_slice())?;
    drop(table);
    if self
      .tx
      .open_table(EXCLUSION.definition)?
      .get(encode(&id)?.as_slice())?
      .is_some()
    {
      if let Some(previous) = previous
        && previous.created_at != created_at
      {
        self.unindex(source, previous.created_at, id)?;
      }
      self.index(source, created_at, id, kind)?;
    }
    Ok(())
  }

  /// The `excl_seen` row of `source`'s receipt of the excluded event `id`.
  fn index(
    &mut self,
    source: &SourceId,
    created_at: u64,
    id: EventId,
    kind: u16,
  ) -> Result<(), Error> {
    let number = self.source(source, true)?.ok_or(Error::Encoding)?;
    self.tx.open_table(EXCL_SEEN)?.insert(
      k5_key(number, created_at, id).as_slice(),
      kind.to_be_bytes().as_slice(),
    )?;
    Ok(())
  }

  fn unindex(&mut self, source: &SourceId, created_at: u64, id: EventId) -> Result<(), Error> {
    if let Some(number) = self.source(source, false)? {
      self
        .tx
        .open_table(EXCL_SEEN)?
        .remove(k5_key(number, created_at, id).as_slice())?;
    }
    Ok(())
  }

  /// Write the buffered tombstones in key order.
  fn flush(&mut self) -> Result<(), Error> {
    for (definition, rows) in [
      (
        TOMB_ID,
        std::mem::take(&mut self.ids)
          .into_iter()
          .map(|(key, cutoff)| (key.to_vec(), cutoff))
          .collect::<Vec<_>>(),
      ),
      (
        TOMB_ADDR,
        std::mem::take(&mut self.addresses).into_iter().collect(),
      ),
    ] {
      if rows.is_empty() {
        continue;
      }
      let mut table = self.tx.open_table(definition)?;
      for (key, cutoff) in rows {
        if table
          .get(key.as_slice())?
          .is_none_or(|old| cutoff > old.value())
        {
          table.insert(key.as_slice(), cutoff)?;
        }
      }
    }
    Ok(())
  }

  fn finish(mut self) -> Result<(), Error> {
    self.flush()
  }
}

pub struct Snapshot(ReadTransaction);

/// A kind 5 event of one source's window: `(created_at, id, receipt)`.
pub type Kind5Item = (u64, EventId, Kind5Receipt);
/// A `k5_seen` row: `(source, created_at, id, receipt)`.
pub type Kind5Row = (SourceId, u64, EventId, Kind5Receipt);
/// The `k5_seen` rows of one source by ID: `id -> (created_at, receipt)`.
pub type Kind5ById = BTreeMap<EventId, (u64, Kind5Receipt)>;

/// Row counts of the schema 2 tables (`meta-migrate` verifies them).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Counts {
  pub id_tombstones: u64,
  pub address_tombstones: u64,
  pub kind5: u64,
  pub histories_done: u64,
  pub sources: u64,
  /// Rows of the `excl_seen` index.
  pub exclusion_index: u64,
  /// Rows of each JSON table, in [`JSON_TABLES`] order.
  pub json: Vec<(String, u64)>,
}

impl Snapshot {
  pub fn identity(&self) -> Result<Option<String>, Error> {
    match self.0.open_table(IDENTITY) {
      Ok(table) => Ok(table.get("store")?.map(|entry| entry.value().to_owned())),
      Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
      Err(error) => Err(error.into()),
    }
  }

  pub fn denied_authors(
    &self,
  ) -> Result<impl Iterator<Item = Result<(EventId, Pubkey), Error>>, Error> {
    DENIED_AUTHOR.scan(&self.0)
  }

  /// Every author who vanished, with the cutoff and whether the rows naming it were purged since.
  /// Empty for a file that never recorded one.
  pub fn vanished(&self) -> Result<BTreeMap<Pubkey, (u64, bool)>, Error> {
    let table = match self.0.open_table(VANISHED) {
      Ok(table) => table,
      Err(redb::TableError::TableDoesNotExist(_)) => return Ok(BTreeMap::new()),
      Err(error) => return Err(error.into()),
    };
    table
      .range::<&[u8]>(..)?
      .map(|row| {
        let (key, value) = row?;
        let key: [u8; 32] = key.value().try_into().map_err(|_| Error::Encoding)?;
        Ok((Pubkey::from_bytes(key), decode_vanished(value.value())?))
      })
      .collect()
  }

  /// The rows a restore needs: requests to vanish, tombstones, the kind 5 IDs of each source, replacement winners and
  /// irreversible exclusions. Receipts, removals and the history state are not exported.
  pub fn export(&self, write: impl FnMut(MetaOp) -> std::io::Result<()>) -> Result<(), Error> {
    self.export_until(&|| false, write)?;
    Ok(())
  }

  /// [`Snapshot::export`] that polls `stop` while it reads, the rows it leaves out included.
  /// `Ok(false)` means `stop` asked to give up.
  pub fn export_until(
    &self,
    stop: &dyn Fn() -> bool,
    mut write: impl FnMut(MetaOp) -> std::io::Result<()>,
  ) -> Result<bool, Error> {
    let mut rows = 0usize;
    let mut stopped = || {
      rows += 1;
      (rows - 1).is_multiple_of(STOP_POLL_ROWS) && stop()
    };
    for (pubkey, (created_at, _)) in self.vanished()? {
      if stopped() {
        return Ok(false);
      }
      write(MetaOp::Vanish { pubkey, created_at })?;
    }
    for entry in self.id_tombstones()? {
      if stopped() {
        return Ok(false);
      }
      let (id, signer, created_at) = entry?;
      write(MetaOp::IdTombstone {
        id,
        signer,
        created_at,
      })?;
    }
    for entry in self.address_tombstones()? {
      if stopped() {
        return Ok(false);
      }
      let (address, created_at) = entry?;
      write(MetaOp::AddressTombstone {
        signer: address.pubkey(),
        address,
        created_at,
      })?;
    }
    for entry in self.kind5_rows()? {
      if stopped() {
        return Ok(false);
      }
      let (source, created_at, id, _) = entry?;
      write(MetaOp::Kind5 {
        id,
        source,
        created_at,
        seen: true,
      })?;
    }
    for entry in REPLACEMENT.scan(&self.0)? {
      if stopped() {
        return Ok(false);
      }
      let (address, replacement) = entry?;
      write(MetaOp::Replacement {
        address,
        replacement,
      })?;
    }
    for entry in self.exclusions()? {
      if stopped() {
        return Ok(false);
      }
      let (id, exclusion) = entry?;
      if !exclusion.reversible {
        write(MetaOp::Exclusion {
          id,
          exclusion: Some(exclusion),
        })?;
      }
    }
    Ok(true)
  }

  pub fn last_batch(&self) -> Result<u64, Error> {
    let table = self.0.open_table(HEADER)?;
    Ok(table.get("last_batch")?.ok_or(Error::Encoding)?.value())
  }

  /// The number of the oldest journal record still kept (applied or not), if any.
  pub fn first_journal(&self) -> Result<Option<u64>, Error> {
    Ok(
      self
        .0
        .open_table(JOURNAL)?
        .first()?
        .map(|(key, _)| key.value()),
    )
  }

  pub fn pending_after(&self, committed: u64) -> Result<Vec<BatchRecord>, Error> {
    use std::ops::Bound::{Excluded, Unbounded};
    self
      .0
      .open_table(JOURNAL)?
      .range((Excluded(committed), Unbounded))?
      .map(|entry| {
        let (key, value) = entry?;
        let batch: BatchRecord = decode(value.value())?;
        if batch.number != key.value() {
          return Err(Error::Encoding);
        }
        Ok(batch)
      })
      .collect()
  }

  pub fn id_tombstone(&self, id: EventId, signer: Pubkey) -> Result<Option<u64>, Error> {
    let table = self.0.open_table(TOMB_ID)?;
    Ok(table.get(id_key(id, signer).as_slice())?.map(|v| v.value()))
  }

  pub fn address_tombstone(&self, addr: &Address, signer: Pubkey) -> Result<Option<u64>, Error> {
    if addr.pubkey() != signer {
      return Ok(None);
    }
    let table = self.0.open_table(TOMB_ADDR)?;
    Ok(table.get(address_key(addr).as_slice())?.map(|v| v.value()))
  }

  /// Every ID tombstone, `(target, signer, cutoff)`, in key order.
  pub fn id_tombstones(
    &self,
  ) -> Result<impl Iterator<Item = Result<(EventId, Pubkey, u64), Error>> + use<>, Error> {
    let table = self.0.open_table(TOMB_ID)?;
    Ok(table.range::<&[u8]>(..)?.map(|row| {
      let (key, cutoff) = row?;
      let (id, signer) = decode_id_key(key.value())?;
      Ok((id, signer, cutoff.value()))
    }))
  }

  /// Every address tombstone, `(address, cutoff)`; the signer is the address's pubkey.
  pub fn address_tombstones(
    &self,
  ) -> Result<impl Iterator<Item = Result<(Address, u64), Error>> + use<>, Error> {
    let table = self.0.open_table(TOMB_ADDR)?;
    Ok(table.range::<&[u8]>(..)?.map(|row| {
      let (key, cutoff) = row?;
      Ok((decode_address_key(key.value())?, cutoff.value()))
    }))
  }

  fn source_number(&self, source: &SourceId) -> Result<Option<u16>, Error> {
    let table = self.0.open_table(SOURCE_NO)?;
    Ok(table.get(source.expose().as_str())?.map(|v| v.value()))
  }

  /// Source numbers and their sources.
  pub fn sources(&self) -> Result<BTreeMap<u16, SourceId>, Error> {
    let table = self.0.open_table(SOURCE_NO)?;
    table
      .iter()?
      .map(|row| {
        let (source, number) = row?;
        Ok((number.value(), SourceId::new(source.value().to_owned())))
      })
      .collect()
  }

  /// The receipt of the kind 5 event `id` from `source`, when `source` holds it.
  pub fn kind5(
    &self,
    source: &SourceId,
    created_at: u64,
    id: EventId,
  ) -> Result<Option<Kind5Receipt>, Error> {
    let Some(number) = self.source_number(source)? else {
      return Ok(None);
    };
    let table = self.0.open_table(K5_SEEN)?;
    table
      .get(k5_key(number, created_at, id).as_slice())?
      .map(|value| Kind5Receipt::decode(value.value()))
      .transpose()
  }

  /// The kind 5 events `source` holds that were created in `since..=until`, as
  /// `(created_at, id, receipt)` in `(created_at, id)` order: one range read, whatever the size of
  /// the store. `stop` is polled while the range is read; `Ok(None)` means it asked to stop and
  /// nothing is returned.
  pub fn kind5_window(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Vec<Kind5Item>>, Error> {
    self.kind5_window_within(source, since, until, usize::MAX, stop)
  }

  /// [`Self::kind5_window`] that stops after `max + 1` rows: a result longer than
  /// `max` means the window holds more than `max` rows, and only its first `max + 1` were read.
  pub fn kind5_window_within(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    max: usize,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Vec<Kind5Item>>, Error> {
    if stop() {
      return Ok(None);
    }
    let Some(number) = self.source_number(source)? else {
      return Ok(Some(Vec::new()));
    };
    if since > until {
      return Ok(Some(Vec::new()));
    }
    let (low, high) = k5_bounds(number, since, until);
    let table = self.0.open_table(K5_SEEN)?;
    let mut items = Vec::new();
    for (row, entry) in table.range(low.as_slice()..=high.as_slice())?.enumerate() {
      if row % STOP_POLL_ROWS == STOP_POLL_ROWS - 1 && stop() {
        return Ok(None);
      }
      let (key, value) = entry?;
      let (_, created_at, id) = decode_k5_key(key.value())?;
      items.push((created_at, id, Kind5Receipt::decode(value.value())?));
      if items.len() > max {
        break;
      }
    }
    Ok(Some(items))
  }

  /// The `k5_seen` rows of `ids` that `source` holds in `since..=until`, by ID, as
  /// `(created_at, receipt)`. `k5_seen` is keyed by `created_at`, which a bare ID does not carry,
  /// so this reads the window's range; it keeps only the wanted rows and stops at the last of
  /// them. With no ID wanted nothing is read. `stop` is polled as in [`Self::kind5_window`].
  pub fn kind5_of(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    ids: &BTreeSet<EventId>,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Kind5ById>, Error> {
    let mut found = Kind5ById::new();
    if since > until || ids.is_empty() {
      return Ok(Some(found));
    }
    if stop() {
      return Ok(None);
    }
    let Some(number) = self.source_number(source)? else {
      return Ok(Some(found));
    };
    let (low, high) = k5_bounds(number, since, until);
    let table = self.0.open_table(K5_SEEN)?;
    for (row, entry) in table.range(low.as_slice()..=high.as_slice())?.enumerate() {
      if row % STOP_POLL_ROWS == STOP_POLL_ROWS - 1 && stop() {
        return Ok(None);
      }
      let (key, value) = entry?;
      let (_, created_at, id) = decode_k5_key(key.value())?;
      if ids.contains(&id) {
        found.insert(id, (created_at, Kind5Receipt::decode(value.value())?));
        if found.len() == ids.len() {
          break;
        }
      }
    }
    Ok(Some(found))
  }

  /// The exclusions a reconciliation snapshot of `source`'s window lists, in ID order: every event
  /// excluded at `now` that `source` has a receipt of, created in `since..=until`, of `kind` when
  /// one is given. The receipts in `source_receipt` are found through the `excl_seen` index; the
  /// receipt of a recorded kind 5 lives in its `k5_seen` row (`generation` 0 means none). Both are
  /// range reads of the window. `stop` is polled as in [`Self::kind5_window`].
  pub fn window_exclusions(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    kind: Option<u16>,
    now: u64,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Vec<(EventId, Exclusion)>>, Error> {
    if stop() {
      return Ok(None);
    }
    let Some(number) = self.source_number(source)? else {
      return Ok(Some(Vec::new()));
    };
    if since > until {
      return Ok(Some(Vec::new()));
    }
    let exclusions = self.0.open_table(EXCLUSION.definition)?;
    let in_force = |id: EventId| -> Result<Option<Exclusion>, Error> {
      Ok(
        exclusions
          .get(encode(&id)?.as_slice())?
          .map(|value| decode::<Exclusion>(value.value()))
          .transpose()?
          .filter(|exclusion| exclusion.until.is_none_or(|until| now < until)),
      )
    };
    let (low, high) = k5_bounds(number, since, until);
    let mut found = BTreeMap::new();
    let index = self.0.open_table(EXCL_SEEN)?;
    for (row, entry) in index.range(low.as_slice()..=high.as_slice())?.enumerate() {
      if row % STOP_POLL_ROWS == STOP_POLL_ROWS - 1 && stop() {
        return Ok(None);
      }
      let (key, value) = entry?;
      let (_, _, id) = decode_k5_key(key.value())?;
      let stored: [u8; 2] = value.value().try_into().map_err(|_| Error::Encoding)?;
      if kind.is_some_and(|kind| kind != u16::from_be_bytes(stored)) {
        continue;
      }
      if let Some(exclusion) = in_force(id)? {
        found.insert(id, exclusion);
      }
    }
    if kind.is_none_or(|kind| kind == 5) {
      let rows = self.0.open_table(K5_SEEN)?;
      for (row, entry) in rows.range(low.as_slice()..=high.as_slice())?.enumerate() {
        if row % STOP_POLL_ROWS == STOP_POLL_ROWS - 1 && stop() {
          return Ok(None);
        }
        let (key, value) = entry?;
        if Kind5Receipt::decode(value.value())?.generation == 0 {
          continue;
        }
        let (_, _, id) = decode_k5_key(key.value())?;
        if let Some(exclusion) = in_force(id)? {
          found.insert(id, exclusion);
        }
      }
    }
    Ok(Some(found.into_iter().collect()))
  }

  /// The `excl_seen` index agrees with `exclusion` and `source_receipt`: one row for every receipt
  /// of an excluded event, with its kind, and no other row (the full check, `meta-check`).
  pub(crate) fn verify_exclusion_index(&self) -> Result<(), Error> {
    let numbers: BTreeMap<SourceId, u16> = self
      .sources()?
      .into_iter()
      .map(|(number, source)| (source, number))
      .collect();
    let receipts = self.0.open_table(RECEIPT.definition)?;
    let index = self.0.open_table(EXCL_SEEN)?;
    let mut expected = 0;
    for row in self.0.open_table(EXCLUSION.definition)?.iter()? {
      let id: EventId = decode(row?.0.value())?;
      for (source, receipt) in receipts_of(&receipts, id)? {
        let number = numbers
          .get(&source)
          .ok_or(Error::Mismatch("exclusion_index"))?;
        let stored = index.get(k5_key(*number, receipt.created_at, id).as_slice())?;
        if stored.is_none_or(|kind| kind.value() != receipt.kind.to_be_bytes()) {
          return Err(Error::Mismatch("exclusion_index"));
        }
        expected += 1;
      }
    }
    if index.len()? != expected {
      return Err(Error::Mismatch("exclusion_index"));
    }
    Ok(())
  }

  /// `since..=until` cut into windows of about `rows` of the `k5_seen` rows `source` holds, for the
  /// re-check of a walked kind 5 history: contiguous, ascending, covering the range. A window
  /// is closed at the first new second after it reached `rows` rows, so one second is never split
  /// (a second that alone holds more is one window). Reads keys only. `Ok(None)`: `stop` asked to
  /// give up.
  pub fn kind5_windows(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    rows: usize,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Vec<(u64, u64)>>, Error> {
    if stop() {
      return Ok(None);
    }
    if since > until {
      return Ok(Some(Vec::new()));
    }
    let mut windows = Vec::new();
    let mut start = since;
    if let Some(number) = self.source_number(source)? {
      let (low, high) = k5_bounds(number, since, until);
      let table = self.0.open_table(K5_SEEN)?;
      let (mut count, mut last) = (0, None);
      for (row, entry) in table.range(low.as_slice()..=high.as_slice())?.enumerate() {
        if row % STOP_POLL_ROWS == STOP_POLL_ROWS - 1 && stop() {
          return Ok(None);
        }
        let (key, _) = entry?;
        let (_, created_at, _) = decode_k5_key(key.value())?;
        if count >= rows.max(1) && last != Some(created_at) {
          // `last` is in this window and older than `created_at`, so `created_at > start`.
          windows.push((start, created_at - 1));
          (start, count) = (created_at, 0);
        }
        count += 1;
        last = Some(created_at);
      }
    }
    windows.push((start, until));
    Ok(Some(windows))
  }

  /// Every `k5_seen` row, `(source, created_at, id, receipt)`, in key order.
  pub fn kind5_rows(&self) -> Result<impl Iterator<Item = Result<Kind5Row, Error>> + use<>, Error> {
    let sources = self.sources()?;
    let table = self.0.open_table(K5_SEEN)?;
    Ok(table.range::<&[u8]>(..)?.map(move |row| {
      let (key, value) = row?;
      let (number, created_at, id) = decode_k5_key(key.value())?;
      let source = sources.get(&number).ok_or(Error::Encoding)?.clone();
      Ok((source, created_at, id, Kind5Receipt::decode(value.value())?))
    }))
  }

  pub fn kind5_history(&self, source: &SourceId) -> Result<Kind5History, Error> {
    let Some(number) = self.source_number(source)? else {
      return Ok(Kind5History::default());
    };
    let table = self.0.open_table(K5_HISTORY)?;
    table
      .get(number)?
      .map(|value| Kind5History::decode(value.value()))
      .transpose()
      .map(Option::unwrap_or_default)
  }

  /// Whether the kind 5 history of `source` is done (the startup fence may open for it).
  pub fn bootstrapped(&self, source: &SourceId) -> Result<bool, Error> {
    Ok(self.kind5_history(source)?.done)
  }

  pub fn counts(&self) -> Result<Counts, Error> {
    let mut histories_done = 0;
    for row in self.0.open_table(K5_HISTORY)?.iter()? {
      histories_done += u64::from(Kind5History::decode(row?.1.value())?.done);
    }
    let mut json = Vec::new();
    for table in JSON_TABLES {
      json.push((table.name().to_owned(), self.0.open_table(table)?.len()?));
    }
    Ok(Counts {
      id_tombstones: self.0.open_table(TOMB_ID)?.len()?,
      address_tombstones: self.0.open_table(TOMB_ADDR)?.len()?,
      kind5: self.0.open_table(K5_SEEN)?.len()?,
      histories_done,
      sources: self.0.open_table(SOURCE_NO)?.len()?,
      exclusion_index: self.0.open_table(EXCL_SEEN)?.len()?,
      json,
    })
  }

  pub fn replacement(&self, addr: &Address) -> Result<Option<Replacement>, Error> {
    REPLACEMENT.get(&self.0, addr)
  }

  pub fn position(&self, source: &SourceId) -> Result<Option<SourcePosition>, Error> {
    POSITION.get(&self.0, source)
  }

  pub fn exclusion(&self, id: EventId) -> Result<Option<Exclusion>, Error> {
    EXCLUSION.get(&self.0, &id)
  }

  pub fn exclusions(
    &self,
  ) -> Result<impl Iterator<Item = Result<(EventId, Exclusion), Error>>, Error> {
    EXCLUSION.scan(&self.0)
  }

  /// The live `invalid` row of `(id, source)`. A row of reason `id` is never returned: a copy that
  /// fails the ID check proves nothing about the stored event of the ID it claims, and only the
  /// earlier rule wrote one (docs/history/invalid-rule.md).
  pub fn invalid(
    &self,
    id: EventId,
    source: &SourceId,
    now: u64,
  ) -> Result<Option<Invalid>, Error> {
    Ok(
      INVALID
        .get(&self.0, &(id, source.clone()))?
        .filter(|v| v.until > now && v.reason != Rejection::Id),
    )
  }

  /// The receipt of an event, except a recorded kind 5 event's, which is [`Snapshot::kind5`].
  pub fn receipt(&self, id: EventId, source: &SourceId) -> Result<Option<Receipt>, Error> {
    match RECEIPT.get(&self.0, &(id, source.clone())) {
      Err(Error::Table(redb::TableError::TableDoesNotExist(_))) => Ok(None),
      result => result,
    }
  }

  pub fn removal(
    &self,
    id: EventId,
    source: &SourceId,
    now: u64,
  ) -> Result<Option<Removal>, Error> {
    Ok(
      REMOVAL
        .get(&self.0, &(id, source.clone()))?
        .filter(|v| v.until > now),
    )
  }
}

/// Every `source_receipt` row of `id`: the rows whose JSON key starts with `["<id>",`, one range.
fn receipts_of(
  table: &impl ReadableTable<&'static [u8], &'static [u8]>,
  id: EventId,
) -> Result<Vec<(SourceId, Receipt)>, Error> {
  let mut prefix = encode(&(id, SourceId::new(String::new())))?;
  // `["<id>",""]` without its last three bytes.
  prefix.truncate(prefix.len().checked_sub(3).ok_or(Error::Encoding)?);
  let mut rows = Vec::new();
  for entry in table.range(prefix.as_slice()..)? {
    let (key, value) = entry?;
    if !key.value().starts_with(&prefix) {
      break;
    }
    let (_, source): (EventId, SourceId) = decode(key.value())?;
    rows.push((source, decode(value.value())?));
  }
  Ok(rows)
}

struct JsonTable<K, V> {
  definition: TableDefinition<'static, &'static [u8], &'static [u8]>,
  types: PhantomData<(K, V)>,
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
  serde_json::to_vec(value).map_err(|_| Error::Encoding)
}

fn decode<T: DeserializeOwned>(value: &[u8]) -> Result<T, Error> {
  serde_json::from_slice(value).map_err(|_| Error::Encoding)
}

impl<K: Serialize, V: Serialize + DeserializeOwned> JsonTable<K, V> {
  const fn new(name: &'static str) -> Self {
    Self {
      definition: TableDefinition::new(name),
      types: PhantomData,
    }
  }

  fn get(&self, tx: &ReadTransaction, key: &K) -> Result<Option<V>, Error> {
    let table = tx.open_table(self.definition)?;
    let key = encode(key)?;
    table
      .get(key.as_slice())?
      .map(|value| decode(value.value()))
      .transpose()
  }

  fn set(&self, tx: &WriteTransaction, key: &K, value: Option<&V>) -> Result<(), Error> {
    let mut table = tx.open_table(self.definition)?;
    let key = encode(key)?;
    if let Some(value) = value {
      table.insert(key.as_slice(), encode(value)?.as_slice())?;
    } else {
      table.remove(key.as_slice())?;
    }
    Ok(())
  }

  /// Drop the rows `live` rejects. `stop` is polled every [`STOP_POLL_ROWS`] rows, counted in
  /// `walked`. A stop ends the walk there and returns `false`; the caller must then abort `tx`.
  fn retain_live(
    &self,
    tx: &WriteTransaction,
    walked: &mut usize,
    stop: &dyn Fn() -> bool,
    mut live: impl FnMut(V) -> bool,
  ) -> Result<bool, Error> {
    let mut table = tx.open_table(self.definition)?;
    let mut malformed = false;
    let stopped = Cell::new(false);
    // `extract_if` walks only as far as it is read.
    let expired = table.extract_if(|_, bytes| {
      stopped.set(walked.is_multiple_of(STOP_POLL_ROWS) && stop());
      *walked += 1;
      // After a stop the row is only taken to hand control back, before any decoding.
      stopped.get()
        || match decode(bytes) {
          Ok(value) => !live(value),
          Err(_) => {
            malformed = true;
            false
          }
        }
    })?;
    for row in expired {
      row?;
      if stopped.get() {
        return Ok(false);
      }
    }
    if malformed {
      Err(Error::Encoding)
    } else {
      Ok(true)
    }
  }
}

impl<K: DeserializeOwned, V: DeserializeOwned> JsonTable<K, V> {
  fn scan(
    &self,
    tx: &ReadTransaction,
  ) -> Result<impl Iterator<Item = Result<(K, V), Error>> + use<K, V>, Error> {
    let table = tx.open_table(self.definition)?;
    Ok(table.range::<&[u8]>(..)?.map(|row| {
      let (key, value) = row?;
      Ok((decode(key.value())?, decode(value.value())?))
    }))
  }
}

#[cfg(test)]
mod guard_tests {
  use super::*;

  #[test]
  fn a_panic_while_reading_a_damaged_file_is_corruption() {
    assert!(matches!(
      guarded::<()>(|| panic!("redb hit a page it cannot decode")),
      Err(Error::Corrupt)
    ));
    assert_eq!(guarded(|| Ok(7)).unwrap(), 7);
  }

  #[test]
  fn a_stop_ends_the_walk_of_an_expiry_at_the_next_poll() {
    const TABLE: JsonTable<u32, u64> = JsonTable::new("expiry");
    let dir = tempfile::tempdir().unwrap();
    let db = redb::Database::create(dir.path().join("expiry.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    for n in 0..10 * STOP_POLL_ROWS as u32 {
      TABLE.set(&tx, &n, Some(&u64::from(n))).unwrap();
    }
    // A row that is not JSON, after all the others: only a walk that reaches it reports it.
    tx.open_table(TABLE.definition)
      .unwrap()
      .insert(b"~".as_slice(), b"not JSON".as_slice())
      .unwrap();
    let polls = Cell::new(0);
    let second = || {
      polls.set(polls.get() + 1);
      polls.get() > 1
    };
    let (mut walked, mut decoded) = (0, 0);
    let complete = TABLE.retain_live(&tx, &mut walked, &second, |_| {
      decoded += 1;
      true
    });
    assert!(!complete.unwrap());
    assert_eq!((walked, decoded), (STOP_POLL_ROWS + 1, STOP_POLL_ROWS));
    let whole = TABLE.retain_live(&tx, &mut 0, &|| false, |n| n % 2 == 0);
    assert!(matches!(whole, Err(Error::Encoding)));
  }
}
