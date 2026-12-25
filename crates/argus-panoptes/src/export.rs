//! The daily metadata export (D49, docs/history/meta-export.md).
//!
//! A generation is two files in the backup directory:
//!
//! * `meta-<day>-<sha256 prefix>.jsonl.zst`: the zstd-compressed JSONL export;
//! * `meta-<day>-<sha256 prefix>.manifest.json`: its [`Manifest`], written last. A generation
//!   without a manifest is incomplete: nothing may upload or restore it.
//!
//! The name holds the digest of the data, so a manifest never describes other bytes than those
//! beside it, also while a day is exported again. [`KEEP_DAILY`] newest generations are kept, and
//! [`KEEP_WEEKLY`] older ones that were the first of their ISO week. Only files with these names
//! (and the uncompressed `meta-<day>.jsonl` of earlier releases) are ever removed, never a
//! directory.
//!
//! The export reads one redb read transaction, taken by the writer between two batches, and runs
//! beside it on a thread of its own ([`Backup`]).

use std::{
  collections::BTreeSet,
  fs::{self, File},
  io::{self, BufWriter, Write},
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  thread::{self, JoinHandle},
  time::{Instant, SystemTime, UNIX_EPOCH},
};

use argus_meta::Snapshot;
use argus_obs::{BackupFailure, Metrics};
use argus_rules::MetaOp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::sync_dir;

/// Version 3 is the version 2 JSONL (schema 2 rows) compressed, with a manifest. A restore also
/// reads the uncompressed versions 1 (whole kind 5 events) and 2.
pub const EXPORT_VERSION: u64 = 3;
pub(crate) const DATA_SUFFIX: &str = ".jsonl.zst";
const MANIFEST_SUFFIX: &str = ".manifest.json";
const TEMP_PREFIX: &str = ".export-";
const TEMP_SUFFIX: &str = ".tmp";
/// Measured on the 7.23 M-deletion store (docs/history/meta-export.md): mostly random hex, where level 3
/// writes more bytes than level 1 and takes twice as long.
const LEVEL: i32 = 1;
const KEEP_DAILY: usize = 7;
const KEEP_WEEKLY: usize = 4;
/// Seconds before a day's export is tried again after it failed for lack of room or on I/O, and how
/// often at most.
pub const RETRY_SECONDS: u64 = 3_600;
const RETRIES: u32 = 3;
const DAY_SECONDS: u64 = 86_400;
/// How far past the clock the date of an export may lie.
const FUTURE_MARGIN_SECONDS: u64 = 3_600;
/// Compressed bytes between two syncs, so the last sync, which cannot be stopped, is short.
const SYNC_BYTES: u64 = 32 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerationKind {
  Daily,
  /// The first generation of its ISO week.
  Weekly,
}

impl GenerationKind {
  fn label(self) -> &'static str {
    match self {
      Self::Daily => "daily",
      Self::Weekly => "weekly",
    }
  }
}

/// Rows of an export by kind of row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RowCounts {
  pub id_tombstone: u64,
  pub address_tombstone: u64,
  pub kind5: u64,
  pub replacement: u64,
  pub exclusion: u64,
  /// Authors who vanished (NIP-62). Left out when there are none, as in earlier releases.
  #[serde(default, skip_serializing_if = "is_zero")]
  pub vanished: u64,
}

fn is_zero(count: &u64) -> bool {
  *count == 0
}

impl RowCounts {
  pub(crate) fn count(&mut self, op: &MetaOp) {
    let count = match op {
      MetaOp::IdTombstone { .. } => &mut self.id_tombstone,
      MetaOp::AddressTombstone { .. } => &mut self.address_tombstone,
      MetaOp::Kind5 { .. } => &mut self.kind5,
      MetaOp::Replacement { .. } => &mut self.replacement,
      MetaOp::Exclusion { .. } => &mut self.exclusion,
      MetaOp::Vanish { .. } => &mut self.vanished,
      // No export holds another row.
      _ => return,
    };
    *count += 1;
  }

