//! Daily copies of events.redb on the backup volume, and `--restore-events` (plan §2.3).
//!
//! A copy is read from one read transaction (a consistent store at one batch) while ingest goes
//! on, and written in durable chunks of [`CHUNK_ROWS`] rows: one transaction with one final sync
//! of gigabytes stalled a concurrent commit for a long time. The copy is checked with redb's
//! integrity check, hashed, and named `events-<UTC day>-<batch>.redb` with a manifest
//! `events-<UTC day>-<batch>.json` written last. The two newest complete copies are kept.

use std::{
  fs::{self, File},
  io::{self, Read},
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  thread::{self, JoinHandle},
  time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use argus_obs::Metrics;
use redb::{
  Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
  archive,
  files::{atomic_write, sync_dir},
  store::{self, CommitPayload, Store},
  writer::unix_now,
};

pub const DIR: &str = "events";
const CHUNK_ROWS: u64 = 100_000;
const KEEP: usize = 2;
/// The cache of the copy's own database: it is only written in key order.
const COPY_CACHE: usize = 64 << 20;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CopyManifest {
  pub store_id: String,
  pub batch: u64,
  pub max_seq: u64,
  pub gone_floor: u64,
  pub sha256: String,
  pub bytes: u64,
  pub created_at: u64,
}

/// A complete copy: its manifest and file.
#[derive(Clone, Debug)]
pub struct Copy {
  pub manifest: CopyManifest,
  pub path: PathBuf,
}

fn stem(day: u64, batch: u64) -> String {
  format!("events-{day:08}-{batch:020}")
}

/// The complete copies in `dir`, oldest first (by batch, then time).
pub fn copies(dir: &Path) -> Result<Vec<Copy>> {
  let mut out = Vec::new();
  let entries = match fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(out),
    Err(error) => return Err(error.into()),
  };
  for entry in entries {
    let path = entry?.path();
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
      continue;
    };
    if !(name.starts_with("events-") && name.ends_with(".json")) {
      continue;
    }
    let Ok(manifest) = fs::read(&path)
      .map_err(anyhow::Error::from)
      .and_then(|bytes| Ok(serde_json::from_slice::<CopyManifest>(&bytes)?))
    else {
      continue;
    };
    let file = path.with_extension("redb");
    if fs::metadata(&file).is_ok_and(|meta| meta.len() == manifest.bytes) {
      out.push(Copy {
        manifest,
        path: file,
      });
    }
  }
  out.sort_by_key(|copy| (copy.manifest.batch, copy.manifest.created_at));
  Ok(out)
}

fn copy_table<K: redb::Key + 'static, V: redb::Value + 'static>(
  from: &ReadTransaction,
  to: &Database,
  table: TableDefinition<K, V>,
  stop: &dyn Fn() -> bool,
) -> Result<bool>
where
  for<'a> K::SelfType<'a>: std::borrow::Borrow<K::SelfType<'a>>,
  for<'a> V::SelfType<'a>: std::borrow::Borrow<V::SelfType<'a>>,
{
  // An older store lacks the tables of a later schema: the copy keeps them empty.
  let Some(source) = store::optional_table(from, table)? else {
    return Ok(true);
  };
  let mut rows = source.iter()?;
  loop {
    if stop() {
      return Ok(false);
    }
    let mut tx = to.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    let mut taken = 0;
    {
      let mut target = tx.open_table(table)?;
      for row in rows.by_ref() {
        let (key, value) = row?;
        target.insert(key.value(), value.value())?;
        taken += 1;
        if taken == CHUNK_ROWS {
          break;
        }
      }
    }
    tx.commit()?;
    if taken < CHUNK_ROWS {
      return Ok(true);
    }
  }
}

fn sha256_file(path: &Path) -> Result<String> {
  let mut file = File::open(path)?;
  let mut hash = Sha256::new();
  let mut buffer = vec![0; 1 << 20];
  loop {
    let read = file.read(&mut buffer)?;
    if read == 0 {
      break;
    }
    hash.update(&buffer[..read]);
  }
  Ok(hex::encode(hash.finalize()))
}

pub(crate) enum CopyOutcome {
  Done {
    copy: Copy,
    /// The batch of the older copy kept: the archive is needed only above it.
    older: Option<u64>,
  },
  Stopped,
}

/// Copy the store `db` into `dir` as it is in one read transaction.
pub(crate) fn copy(db: &Database, dir: &Path, stop: &dyn Fn() -> bool) -> Result<CopyOutcome> {
  fs::create_dir_all(dir)?;
  // One copy runs at a time: what a failed or killed one left would hold the space this one needs.
  remove_stale_temporaries(dir)?;
  let reader = store::Reader::new(db.begin_read()?)?;
  let payload = reader.payload()?;
  let day = unix_now() / 86_400;
  let name = stem(day, payload.batch);
  let tmp = dir.join(format!(".{name}.redb.tmp"));
  let copied = copy_into(reader, &payload, dir, &name, &tmp, stop);
  if copied.is_err() {
    let _ = fs::remove_file(&tmp);
  }
  copied
}

