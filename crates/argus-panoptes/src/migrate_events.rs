//! `argus events-migrate`: the one-shot conversion of a stopped store from the tantivy working
//! index (`state/index`) to `state/events.redb` (plan §3.1 R3, §3.3).
//!
//! The working index is read by several threads; the rows are spilled into 256 bucket files by
//! id (and by author), the small indexes are kept in memory and sorted, and events.redb is written
//! in key order with one durable commit per bucket. Writing rows in the order they are read is
//! about 2.5 times slower (random B-tree inserts), and commits that are not durable bloat the file.
//!
//! The store keeps its identity, batch, positions and every seq, origin_seq, sources and
//! judgement. Then the result is checked against the index (row counts, a spread sample of
//! documents, `by_source` windows, redb's integrity check), renamed into place, and the first copy
//! is taken. `index/`, `snapshots/` and meta.redb are only read.

use std::{
  collections::{BTreeMap, HashMap},
  fs::{self, File},
  io::{BufWriter, Write},
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
  },
  thread,
  time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use argus_index::Fields;
use argus_meta::PinnedFile;
use argus_nostr::EventId;
use redb::{Database, Durability, WriteTransaction};
use tantivy::{
  DocAddress, Searcher, Term,
  collector::Count,
  query::{BooleanQuery, Occur, Query, RangeQuery, TermQuery},
  schema::IndexRecordOption,
};

use crate::{
  events_copy,
  files::sync_dir,
  meta_check::free_bytes,
  store::{
    self, BATCH_END, BY_AUTHOR, BY_EXPIRY, BY_SEQ, BY_SOURCE, CommitPayload, DOC, EVENT, HEADER,
    KIND_COUNT, SOURCE_NO, Store,
    encoding::{
      DocRow, author_key, encode_doc, encode_event, expiry_key, source_key, stored_expiration,
    },
  },
};

pub struct MigrateOptions {
  pub root: PathBuf,
  pub backup: PathBuf,
  /// Where the bucket files go (about 0.4 GiB per million documents); default `state/.events-migrate`.
  pub spill: Option<PathBuf>,
  pub readers: usize,
  /// Only take the first copy of an events.redb an earlier run converted.
  pub copy_only: bool,
}

const SAMPLE: usize = 10_000;
const WINDOWS: usize = 30;
const RANGE_DOCS: usize = 2048;

struct Row {
  id: [u8; 32],
  event: Vec<u8>,
  doc: DocRow,
  sources: Vec<String>,
}

fn durable(db: &Database) -> Result<WriteTransaction> {
  let mut tx = db.begin_write()?;
  tx.set_durability(Durability::Immediate)?;
  Ok(tx)
}

fn directory_bytes(path: &Path) -> Result<u64> {
  let mut bytes = 0;
  for entry in fs::read_dir(path)? {
    let entry = entry?;
    let meta = entry.metadata()?;
    if meta.is_file() {
      bytes += meta.len();
    }
  }
  Ok(bytes)
}

/// The store identity and last batch of a cleanly closed meta.redb, without copying it.
fn meta_state(path: &Path) -> Result<(Option<String>, u64)> {
  let pinned = PinnedFile::open(path, false).context("open meta.redb")?;
  let snapshot = pinned.snapshot()?.context(
    "meta.redb was not closed cleanly: run `just meta-check` (or start and stop ingest) first",
  )?;
  Ok((snapshot.identity()?, snapshot.last_batch()?))
}