  pub fn total(&self) -> u64 {
    self.id_tombstone
      + self.address_tombstone
      + self.kind5
      + self.replacement
      + self.exclusion
      + self.vanished
  }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
  /// [`EXPORT_VERSION`].
  pub format_version: u64,
  /// The metadata schema the rows came from.
  pub schema_version: u64,
  /// The name of the compressed file.
  pub file: String,
  /// SHA-256 of the compressed file, in hex.
  pub sha256: String,
  /// Size of the compressed file in bytes.
  pub size: u64,
  pub rows: RowCounts,
  /// UNIX seconds.
  pub created_at: u64,
  pub generation_kind: GenerationKind,
  /// The identity of the store that was exported.
  pub store_id: String,
  /// The batch of the store at the time of the export.
  pub batch: u64,
}

/// The manifest path of a compressed export, if it is named like one.
pub(crate) fn manifest_path(export: &Path) -> Option<PathBuf> {
  let stem = export.file_name()?.to_str()?.strip_suffix(DATA_SUFFIX)?;
  Some(export.with_file_name(format!("{stem}{MANIFEST_SUFFIX}")))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The ISO week (Monday to Sunday, UTC) of a UNIX day, as a running number. Day 0 was a Thursday.
fn week(day: u64) -> u64 {
  (day + 3) / 7
}

/// A complete generation in the backup directory.
#[derive(Debug)]
struct Generation {
  day: u64,
  /// `created_at` and `batch` of the manifest: which of two exports of a day is newer.
  made: (u64, u64),
  /// In the order they are removed: the manifest first.
  files: Vec<PathBuf>,
  /// `None` for an uncompressed export of an earlier release, which has no manifest.
  manifest: Option<(String, GenerationKind)>,
}

#[derive(Default)]
struct Listing {
  generations: Vec<Generation>,
  /// What an interrupted export left: temporary files, and a data file or a manifest alone.
  leftovers: Vec<PathBuf>,
}

fn day_of(digits: &str) -> Option<u64> {
  digits
    .bytes()
    .all(|byte| byte.is_ascii_digit())
    .then(|| digits.parse().ok())
    .flatten()
}

/// `meta-<day>-<12 hex digits>`.
fn day_of_stem(stem: &str) -> Option<u64> {
  let (day, digest) = stem.strip_prefix("meta-")?.split_once('-')?;
  (digest.len() == 12 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then(|| day_of(day))
    .flatten()
}

fn list(dir: &Path) -> io::Result<Listing> {
  let mut listing = Listing::default();
  let (mut data, mut manifests) = (BTreeSet::new(), BTreeSet::new());
  for entry in fs::read_dir(dir)? {
    let entry = entry?;
    // Neither a directory nor a symlink is ever ours.
    if !entry.file_type()?.is_file() {
      continue;
    }
    let Ok(name) = entry.file_name().into_string() else {
      continue;
    };
    if name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX) {
      listing.leftovers.push(entry.path());
    } else if let Some(stem) = name.strip_suffix(DATA_SUFFIX)
      && day_of_stem(stem).is_some()
    {
      data.insert(stem.to_owned());
    } else if let Some(stem) = name.strip_suffix(MANIFEST_SUFFIX)
      && day_of_stem(stem).is_some()
    {
      manifests.insert(stem.to_owned());
    } else if let Some(day) = name
      .strip_prefix("meta-")
      .and_then(|rest| rest.strip_suffix(".jsonl"))
      .and_then(day_of)
    {
      listing.generations.push(Generation {
        day,
        made: (0, 0),
        files: vec![entry.path()],
        manifest: None,
      });
    }
  }
  let path = |stem: &str, suffix: &str| dir.join(format!("{stem}{suffix}"));
  for stem in data.difference(&manifests) {
    listing.leftovers.push(path(stem, DATA_SUFFIX));
  }
  for stem in manifests.difference(&data) {
    listing.leftovers.push(path(stem, MANIFEST_SUFFIX));
  }
  for stem in manifests.intersection(&data) {
    let manifest = path(stem, MANIFEST_SUFFIX);
    // A manifest that cannot be read or parsed is neither counted nor removed: an operator has to
    // look.
    let Some(parsed) = fs::read(&manifest)
      .ok()
      .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
    else {
      continue;
    };
    listing.generations.push(Generation {
      day: day_of_stem(stem).expect("checked above"),
      made: (parsed.created_at, parsed.batch),
      files: vec![manifest, path(stem, DATA_SUFFIX)],
      manifest: Some((parsed.store_id, parsed.generation_kind)),
    });
  }
  Ok(listing)
}

/// Whether `dir` holds a complete export of the store `store_id` made on `day`.
pub(crate) fn exists(dir: &Path, day: u64, store_id: &str) -> bool {
  list(dir).is_ok_and(|listing| {
    listing.generations.iter().any(|generation| {
      generation.day == day
        && generation
          .manifest
          .as_ref()
          .is_some_and(|(store, _)| store == store_id)
    })
  })
}

/// When the newest complete export in `dir` was made (`created_at` of its manifest). One dated
/// beyond the clock was made while the clock was wrong: it would hide that no export succeeds, so
/// it is not counted, and reported.
pub fn newest_export(dir: &Path) -> Option<u64> {
  let limit = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
    + FUTURE_MARGIN_SECONDS;
  let (future, past): (Vec<_>, Vec<_>) = list(dir)
    .ok()?
    .generations
    .into_iter()
    .filter(|generation| generation.manifest.is_some())
    .map(|generation| generation.made.0)
    .partition(|created_at| *created_at > limit);
  if !future.is_empty() {
    tracing::warn!(
      phase = "backup_future_dated",
      generations = future.len(),
      "metadata exports dated in the future are not counted as the newest"
    );
  }
  past.into_iter().max()
}

/// The generations that retention removes.
fn expired(mut generations: Vec<Generation>) -> Vec<Generation> {
  generations.sort_by_key(|generation| std::cmp::Reverse((generation.day, generation.made)));
  let weekly: Vec<bool> = generations
    .iter()
    .map(|generation| match &generation.manifest {
      Some((_, kind)) => *kind == GenerationKind::Weekly,
      // An export without a manifest stands for its week when it is the oldest of it and no
      // generation with a manifest does.
      None => !generations.iter().any(|other| {
        week(other.day) == week(generation.day)
          && (other.day < generation.day
            || matches!(other.manifest, Some((_, GenerationKind::Weekly))))
      }),
    })
    .collect();
  let mut kept_weekly = 0;
  generations
    .into_iter()
    .zip(weekly)
    .skip(KEEP_DAILY)
    .filter_map(|(generation, weekly)| {
      if weekly && kept_weekly < KEEP_WEEKLY {
        kept_weekly += 1;
        None
      } else {
        Some(generation)
      }
    })
    .collect()
}

fn remove(path: &Path) -> io::Result<()> {
  match fs::remove_file(path) {
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
    result => result,
  }
}

#[derive(Debug)]
pub struct Failure {
  pub reason: BackupFailure,
  pub os_error: Option<i32>,
}

impl From<io::Error> for Failure {
  fn from(error: io::Error) -> Self {
    let reason = match error.kind() {
      io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => BackupFailure::NoSpace,
      _ => BackupFailure::Io,
    };
    Self {
      reason,
      os_error: error.raw_os_error(),
    }
  }
}

impl From<argus_meta::Error> for Failure {
  fn from(error: argus_meta::Error) -> Self {
    match error {
      // What the row writer returned.
      argus_meta::Error::Create(error) => error.into(),
      _ => Self {
        reason: BackupFailure::Metadata,
        os_error: None,
      },
    }
  }
}

#[derive(Debug)]
pub enum Outcome {
  /// The new generation is complete. `retention` says whether removing older ones failed.
  Exported {
    manifest: Box<Manifest>,
    retention: Option<Failure>,
  },
  /// The stop condition asked to give up; nothing of this export is left.
  Stopped,
}

/// The compressed file under construction: counts, hashes and syncs what reaches it.
struct Sink<'a> {
  file: &'a mut File,
  digest: Sha256,
  size: u64,
  unsynced: u64,
}

