//! The metadata database open, made visible, with a fast path for a cleanly closed file (D45).
//!
//! Opening `meta.redb` has two expensive parts:
//!
//! 1. validation of an isolated copy (copy the file, then redb's full integrity check); and
//! 2. the real open, which repairs the file by scanning all of it when it was not closed cleanly.
//!
//! **Fast path.** When a *clean close can be proven*, a start skips part 1 and logs
//! `meta_validate_skipped` with the reason `clean_close`. Proof means all of:
//!
//! * `meta-check.json` exists, parses, records no failure and names this very file (inode), and the
//!   file is a regular file with one link;
//! * `redb::ReadOnlyDatabase::open` accepts the file. It writes nothing and refuses a file that was
//!   not closed cleanly, so it reads the clean-shutdown flag without touching the file;
//! * the store identity and the journal check out on that read-only snapshot, **before** anything
//!   is written, so a foreign or inconsistent file is rejected with its bytes untouched; and
//! * only then the real open is done, with the repair aborted, so a file that turns out to need a
//!   repair is refused before anything is repaired in place.
//!
//! **Fallback.** Anything else (an unclean close after a kill or a crash, an unreadable flag, odd
//! file metadata, a missing or failed record, `--restore-meta`, `--accept-meta-loss`, or any error
//! on the fast path) takes today's path unchanged: copy, full integrity check of the copy, and only
//! then a real open that may repair. Corruption is found there and enters safe mode; the original is
//! never repaired in place before the copy passed.
//!
//! What the fast path does not do is read every page. A cleanly closed file with a damaged data page
//! passes it. The full check therefore runs against a stopped store (`meta_check.rs`: before every
//! upgrade or restart and in the weekly maintenance step), and a failure there forces the next
//! start onto the fallback.
//!
//! **One pinned file.** Every step of a start (the record check, the read-only snapshot, the copy
//! for the full check and the writable open) goes through one file descriptor, never through the
//! path a second time, and the path must still name that file once the writable open is done. A
//! replacement, a symlink or a hard link that appears in between is never written to or adopted.
//!
//! **Stops.** An immediate exit on a shutdown request is allowed only while no writable handle
//! exists (the read-only phase, the copy and the check of the copy) and during a repair that is
//! already under way. Once the writable handle exists the open has marked the file as in use, so
//! the stop is carried out the normal way and closes the database inside the watchdog bound.
//!
//! All phases log fixed fields only (never keys or values), a bounded-rate "still opening" line comes
//! from a timer, and `argus_meta_open_seconds`, `argus_meta_validate_seconds` and
//! `argus_meta_repairs_total` are set.

use std::{
  path::Path,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    mpsc,
  },
  thread,
  time::{Duration, Instant},
};

use crate::store::CommitPayload;
use anyhow::{Result, ensure};
use argus_meta::{BatchRecord, MetaDb, Named, PinnedFile};
use argus_obs::{
  Metrics,
  shutdown::{self, OpenGuard},
};

use crate::{
  meta_check,
  writer::{inspect_pending, pending_records},
};

const TICK: Duration = Duration::from_secs(10);

const VALIDATE: u8 = 0;
const OPEN: u8 = 1;

#[derive(Default)]
struct Shared {
  stage: AtomicU8,
  repair: AtomicBool,
  progress_milli: AtomicU64,
}

impl Shared {
  fn stage_name(&self) -> &'static str {
    match self.stage.load(Ordering::Relaxed) {
      VALIDATE => "validate",
      _ => "open",
    }
  }
}

fn tick() -> Duration {
  #[cfg(debug_assertions)]
  if let Some(millis) = std::env::var("ARGUS_TEST_META_OPEN_TICK_MS")
    .ok()
    .and_then(|value| value.parse::<u64>().ok())
  {
    return Duration::from_millis(millis.max(1));
  }
  TICK
}

/// Bytes read by this process so far, from `/proc/self/io`. Only a rough progress indicator.
fn read_mib() -> Option<u64> {
  std::fs::read_to_string("/proc/self/io")
    .ok()?
    .lines()
    .find_map(|line| line.strip_prefix("rchar: "))
    .and_then(|value| value.trim().parse::<u64>().ok())
    .map(|bytes| bytes >> 20)
}

struct Ticker {
  stop: Option<mpsc::Sender<()>>,
  thread: Option<thread::JoinHandle<()>>,
}

