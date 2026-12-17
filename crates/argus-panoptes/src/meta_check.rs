//! The full metadata integrity check, run against a stopped store only (D45, D46).
//!
//! A start used to copy `meta.redb` and run redb's full integrity check on the copy every time,
//! which costs minutes on a multi-GB file. A start now trusts a *proven clean close* instead (see
//! `open.rs`), and this module keeps the full check where it can run without costing live latency:
//!
//! * `argus meta-check` runs it by hand. The runbook runs it before every ingest upgrade or
//!   restart (`just meta-check`), and the weekly step (`weekly_check.rs`) runs it in a new ingest
//!   process after the old one stopped, before the store is opened again. **The running ingest
//!   never runs it**: a copy of a multi-GB file on the writer's thread would stall commits for
//!   minutes (D46).
//! * It holds the data directory lock (`.ingest.lock`, the lock every writer takes) from before
//!   the copy to after the record is published, so a writer cannot start in between. The redb
//!   lock probe stays as an extra guard against a process outside the lock protocol.
//! * It works on a private copy, read through the file descriptor it pinned, never on the path
//!   again. The record names the inode of the file that was copied, so a file that replaced it in
//!   the meantime is not covered by it.
//! * `meta-check.json` records the last successful check, a failed marker and that identity. The
//!   record is invalidated (failed marker, `check_incomplete`) **before** the check starts and is
//!   replaced only by a recorded result. A check that fails, is killed or cannot write its result
//!   therefore leaves a failed marker, never an old success the next start would trust. The
//!   marker also raises `argus_meta_check_failed` at the next metrics write of an ingest.

use std::{
  fs::{self, File},
  io::{self, Write},
  path::Path,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argus_meta::{MetaDb, PinnedFile};
use argus_obs::Metrics;
use serde::{Deserialize, Serialize};

use crate::publication::atomic_write;

pub const STATE_FILE: &str = "meta-check.json";
const VERSION: u64 = 1;
/// The reason recorded while a check is running, or after one that never recorded a result.
const INCOMPLETE: &str = "check_incomplete";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckState {
  pub version: u64,
  /// Inode of the `meta.redb` the record is about. A replaced file is not covered by it.
  pub inode: u64,
  pub last_success_unix: u64,
  #[serde(default)]
  pub last_seconds: Option<f64>,
  /// Set before a check starts and by a failed one, cleared only by a later successful check.
  #[serde(default)]
  pub failed: bool,
  #[serde(default)]
  pub last_failure_unix: Option<u64>,
  /// One of a fixed set of reasons, never file content.
  #[serde(default)]
  pub failure_reason: Option<String>,
}

pub fn now_unix() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|elapsed| elapsed.as_secs())
    .unwrap_or(0)
}

/// `None` for a missing, unreadable, malformed or foreign-version record.
pub fn read_state(root: &Path) -> Option<CheckState> {
  let state: CheckState = serde_json::from_slice(&fs::read(root.join(STATE_FILE)).ok()?).ok()?;
  (state.version == VERSION).then_some(state)
}

fn write_state(root: &Path, state: &CheckState) -> io::Result<()> {
  #[cfg(debug_assertions)]
  {
    // Test hook: every state write after the first `n` fails.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(allowed) = std::env::var("ARGUS_TEST_META_STATE_FAIL_AFTER")
      .ok()
      .and_then(|value| value.parse::<u64>().ok())
      && WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= allowed
    {
      return Err(io::Error::other("injected state write failure"));
    }
  }
  let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
  atomic_write(root, STATE_FILE, &bytes)
}

/// Why a start cannot take the fast path. `Ok` means the record vouches for the file whose inode
/// is `inode` (the pinned file); whether that file is cleanly closed is a separate question.
pub fn record_covers(root: &Path, inode: u64) -> Result<(), &'static str> {
  let state = match fs::read(root.join(STATE_FILE)) {
    Ok(bytes) => serde_json::from_slice::<CheckState>(&bytes)
      .ok()
      .filter(|state| state.version == VERSION)
      .ok_or("state_invalid")?,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Err("state_missing"),
    Err(_) => return Err("state_unreadable"),
  };
  if state.failed {
    return Err("check_failed");
  }
  if state.inode != inode {
    return Err("file_replaced");
  }
  Ok(())
}

fn fresh(inode: u64) -> CheckState {
  CheckState {
    version: VERSION,
    inode,
    last_success_unix: 0,
    last_seconds: None,
    failed: false,
    last_failure_unix: None,
    failure_reason: None,
  }
}