impl Write for Sink<'_> {
  fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
    let written = self.file.write(bytes)?;
    self.digest.update(&bytes[..written]);
    self.size += written as u64;
    self.unsynced += written as u64;
    if self.unsynced >= SYNC_BYTES {
      self.file.sync_data()?;
      self.unsynced = 0;
    }
    Ok(written)
  }

  fn flush(&mut self) -> io::Result<()> {
    self.file.flush()
  }
}

/// One export of one snapshot of the metadata.
pub struct ExportJob {
  dir: PathBuf,
  day: u64,
  snapshot: Snapshot,
  store_id: String,
  batch: u64,
  /// An export this one must not remove.
  keep: Option<PathBuf>,
}

impl ExportJob {
  /// `snapshot` is the store as of `batch`; `day` is the UNIX day the generation is for.
  pub fn new(dir: &Path, day: u64, snapshot: Snapshot, store_id: String, batch: u64) -> Self {
    Self {
      dir: dir.to_owned(),
      day,
      snapshot,
      store_id,
      batch,
      keep: None,
    }
  }

  /// Never remove the generation that holds the file `path`: a restore keeps the export it read.
  pub fn keeping(mut self, path: Option<&Path>) -> Self {
    self.keep = path.and_then(|path| fs::canonicalize(path).ok());
    self
  }

