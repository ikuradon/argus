//! Process-wide shutdown request for long-running subcommands.
//!
//! A signal handler (installed by the binary) calls [`request`], which is a single atomic store and
//! therefore async-signal-safe. Everything else polls [`requested`]. [`watch`] runs the supervisor
//! thread that enforces the bound on the whole shutdown.

use std::{
  sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
  },
  thread,
  time::{Duration, Instant},
};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNALLED: AtomicBool = AtomicBool::new(false);
static RESTART: AtomicBool = AtomicBool::new(false);
static OPENING: Mutex<bool> = Mutex::new(false);

/// Ask the process to shut down. Safe to call from a signal handler.
pub fn request() {
  SIGNALLED.store(true, Ordering::SeqCst);
  REQUESTED.store(true, Ordering::SeqCst);
}

/// Ask the process to shut down the normal, graceful way and then start again in place (the weekly
/// stopped-store check, D46). The same bound applies to the stop.
pub fn request_restart() {
  RESTART.store(true, Ordering::SeqCst);
  REQUESTED.store(true, Ordering::SeqCst);
}

/// The stop was a restart request and no stop signal came as well: a signal always wins, so a
/// `docker stop` during the weekly step ends the process instead of starting it again.
pub fn restart_requested() -> bool {
  RESTART.load(Ordering::SeqCst) && !SIGNALLED.load(Ordering::SeqCst)
}

pub fn requested() -> bool {
  REQUESTED.load(Ordering::SeqCst)
}

/// While alive, and while exit is allowed, a shutdown request ends the process at once.
///
/// This is only for the phases in which the metadata file has no writable handle yet (the
/// read-only checks, the copy and the check of the copy) or in which a repair of an already
/// unclean file is under way: stopping there leaves the file exactly as a kill would, and waiting
/// for the phase to notice would take as long as the phase. Once a writable handle exists the
/// open has already marked the file as in use, so an immediate exit would turn a clean file into
/// one that needs a repair: the open code calls [`OpenGuard::exit_allowed`] with `false` before it
/// creates the handle, and the stop is then carried out the normal way, inside the watchdog bound.
#[must_use]
pub struct OpenGuard(());

impl OpenGuard {
  pub fn enter() -> Self {
    *OPENING
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    Self(())
  }

  /// Allow or forbid the immediate exit for the rest of the open.
  pub fn exit_allowed(&self, allowed: bool) {
    set_exit_allowed(allowed);
  }
}

/// Like [`OpenGuard::exit_allowed`], for code that does not hold the guard (a repair callback).
pub fn set_exit_allowed(allowed: bool) {
  *OPENING
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner()) = allowed;
}

impl Drop for OpenGuard {
  fn drop(&mut self) {
    *OPENING
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
  }
}

/// Start the supervisor. After a request it exits immediately with `open_status`
/// (`shutdown_during_meta_open`) if a metadata open is in progress, and otherwise exits 1 with
/// `shutdown_timeout` when the process is still running `bound` after the request. The ingest loop
/// logs `shutdown_started` itself.
///
/// A long-running ingest passes 0: it was stopped before it did anything. A one-shot run (`--once`,
/// or a metadata restore) passes a failure status so its caller does not take the stop for success.
pub fn watch(bound: Duration, open_status: i32) {
  thread::Builder::new()
    .name("shutdown-watch".into())
    .spawn(move || {
      while !requested() {
        thread::sleep(Duration::from_millis(20));
      }
      let requested_at = Instant::now();
      loop {
        {
          let opening = OPENING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
          if *opening {
            tracing::info!(
              phase = "shutdown_during_meta_open",
              note = "the metadata file keeps its previous state; the next open repairs again if it was unclean"
            );
            std::process::exit(open_status);
          }
        }
        if requested_at.elapsed() >= bound {
          tracing::error!(phase = "shutdown_timeout", reason = "bound_exceeded");
          std::process::exit(1);
        }
        thread::sleep(Duration::from_millis(20));
      }
    })
    .expect("spawn shutdown supervisor");
}