/// Record a successful full check of the file with `inode`.
pub fn record_success(root: &Path, inode: u64, seconds: f64) -> io::Result<()> {
  write_state(
    root,
    &CheckState {
      last_success_unix: now_unix(),
      last_seconds: Some(seconds),
      ..fresh(inode)
    },
  )
}

/// Record a failed check of the file with `inode`. The last success time stays as it was, but the
/// failed marker means no start trusts it.
pub fn record_failure(root: &Path, inode: u64, reason: &'static str) -> io::Result<()> {
  let mut state = read_state(root).unwrap_or_else(|| fresh(inode));
  state.inode = inode;
  state.failed = true;
  state.last_failure_unix = Some(now_unix());
  state.failure_reason = Some(reason.to_string());
  write_state(root, &state)
}

/// Durably take back the trust in the previous record, before a check can produce a result that
/// nobody records. Fails if the marker cannot be written; the check must not run then.
fn invalidate(root: &Path, inode: u64) -> io::Result<()> {
  record_failure(root, inode, INCOMPLETE)?;
  // The marker is only worth anything once it is on disk, directory entry included.
  File::open(root.join(STATE_FILE))?.sync_all()?;
  File::open(root)?.sync_all()
}

/// Mirror the record into the gauges. The record is the single source of truth, so a check run by
/// hand shows up at the next metrics write of an ingest.
pub(crate) fn export(root: &Path, metrics: &Metrics) {
  let state = read_state(root);
  metrics.meta_check_last_success_timestamp_seconds.set(
    state
      .as_ref()
      .map_or(0, |state| state.last_success_unix as i64),
  );
  metrics
    .meta_check_failed
    .set(i64::from(state.as_ref().is_some_and(|state| state.failed)));
  if let Some(seconds) = state.and_then(|state| state.last_seconds) {
    metrics.meta_check_seconds.set(seconds);
  }
}