fn copy_into(
  reader: store::Reader,
  payload: &CommitPayload,
  dir: &Path,
  name: &str,
  tmp: &Path,
  stop: &dyn Fn() -> bool,
) -> Result<CopyOutcome> {
  let tx = reader.transaction();
  let store_id = payload.store_id.clone().context("no store identity")?;
  let target = {
    let mut builder = Database::builder();
    builder.set_cache_size(COPY_CACHE);
    builder.create(tmp).context("create the events copy")?
  };
  {
    let mut init = target.begin_write()?;
    init.set_durability(Durability::Immediate)?;
    store::create_tables(&init)?;
    init.commit()?;
  }
  let done = copy_table(tx, &target, store::HEADER, stop)?
    && copy_table(tx, &target, store::SOURCE_NO, stop)?
    && copy_table(tx, &target, store::EVENT, stop)?
    && copy_table(tx, &target, store::DOC, stop)?
    && copy_table(tx, &target, store::BY_SEQ, stop)?
    && copy_table(tx, &target, store::GONE, stop)?
    && copy_table(tx, &target, store::BATCH_END, stop)?
    && copy_table(tx, &target, store::BY_AUTHOR, stop)?
    && copy_table(tx, &target, store::BY_EXPIRY, stop)?
    && copy_table(tx, &target, store::BY_SOURCE, stop)?
    && copy_table(tx, &target, store::KIND_COUNT, stop)?
    && copy_table(tx, &target, store::EMB_VERSION, stop)?
    && copy_table(tx, &target, store::VECTOR, stop)?
    && copy_table(tx, &target, store::reactions::STATE, stop)?
    && copy_table(tx, &target, store::reactions::BY_TARGET, stop)?
    && copy_table(tx, &target, store::reactions::BY_PERSON, stop)?
    && copy_table(tx, &target, store::reactions::REPLY_BY, stop)?
    && copy_table(tx, &target, store::reactions::DUE, stop)?;
  // The read transaction pins the store's old pages: not held through the check of the copy.
  drop(reader);
  drop(target);
  if !done {
    let _ = fs::remove_file(tmp);
    return Ok(CopyOutcome::Stopped);
  }
  verify_file(tmp, payload)?;
  let sha256 = sha256_file(tmp)?;
  let bytes = fs::metadata(tmp)?.len();
  File::open(tmp)?.sync_all()?;
  let file = dir.join(format!("{name}.redb"));
  fs::rename(tmp, &file)?;
  sync_dir(dir)?;
  let manifest = CopyManifest {
    store_id,
    batch: payload.batch,
    max_seq: payload.max_seq,
    gone_floor: payload.gone_floor,
    sha256,
    bytes,
    created_at: unix_now(),
  };
  atomic_write(
    dir,
    &format!("{name}.json"),
    &serde_json::to_vec_pretty(&manifest)?,
  )?;
  // Retention: the oldest copies go first, then (by the caller) the archive behind them.
  let mut all = copies(dir)?;
  all.retain(|copy| copy.manifest.store_id == manifest.store_id);
  while all.len() > KEEP {
    let old = all.remove(0);
    fs::remove_file(old.path.with_extension("json"))?;
    fs::remove_file(&old.path)?;
  }
  remove_stale_temporaries(dir)?;
  sync_dir(dir)?;
  let older = all.first().map(|copy| copy.manifest.batch);
  Ok(CopyOutcome::Done {
    copy: Copy {
      manifest,
      path: file,
    },
    older,
  })
}

fn remove_stale_temporaries(dir: &Path) -> Result<()> {
  for entry in fs::read_dir(dir)? {
    let path = entry?.path();
    if path
      .file_name()
      .and_then(|name| name.to_str())
      .is_some_and(|name| name.starts_with(".events-") && name.ends_with(".tmp"))
    {
      let _ = fs::remove_file(path);
    }
  }
  Ok(())
}

/// Open a copy read-write on its own, run redb's integrity check and compare its header.
fn verify_file(path: &Path, expected: &CommitPayload) -> Result<()> {
  let mut db = Database::builder()
    .set_cache_size(COPY_CACHE)
    .open(path)
    .context("open the events copy")?;
  // redb panics on a page it cannot decode: a damaged copy, not a crash.
  let intact = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.check_integrity()))
    .map_err(|_| anyhow::anyhow!("the events copy panicked its integrity check"))?
    .context("integrity check of the events copy")?;
  ensure!(intact, "the events copy failed its integrity check");
  let payload = store::Reader::new(db.begin_read()?)?.payload()?;
  ensure!(
    &payload == expected,
    "the events copy header differs from the store"
  );
  Ok(())
}

/// A copy running beside the writer. Dropping it stops it and waits for it.
pub struct EventsCopy {
  thread: Option<JoinHandle<Result<CopyOutcome>>>,
  cancel: Arc<AtomicBool>,
  started: Instant,
}