  /// Write the generation, then remove the ones retention no longer keeps. `stop` is polled while
  /// the store is read. On any failure, and after a stop, the older generations stay and nothing
  /// of this one is left.
  pub fn run(self, stop: &dyn Fn() -> bool) -> Result<Outcome, Failure> {
    fs::create_dir_all(&self.dir)?;
    // What an interrupted export left takes the room this one needs.
    for path in list(&self.dir)?.leftovers {
      remove(&path)?;
    }
    let temporary = || {
      tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .suffix(TEMP_SUFFIX)
        .tempfile_in(&self.dir)
    };
    // Dropping a temporary file removes it, on every early return.
    let mut data = temporary()?;
    let Some((sha256, size, rows)) = self.write_rows(data.as_file_mut(), stop)? else {
      return Ok(Outcome::Stopped);
    };
    data.as_file().sync_all()?;

    let stem = format!("meta-{:010}-{}", self.day, &sha256[..12]);
    let data_path = self.dir.join(format!("{stem}{DATA_SUFFIX}"));
    let manifest_path = self.dir.join(format!("{stem}{MANIFEST_SUFFIX}"));
    let first_of_week = !list(&self.dir)?.generations.iter().any(|generation| {
      generation.day != self.day
        && week(generation.day) == week(self.day)
        && generation
          .manifest
          .as_ref()
          .is_some_and(|(store, _)| *store == self.store_id)
    });
    let manifest = Manifest {
      format_version: EXPORT_VERSION,
      schema_version: argus_meta::SCHEMA_VERSION,
      file: format!("{stem}{DATA_SUFFIX}"),
      sha256,
      size,
      rows,
      created_at: SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs(),
      generation_kind: if first_of_week {
        GenerationKind::Weekly
      } else {
        GenerationKind::Daily
      },
      store_id: self.store_id.clone(),
      batch: self.batch,
    };
    // The same bytes exported again keep their complete generation if the manifest fails.
    let existed = manifest_path.is_file();
    data.persist(&data_path).map_err(|error| error.error)?;
    let written = (|| -> io::Result<()> {
      // The data must be durably named before a manifest can name it.
      sync_dir(&self.dir)?;
      let mut file = temporary()?;
      serde_json::to_writer(&mut file, &manifest)?;
      file.write_all(b"\n")?;
      file.as_file().sync_all()?;
      file.persist(&manifest_path).map_err(|error| error.error)?;
      sync_dir(&self.dir)
    })();
    if let Err(error) = written {
      if !existed {
        let _ = remove(&manifest_path);
        let _ = remove(&data_path);
      }
      return Err(error.into());
    }
    let retention = self.retain(&manifest_path).err().map(|error| Failure {
      reason: BackupFailure::Retention,
      os_error: error.raw_os_error(),
    });
    Ok(Outcome::Exported {
      manifest: Box::new(manifest),
      retention,
    })
  }

