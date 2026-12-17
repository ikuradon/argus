//! `state/events.redb`: the documents of the store, written by ingest only (plan §2.3, R3).
//!
//! | Table | Key → value |
//! |---|---|
//! | `header` | `"payload"` → [`CommitPayload`] JSON |
//! | `source_no` | source id → number (never renumbered) |
//! | `event` | id → the signed event ([`encoding`]), immutable |
//! | `doc` | id → the document's mutable row ([`encoding::DocRow`]) |
//! | `by_seq` | seq → id, live documents only |
//! | `gone` | seq → id + removal time: removals, for the mirror; pruned by age |
//! | `batch_end` | max_seq → the newest batch that ended at that seq |
//! | `by_author` | pubkey + id → () |
//! | `by_expiry` | expiration + id → () |
//! | `by_source` | source number + created_at + id → kind |
//! | `kind_count` | kind → number of documents |
//!
//! One write transaction per journal record ([`Store::apply`]), durable at commit: a record is
//! applied entirely or not at all, and the journal of meta.redb replays what is missing.

pub mod encoding;

use std::{
  collections::{BTreeMap, BTreeSet, HashMap},
  path::Path,
  sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use argus_meta::BatchRecord;
use argus_nostr::{Event, EventId, Pubkey, Sensitive};
use argus_proto::{SourceId, SourcePosition, SpoolPosition};
use argus_rules::{DocumentSummary, IndexOp, IndexedEvent, Operation, is_indexed_kind};
use redb::{
  Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
  TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Serialize};

use encoding::{
  DocRow, author_key, decode_doc, decode_event, decode_gone, doc_seq, encode_doc, encode_event,
  encode_gone, event_head, expiry_key, id_of, source_key,
};

/// The format of events.redb (`CommitPayload::schema_version`).
pub const EVENTS_SCHEMA: u64 = 1;
pub const FILE: &str = "events.redb";

pub(crate) const HEADER: TableDefinition<&str, &[u8]> = TableDefinition::new("header");
pub(crate) const SOURCE_NO: TableDefinition<&str, u16> = TableDefinition::new("source_no");
pub(crate) const EVENT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("event");
pub(crate) const DOC: TableDefinition<&[u8], &[u8]> = TableDefinition::new("doc");
pub(crate) const BY_SEQ: TableDefinition<u64, &[u8]> = TableDefinition::new("by_seq");
pub(crate) const GONE: TableDefinition<u64, &[u8]> = TableDefinition::new("gone");
pub(crate) const BATCH_END: TableDefinition<u64, u64> = TableDefinition::new("batch_end");
pub(crate) const BY_AUTHOR: TableDefinition<&[u8], ()> = TableDefinition::new("by_author");
pub(crate) const BY_EXPIRY: TableDefinition<&[u8], ()> = TableDefinition::new("by_expiry");
pub(crate) const BY_SOURCE: TableDefinition<&[u8], u16> = TableDefinition::new("by_source");
pub(crate) const KIND_COUNT: TableDefinition<u16, u64> = TableDefinition::new("kind_count");

const PAYLOAD: &str = "payload";

/// The header of events.redb: where the store is.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitPayload {
  pub schema_version: u64,
  pub batch: u64,
  pub max_seq: u64,
  pub positions: BTreeMap<SourceId, SourcePosition>,
  #[serde(default)]
  pub spool: BTreeMap<SourceId, SpoolPosition>,
  #[serde(default)]
  pub store_id: Option<String>,
  /// The lowest seq the `gone` log is complete from: every removal with a higher seq has its row.
  #[serde(default)]
  pub gone_floor: u64,
}

impl Default for CommitPayload {
  fn default() -> Self {
    Self {
      schema_version: EVENTS_SCHEMA,
      batch: 0,
      max_seq: 0,
      positions: BTreeMap::new(),
      spool: BTreeMap::new(),
      store_id: None,
      gone_floor: 0,
    }
  }
}

