//! The OpenSearch mirror of events.redb, run by ingest (plan §2.3, R3).
//!
//! Two threads of their own, each with a current-thread tokio runtime:
//!
//! - `argus-mirror` follows the change feed of events.redb ([`mirror`]). An error or a panic ends
//!   one incarnation; it is logged, counted (`argus_mirror_restarts_total`) and the mirror starts
//!   again after [`RESTART_DELAY`]. Nothing of it reaches the writer.
//! - `argus-mirror-source` writes the source document (`source_max_seq`, the store's committed
//!   `max_seq`) from the writer's commit notifications, at most once a second with the newest value
//!   written last, so serve can tell how far the index is behind. On a stop it writes the
//!   mirror's acknowledged `max_seq` last, so positions are equal while ingest is down.
//!
//! Both only read events.redb, through clones of the writer's database; ingest stops and joins them
//! before it closes it.

mod build;
mod limits;
mod metrics;
mod mirror;
mod target;
#[cfg(test)]
mod tests;

use std::{
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  thread::{self, JoinHandle},
  time::{Duration, Instant},
};

use anyhow::{Context, Result};
use argus_os::{Client, Config, Credentials, SourceState};
use argus_panoptes::Committed;
use redb::Database;
use tokio::sync::watch;

pub use metrics::{Metrics, Progress};
pub use mirror::{DROP_PREVIOUS_REQUEST, REBUILD_REQUEST, RECONCILE_REQUEST};

use crate::mirror::{Mirror, RolledBack, Tuning, unix_now};

/// The least a request may take: a bulk request of a few megabytes is analysed in one, which takes
/// longer than the search timeout.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// The pause before a mirror that failed or panicked starts again.
const RESTART_DELAY: Duration = Duration::from_secs(30);
/// The source document is written at most this often.
const SOURCE_INTERVAL: Duration = Duration::from_secs(1);
/// How long the last source write on a stop may take.
const SOURCE_FINAL: Duration = Duration::from_secs(5);

pub struct Options {
  /// The OpenSearch base URL.
  pub url: String,
  /// The file with its account, read again whenever a client is made.
  pub credentials_file: Option<PathBuf>,
  /// The configured request timeout; raised to what a bulk request needs.
  pub timeout: Duration,
  /// The writer's events.redb (read only).
  pub db: Arc<Database>,
  /// The data directory: where the request files are.
  pub root: PathBuf,
  /// The writer's commits.
  pub committed: watch::Receiver<Committed>,
  pub metrics: Arc<Metrics>,
}

/// The running mirror. [`Handle::stop`] (or dropping it) stops and joins both threads.
pub struct Handle {
  stop: Arc<AtomicBool>,
  mirror: Option<JoinHandle<()>>,
  source: Option<JoinHandle<()>>,
  metrics: Arc<Metrics>,
}

impl Handle {
  /// Wait until OpenSearch holds the store up to `max_seq`, at most `bound`. Whether it does.
  pub fn wait_for(&self, max_seq: u64, bound: Duration, mut tick: impl FnMut()) -> bool {
    let started = Instant::now();
    let mut said = Instant::now();
    loop {
      if self.metrics.progress.acked_seq.load(Ordering::Acquire) >= max_seq {
        return true;
      }
      if started.elapsed() >= bound {
        return false;
      }
      if said.elapsed() >= Duration::from_secs(10) {
        tracing::info!(
          phase = "mirror_wait",
          max_seq,
          acknowledged = self.metrics.progress.acked_seq.load(Ordering::Acquire),
          elapsed_seconds = started.elapsed().as_secs()
        );
        said = Instant::now();
      }
      tick();
      thread::sleep(Duration::from_millis(50));
    }
  }

  /// The mirror's acknowledged `max_seq`.
  pub fn acknowledged(&self) -> u64 {
    self.metrics.progress.acked_seq.load(Ordering::Acquire)
  }

  /// Stop both threads and wait for them. Every clone of the database is released after this.
  pub fn stop(mut self) {
    self.shutdown();
  }