  /// Compress the export into `file`: its digest, size and row counts, or `None` after a stop.
  fn write_rows(
    &self,
    file: &mut File,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<(String, u64, RowCounts)>, Failure> {
    let sink = Sink {
      file,
      digest: Sha256::new(),
      size: 0,
      unsynced: 0,
    };
    let mut encoder = zstd::stream::write::Encoder::new(sink, LEVEL)?;
    encoder.include_checksum(true)?;
    let mut writer = BufWriter::with_capacity(1 << 17, encoder);
    let header = serde_json::json!({
      "version": EXPORT_VERSION,
      "store_id": self.store_id,
      "batch": self.batch
    });
    writeln!(writer, "{header}")?;
    let mut rows = RowCounts::default();
    let complete = self.snapshot.export_until(stop, |op| {
      rows.count(&op);
      serde_json::to_writer(&mut writer, &op)?;
      writer.write_all(b"\n")
    })?;
    if !complete {
      return Ok(None);
    }
    writeln!(writer, "{{\"rows\":{}}}", rows.total())?;
    let sink = writer
      .into_inner()
      .map_err(|error| error.into_error())?
      .finish()?;
    Ok(Some((hex(&sink.digest.finalize()), sink.size, rows)))
  }

  /// Only after the new generation is complete: remove the earlier exports of a day that has a
  /// newer one of the same store, then what the retention no longer keeps.
  fn retain(&self, new: &Path) -> io::Result<()> {
    let mut generations = list(&self.dir)?.generations;
    // The new one first, then the newest first: the first of a day and store is the one it keeps.
    generations.sort_by_key(|generation| {
      std::cmp::Reverse((
        generation.files.first().is_some_and(|file| file == new),
        generation.day,
        generation.made,
      ))
    });
    let mut seen = BTreeSet::new();
    let (replaced, others): (Vec<_>, Vec<_>) =
      generations
        .into_iter()
        .partition(|generation| match &generation.manifest {
          Some((store, _)) => !seen.insert((generation.day, store.clone())),
          None => false,
        });
    for generation in replaced.into_iter().chain(expired(others)) {
      // The new one stays also when it sorts as old, after the clock went back.
      let kept = generation.files.iter().any(|file| {
        file == new
          || self
            .keep
            .as_ref()
            .is_some_and(|keep| fs::canonicalize(file).is_ok_and(|file| file == *keep))
      });
      if kept {
        continue;
      }
      for path in &generation.files {
        remove(path)?;
      }
    }
    sync_dir(&self.dir)
  }

  /// [`ExportJob::run`] with its log lines. Counts only, never a row.
  pub(crate) fn run_logged(self, stop: &dyn Fn() -> bool) -> Result<Outcome, Failure> {
    let (day, batch) = (self.day, self.batch);
    let started = Instant::now();
    let result = self.run(stop);
    let duration_ms = started.elapsed().as_millis() as u64;
    match &result {
      Ok(Outcome::Exported {
        manifest,
        retention,
      }) => {
        tracing::info!(
          phase = "backup_finished",
          day,
          batch,
          duration_ms,
          bytes = manifest.size,
          rows = manifest.rows.total(),
          generation_kind = manifest.generation_kind.label()
        );
        if let Some(failure) = retention {
          tracing::warn!(
            phase = "backup_failed",
            day,
            reason = failure.reason.label(),
            os_error = failure.os_error,
            "removing old metadata exports failed"
          );
        }
      }
      Ok(Outcome::Stopped) => {
        tracing::info!(phase = "backup_stopped", day, duration_ms);
      }
      Err(failure) => warn_failed(day, failure),
    }
    result
  }
}

pub(crate) fn warn_failed(day: u64, failure: &Failure) {
  tracing::warn!(
    phase = "backup_failed",
    day,
    reason = failure.reason.label(),
    os_error = failure.os_error,
    "metadata export failed; the previous generations are kept"
  );
}

/// When a running ingest exports: once per UNIX day, and again after a back-off while that day's
/// attempt failed for a cause that may pass.
#[derive(Debug)]
pub struct Schedule {
  retry_seconds: u64,
  day: Option<u64>,
  retries: u32,
  retry_at: Option<u64>,
}

impl Schedule {
  pub fn new(retry_seconds: u64) -> Self {
    Self {
      retry_seconds,
      day: None,
      retries: 0,
      retry_at: None,
    }
  }