/// How a check ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Verdict {
  Success,
  /// The check ran (or could not run) and the store must not be trusted or upgraded.
  Failed(&'static str),
  /// Nothing was checked and nothing was changed.
  Skipped(&'static str),
}

pub fn free_bytes(directory: &Path) -> Option<u64> {
  #[cfg(debug_assertions)]
  if let Some(bytes) = std::env::var("ARGUS_TEST_META_CHECK_FREE_BYTES")
    .ok()
    .and_then(|value| value.parse::<u64>().ok())
  {
    return Some(bytes);
  }
  let path = std::ffi::CString::new(directory.as_os_str().as_encoded_bytes()).ok()?;
  let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
  // SAFETY: `path` is a valid C string and `stat` is a valid out pointer.
  if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
    return None;
  }
  // SAFETY: statvfs succeeded, so it initialized the structure.
  let stat = unsafe { stat.assume_init() };
  Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

const CHUNK: usize = 8 << 20;

enum CopyError {
  Read,
  Write,
}

/// Copy the pinned file into an unnamed file next to it.
fn copy_pinned(pinned: &PinnedFile, directory: &Path) -> Result<File, CopyError> {
  let mut input = pinned.reader().map_err(|_| CopyError::Read)?;
  let mut copy = tempfile::tempfile_in(directory).map_err(|_| CopyError::Write)?;
  let mut buffer = vec![0u8; CHUNK];
  loop {
    let read = match io::Read::read(&mut input, &mut buffer) {
      Ok(0) => return Ok(copy),
      Ok(read) => read,
      Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
      Err(_) => return Err(CopyError::Read),
    };
    copy
      .write_all(&buffer[..read])
      .map_err(|_| CopyError::Write)?;
  }
}

fn end(verdict: Verdict, took: Duration) -> Verdict {
  match verdict {
    Verdict::Success => tracing::info!(
      phase = "meta_check_finished",
      result = "success",
      duration_ms = took.as_millis() as u64
    ),
    Verdict::Failed(reason) => tracing::error!(
      phase = "meta_check_finished",
      result = "failed",
      reason,
      duration_ms = took.as_millis() as u64
    ),
    Verdict::Skipped(reason) => {
      tracing::warn!(phase = "meta_check_finished", result = "skipped", reason)
    }
  }
  verdict
}

/// The check of a stopped store (`argus meta-check`).
///
/// It takes the data directory lock first and holds it to the end, so a writer cannot start while
/// the file is copied, checked and recorded, and it refuses a store whose writer is still running
/// (the lock is held, or redb still has the file open). It never changes the original file.
pub fn check_stopped_store(root: &Path) -> Verdict {
  let started = Instant::now();
  let meta = root.join("meta.redb");
  tracing::info!(
    phase = "meta_check_started",
    file_bytes = fs::metadata(&meta).map(|stat| stat.len()).ok()
  );
  let lock = match fs::OpenOptions::new()
    .read(true)
    .write(true)
    .truncate(false)
    .create(true)
    .open(root.join(".ingest.lock"))
  {
    Ok(lock) => lock,
    Err(_) => return end(Verdict::Failed("lock_unavailable"), started.elapsed()),
  };
  if lock.try_lock().is_err() {
    return end(Verdict::Failed("locked"), started.elapsed());
  }
  let verdict = check_locked(root, &meta, started);
  drop(lock);
  end(verdict, started.elapsed())
}

/// The full check for a caller that already holds the data directory lock and keeps it after the
/// check (`meta-migrate`): the lock is never released between that caller's work and
/// the check, so no start can take the file in between.
pub(crate) fn check_held_store(root: &Path) -> Verdict {
  let started = Instant::now();
  let meta = root.join("meta.redb");
  tracing::info!(
    phase = "meta_check_started",
    file_bytes = fs::metadata(&meta).map(|stat| stat.len()).ok()
  );
  let verdict = check_locked(root, &meta, started);
  end(verdict, started.elapsed())
}

fn check_locked(root: &Path, meta: &Path, started: Instant) -> Verdict {
  // An extra guard for a process that does not use the application lock.
  if matches!(MetaDb::cleanly_closed(meta), Err(argus_meta::Error::InUse)) {
    return Verdict::Failed("in_use");
  }
  let pinned = match PinnedFile::open(meta, false) {
    Ok(pinned) => pinned,
    Err(_) => return Verdict::Failed("open_failed"),
  };
  // A schema 1 file is not damaged and this release cannot check it: it needs `argus
  // meta-migrate` (or the check of the release that wrote it). Its record is left as it is.
  if crate::writer::pinned_schema_one(&pinned) {
    return Verdict::Skipped("schema_one");
  }
  let size = pinned.len().unwrap_or(0);
  if free_bytes(root).is_some_and(|free| free < size) {
    return Verdict::Skipped("disk_space");
  }
  // The previous proof is taken back before anything is copied, whatever kind of file this is:
  // a check that is interrupted or fails must never leave an old success that the same file
  // (a link removed again, say) could get back.
  let inode = pinned.inode();
  let plain_at_start = pinned.plain_inode().is_some();
  if invalidate(root, inode).is_err() {
    tracing::warn!(phase = "meta_check_state_unwritable", stage = "before");
    return Verdict::Failed("state_unwritable");
  }
  let outcome = match copy_pinned(&pinned, root) {
    Ok(copy) => {
      tracing::info!(
        phase = "meta_check_copied",
        copy_ms = started.elapsed().as_millis() as u64
      );
      crate::gate("meta_check_copied");
      MetaDb::validate_copy(copy)
        .map(drop)
        .map_err(|error| match error {
          // Schema 1 that was not closed cleanly (a clean one is told above).
          argus_meta::Error::Version(Some(argus_meta::legacy::SCHEMA_VERSION)) => "schema_one",
          _ => "integrity_failed",
        })
    }
    Err(CopyError::Read) => Err("read_failed"),
    Err(CopyError::Write) => Err("copy_failed"),
  };
  // A record can only vouch for a plain file (one link, regular), judged when the check is over.
  // A linked file is checked but a success is never recorded for it: the marker written above
  // stays, so a start takes the copy path for it, also after the extra link is gone again.
  let plain = plain_at_start && !pinned.has_extra_links();
  let outcome = match outcome {
    Ok(()) if !plain => Err("unusual_file"),
    other => other,
  };
  let recorded = match outcome {
    Ok(()) => record_success(root, inode, started.elapsed().as_secs_f64()),
    Err(reason) => record_failure(root, inode, reason),
  };
  match (outcome, recorded) {
    (Err(reason), _) => Verdict::Failed(reason),
    (Ok(()), Ok(())) => Verdict::Success,
    // The check passed but its result could not be recorded: the failed marker written before the
    // check is still on disk, so nothing trusts it, and the run is reported as a failure.
    (Ok(()), Err(_)) => {
      tracing::warn!(phase = "meta_check_state_unwritable", stage = "after");
      Verdict::Failed("state_unwritable")
    }
  }
}