  fn shutdown(&mut self) {
    self.stop.store(true, Ordering::Release);
    if let Some(mirror) = self.mirror.take()
      && mirror.join().is_err()
    {
      tracing::error!(phase = "mirror_join_failed");
    }
    if let Some(source) = self.source.take()
      && source.join().is_err()
    {
      tracing::error!(phase = "mirror_source_join_failed");
    }
  }
}

impl Drop for Handle {
  fn drop(&mut self) {
    self.shutdown();
  }
}

fn client(url: &str, credentials_file: Option<&Path>, timeout: Duration) -> Result<Client> {
  Client::new(Config {
    url: url.to_owned(),
    timeout: timeout.max(WRITE_TIMEOUT),
    connect_timeout: Duration::from_secs(2),
    credentials: credentials_file
      .map(Credentials::read)
      .transpose()
      .context("cannot read the OpenSearch account")?,
  })
  .context("invalid OpenSearch settings")
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
  tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
}

async fn stopped(stop: &AtomicBool) {
  while !stop.load(Ordering::Acquire) {
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
}

/// Start the mirror and the source writer.
pub fn start(options: Options) -> Result<Handle> {
  let tuning = limits::tuning(|name| std::env::var_os(name))?;
  // Fail now on a bad URL rather than in every incarnation.
  client(
    &options.url,
    options.credentials_file.as_deref(),
    options.timeout,
  )?;
  let stop = Arc::new(AtomicBool::new(false));
  let initial = options.committed.borrow().clone();
  options
    .metrics
    .progress
    .committed(initial.batch, initial.max_seq);
  let mirror = {
    let (stop, metrics, db, root, url, credentials, timeout) = (
      Arc::clone(&stop),
      Arc::clone(&options.metrics),
      Arc::clone(&options.db),
      options.root.clone(),
      options.url.clone(),
      options.credentials_file.clone(),
      options.timeout,
    );
    thread::Builder::new()
      .name("argus-mirror".into())
      .spawn(move || {
        while !stop.load(Ordering::Acquire) {
          let incarnation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let runtime = runtime()?;
            runtime.block_on(async {
              let client = client(&url, credentials.as_deref(), timeout)?;
              let mut mirror = Mirror::new(
                client,
                Arc::clone(&db),
                root.clone(),
                Arc::clone(&metrics),
                tuning,
                false,
              );
              tracing::info!("mirror started");
              tokio::select! {
                () = mirror.follow() => {}
                () = stopped(&stop) => tracing::info!("mirror stopped"),
              }
              anyhow::Ok(())
            })
          }));
          if stop.load(Ordering::Acquire) {
            break;
          }
          match incarnation {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
              tracing::error!(phase = "mirror_failed", error = %format_args!("{error:#}"));
            }
            Err(_) => tracing::error!(phase = "mirror_panicked"),
          }
          metrics.restarts.inc();
          let until = Instant::now() + RESTART_DELAY;
          while Instant::now() < until && !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(50));
          }
        }
      })?
  };
  let source = {
    let (stop, metrics, url, credentials, timeout, committed) = (
      Arc::clone(&stop),
      Arc::clone(&options.metrics),
      options.url.clone(),
      options.credentials_file.clone(),
      options.timeout,
      options.committed,
    );
    thread::Builder::new()
      .name("argus-mirror-source".into())
      .spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
          let runtime = runtime()?;
          runtime.block_on(write_sources(
            &client(&url, credentials.as_deref(), timeout)?,
            committed,
            &metrics,
            &stop,
          ));
          anyhow::Ok(())
        }));
        match result {
          Ok(Ok(())) => {}
          Ok(Err(error)) => {
            tracing::error!(phase = "mirror_source_failed", error = %format_args!("{error:#}"));
          }
          Err(_) => tracing::error!(phase = "mirror_source_panicked"),
        }
      })?
  };
  Ok(Handle {
    stop,
    mirror: Some(mirror),
    source: Some(source),
    metrics: options.metrics,
  })
}