  /// The day to export at `now` (UNIX seconds), if one is due.
  pub fn due(&self, now: u64) -> Option<u64> {
    let day = now / DAY_SECONDS;
    (self.day != Some(day) || self.retry_at.is_some_and(|at| now >= at)).then_some(day)
  }

  /// The export of `day` is being dealt with.
  pub fn started(&mut self, day: u64) {
    if self.day.replace(day) != Some(day) {
      self.retries = 0;
    }
    self.retry_at = None;
  }

  /// That attempt failed at `now`.
  pub fn failed(&mut self, now: u64, reason: BackupFailure) {
    if matches!(reason, BackupFailure::NoSpace | BackupFailure::Io) && self.retries < RETRIES {
      self.retries += 1;
      self.retry_at = Some(now + self.retry_seconds);
    }
  }
}

/// Count what an export did.
pub(crate) fn record(result: &Result<Outcome, Failure>, metrics: &Metrics) {
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs();
  match result {
    Ok(Outcome::Exported {
      manifest,
      retention,
    }) => {
      metrics
        .backup_last_success_timestamp_seconds
        .set(manifest.created_at as i64);
      if let Some(failure) = retention {
        // Never older than the success it came with, so it stays visible.
        metrics.count_backup_failure(failure.reason, now.max(manifest.created_at));
      }
    }
    Ok(Outcome::Stopped) => (),
    Err(failure) => metrics.count_backup_failure(failure.reason, now),
  }
}

/// An export running beside the writer. Dropping it asks it to stop and waits for it, so it never
/// outlives the metadata file it reads.
pub struct Backup {
  thread: Option<JoinHandle<Result<Outcome, Failure>>>,
  cancel: Arc<AtomicBool>,
  day: u64,
}

impl Backup {
  pub(crate) fn spawn(job: ExportJob, stop: fn() -> bool) -> io::Result<Self> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::clone(&cancel);
    let day = job.day;
    let thread = thread::Builder::new()
      .name("meta-export".into())
      .spawn(move || job.run_logged(&|| cancelled.load(Ordering::Relaxed) || stop()))?;
    Ok(Self {
      thread: Some(thread),
      cancel,
      day,
    })
  }

  pub fn is_finished(&self) -> bool {
    self.thread.as_ref().is_none_or(JoinHandle::is_finished)
  }

  /// Wait for the export and count what it did. The reason is returned when no new generation was
  /// written because of a failure.
  pub fn finish(mut self, metrics: &Metrics) -> Option<BackupFailure> {
    let thread = self.thread.take()?;
    let result = thread.join().unwrap_or_else(|_| {
      // redb panics on a page it cannot decode.
      let failure = Failure {
        reason: BackupFailure::Metadata,
        os_error: None,
      };
      warn_failed(self.day, &failure);
      Err(failure)
    });
    record(&result, metrics);
    result.err().map(|failure| failure.reason)
  }