impl EventsCopy {
  pub(crate) fn spawn(db: Arc<Database>, dir: PathBuf, stop: fn() -> bool) -> io::Result<Self> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::clone(&cancel);
    let thread = thread::Builder::new()
      .name("events-copy".into())
      .spawn(move || {
        tracing::info!(phase = "events_copy_started");
        copy(&db, &dir, &|| cancelled.load(Ordering::Relaxed) || stop())
      })?;
    Ok(Self {
      thread: Some(thread),
      cancel,
      started: Instant::now(),
    })
  }

  pub fn is_finished(&self) -> bool {
    self.thread.as_ref().is_none_or(JoinHandle::is_finished)
  }

  /// Wait for the copy and count it. The batch of the older copy kept, after a success.
  pub fn finish(mut self, metrics: &Metrics) -> Option<Option<u64>> {
    let thread = self.thread.take()?;
    let result = thread
      .join()
      .unwrap_or_else(|_| Err(anyhow::anyhow!("the events copy panicked")));
    let seconds = self.started.elapsed().as_secs_f64();
    match result {
      Ok(CopyOutcome::Done { copy, older }) => {
        metrics.events_copy_seconds.set(seconds);
        metrics
          .events_copy_last_success_timestamp_seconds
          .set(copy.manifest.created_at as i64);
        metrics.journal_archive_gap.set(0);
        tracing::info!(
          phase = "events_copy_finished",
          batch = copy.manifest.batch,
          bytes = copy.manifest.bytes,
          seconds
        );
        Some(older)
      }
      // A stop request (shutdown), not a failure: the next start copies again.
      Ok(CopyOutcome::Stopped) => {
        tracing::info!(phase = "events_copy_stopped", seconds);
        None
      }
      Err(error) => {
        metrics.events_copy_failures_total.inc();
        tracing::warn!(phase = "events_copy_failed", error = %format_args!("{error:#}"));
        None
      }
    }
  }

  /// Ask the copy to stop and wait for it.
  pub fn stop(self, metrics: &Metrics) {
    self.cancel.store(true, Ordering::Relaxed);
    self.finish(metrics);
  }
}

impl Drop for EventsCopy {
  fn drop(&mut self) {
    self.cancel.store(true, Ordering::Relaxed);
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

/// The copy `path` names: a manifest (`.json`) or its `.redb` beside it.
fn resolve(path: &Path) -> Result<Copy> {
  let manifest_path = if path.extension().is_some_and(|ext| ext == "json") {
    path.to_owned()
  } else {
    path.with_extension("json")
  };
  let manifest: CopyManifest = serde_json::from_slice(
    &fs::read(&manifest_path)
      .with_context(|| format!("read the copy manifest {}", manifest_path.display()))?,
  )
  .context("the copy manifest does not decode")?;
  Ok(Copy {
    manifest,
    path: manifest_path.with_extension("redb"),
  })
}

/// `--restore-events`: install the copy as `state/events.redb` and bring it forward with the
/// journal archive. The normal open that follows replays meta.redb's own journal.
pub(crate) fn restore(root: &Path, _backup: &Path, copy: &Path, metrics: &Metrics) -> Result<()> {
  let copy = resolve(copy)?;
  let meta = root.join("meta.redb");
  let identity = crate::writer::meta_identity(&meta)?;
  ensure!(
    identity.as_deref() == Some(copy.manifest.store_id.as_str()),
    "the copy is of another store than meta.redb"
  );
  tracing::info!(
    phase = "events_restore_started",
    batch = copy.manifest.batch,
    bytes = copy.manifest.bytes
  );
  ensure!(
    sha256_file(&copy.path)? == copy.manifest.sha256,
    "the copy does not match its manifest checksum"
  );
  let tmp = root.join(format!(".{}.restore.tmp", store::FILE));
  let _ = fs::remove_file(&tmp);
  fs::copy(&copy.path, &tmp).context("copy the events copy into the data directory")?;
  File::open(&tmp)?.sync_all()?;
  let expected = {
    let db = Database::builder()
      .set_cache_size(COPY_CACHE)
      .open(&tmp)
      .context("open the restored copy")?;
    store::Reader::new(db.begin_read()?)?.payload()?
  };
  verify_file(&tmp, &expected)?;
  ensure!(
    expected.batch == copy.manifest.batch && expected.max_seq == copy.manifest.max_seq,
    "the copy header differs from its manifest"
  );
  let store = Store::open(&tmp, |_| true)?;
  let mut payload = expected;
  let records = archive::records_after(root, &copy.manifest.store_id, payload.batch)?;
  let count = records.len();
  for record in &records {
    payload = store.apply(&payload, record, unix_now())?;
  }
  store.close()?;
  let events = root.join(store::FILE);
  if events.try_exists()? {
    let aside = root.join(format!("{}.replaced-{}", store::FILE, unix_now()));
    fs::rename(&events, &aside)?;
    tracing::warn!(
      phase = "events_restore_kept_old_file",
      "the old events.redb was moved aside"
    );
  }
  fs::rename(&tmp, &events)?;
  sync_dir(root)?;
  metrics.ingest_seq.set(payload.max_seq as i64);
  metrics.ingest_batch.set(payload.batch as i64);
  tracing::info!(
    phase = "events_restore_replayed",
    records = count,
    batch = payload.batch,
    max_seq = payload.max_seq
  );
  if payload.batch < copy.manifest.batch {
    bail!("restore went backwards");
  }
  Ok(())
}