/// The source document task: one writer, in order, the newest value last.
pub(crate) async fn write_sources<T: target::Target>(
  client: &T,
  mut committed: watch::Receiver<Committed>,
  metrics: &Metrics,
  stop: &AtomicBool,
) {
  let mut written: Option<(String, u64)> = None;
  let mut last = Instant::now() - SOURCE_INTERVAL;
  let mut store_id = committed.borrow().store_id.clone();
  loop {
    if stop.load(Ordering::Acquire) {
      break;
    }
    let _ = tokio::time::timeout(Duration::from_millis(100), committed.changed()).await;
    let now = committed.borrow_and_update().clone();
    metrics.progress.committed(now.batch, now.max_seq);
    store_id.clone_from(&now.store_id);
    let wanted = (now.store_id.clone(), now.max_seq);
    if written.as_ref() == Some(&wanted) || last.elapsed() < SOURCE_INTERVAL {
      continue;
    }
    last = Instant::now();
    let source = SourceState {
      store_id: wanted.0.clone(),
      source_max_seq: wanted.1,
      updated_at: unix_now(),
    };
    // A hung OpenSearch must not hold the stop past the shutdown budget: the final write below
    // is bounded on its own.
    tokio::select! {
      result = client.put_source(&source) => match result {
        Ok(()) => written = Some(wanted),
        Err(error) => {
          tracing::warn!(error = %crate::mirror::describe(&error), "cannot write the source state");
        }
      },
      () = stopped(stop) => break,
    }
  }
  // At rest the source says what the index holds, so a stopped ingest is never "behind".
  let acked = metrics.progress.acked_seq.load(Ordering::Acquire);
  if acked == 0 || store_id.is_empty() {
    return;
  }
  let source = SourceState {
    store_id,
    source_max_seq: acked,
    updated_at: unix_now(),
  };
  match tokio::time::timeout(SOURCE_FINAL, client.put_source(&source)).await {
    Ok(Ok(())) => tracing::info!(phase = "mirror_source_final", max_seq = acked),
    _ => tracing::warn!(phase = "mirror_source_final_failed"),
  }
}

/// Point the event alias back at the index kept after the last rebuild, or give up a rebuild that
/// did not get there, with ingest stopped (its data directory lock is taken). Whatever release starts next goes on from that index's position;
/// it deletes the index left.
pub fn roll_back(
  url: &str,
  credentials_file: Option<&Path>,
  timeout: Duration,
  root: &Path,
) -> Result<()> {
  let lock = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .truncate(false)
    .create(true)
    .open(root.join(".ingest.lock"))
    .context("open the data directory lock")?;
  lock
    .try_lock()
    .context("ingest is running: stop it before the rollback")?;
  // Removals since the swap are in the store; a repair after an unclean stop is waited for.
  let store = argus_panoptes::store::Store::open(&root.join("events.redb"), |_| true)?;
  let done = runtime()?.block_on(async {
    let mirror = Mirror::new(
      client(url, credentials_file, timeout)?,
      store.database(),
      root.to_owned(),
      Arc::new(Metrics::new()?),
      Tuning {
        // Somebody waits for it.
        outage_limit: Duration::from_secs(60),
        ..Tuning::default()
      },
      false,
    );
    mirror.roll_back().await
  })?;
  // A rebuild asked for before would leave the index again at the next start.
  for name in [REBUILD_REQUEST, DROP_PREVIOUS_REQUEST] {
    match std::fs::remove_file(root.join(name)) {
      Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
      _ => {}
    }
  }
  match done {
    RolledBack::To {
      index,
      max_seq,
      removed,
    } => tracing::info!(index, max_seq, removed, "mirror: alias moved back"),
    RolledBack::RebuildGivenUp { index } => {
      tracing::info!(index, "mirror: the rebuild is given up, the alias stays");
    }
  }
  Ok(())
}

/// Ask the mirror of the running (or the next) ingest for a rebuild, a reconcile, or to delete the
/// index kept after a rebuild.
pub fn request(root: &Path, name: &str) -> Result<()> {
  let path = root.join(name);
  let tmp = root.join(format!(".{name}.tmp"));
  std::fs::write(&tmp, b"1\n")?;
  std::fs::rename(&tmp, &path)?;
  std::fs::File::open(root)?.sync_all()?;
  Ok(())
}