  /// Ask the export to stop, wait for it and count what it did.
  pub fn stop(self, metrics: &Metrics) {
    self.cancel.store(true, Ordering::Relaxed);
    self.finish(metrics);
  }
}

impl Drop for Backup {
  fn drop(&mut self) {
    self.cancel.store(true, Ordering::Relaxed);
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn generation(day: u64, kind: Option<GenerationKind>) -> Generation {
    Generation {
      day,
      made: (day, 0),
      files: Vec::new(),
      manifest: kind.map(|kind| ("store".into(), kind)),
    }
  }

  fn removed(generations: Vec<Generation>) -> Vec<u64> {
    let mut days: Vec<u64> = expired(generations)
      .iter()
      .map(|generation| generation.day)
      .collect();
    days.sort_unstable();
    days
  }

  #[test]
  fn a_passing_failure_is_retried_hourly_three_times_a_day() {
    let mut schedule = Schedule::new(RETRY_SECONDS);
    let mut now = 100 * DAY_SECONDS;
    for attempt in 0..4 {
      assert_eq!(schedule.due(now), Some(100), "attempt {attempt}");
      schedule.started(100);
      assert_eq!(schedule.due(now), None);
      schedule.failed(now, BackupFailure::NoSpace);
      assert_eq!(schedule.due(now + RETRY_SECONDS - 1), None);
      now += RETRY_SECONDS;
    }
    assert_eq!(schedule.due(now), None);
    // The next day starts over.
    now = 101 * DAY_SECONDS;
    assert_eq!(schedule.due(now), Some(101));
    schedule.started(101);
    schedule.failed(now, BackupFailure::Io);
    assert_eq!(schedule.due(now + RETRY_SECONDS), Some(101));
  }

  #[test]
  fn a_failure_that_does_not_pass_waits_for_the_next_day() {
    for reason in [BackupFailure::Metadata, BackupFailure::Retention] {
      let mut schedule = Schedule::new(RETRY_SECONDS);
      schedule.started(100);
      schedule.failed(100 * DAY_SECONDS, reason);
      assert_eq!(schedule.due(100 * DAY_SECONDS + 5 * RETRY_SECONDS), None);
    }
  }

  #[test]
  fn weeks_start_on_monday() {
    // 1970-01-04 was a Sunday, 1970-01-05 a Monday.
    assert_eq!(week(3), week(0));
    assert_ne!(week(4), week(3));
    assert_eq!(week(10), week(4));
    assert_ne!(week(11), week(10));
  }

  #[test]
  fn exports_without_a_manifest_stand_for_their_week_only_when_nothing_else_does() {
    use GenerationKind::{Daily, Weekly};
    // Weeks begin on days 4, 11, 18, ...: seven newer generations, then the week of the upgrade
    // (uncompressed Monday and Tuesday, a compressed weekly one on Wednesday) and two older weeks
    // of uncompressed exports.
    let mut generations: Vec<_> = (40..47).map(|day| generation(day, Some(Daily))).collect();
    generations.push(generation(20, Some(Weekly)));
    generations.extend([19, 18, 12, 11, 5, 4].map(|day| generation(day, None)));
    assert_eq!(removed(generations), vec![5, 12, 18, 19]);
  }

  #[test]
  fn seven_newest_are_kept_whatever_their_kind_and_gaps() {
    use GenerationKind::{Daily, Weekly};
    // Seven generations spread over months are all kept.
    let generations = (0..7).map(|n| generation(n * 30, Some(Daily))).collect();
    assert_eq!(removed(generations), Vec::<u64>::new());
    // With an eighth, the oldest goes unless it is a weekly one.
    let eight = |kind| {
      let mut generations: Vec<_> = (1..8).map(|n| generation(n * 30, Some(Daily))).collect();
      generations.push(generation(0, Some(kind)));
      generations
    };
    assert_eq!(removed(eight(Daily)), vec![0]);
    assert_eq!(removed(eight(Weekly)), Vec::<u64>::new());
  }
}