pub fn migrate_events(options: &MigrateOptions) -> Result<()> {
  let root = &options.root;
  let lock = fs::OpenOptions::new()
    .read(true)
    .write(true)
    .truncate(false)
    .create(true)
    .open(root.join(".ingest.lock"))
    .context("open the data directory lock")?;
  lock
    .try_lock()
    .context("ingest is running: stop it before events-migrate")?;
  let events = root.join(store::FILE);
  let copies = options.backup.join(events_copy::DIR);
  if options.copy_only {
    ensure!(
      events.try_exists()?,
      "--copy-only needs a converted events.redb"
    );
    let store = Store::open(&events, |_| true)?;
    let copied = first_copy(&store, &copies);
    store.close()?;
    return copied;
  }
  ensure!(
    !events.try_exists()?,
    "events.redb exists already: the store is converted"
  );
  let index_dir = root.join("index");
  let fields = Fields::default();
  let index = fields
    .open_snapshot(&index_dir)
    .context("open the working index (state/index)")?;
  let tantivy_payload = argus_index::CommitPayload::read(&index)?;
  let store_id = tantivy_payload
    .store_id
    .clone()
    .context("the working index has no store identity")?;
  if let Some(current) = read_current(&root.join("snapshots"))? {
    ensure!(
      current == tantivy_payload.batch,
      "snapshots/CURRENT ({current}) differs from the working index ({})",
      tantivy_payload.batch
    );
  }
  let (identity, last_batch) = meta_state(&root.join("meta.redb"))?;
  ensure!(
    identity.as_deref() == Some(store_id.as_str()),
    "meta.redb belongs to another store"
  );
  ensure!(
    last_batch == tantivy_payload.batch,
    "meta.redb is at batch {last_batch}, the index at {}: start and stop ingest once so the \
     journal is applied",
    tantivy_payload.batch
  );
  let spill = options
    .spill
    .clone()
    .unwrap_or_else(|| root.join(".events-migrate"));
  let tmp = root.join(format!(".{}.migrate.tmp", store::FILE));
  // What an interrupted run left. The spill directory may be given on the command line: only a
  // directory this tool made (its marker inside) or an empty one is removed.
  let _ = fs::remove_file(&tmp);
  clear_spill(&spill)?;
  let index_bytes = directory_bytes(&index_dir)?;
  for (dir, need, what) in [
    (root.as_path(), index_bytes, "state (events.redb)"),
    (
      spill.parent().unwrap_or(root.as_path()),
      index_bytes / 2,
      "spill",
    ),
  ] {
    if let Some(free) = free_bytes(dir) {
      ensure!(
        free >= need,
        "not enough free space for the {what}: {free} bytes free, about {need} needed"
      );
    }
  }
  fs::create_dir_all(&spill)?;
  fs::write(spill.join(SPILL_MARKER), b"")?;
  let started = Instant::now();
  tracing::info!(
    phase = "events_migrate_started",
    batch = tantivy_payload.batch,
    max_seq = tantivy_payload.max_seq,
    index_bytes
  );
  let reader: tantivy::IndexReader = index
    .reader_builder()
    .reload_policy(tantivy::ReloadPolicy::Manual)
    .try_into()?;
  let searcher = reader.searcher();
  let payload = CommitPayload {
    schema_version: store::EVENTS_SCHEMA,
    batch: tantivy_payload.batch,
    max_seq: tantivy_payload.max_seq,
    positions: tantivy_payload.positions.clone(),
    spool: tantivy_payload.spool.clone(),
    store_id: Some(store_id),
    gone_floor: tantivy_payload.max_seq,
  };
  let converted =
    convert(&fields, &searcher, &spill, &tmp, &payload, options.readers).and_then(|written| {
      tracing::info!(
        phase = "events_migrate_written",
        documents = written,
        seconds = started.elapsed().as_secs_f64()
      );
      verify(&fields, &searcher, &tmp, &payload).map(|()| written)
    });
  // A failed conversion leaves nothing behind: the half-made store is about the size of the index.
  let _ = fs::remove_dir_all(&spill);
  let written = match converted {
    Ok(written) => written,
    Err(error) => {
      let _ = fs::remove_file(&tmp);
      return Err(error);
    }
  };
  File::open(&tmp)?.sync_all()?;
  fs::rename(&tmp, &events)?;
  sync_dir(root)?;
  tracing::info!(
    phase = "events_migrate_verified",
    seconds = started.elapsed().as_secs_f64()
  );
  drop(searcher);
  drop(reader);
  let store = Store::open(&events, |_| true).map_err(|error| error.context(FirstCopyFailed))?;
  let copied = first_copy(&store, &copies);
  store
    .close()
    .map_err(|error| error.context(FirstCopyFailed))?;
  copied?;
  tracing::info!(
    phase = "events_migrate_finished",
    documents = written,
    seconds = started.elapsed().as_secs_f64()
  );
  drop(lock);
  Ok(())
}