impl Ticker {
  fn start(shared: Arc<Shared>, started: Instant) -> Self {
    let (stop, wait) = mpsc::channel::<()>();
    let period = tick();
    let thread = thread::Builder::new()
      .name("meta-open-progress".into())
      .spawn(move || {
        while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(period) {
          tracing::info!(
            phase = "meta_open_progress",
            stage = shared.stage_name(),
            repair = shared.repair.load(Ordering::Relaxed),
            repair_progress = shared.progress_milli.load(Ordering::Relaxed) as f64 / 1000.0,
            elapsed_seconds = started.elapsed().as_secs(),
            read_mib = read_mib()
          );
        }
      })
      .expect("spawn metadata open progress timer");
    Self {
      stop: Some(stop),
      thread: Some(thread),
    }
  }
}

impl Drop for Ticker {
  fn drop(&mut self) {
    drop(self.stop.take());
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

/// Try the fast path. `Err(reason)` is a fixed reason to take the full path instead.
///
/// Everything goes through one pinned file (a descriptor), never through the path again: the
/// record check, the read-only snapshot and the writable open all see the same file, and when the
/// writable open is done the path must still name it. A file swapped in meanwhile (a replacement,
/// a symlink, a hard link) is therefore never written to and never adopted.
fn open_clean(
  path: &Path,
  payload: &CommitPayload,
  guard: &OpenGuard,
) -> Result<(MetaDb, Vec<BatchRecord>), &'static str> {
  let root = path.parent().ok_or("unusual_file")?;
  let pinned = PinnedFile::open(path, true).map_err(|error| match error {
    argus_meta::Error::Unusual => "unusual_file",
    argus_meta::Error::Replaced => "file_replaced",
    _ => "open_failed",
  })?;
  meta_check::record_covers(root, pinned.inode())?;
  // Everything that can reject the file is checked on a read-only snapshot first: a foreign or
  // inconsistent file must not be written to (not even its header) before it is rejected.
  let pending = {
    let snapshot = match pinned.snapshot() {
      Ok(Some(snapshot)) => snapshot,
      Ok(None) => return Err("unclean_close"),
      Err(_) => return Err("clean_flag_unreadable"),
    };
    // Reading a damaged file can panic inside redb; that is a failed check, not a crash.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      pending_records(snapshot, payload)
    }))
    .map_err(|_| "pending_check_failed")?
    .map_err(|_| "pending_check_failed")?
  };
  // The snapshot is gone, so its lock is released. From the moment the writable handle exists the
  // file is marked as in use, so a stop must not exit the process here (see `OpenGuard`).
  crate::gate("meta_after_snapshot");
  guard.exit_allowed(false);
  let db = MetaDb::open_pinned_without_repair(&pinned).map_err(|error| {
    guard.exit_allowed(true);
    match error {
      argus_meta::Error::NeedsRepair => "unclean_close",
      _ => "open_failed",
    }
  })?;
  crate::gate("meta_after_writable_open");
  let named = pinned.named_by(path);
  if named == Named::Same {
    return Ok((db, pending));
  }
  // The path names something else now. Close the file we opened for writing first (that marks it
  // clean again) and only then allow a stop to end the process at once.
  drop(db);
  guard.exit_allowed(true);
  crate::gate("meta_rejected");
  Err(if named == Named::Replaced {
    "file_replaced"
  } else {
    "unusual_file"
  })
}

