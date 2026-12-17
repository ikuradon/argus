mod archive;
mod backup;
pub mod events_copy;
mod export;
mod files;
mod meta_check;
mod migrate;
mod migrate_events;
#[doc(hidden)]
pub mod observe;
mod open;
mod state;
pub mod store;
pub mod weekly_check;
mod writer;

pub use events_copy::EventsCopy;
pub use export::{
  Backup, EXPORT_VERSION, ExportJob, Failure, GenerationKind, Manifest, Outcome,
  RETRY_SECONDS as BACKUP_RETRY_SECONDS, RowCounts, Schedule as BackupSchedule, newest_export,
};
pub use meta_check::now_unix as weekly_check_now;
pub use meta_check::{CheckState, STATE_FILE, Verdict, check_stopped_store, read_state};
pub use migrate::{Migrated, migrate_stopped_store};
pub use migrate_events::{FirstCopyFailed, MigrateOptions, migrate_events};
pub use store::{CommitPayload, Store};
pub use writer::{
  COMMIT_ADDRESS_BYTES, COMMIT_DELETION_TARGETS, Changes, Committed, Options, Recovery, Startup,
  Writer,
};

/// The journal records archived after `batch` (tests and checks).
#[doc(hidden)]
pub fn archived_records(
  root: &std::path::Path,
  store_id: Option<&str>,
  batch: u64,
) -> anyhow::Result<Vec<argus_meta::BatchRecord>> {
  match store_id {
    Some(store_id) => archive::records_after(root, store_id, batch),
    None => archive::records_of_any_store(root, batch),
  }
}

pub fn write_metrics(root: &std::path::Path, metrics: &argus_obs::Metrics) -> anyhow::Result<()> {
  meta_check::export(root, metrics);
  files::atomic_write(root, "ingest.prom", metrics.encode()?.as_bytes())?;
  Ok(())
}

#[cfg(debug_assertions)]
type ArmedCheckpoint = (String, String, SourceId);

#[cfg(debug_assertions)]
use argus_proto::SourceId;

#[cfg(debug_assertions)]
static CHECKPOINT: std::sync::Mutex<Option<ArmedCheckpoint>> = std::sync::Mutex::new(None);

#[cfg(debug_assertions)]
thread_local! {
    static COMMIT_CAUSE: std::cell::RefCell<Option<(&'static str, SourceId)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(debug_assertions)]
thread_local! {
    static FAIL_AFTER_BATCH: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Tests: make this thread's commit fail right after the batch `number` is durable in
/// events.redb, before anything after it (what a stop at that point leaves).
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn fail_after_batch(number: Option<u64>) {
  FAIL_AFTER_BATCH.set(number);
}

pub(crate) fn armed_failure(_number: u64) -> anyhow::Result<()> {
  #[cfg(debug_assertions)]
  if FAIL_AFTER_BATCH.get() == Some(_number) {
    FAIL_AFTER_BATCH.set(None);
    anyhow::bail!("test stop after batch {_number}");
  }
  Ok(())
}

#[cfg(debug_assertions)]
pub fn arm_checkpoint(phase: String, cause: String, source: SourceId) {
  *CHECKPOINT.lock().unwrap() = Some((phase, cause, source));
}

pub(crate) fn with_commit_cause<T>(
  _cause: &'static str,
  _source: Option<&argus_proto::SourceId>,
  commit: impl FnOnce() -> T,
) -> T {
  #[cfg(debug_assertions)]
  COMMIT_CAUSE.set(_source.map(|source| (_cause, source.clone())));
  let result = commit();
  #[cfg(debug_assertions)]
  COMMIT_CAUSE.set(None);
  result
}

#[cfg(debug_assertions)]
fn checkpoint_armed(phase: &str) -> bool {
  let mut armed = CHECKPOINT.lock().unwrap();
  let matches = COMMIT_CAUSE.with_borrow(|current| {
    current.as_ref().zip(armed.as_ref()).is_some_and(
      |((cause, source), (expected, expected_cause, expected_source))| {
        expected == phase && expected_cause == cause && expected_source == source
      },
    )
  });
  if matches {
    armed.take();
  }
  matches
}

fn checkpoint(_phase: &str) {
  #[cfg(debug_assertions)]
  if std::env::var_os("ARGUS_TEST_PAUSE").as_deref() == Some(_phase.as_ref())
    || checkpoint_armed(_phase)
  {
    tracing::info!(phase = _phase, "test checkpoint");
    loop {
      std::thread::park();
    }
  }
}

/// Test hook: when `ARGUS_TEST_GATE` is `<phase>:<path>[,<phase>:<path>...]`, stop at `phase` until `<path>` exists, so a
/// test can change the world between two steps of an operation. Debug builds only.
pub(crate) fn gate(_phase: &str) {
  #[cfg(debug_assertions)]
  for gate in std::env::var("ARGUS_TEST_GATE")
    .unwrap_or_default()
    .split(',')
  {
    if let Some((name, path)) = gate.split_once(':')
      && name == _phase
    {
      tracing::info!(phase = _phase, "test gate");
      while !std::path::Path::new(path).exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
      }
    }
  }
}

use argus_proto::{Judged, ReconcileRequest, ReconcileSnapshot, SnapshotError, SourceControl};
use tokio::sync::{mpsc, oneshot};

pub enum Input {
  Judged(Box<Judged>),
  Control(SourceControl),
  Snapshot {
    request: ReconcileRequest,
    reply: oneshot::Sender<Result<ReconcileSnapshot, SnapshotError>>,
  },
}

pub type InputSender = mpsc::Sender<Input>;
pub type InputReceiver = mpsc::Receiver<Input>;

pub fn channel(capacity: std::num::NonZeroUsize) -> (InputSender, InputReceiver) {
  mpsc::channel(capacity.get())
}