/// A new store identity: a random UUID (version 4) as text.
pub fn new_store_id() -> Result<String> {
  let mut bytes = [0u8; 16];
  getrandom(&mut bytes)?;
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  let hex = hex::encode(bytes);
  Ok(format!(
    "{}-{}-{}-{}-{}",
    &hex[..8],
    &hex[8..12],
    &hex[12..16],
    &hex[16..20],
    &hex[20..]
  ))
}

fn getrandom(out: &mut [u8]) -> Result<()> {
  use std::io::Read;
  std::fs::File::open("/dev/urandom")
    .and_then(|mut file| file.read_exact(out))
    .context("read random bytes")
}

pub(crate) fn write_payload(tx: &WriteTransaction, payload: &CommitPayload) -> Result<()> {
  tx.open_table(HEADER)?
    .insert(PAYLOAD, serde_json::to_vec(payload)?.as_slice())?;
  Ok(())
}

fn read_payload(table: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<CommitPayload> {
  let bytes = table
    .get(PAYLOAD)?
    .context("events.redb has no header")?
    .value()
    .to_vec();
  let payload: CommitPayload =
    serde_json::from_slice(&bytes).context("events.redb header does not decode")?;
  ensure!(
    payload.schema_version == EVENTS_SCHEMA,
    "events.redb has format {} (this release reads {EVENTS_SCHEMA})",
    payload.schema_version
  );
  Ok(payload)
}

/// Every table, so that a reader never meets a missing one.
pub(crate) fn create_tables(tx: &WriteTransaction) -> Result<()> {
  tx.open_table(HEADER)?;
  tx.open_table(SOURCE_NO)?;
  tx.open_table(EVENT)?;
  tx.open_table(DOC)?;
  tx.open_table(BY_SEQ)?;
  tx.open_table(GONE)?;
  tx.open_table(BATCH_END)?;
  tx.open_table(BY_AUTHOR)?;
  tx.open_table(BY_EXPIRY)?;
  tx.open_table(BY_SOURCE)?;
  tx.open_table(KIND_COUNT)?;
  Ok(())
}

pub(crate) fn builder() -> redb::Builder {
  let mut builder = Database::builder();
  builder.set_cache_size(argus_meta::cache_bytes());
  builder
}

/// The open events.redb of the writer. Readers in other threads hold clones of [`Store::database`].
pub struct Store {
  db: Arc<Database>,
}

impl Store {
  /// Create a new store at `path` (which must not exist) with `payload` as its header.
  pub fn create(path: &Path, payload: &CommitPayload) -> Result<Self> {
    ensure!(!path.try_exists()?, "events.redb exists already");
    let db = builder().create(path).context("create events.redb")?;
    let mut tx = db.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    create_tables(&tx)?;
    write_payload(&tx, payload)?;
    tx.commit()?;
    Ok(Self { db: Arc::new(db) })
  }

  /// Open an existing store. `repair` is called with the progress of a repair after an unclean
  /// close; it returns false to abort it.
  pub fn open(path: &Path, repair: impl Fn(f64) -> bool + 'static) -> Result<Self> {
    let mut builder = builder();
    builder.set_repair_callback(move |session| {
      if !repair(session.progress()) {
        session.abort();
      }
    });
    let db = builder.open(path).context("open events.redb")?;
    let store = Self { db: Arc::new(db) };
    store.payload()?;
    Ok(store)
  }

  pub fn database(&self) -> Arc<Database> {
    Arc::clone(&self.db)
  }

  pub fn payload(&self) -> Result<CommitPayload> {
    let tx = self.db.begin_read()?;
    read_payload(&tx.open_table(HEADER)?)
  }

  pub fn read(&self) -> Result<Reader> {
    Reader::new(self.db.begin_read()?)
  }

  /// Apply one journal record on top of `current` (the header as committed) and commit it.
  /// Returns the new header.
  pub fn apply(
    &self,
    current: &CommitPayload,
    record: &BatchRecord,
    now: u64,
  ) -> Result<CommitPayload> {
    let mut tx = self.db.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    let next = apply_in(&tx, current, record, now)?;
    crate::checkpoint("before_commit");
    tx.commit()?;
    crate::checkpoint("after_commit");
    Ok(next)
  }

  /// Delete the `gone` rows at or below `through` that were removed before `before`, at most
  /// `limit` of them, and raise the floor past them. Returns the new header if anything changed.
  pub fn prune_gone(
    &self,
    current: &CommitPayload,
    through: u64,
    before: u64,
    limit: usize,
  ) -> Result<Option<CommitPayload>> {
    let mut tx = self.db.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    let mut floor = None;
    {
      let mut gone = tx.open_table(GONE)?;
      let mut doomed = Vec::new();
      for row in gone.range(..=through)? {
        let (seq, value) = row?;
        let (_, at) = decode_gone(value.value())?;
        if at >= before || doomed.len() == limit {
          break;
        }
        doomed.push(seq.value());
      }
      for seq in &doomed {
        gone.remove(*seq)?;
      }
      if let Some(&last) = doomed.last() {
        floor = Some(last + 1);
      }
    }
    let Some(floor) = floor.filter(|&floor| floor > current.gone_floor) else {
      return Ok(None);
    };
    {
      // Keep the newest batch end below the floor: a page from there needs its batch.
      let mut ends = tx.open_table(BATCH_END)?;
      let keep = ends
        .range(..floor)?
        .next_back()
        .transpose()?
        .map(|(k, _)| k.value());
      if let Some(keep) = keep {
        let old: Vec<u64> = ends
          .range(..keep)?
          .map(|row| row.map(|(k, _)| k.value()))
          .collect::<Result<_, _>>()?;
        for key in old {
          ends.remove(key)?;
        }
      }
    }
    let next = CommitPayload {
      gone_floor: floor,
      ..current.clone()
    };
    write_payload(&tx, &next)?;
    tx.commit()?;
    Ok(Some(next))
  }

  /// Close the database cleanly (redb marks it closed, so the next open does not repair). Every
  /// other holder of [`Store::database`] must have dropped its clone.
  pub fn close(self) -> Result<()> {
    let db = Arc::into_inner(self.db).context("events.redb is still in use by a reader")?;
    drop(db);
    Ok(())
  }
}

/// The number of `source`, assigned on first use.
fn source_number(tx: &WriteTransaction, source: &SourceId) -> Result<u16> {
  let mut table = tx.open_table(SOURCE_NO)?;
  if let Some(no) = table.get(source.expose().as_str())? {
    return Ok(no.value());
  }
  let next = table.len()?;
  let no = u16::try_from(next).context("too many sources")?;
  table.insert(source.expose().as_str(), no)?;
  Ok(no)
}

/// Apply `record` inside `tx`. The same function replays the journal archive on a restore.
pub(crate) fn apply_in(
  tx: &WriteTransaction,
  current: &CommitPayload,
  record: &BatchRecord,
  now: u64,
) -> Result<CommitPayload> {
  let mut next = current.clone();
  ensure!(
    next.batch.checked_add(1) == Some(record.number) && next.max_seq == record.base_seq,
    "journal does not follow the events.redb commit"
  );
  next.batch = record.number;
  // The origin of an id is taken from the store as committed before this record: a Remove and
  // a Put of the same id in one record keep it, as do two Puts.
  let mut origins = HashMap::<EventId, Option<u64>>::new();
  let mut event = tx.open_table(EVENT)?;
  let mut doc = tx.open_table(DOC)?;
  let mut by_seq = tx.open_table(BY_SEQ)?;
  let mut gone = tx.open_table(GONE)?;
  let mut by_author = tx.open_table(BY_AUTHOR)?;
  let mut by_expiry = tx.open_table(BY_EXPIRY)?;
  let mut by_source = tx.open_table(BY_SOURCE)?;
  let mut kinds = tx.open_table(KIND_COUNT)?;
  for operation in &record.operations {
    let Operation::Index(op) = operation else {
      match operation {
        Operation::Meta(argus_rules::MetaOp::Position { source, position }) => {
          next.positions.insert(source.clone(), *position);
        }
        Operation::Meta(argus_rules::MetaOp::Spool { source, position }) => {
          next.spool.insert(source.clone(), position.clone());
        }
        _ => (),
      }
      continue;
    };
    next.max_seq = next.max_seq.checked_add(1).context("sequence exhausted")?;
    let seq = next.max_seq;
    let id = match op {
      IndexOp::Remove(id) => *id,
      IndexOp::Put(doc) => doc.event.id,
    };
    let old = doc
      .get(id.as_bytes().as_slice())?
      .map(|row| decode_doc(row.value()))
      .transpose()?;
    let committed = *origins
      .entry(id)
      .or_insert_with(|| old.as_ref().map(|row| row.origin_seq));
    // Drop the index rows of the old version.
    if let Some(old) = &old {
      by_seq.remove(old.seq)?;
      by_author.remove(author_key(&old.author, &id).as_slice())?;
      if let Some(at) = old.expiration {
        by_expiry.remove(expiry_key(at, &id).as_slice())?;
      }
      for &no in &old.sources {
        by_source.remove(source_key(no, old.created_at, &id).as_slice())?;
      }
    }
    match op {
      IndexOp::Remove(_) => {
        if let Some(old) = old {
          doc.remove(id.as_bytes().as_slice())?;
          event.remove(id.as_bytes().as_slice())?;
          count(&mut kinds, old.kind, -1)?;
          gone.insert(seq, encode_gone(&id, now).as_slice())?;
        }
      }
      IndexOp::Put(input) => {
        let input = &**input;
        ensure!(
          is_indexed_kind(input.event.kind),
          "event kind cannot be indexed"
        );
        let origin = match committed {
          Some(origin) => origin,
          None => {
            origins.insert(id, Some(seq));
            seq
          }
        };
        let mut sources = Vec::with_capacity(input.sources.len());
        for source in &input.sources {
          sources.push(source_number(tx, source)?);
        }
        sources.sort_unstable();
        sources.dedup();
        let row = DocRow {
          seq,
          origin_seq: origin,
          judge_version: input.judge_version,
          created_at: input.event.created_at,
          kind: input.event.kind,
          expiration: encoding::stored_expiration(&input.event),
          author: input.event.pubkey,
          sources,
          annotations: input.annotations.clone(),
          ml: None,
        };
        if event.get(id.as_bytes().as_slice())?.is_none() {
          event.insert(
            id.as_bytes().as_slice(),
            encode_event(&input.event).as_slice(),
          )?;
        }
        doc.insert(id.as_bytes().as_slice(), encode_doc(&row).as_slice())?;
        by_seq.insert(seq, id.as_bytes().as_slice())?;
        by_author.insert(author_key(&row.author, &id).as_slice(), ())?;
        if let Some(at) = row.expiration {
          by_expiry.insert(expiry_key(at, &id).as_slice(), ())?;
        }
        for &no in &row.sources {
          by_source.insert(source_key(no, row.created_at, &id).as_slice(), row.kind)?;
        }
        if old.is_none() {
          count(&mut kinds, row.kind, 1)?;
        }
      }
    }
  }
  drop((
    event, doc, by_seq, gone, by_author, by_expiry, by_source, kinds,
  ));
  tx.open_table(BATCH_END)?.insert(next.max_seq, next.batch)?;
  write_payload(tx, &next)?;
  Ok(next)
}

fn count(table: &mut redb::Table<u16, u64>, kind: u16, by: i64) -> Result<()> {
  let now = table.get(kind)?.map_or(0, |value| value.value());
  let next = now
    .checked_add_signed(by)
    .context("kind count out of range")?;
  if next == 0 {
    table.remove(kind)?;
  } else {
    table.insert(kind, next)?;
  }
  Ok(())
}

/// A document as the mirror and the rules read it.
pub struct Stored {
  pub indexed: IndexedEvent,
  pub seq: u64,
  pub origin_seq: u64,
  /// Bytes of the event JSON (what the tantivy store held), for batch sizing.
  pub bytes: usize,
}

/// One page of the change feed: what changed in `(after, end]`.
pub struct Page {
  pub end: u64,
  /// The newest batch that ended at `end`.
  pub batch: u64,
  /// `(seq, id)` of the live documents put in the page, ascending.
  pub puts: Vec<(u64, EventId)>,
  /// `(seq, id)` of removals, without those whose id was put again at a higher seq.
  pub deletes: Vec<(u64, EventId)>,
}

/// A read transaction on events.redb. Never held across an `.await`: build owned data and drop it.
pub struct Reader {
  tx: ReadTransaction,
  names: BTreeMap<u16, SourceId>,
}

impl Reader {
  pub(crate) fn new(tx: ReadTransaction) -> Result<Self> {
    let mut names = BTreeMap::new();
    for row in tx.open_table(SOURCE_NO)?.iter()? {
      let (name, no) = row?;
      names.insert(no.value(), Sensitive::new(name.value().to_owned()));
    }
    Ok(Self { tx, names })
  }

  /// A reader of another thread's handle on the file, or of a file opened read only (a copy).
  pub fn of(db: &(impl ReadableDatabase + ?Sized)) -> Result<Self> {
    Self::new(db.begin_read()?)
  }

  pub fn payload(&self) -> Result<CommitPayload> {
    read_payload(&self.tx.open_table(HEADER)?)
  }

  pub(crate) fn transaction(&self) -> &ReadTransaction {
    &self.tx
  }

  pub fn doc(&self, id: EventId) -> Result<Option<DocRow>> {
    Ok(
      self
        .tx
        .open_table(DOC)?
        .get(id.as_bytes().as_slice())?
        .map(|row| decode_doc(row.value()))
        .transpose()?,
    )
  }

  pub fn contains(&self, id: EventId) -> Result<bool> {
    Ok(
      self
        .tx
        .open_table(DOC)?
        .get(id.as_bytes().as_slice())?
        .is_some(),
    )
  }

  /// The seq of the document `id`, if it is one.
  pub fn seq(&self, id: EventId) -> Result<Option<u64>> {
    Ok(
      self
        .tx
        .open_table(DOC)?
        .get(id.as_bytes().as_slice())?
        .map(|row| doc_seq(row.value()))
        .transpose()?,
    )
  }

  pub fn event(&self, id: EventId) -> Result<Option<Event>> {
    Ok(
      self
        .tx
        .open_table(EVENT)?
        .get(id.as_bytes().as_slice())?
        .map(|row| decode_event(id, row.value()))
        .transpose()?,
    )
  }

  pub fn summary(&self, id: EventId) -> Result<Option<DocumentSummary>> {
    Ok(self.doc(id)?.map(|row| DocumentSummary {
      author: row.author,
      judge_version: row.judge_version,
      expiration: row.expiration,
    }))
  }

  fn names(&self, numbers: &[u16]) -> Result<BTreeSet<SourceId>> {
    numbers
      .iter()
      .map(|no| self.names.get(no).cloned().context("unknown source number"))
      .collect()
  }

  pub fn stored(&self, id: EventId) -> Result<Option<Stored>> {
    let Some(row) = self.doc(id)? else {
      return Ok(None);
    };
    let event = self
      .event(id)?
      .context("events.redb document without its event")?;
    Ok(Some(self.stored_of(event, row)?))
  }

  fn stored_of(&self, event: Event, row: DocRow) -> Result<Stored> {
    let bytes = serde_json::to_vec(&event)?.len();
    Ok(Stored {
      indexed: IndexedEvent {
        event,
        sources: self.names(&row.sources)?,
        judge_version: row.judge_version,
        annotations: row.annotations,
      },
      seq: row.seq,
      origin_seq: row.origin_seq,
      bytes,
    })
  }

  pub fn indexed(&self, id: EventId) -> Result<Option<IndexedEvent>> {
    Ok(self.stored(id)?.map(|stored| stored.indexed))
  }

  /// The source number of `source`, if it has one.
  pub fn source_no(&self, source: &SourceId) -> Option<u16> {
    self
      .names
      .iter()
      .find(|(_, name)| *name == source)
      .map(|(no, _)| *no)
  }

  /// The documents that expired at `now`, in expiration order. `each` returns false to stop.
  pub fn expired(&self, now: u64, mut each: impl FnMut(EventId) -> Result<bool>) -> Result<()> {
    let table = self.tx.open_table(BY_EXPIRY)?;
    let end = expiry_key(now, &EventId::from_bytes([0xff; 32]));
    for row in table.range(..=end.as_slice())? {
      let (key, _) = row?;
      if !each(id_of(&key.value()[8..])?)? {
        break;
      }
    }
    Ok(())
  }

  /// The documents of `author`, in id order. `each` returns false to stop.
  pub fn by_author(
    &self,
    author: &Pubkey,
    mut each: impl FnMut(EventId) -> Result<bool>,
  ) -> Result<()> {
    let table = self.tx.open_table(BY_AUTHOR)?;
    let from = author_key(author, &EventId::from_bytes([0; 32]));
    let to = author_key(author, &EventId::from_bytes([0xff; 32]));
    for row in table.range(from.as_slice()..=to.as_slice())? {
      let (key, _) = row?;
      if !each(id_of(&key.value()[32..])?)? {
        break;
      }
    }
    Ok(())
  }

  /// The `(created_at, id)` of the documents `source` holds with `created_at` in
  /// `since..=until`, of `kind` if given, in key order. `each` returns false to stop.
  pub fn source_window(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    kind: Option<u16>,
    mut each: impl FnMut(u64, EventId) -> Result<bool>,
  ) -> Result<()> {
    let Some(no) = self.source_no(source) else {
      return Ok(());
    };
    let table = self.tx.open_table(BY_SOURCE)?;
    let from = source_key(no, since, &EventId::from_bytes([0; 32]));
    let to = source_key(no, until, &EventId::from_bytes([0xff; 32]));
    for row in table.range(from.as_slice()..=to.as_slice())? {
      let (key, value) = row?;
      if kind.is_some_and(|kind| kind != value.value()) {
        continue;
      }
      let key = key.value();
      let created_at = u64::from_be_bytes(key[2..10].try_into().expect("8 bytes"));
      if !each(created_at, id_of(&key[10..])?)? {
        break;
      }
    }
    Ok(())
  }

  pub fn kind_counts(&self) -> Result<BTreeMap<u16, u64>> {
    let mut counts = BTreeMap::new();
    for row in self.tx.open_table(KIND_COUNT)?.iter()? {
      let (kind, n) = row?;
      counts.insert(kind.value(), n.value());
    }
    Ok(counts)
  }

  /// Every event whose kind has an address (replaceable and addressable), for rebuilding the
  /// replacement index of meta.redb. `each` returns false to stop.
  pub fn addressed(&self, mut each: impl FnMut(Event) -> Result<bool>) -> Result<()> {
    for row in self.tx.open_table(EVENT)?.iter()? {
      let (key, value) = row?;
      let head = event_head(value.value())?;
      if !matches!(head.kind, 0 | 3 | 10000..=19999 | 30000..=39999) {
        continue;
      }
      let event = decode_event(id_of(key.value())?, value.value())?;
      if event.address().is_some() && !each(event)? {
        break;
      }
    }
    Ok(())
  }

  /// The newest batch that ended at or below `seq`.
  pub fn batch_at(&self, seq: u64) -> Result<Option<u64>> {
    Ok(
      self
        .tx
        .open_table(BATCH_END)?
        .range(..=seq)?
        .next_back()
        .transpose()?
        .map(|(_, batch)| batch.value()),
    )
  }

  /// The change feed after `after`: whole batches up to about `limit` seqs and `bytes` of event
  /// JSON. A single batch bigger than that is returned whole. None if nothing is newer.
  pub fn page(&self, after: u64, limit: u64, bytes: usize) -> Result<Option<Page>> {
    let payload = self.payload()?;
    if payload.max_seq <= after {
      return Ok(None);
    }
    let ends = self.tx.open_table(BATCH_END)?;
    // Batch ends after `after`, up to the limit; at least the first one.
    let mut end = None;
    for row in ends.range(after + 1..)? {
      let (seq, _) = row?;
      let seq = seq.value();
      if end.is_some() && seq > after.saturating_add(limit) {
        break;
      }
      end = Some(seq);
      if seq >= after.saturating_add(limit) {
        break;
      }
    }
    let Some(mut end) = end else {
      bail!("events.redb has no batch end after seq {after}");
    };
    let by_seq = self.tx.open_table(BY_SEQ)?;
    let event = self.tx.open_table(EVENT)?;
    let doc = self.tx.open_table(DOC)?;
    let mut puts = Vec::new();
    let mut size = 0;
    for row in by_seq.range(after + 1..=end)? {
      let (seq, id) = row?;
      let (seq, id) = (seq.value(), id_of(id.value())?);
      if seq > end {
        break;
      }
      // The stored record stands for the size; the JSON is about twice that.
      size += event
        .get(id.as_bytes().as_slice())?
        .context("doc without event")?
        .value()
        .len()
        * 2;
      puts.push((seq, id));
      if size >= bytes {
        // Over the budget: end the page with the batch of this put.
        let cut = ends
          .range(seq..)?
          .next()
          .transpose()?
          .map(|(k, _)| k.value())
          .context("batch end missing")?;
        end = end.min(cut);
      }
    }
    let mut deletes = Vec::new();
    for row in self.tx.open_table(GONE)?.range(after + 1..=end)? {
      let (seq, value) = row?;
      let (id, _) = decode_gone(value.value())?;
      let seq = seq.value();
      // Put again later: that version wins anyway.
      if let Some(row) = doc.get(id.as_bytes().as_slice())?
        && doc_seq(row.value())? > seq
      {
        continue;
      }
      deletes.push((seq, id));
    }
    let batch = ends
      .get(end)?
      .map(|batch| batch.value())
      .context("batch end missing")?;
    Ok(Some(Page {
      end,
      batch,
      puts,
      deletes,
    }))
  }

  /// The ids of at most `limit` live documents with seq in `(after, upto]`, ascending by seq.
  pub fn seqs(&self, after: u64, upto: u64, limit: usize) -> Result<Vec<(u64, EventId)>> {
    let mut out = Vec::new();
    if upto <= after {
      return Ok(out);
    }
    for row in self.tx.open_table(BY_SEQ)?.range(after + 1..=upto)? {
      let (seq, id) = row?;
      out.push((seq.value(), id_of(id.value())?));
      if out.len() == limit {
        break;
      }
    }
    Ok(out)
  }

  /// The document `id` if it is still at `seq`.
  pub fn stored_at(&self, id: EventId, seq: u64) -> Result<Option<Stored>> {
    match self.doc(id)? {
      Some(row) if row.seq == seq => {
        let event = self.event(id)?.context("doc without event")?;
        Ok(Some(self.stored_of(event, row)?))
      }
      _ => Ok(None),
    }
  }

  /// Every document id, ascending.
  pub fn sorted_ids(&self) -> Result<Vec<[u8; 32]>> {
    let table = self.tx.open_table(DOC)?;
    let mut ids = Vec::with_capacity(table.len()? as usize);
    for row in table.iter()? {
      let (key, _) = row?;
      ids.push(*id_of(key.value())?.as_bytes());
    }
    Ok(ids)
  }

  /// Rows per table, for checks.
  pub fn counts(&self) -> Result<BTreeMap<&'static str, u64>> {
    let mut counts = BTreeMap::new();
    counts.insert("event", self.tx.open_table(EVENT)?.len()?);
    counts.insert("doc", self.tx.open_table(DOC)?.len()?);
    counts.insert("by_seq", self.tx.open_table(BY_SEQ)?.len()?);
    counts.insert("gone", self.tx.open_table(GONE)?.len()?);
    counts.insert("by_author", self.tx.open_table(BY_AUTHOR)?.len()?);
    counts.insert("by_expiry", self.tx.open_table(BY_EXPIRY)?.len()?);
    counts.insert("by_source", self.tx.open_table(BY_SOURCE)?.len()?);
    Ok(counts)
  }
}