fn read_current(snapshots: &Path) -> Result<Option<u64>> {
  match fs::read_to_string(snapshots.join("CURRENT")) {
    Ok(text) => Ok(Some(text.trim().parse().context("invalid CURRENT")?)),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

/// The context of an error of the first copy, after events.redb is in place: `argus
/// events-migrate` then exits with code 2, and `--copy-only` takes the copy again.
#[derive(Debug)]
pub struct FirstCopyFailed;

impl std::fmt::Display for FirstCopyFailed {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(
      "events.redb is converted but its first copy failed: run `argus events-migrate --copy-only`",
    )
  }
}

/// Marks a spill directory as this tool's, so a rerun may remove it.
const SPILL_MARKER: &str = ".argus-events-migrate";

fn clear_spill(spill: &Path) -> Result<()> {
  let mut entries = match fs::read_dir(spill) {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(error).context("read the spill directory"),
  };
  ensure!(
    entries.next().is_none() || spill.join(SPILL_MARKER).try_exists()?,
    "the spill directory {} is not empty and was not made by events-migrate",
    spill.display()
  );
  fs::remove_dir_all(spill).context("remove the spill directory of an earlier run")
}

fn first_copy(store: &Store, copies: &Path) -> Result<()> {
  first_copy_inner(store, copies).map_err(|error| error.context(FirstCopyFailed))
}

fn first_copy_inner(store: &Store, copies: &Path) -> Result<()> {
  let started = Instant::now();
  match events_copy::copy(&store.database(), copies, &|| false)? {
    events_copy::CopyOutcome::Done { copy, .. } => {
      tracing::info!(
        phase = "events_migrate_copied",
        batch = copy.manifest.batch,
        bytes = copy.manifest.bytes,
        seconds = started.elapsed().as_secs_f64()
      );
      Ok(())
    }
    events_copy::CopyOutcome::Stopped => bail!("the first copy stopped"),
  }
}

/// Live documents as (segment, docs), in ranges of at most [`RANGE_DOCS`].
fn ranges(searcher: &Searcher) -> Vec<(u32, Vec<u32>)> {
  let mut out = Vec::new();
  for (ord, segment) in searcher.segment_readers().iter().enumerate() {
    let alive: Vec<u32> = segment.doc_ids_alive().collect();
    for part in alive.chunks(RANGE_DOCS) {
      out.push((ord as u32, part.to_vec()));
    }
  }
  out
}

fn columns(searcher: &Searcher, address: DocAddress) -> Result<(u64, u64)> {
  let fast = searcher.segment_reader(address.segment_ord).fast_fields();
  let value = |name| -> Result<u64> {
    fast
      .u64(name)?
      .first(address.doc_id)
      .context("missing column")
  };
  Ok((value("seq")?, value("origin_seq")?))
}

fn convert(
  fields: &Fields,
  searcher: &Searcher,
  spill: &Path,
  out: &Path,
  payload: &CommitPayload,
  readers: usize,
) -> Result<u64> {
  let ranges = Arc::new(ranges(searcher));
  let next = Arc::new(AtomicUsize::new(0));
  let (sender, receiver) = mpsc::sync_channel::<Result<Vec<Row>>>(32);
  let workers: Vec<_> = (0..readers.max(1))
    .map(|_| {
      let (fields, searcher, ranges, next, sender) = (
        fields.clone(),
        searcher.clone(),
        Arc::clone(&ranges),
        Arc::clone(&next),
        sender.clone(),
      );
      thread::spawn(move || {
        loop {
          let at = next.fetch_add(1, Ordering::Relaxed);
          let Some((segment, docs)) = ranges.get(at) else {
            return;
          };
          let rows = (|| -> Result<Vec<Row>> {
            let mut rows = Vec::with_capacity(docs.len());
            for &doc in docs {
              let address = DocAddress::new(*segment, doc);
              let stored = fields.stored_indexed_event(&searcher, address)?;
              let (seq, origin_seq) = columns(&searcher, address)?;
              let event = &stored.event;
              rows.push(Row {
                id: *event.id.as_bytes(),
                event: encode_event(event),
                doc: DocRow {
                  seq,
                  origin_seq,
                  judge_version: stored.judge_version,
                  created_at: event.created_at,
                  kind: event.kind,
                  expiration: stored_expiration(event),
                  author: event.pubkey,
                  sources: Vec::new(),
                  annotations: stored.annotations.clone(),
                  ml: None,
                },
                sources: stored
                  .sources
                  .iter()
                  .map(|source| source.expose().clone())
                  .collect(),
              });
            }
            Ok(rows)
          })();
          let failed = rows.is_err();
          if sender.send(rows).is_err() || failed {
            return;
          }
        }
      })
    })
    .collect();
  drop(sender);
  let open = |name: String| -> Result<BufWriter<File>> {
    Ok(BufWriter::with_capacity(
      64 * 1024,
      File::create(spill.join(name))?,
    ))
  };
  let mut event_files = (0..256)
    .map(|b| open(format!("event-{b:03}")))
    .collect::<Result<Vec<_>>>()?;
  let mut author_files = (0..256)
    .map(|b| open(format!("author-{b:03}")))
    .collect::<Result<Vec<_>>>()?;
  let mut seqs: Vec<(u64, [u8; 32])> = Vec::new();
  let mut sources: Vec<([u8; 42], u16)> = Vec::new();
  let mut expiries: Vec<[u8; 40]> = Vec::new();
  let mut numbers: HashMap<String, u16> = HashMap::new();
  let mut kinds: BTreeMap<u16, u64> = BTreeMap::new();
  let mut written = 0u64;
  let mut ends = BTreeMap::new();
  ends.insert(payload.max_seq, payload.batch);
  for rows in receiver {
    for mut row in rows? {
      let mut nos = Vec::with_capacity(row.sources.len());
      for name in &row.sources {
        let len = u16::try_from(numbers.len()).context("too many sources")?;
        nos.push(*numbers.entry(name.clone()).or_insert(len));
      }
      nos.sort_unstable();
      nos.dedup();
      row.doc.sources = nos;
      let id = EventId::from_bytes(row.id);
      let doc = encode_doc(&row.doc);
      let file = &mut event_files[usize::from(row.id[0])];
      file.write_all(&row.id)?;
      file.write_all(&(row.event.len() as u32).to_le_bytes())?;
      file.write_all(&row.event)?;
      file.write_all(&(doc.len() as u32).to_le_bytes())?;
      file.write_all(&doc)?;
      author_files[usize::from(row.doc.author.as_bytes()[0])]
        .write_all(&author_key(&row.doc.author, &id))?;
      seqs.push((row.doc.seq, row.id));
      for &no in &row.doc.sources {
        sources.push((source_key(no, row.doc.created_at, &id), row.doc.kind));
      }
      if let Some(at) = row.doc.expiration {
        expiries.push(expiry_key(at, &id));
      }
      *kinds.entry(row.doc.kind).or_default() += 1;
      written += 1;
      if written.is_multiple_of(1_000_000) {
        tracing::info!(phase = "events_migrate_progress", documents = written);
      }
    }
  }
  for worker in workers {
    worker
      .join()
      .map_err(|_| anyhow::anyhow!("a reader thread panicked"))?;
  }
  ensure!(
    written == searcher.num_docs(),
    "read {written} documents of {}",
    searcher.num_docs()
  );
  for file in event_files.iter_mut().chain(author_files.iter_mut()) {
    file.flush()?;
  }
  drop(event_files);
  drop(author_files);
  tracing::info!(phase = "events_migrate_spilled", documents = written);

  let db = store::builder().create(out).context("create events.redb")?;
  let tx = durable(&db)?;
  store::create_tables(&tx)?;
  tx.commit()?;
  for bucket in 0..256 {
    let path = spill.join(format!("event-{bucket:03}"));
    let bytes = fs::read(&path)?;
    let mut records = Vec::new();
    let mut at = 0;
    let field = |at: &mut usize, len: usize| -> Result<&[u8]> {
      let slice = bytes.get(*at..*at + len).context("truncated spill file")?;
      *at += len;
      Ok(slice)
    };
    while at < bytes.len() {
      let id = field(&mut at, 32)?;
      let len = u32::from_le_bytes(field(&mut at, 4)?.try_into()?) as usize;
      let event = field(&mut at, len)?;
      let len = u32::from_le_bytes(field(&mut at, 4)?.try_into()?) as usize;
      let doc = field(&mut at, len)?;
      records.push((id, event, doc));
    }
    records.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let tx = durable(&db)?;
    {
      let mut table = tx.open_table(EVENT)?;
      for (id, event, _) in &records {
        table.insert(*id, *event)?;
      }
      let mut table = tx.open_table(DOC)?;
      for (id, _, doc) in &records {
        table.insert(*id, *doc)?;
      }
    }
    tx.commit()?;
    fs::remove_file(path)?;
  }
  for bucket in 0..256 {
    let path = spill.join(format!("author-{bucket:03}"));
    let bytes = fs::read(&path)?;
    let mut keys: Vec<&[u8; 64]> = bytes.as_chunks::<64>().0.iter().collect();
    keys.sort_unstable();
    let tx = durable(&db)?;
    {
      let mut table = tx.open_table(BY_AUTHOR)?;
      for key in keys {
        table.insert(key.as_slice(), ())?;
      }
    }
    tx.commit()?;
    fs::remove_file(path)?;
  }
  seqs.sort_unstable();
  sources.sort_unstable();
  expiries.sort_unstable();
  for chunk in seqs.chunks(500_000) {
    let tx = durable(&db)?;
    {
      let mut table = tx.open_table(BY_SEQ)?;
      for (seq, id) in chunk {
        table.insert(*seq, id.as_slice())?;
      }
    }
    tx.commit()?;
  }
  for chunk in sources.chunks(500_000) {
    let tx = durable(&db)?;
    {
      let mut table = tx.open_table(BY_SOURCE)?;
      for (key, kind) in chunk {
        table.insert(key.as_slice(), *kind)?;
      }
    }
    tx.commit()?;
  }
  let tx = durable(&db)?;
  {
    let mut table = tx.open_table(BY_EXPIRY)?;
    for key in &expiries {
      table.insert(key.as_slice(), ())?;
    }
    let mut table = tx.open_table(SOURCE_NO)?;
    for (name, no) in &numbers {
      table.insert(name.as_str(), *no)?;
    }
    let mut table = tx.open_table(KIND_COUNT)?;
    for (kind, count) in &kinds {
      table.insert(*kind, *count)?;
    }
    let mut table = tx.open_table(BATCH_END)?;
    for (seq, batch) in &ends {
      table.insert(*seq, *batch)?;
    }
    let mut header = tx.open_table(HEADER)?;
    header.insert("payload", serde_json::to_vec(payload)?.as_slice())?;
  }
  tx.commit()?;
  drop(db);
  Ok(written)
}

/// Plan §3.3: counts, a spread sample, `by_source` windows, the integrity check.
fn verify(
  fields: &Fields,
  searcher: &Searcher,
  path: &Path,
  expected: &CommitPayload,
) -> Result<()> {
  let started = Instant::now();
  let mut db = store::builder().open(path)?;
  ensure!(
    db.check_integrity()?,
    "the new events.redb failed its integrity check"
  );
  let reader = store::Reader::of(&db)?;
  ensure!(
    &reader.payload()? == expected,
    "the header of events.redb differs from the index payload"
  );
  let live = searcher.num_docs();
  let counts = reader.counts()?;
  for table in ["event", "doc", "by_seq", "by_author"] {
    ensure!(
      counts[table] == live,
      "{table} has {} rows, the index {live} documents",
      counts[table]
    );
  }
  let kinds: u64 = reader.kind_counts()?.values().sum();
  ensure!(kinds == live, "kind counts sum to {kinds}, not {live}");
  // A spread sample of documents, compared field by field.
  let all = ranges(searcher);
  let total: usize = all.iter().map(|(_, docs)| docs.len()).sum();
  let step = (total / SAMPLE).max(1);
  let mut n = 0usize;
  let mut sampled = 0usize;
  let mut expiries = 0u64;
  let mut source_rows = 0u64;
  let mut windows = Vec::new();
  for (segment, docs) in &all {
    let fast = searcher.segment_reader(*segment).fast_fields();
    let expiration = fast.u64("expiration")?;
    let source_column = fast.str("source")?.context("missing source column")?;
    for &doc in docs {
      let address = DocAddress::new(*segment, doc);
      if expiration.first(doc).is_some_and(|at| at != u64::MAX) {
        expiries += 1;
      }
      source_rows += source_column.term_ords(doc).count() as u64;
      if n.is_multiple_of(step) {
        let indexed = fields.stored_indexed_event(searcher, address)?;
        let (seq, origin_seq) = columns(searcher, address)?;
        let stored = reader
          .stored(indexed.event.id)?
          .context("a document of the index is missing in events.redb")?;
        ensure!(
          serde_json::to_vec(&stored.indexed.event)? == serde_json::to_vec(&indexed.event)?
            && stored.indexed.sources == indexed.sources
            && stored.indexed.judge_version == indexed.judge_version
            && stored.indexed.annotations == indexed.annotations
            && stored.seq == seq
            && stored.origin_seq == origin_seq,
          "a sampled document differs between the index and events.redb"
        );
        sampled += 1;
        if windows.len() < WINDOWS
          && let Some(source) = indexed.sources.iter().next()
        {
          let at = indexed.event.created_at;
          windows.push((source.clone(), at.saturating_sub(43_200), at + 43_200));
        }
      }
      n += 1;
    }
  }
  ensure!(
    counts["by_expiry"] == expiries,
    "by_expiry has {} rows, the index {expiries} expiring documents",
    counts["by_expiry"]
  );
  ensure!(
    counts["by_source"] == source_rows,
    "by_source has {} rows, the index {source_rows} source entries",
    counts["by_source"]
  );
  for (source, since, until) in &windows {
    let query = BooleanQuery::new(vec![
      (
        Occur::Must,
        Box::new(TermQuery::new(
          Term::from_field_text(fields.source, source.expose()),
          IndexRecordOption::Basic,
        )) as Box<dyn Query>,
      ),
      (
        Occur::Must,
        Box::new(RangeQuery::new(
          std::ops::Bound::Included(Term::from_field_u64(fields.created_at, *since)),
          std::ops::Bound::Included(Term::from_field_u64(fields.created_at, *until)),
        )),
      ),
    ]);
    let tantivy = searcher.search(&query, &Count)? as u64;
    let mut redb = 0u64;
    reader.source_window(source, *since, *until, None, |_, _| {
      redb += 1;
      Ok(true)
    })?;
    ensure!(
      tantivy == redb,
      "a by_source window has {redb} rows, the index {tantivy}"
    );
  }
  tracing::info!(
    phase = "events_migrate_checked",
    documents = live,
    sampled,
    windows = windows.len(),
    seconds = started.elapsed().as_secs_f64()
  );
  Ok(())
}