pub(crate) fn open_metadata(
  path: &Path,
  payload: &CommitPayload,
  metrics: &Metrics,
  allow_fast: bool,
) -> Result<(MetaDb, Vec<BatchRecord>)> {
  let started = Instant::now();
  tracing::info!(
    phase = "meta_open_started",
    file_bytes = std::fs::metadata(path).map(|stat| stat.len()).ok(),
    cache_bytes = argus_meta::cache_bytes() as u64,
    memory_limit_bytes = argus_meta::memory_limit()
  );
  let shared = Arc::new(Shared::default());
  let guard = OpenGuard::enter();
  let _ticker = Ticker::start(Arc::clone(&shared), started);

  if allow_fast {
    match open_clean(path, payload, &guard) {
      Ok((db, pending)) => {
        let total = started.elapsed();
        tracing::info!(phase = "meta_validate_skipped", reason = "clean_close");
        metrics.meta_open_seconds.set(total.as_secs_f64());
        tracing::info!(
          phase = "meta_open_finished",
          repaired = false,
          duration_ms = total.as_millis() as u64,
          open_ms = total.as_millis() as u64,
          validate_ms = 0u64
        );
        return Ok((db, pending));
      }
      Err(reason) => tracing::info!(phase = "meta_validate_fallback", reason),
    }
  }

  // The copy and the final open both use this one held file, and the path must still name it
  // when the open is done.
  let pinned = match PinnedFile::open(path, false) {
    Ok(pinned) => pinned,
    Err(error) => {
      tracing::warn!(
        phase = "meta_open_failed",
        stage = shared.stage_name(),
        duration_ms = started.elapsed().as_millis() as u64
      );
      return Err(error.into());
    }
  };
  // A schema 1 file is refused before it is copied: the copy of a multi-GB file takes a while,
  // and a copy that fails (no room for it) must not end in safe mode for a file that only needs
  // `argus meta-migrate`.
  if crate::writer::pinned_schema_one(&pinned) {
    tracing::warn!(
      phase = "meta_open_failed",
      stage = "schema",
      reason = "schema_one",
      duration_ms = started.elapsed().as_millis() as u64
    );
    return Err(argus_meta::Error::Version(Some(argus_meta::legacy::SCHEMA_VERSION)).into());
  }
  let result = (|| {
    tracing::info!(phase = "meta_validate_started");
    let pending = inspect_pending(&pinned, path, payload).inspect_err(|error| {
      // Only a failure of redb's own check is a verdict on the file; a journal or identity
      // mismatch is a different condition and is reported by the caller.
      if error.downcast_ref::<argus_meta::Error>().is_some()
        && !crate::writer::schema_one(error)
        && let (Some(root), Some(inode)) = (path.parent(), pinned.plain_inode())
        && meta_check::record_failure(root, inode, "integrity_failed").is_err()
      {
        tracing::warn!(phase = "meta_check_state_unwritable", stage = "start");
      }
    })?;
    let validated = started.elapsed();
    metrics.meta_validate_seconds.set(validated.as_secs_f64());
    tracing::info!(
      phase = "meta_validate_finished",
      duration_ms = validated.as_millis() as u64
    );

    shared.stage.store(OPEN, Ordering::Relaxed);
    let opening = Instant::now();
    let observed = Arc::clone(&shared);
    // A writable handle marks the file as in use. A repair that is already under way is an unclean
    // file anyway, so only then may a stop end the process at once.
    guard.exit_allowed(false);
    let db = MetaDb::open_pinned_observed(&pinned, move |progress| {
      let first = !observed.repair.swap(true, Ordering::Relaxed);
      // A repair that is under way is an unclean file anyway, so a stop may end the process now.
      // Not in redb's last stage (0.9): the writable initialization follows it, and the file is
      // about to become a database in use.
      shutdown::set_exit_allowed(progress < 0.9);
      observed
        .progress_milli
        .store((progress * 1000.0) as u64, Ordering::Relaxed);
      if first {
        tracing::info!(
          phase = "meta_repair_started",
          note = "the file was not closed cleanly; redb scans all of it",
          progress
        );
      } else {
        tracing::info!(
          phase = "meta_repair_progress",
          progress,
          elapsed_seconds = opening.elapsed().as_secs()
        );
      }
      #[cfg(debug_assertions)]
      if let Some(millis) = std::env::var("ARGUS_TEST_META_OPEN_DELAY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
      {
        std::thread::sleep(Duration::from_millis(millis));
      }
    })?;
    guard.exit_allowed(false);
    crate::gate("meta_after_writable_open");
    ensure!(
      pinned.named_by(path) != Named::Replaced,
      "metadata file was replaced while it was opened"
    );
    Ok::<_, anyhow::Error>((db, pending, opening.elapsed()))
  })();

  match result {
    Ok((db, pending, opening)) => {
      if let (Some(root), Some(inode)) = (path.parent(), pinned.plain_inode()) {
        // The full check of the copy passed and the file opened: this is a full check too.
        if meta_check::record_success(
          root,
          inode,
          started.elapsed().saturating_sub(opening).as_secs_f64(),
        )
        .is_err()
        {
          tracing::warn!(phase = "meta_check_state_unwritable", stage = "start");
        }
      }
      let repaired = shared.repair.load(Ordering::Relaxed);
      let total = started.elapsed();
      metrics.meta_open_seconds.set(total.as_secs_f64());
      if repaired {
        metrics.meta_repairs_total.inc();
      }
      tracing::info!(
        phase = "meta_open_finished",
        repaired,
        duration_ms = total.as_millis() as u64,
        open_ms = opening.as_millis() as u64,
        validate_ms = total.saturating_sub(opening).as_millis() as u64
      );
      Ok((db, pending))
    }
    Err(error) => {
      tracing::warn!(
        phase = "meta_open_failed",
        stage = shared.stage_name(),
        duration_ms = started.elapsed().as_millis() as u64
      );
      Err(error)
    }
  }
}
