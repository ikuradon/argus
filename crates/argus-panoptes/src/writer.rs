mod reactions;

use std::{
  collections::{BTreeMap, BTreeSet},
  fs::{self, File, OpenOptions},
  path::{Path, PathBuf},
  sync::{Arc, atomic::Ordering},
  time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use argus_meta::{BatchRecord, Kind5Receipt, MetaDb, PinnedFile, Snapshot};
use argus_nostr::{EventId, Pubkey};
use argus_obs::{BackupFailure, IngestResult, Metrics};
use argus_proto::{
  Basis, Judged, ReconcileRequest, ReconcileSnapshot, Rejection, Resolution, SkipReason,
  SourceAction, SourceControl, SourceId, SourcePosition, SpoolPosition, Verdict, Version, Via,
  Window,
};
use argus_rules::{
  Batch, Denylist, ExclusionReason, INVALID_TTL, IndexOp, Input, Invalid, MetaOp, Operation,
  Replacement,
};

use crate::{
  archive::Archive,
  backup, checkpoint,
  export::{self, Backup, ExportJob},
  files,
  open::open_metadata,
  state::View,
  store::{self, CommitPayload, Reader, Store},
};

pub use reactions::ReactionKey;

pub struct Options {
  pub root: PathBuf,
  pub backup: PathBuf,
}

#[derive(Default)]
pub enum Recovery<'a> {
  #[default]
  Normal,
  Restore(&'a Path),
  AcceptLoss,
  /// Install an events.redb copy and replay the journal archive and meta.redb's journal.
  RestoreEvents(&'a Path),
}

pub enum Startup {
  Ready(Box<Writer>),
  Safe { _lock: File },
}

/// How many rows (or IDs) a long writer request reads between two polls of its stop condition.
pub(crate) const POLL_ROWS: usize = 256;

/// The most `gone` rows one maintenance pass prunes.
const GONE_PRUNE_ROWS: usize = 10_000;

/// Where the store is after a commit, for the mirror.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Committed {
  pub store_id: String,
  pub batch: u64,
  pub max_seq: u64,
}

pub struct Writer {
  opts: Options,
  store: Store,
  db: MetaDb,
  payload: CommitPayload,
  archive: Archive,
  /// The export this process restored the metadata from.
  restored_from: Option<PathBuf>,
  committed: tokio::sync::watch::Sender<Committed>,
  /// The `max_seq` the mirror has written to OpenSearch; none while no mirror runs.
  mirrored: Option<Box<dyn Fn() -> u64 + Send>>,
  /// How long `gone` rows are kept for the mirror.
  gone_retention: Duration,
  /// After a failed archive append, the next try waits until then: each try reads every record
  /// meta.redb keeps, and that grows while the archive fails.
  archive_retry_at: Option<std::time::Instant>,
  /// Authors who vanished (NIP-62) and up to when, as meta.redb has them.
  vanished: BTreeMap<Pubkey, u64>,
  /// Those whose documents may still be stored: every one of them after a start (a stop may have
  /// come between the request and the end of its removals), then each new one.
  vanish_due: BTreeMap<Pubkey, u64>,
  /// Set while reactions are counted.
  reaction_key: Option<ReactionKey>,
  /// When [`MetaDb::purge_vanished`] may run next: it reads whole tables.
  vanish_purge_at: Instant,
  // Release process ownership after redb finishes dropping.
  _lock: File,
}

impl Writer {
  pub fn open(opts: Options, recovery: Recovery<'_>, metrics: &Metrics) -> Result<Startup> {
    Self::open_with_initial_commit(opts, recovery, metrics, || {})
  }

  fn open_with_initial_commit(
    opts: Options,
    recovery: Recovery<'_>,
    metrics: &Metrics,
    after_initial_commit: impl FnOnce(),
  ) -> Result<Startup> {
    fs::create_dir_all(&opts.root)?;
    let lock = OpenOptions::new()
      .read(true)
      .write(true)
      .truncate(false)
      .create(true)
      .open(opts.root.join(".ingest.lock"))?;
    lock
      .try_lock()
      .context("another ingest owns the data directory")?;
    let events = opts.root.join(store::FILE);
    let meta = opts.root.join("meta.redb");
    let safety = opts.root.join("SAFE_MODE");
    if let Recovery::RestoreEvents(copy) = recovery {
      crate::events_copy::restore(&opts.root, &opts.backup, copy, metrics)?;
    }
    let events_exist = events.try_exists()?;
    if !events_exist {
      if meta.try_exists()? {
        bail!(
          "events.redb is missing: restore it with `argus ingest --restore-events <copy>` \
           (docs/operations.md §6.6), or convert a store of before 2026-12-18 (§5.7)"
        );
      }
      ensure!(
        matches!(recovery, Recovery::Normal),
        "metadata recovery requires an events.redb"
      );
    }
    let latched = safety.try_exists()?;
    if latched && matches!(recovery, Recovery::Normal) {
      return Self::safe(&opts.root, lock, metrics);
    }
    let store = if events_exist {
      match open_events(&events, metrics) {
        Ok(store) => store,
        Err(error) => {
          tracing::warn!(error = %format_args!("{error:#}"), phase = "events_open_failed");
          return Self::safe(&opts.root, lock, metrics);
        }
      }
    } else {
      // events.redb first: a stop before meta.redb exists leaves a store at batch 0, which the
      // next start initializes the metadata for.
      let payload = CommitPayload {
        store_id: Some(store::new_store_id()?),
        ..CommitPayload::default()
      };
      let store = Store::create(&events, &payload)?;
      files::sync_dir(&opts.root)?;
      after_initial_commit();
      store
    };
    let payload = store.payload()?;
    let id = payload
      .store_id
      .clone()
      .context("events.redb has no store identity")?;
    if payload.batch == 0 && !meta.try_exists()? {
      backup::initialize(&opts.root, &id, 0, None, [])?;
    }
    let mut restored_from = None;
    let (db, pending) = match open_metadata(
      &meta,
      &payload,
      metrics,
      matches!(recovery, Recovery::Normal | Recovery::RestoreEvents(_)),
    ) {
      Ok(state) => state,
      // A schema 1 store is not damaged: it needs `argus meta-migrate`, offline. Neither safe mode
      // nor a failed check record would say that.
      Err(error)
        if !matches!(recovery, Recovery::Restore(_) | Recovery::AcceptLoss)
          && schema_one(&error) =>
      {
        return Err(error.context(
          "meta.redb has metadata schema 1: stop ingest and run `argus meta-migrate` \
           (docs/operations.md)",
        ));
      }
      Err(error) if !matches!(recovery, Recovery::Restore(_) | Recovery::AcceptLoss) => {
        tracing::warn!(error = %format_args!("{error:#}"), "cannot validate ingest metadata");
        return Self::safe(&opts.root, lock, metrics);
      }
      Err(error) => {
        files::atomic_write(&opts.root, "SAFE_MODE", b"1\n")?;
        tracing::warn!(error = %format_args!("{error:#}"), "replacing unusable ingest metadata");
        let backup = match recovery {
          Recovery::Restore(path) => Some(path),
          Recovery::AcceptLoss => {
            tracing::warn!("metadata loss accepted; deletions absent from the source may be lost");
            None
          }
          Recovery::Normal | Recovery::RestoreEvents(_) => unreachable!(),
        };
        let reader = store.read()?;
        let replacements = visible_replacements(&reader)?;
        drop(reader);
        let positions = payload.positions.iter().map(|(source, position)| {
          Ok(MetaOp::Position {
            source: source.clone(),
            position: *position,
          })
        });
        backup::initialize(
          &opts.root,
          &id,
          payload.batch,
          backup,
          replacements.into_iter().map(Ok).chain(positions),
        )?;
        restored_from = backup.map(Path::to_owned);
        open_metadata(&meta, &payload, metrics, false)?
      }
    };
    // Journal records still in meta.redb at or below the store's batch were applied but maybe not
    // archived (a crash between the events commit and the archive append).
    let kept = db.read()?.first_journal()?;
    let archive = Archive::open(&opts.root, &id, payload.batch, kept)?;
    let (committed, _) = tokio::sync::watch::channel(Committed {
      store_id: id,
      batch: payload.batch,
      max_seq: payload.max_seq,
    });
    let vanished: BTreeMap<_, _> = db
      .read()?
      .vanished()?
      .into_iter()
      .map(|(pubkey, (cutoff, _))| (pubkey, cutoff))
      .collect();
    let mut state = Self {
      opts,
      _lock: lock,
      store,
      db,
      payload,
      archive,
      restored_from,
      committed,
      mirrored: None,
      gone_retention: Duration::from_secs(7 * 86_400),
      archive_retry_at: None,
      vanish_due: vanished.clone(),
      vanished,
      reaction_key: None,
      vanish_purge_at: Instant::now(),
    };
    metrics.ingest_journal_pending.set(pending.len() as i64);
    for record in pending {
      state.apply_record(&record)?;
    }
    state.publish_and_prune(None, metrics)?;
    if safety.try_exists()? {
      fs::remove_file(safety)?;
      files::sync_dir(&state.opts.root)?;
    }
    metrics.ingest_safe_mode.set(0);
    metrics.record_io_sizes(&state.opts.root)?;
    Ok(Startup::Ready(Box::new(state)))
  }

  fn safe(root: &Path, lock: File, metrics: &Metrics) -> Result<Startup> {
    files::atomic_write(root, "SAFE_MODE", b"1\n")?;
    metrics.ingest_safe_mode.set(1);
    tracing::warn!(
      argus_ingest_safe_mode = 1,
      "store unavailable; restore an export or an events copy, or explicitly accept metadata loss"
    );
    Ok(Startup::Safe { _lock: lock })
  }

  pub fn payload(&self) -> &CommitPayload {
    &self.payload
  }

  /// The database the mirror and the copy read from (read transactions only).
  pub fn database(&self) -> Arc<redb::Database> {
    self.store.database()
  }

  /// Where the store is, after every commit.
  pub fn committed(&self) -> tokio::sync::watch::Receiver<Committed> {
    self.committed.subscribe()
  }

  /// The mirror's acknowledged `max_seq`, which bounds the pruning of `gone` rows.
  pub fn set_mirrored(&mut self, mirrored: Box<dyn Fn() -> u64 + Send>) {
    self.mirrored = Some(mirrored);
  }

  pub fn set_gone_retention(&mut self, retention: Duration) {
    self.gone_retention = retention;
  }

  /// Release the writer in the order that leaves a clean store behind: events.redb, then the
  /// metadata file, which redb marks as cleanly closed so the next open does not repair it, and
  /// the data directory lock last. Every reader of [`Writer::database`] must be gone (the mirror
  /// and the copy are joined first). Every commit is already durable.
  pub fn close(self) -> Result<()> {
    let Self {
      store, db, _lock, ..
    } = self;
    checkpoint("shutdown_close");
    let started = Instant::now();
    if let Err(error) = store.close() {
      tracing::error!(phase = "events_close_skipped", error = %format_args!("{error:#}"));
      db.close()?;
      return Err(error);
    }
    tracing::info!(phase = "meta_close_started");
    db.close()?;
    tracing::info!(
      phase = "meta_close_finished",
      duration_ms = started.elapsed().as_millis() as u64
    );
    drop(_lock);
    Ok(())
  }

  /// The export of `day` of the store as it is now, between two batches. Only a read transaction
  /// is taken here; the job reads and writes on its own.
  fn export_job(&self, day: u64) -> Result<ExportJob, export::Failure> {
    Ok(
      ExportJob::new(
        &self.opts.backup,
        day,
        self.db.read()?,
        self.payload.store_id.clone().unwrap_or_default(),
        self.payload.batch,
      )
      .keeping(self.restored_from.as_deref()),
    )
  }

  /// Export the metadata and count the result in `metrics`. A failure is logged and counted, never
  /// returned: ingest goes on and the previous generations stay. `false` means `stop` asked to give
  /// up.
  pub fn backup(&self, day: u64, stop: &dyn Fn() -> bool, metrics: &Metrics) -> bool {
    let result = match self.export_job(day) {
      Ok(job) => job.run_logged(stop),
      Err(failure) => {
        export::warn_failed(day, &failure);
        Err(failure)
      }
    };
    export::record(&result, metrics);
    !matches!(result, Ok(export::Outcome::Stopped))
  }

  /// [`Writer::backup`] on a thread of its own, so commits go on beside it. An error is why it
  /// could not be started (logged and counted).
  pub fn start_backup(
    &self,
    day: u64,
    stop: fn() -> bool,
    metrics: &Metrics,
  ) -> Result<Backup, BackupFailure> {
    let started = Instant::now();
    let backup = self
      .export_job(day)
      .and_then(|job| Ok(Backup::spawn(job, stop)?));
    match backup {
      Ok(backup) => {
        tracing::info!(
          phase = "backup_started",
          day,
          batch = self.payload.batch,
          pause_us = started.elapsed().as_micros() as u64
        );
        Ok(backup)
      }
      Err(failure) => {
        export::warn_failed(day, &failure);
        let reason = failure.reason;
        export::record(&Err(failure), metrics);
        Err(reason)
      }
    }
  }

  /// Start a copy of events.redb into the backup volume on a thread of its own.
  pub fn start_events_copy(&self, stop: fn() -> bool) -> std::io::Result<crate::EventsCopy> {
    crate::EventsCopy::spawn(
      self.store.database(),
      self.opts.backup.join(crate::events_copy::DIR),
      stop,
    )
  }

  /// The newest complete events copy of this store: its batch and creation time.
  pub fn newest_events_copy(&self) -> Option<(u64, u64)> {
    let store = self.payload.store_id.as_deref()?;
    crate::events_copy::copies(&self.opts.backup.join(crate::events_copy::DIR))
      .ok()?
      .into_iter()
      .filter(|copy| copy.manifest.store_id == store)
      .map(|copy| (copy.manifest.batch, copy.manifest.created_at))
      .max()
  }

  /// Whether a complete export of this store was already made on `day`.
  pub fn backup_exists(&self, day: u64) -> bool {
    self
      .payload
      .store_id
      .as_deref()
      .is_some_and(|store| export::exists(&self.opts.backup, day, store))
  }

  /// The committed cursor of the kind 5 history walk of `source` (`k5_history.low`).
  pub fn history_cursor(&self, source: &SourceId) -> Result<Option<u64>> {
    Ok(self.db.read()?.kind5_history(source)?.low)
  }

  /// `since..=until` cut into windows of about `rows` of the kind 5 events `source` holds (a range
  /// read of `k5_seen` keys). `Ok(None)` when `stop` asked to give up.
  pub fn kind5_windows(
    &self,
    source: &SourceId,
    since: u64,
    until: u64,
    rows: usize,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Vec<Window>>> {
    Ok(
      self
        .db
        .read()?
        .kind5_windows(source, since, until, rows, stop)?
        .map(|windows| {
          windows
            .into_iter()
            .map(|(since, until)| Window { since, until })
            .collect()
        }),
    )
  }

  pub fn bootstrap(&mut self, source: SourceId, mark: bool, metrics: &Metrics) -> Result<bool> {
    let done = self.db.read()?.bootstrapped(&source)?;
    if mark && !done {
      self.commit_operations(vec![Operation::Meta(MetaOp::Bootstrap { source })], metrics)?;
    }
    Ok(mark || done)
  }

  /// The writer's answer to a reconcile snapshot request: the local `(created_at, id)` set of the
  /// window, sorted, and the exclusions of the window. Posts come from events.redb, kind 5 events from
  /// a range read of `k5_seen`, exclusions from range reads of `excl_seen` and `k5_seen` (the cost
  /// of the window, not of the store). `stop` is polled while
  /// the store is read, so a long request does not delay a shutdown. `Ok(None)` means `stop` asked
  /// to give up; the caller then answers nothing, so the window stays incomplete.
  pub fn reconcile_snapshot(
    &self,
    request: &ReconcileRequest,
    now: u64,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<ReconcileSnapshot>> {
    let basis = Basis {
      generation: self.payload.batch,
      position: self
        .payload
        .positions
        .get(&request.source_id)
        .copied()
        .unwrap_or_default(),
    };
    let mut snapshot = ReconcileSnapshot {
      version: Version,
      basis,
      max_seq: self.payload.max_seq,
      items: Vec::new(),
      exclusions: Vec::new(),
      over_limit: false,
    };
    if request.window.since > request.window.until {
      return Ok(Some(snapshot));
    }
    // More local rows than the asker can compare: it splits the window, so stop as soon as that is
    // known and send no rows.
    let limit = request.limit.unwrap_or(usize::MAX);
    let over = |mut snapshot: ReconcileSnapshot| {
      snapshot.items = Vec::new();
      snapshot.over_limit = true;
      Ok(Some(snapshot))
    };
    let db = self.db.read()?;
    if request.kind != Some(5) {
      let reader = self.store.read()?;
      let mut rows = 0usize;
      let mut over_limit = false;
      let mut stopped = false;
      reader.source_window(
        &request.source_id,
        request.window.since,
        request.window.until,
        request.kind,
        |created_at, id| {
          if rows.is_multiple_of(POLL_ROWS) && stop() {
            stopped = true;
            return Ok(false);
          }
          rows += 1;
          if rows > limit {
            over_limit = true;
            return Ok(false);
          }
          snapshot.items.push((created_at, id));
          Ok(true)
        },
      )?;
      if stopped {
        return Ok(None);
      }
      if over_limit {
        return over(snapshot);
      }
    }
    if request.kind.is_none_or(|kind| kind == 5) {
      let room = limit.saturating_sub(snapshot.items.len());
      let Some(kind5) = db.kind5_window_within(
        &request.source_id,
        request.window.since,
        request.window.until,
        room,
        stop,
      )?
      else {
        return Ok(None);
      };
      if kind5.len() > room {
        return over(snapshot);
      }
      snapshot.items.extend(
        kind5
          .into_iter()
          .map(|(created_at, id, _)| (created_at, id)),
      );
    }
    snapshot.items.sort_unstable();
    // Range reads of the window as well (the `excl_seen` index and the `k5_seen` receipts), in ID
    // order as the scan of the whole exclusion table gave them before schema 2.
    let Some(exclusions) = db.window_exclusions(
      &request.source_id,
      request.window.since,
      request.window.until,
      request.kind,
      now,
      stop,
    )?
    else {
      return Ok(None);
    };
    snapshot.exclusions = exclusions;
    Ok(Some(snapshot))
  }

  ///
  /// `stop` is polled before the first ID and every `POLL_ROWS` IDs after it (a reconcile
  /// window can name up to `count_threshold` IDs, each with several lookups). `Ok(None)` means it
  /// gave up: no partial answer is returned.
  pub fn resolve(
    &self,
    source: &SourceId,
    ids: &[EventId],
    load_originals: bool,
    now: u64,
    judge_version: u64,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<Resolution>> {
    let reader = self.store.read()?;
    let db = self.db.read()?;
    let mut result = Resolution::default();
    for (row, &id) in ids.iter().enumerate() {
      if row % POLL_ROWS == 0 && stop() {
        return Ok(None);
      }
      if let Some(invalid) = db.invalid(id, source, now)? {
        result
          .excluded
          .push((id, SkipReason::Invalid(invalid.reason)));
      } else if let Some(exclusion) = db.exclusion(id)?.filter(|exclusion| {
        exclusion.until.is_none_or(|until| now < until)
          && !(exclusion.reason == ExclusionReason::Size
            && exclusion.judge_version != judge_version)
      }) {
        result
          .excluded
          .push((id, SkipReason::Excluded(exclusion.reason)));
      } else if reader.contains(id)? {
        result.known.push(id);
        if load_originals {
          result
            .originals
            .push(reader.event(id)?.context("document without its event")?);
        }
      }
      // A kind 5 event is never "known" here: schema 2 keeps no original to replay, so one that
      // another source (or this one, before a removal) recorded is fetched from the source again.
    }
    Ok(Some(result))
  }

  /// Record malformed upstream IDs as rejected for one source. The record has
  /// the same expiry as an invalid ID or signature, after which the ID may be
  /// fetched again. It changes no document, deletion or removal state.
  fn record_malformed(
    &mut self,
    source: SourceId,
    ids: Vec<EventId>,
    now: u64,
    metrics: &Metrics,
  ) -> Result<()> {
    let db = self.db.read()?;
    let mut operations = Vec::new();
    for id in ids {
      if db.invalid(id, &source, now)?.is_none() {
        operations.push(Operation::Meta(MetaOp::Invalid {
          id,
          source: source.clone(),
          invalid: Some(Invalid {
            reason: Rejection::MALFORMED,
            judge_version: 0,
            until: now.saturating_add(INVALID_TTL),
          }),
        }));
      }
    }
    drop(db);
    crate::with_commit_cause("malformed", Some(&source), || {
      self.commit_operations(operations, metrics)
    })
  }

  /// Apply a source control message. A removal reads point lookups for the absent IDs that are
  /// documents; for the others (kind 5 events, which `k5_seen` keys by `created_at`) it reads the
  /// source's kind 5 rows of the window, only when the window is of kind 5 or of a kind an older
  /// sender left out, and only up to the last wanted row. `stop` is polled while that range is
  /// read; `Ok(false)` means it asked to stop and nothing was applied, so the IDs stay until a
  /// later pass confirms them absent again.
  pub fn reconcile_removal(
    &mut self,
    control: SourceControl,
    stop: &dyn Fn() -> bool,
    metrics: &Metrics,
  ) -> Result<bool> {
    if let SourceAction::Malformed { ids, recorded_at } = control.action {
      self.record_malformed(control.source_id, ids, recorded_at, metrics)?;
      return Ok(true);
    }
    let SourceAction::Reconcile {
      window,
      kind,
      basis,
      max_seq,
      basis_at,
      absent,
      checked_at,
    } = control.action
    else {
      return Ok(true);
    };
    let source = control.source_id;
    ensure!(
      basis.generation <= self.payload.batch && max_seq <= self.payload.max_seq,
      "invalid reconciliation basis"
    );
    let reader = self.store.read()?;
    let view = View {
      store: &reader,
      db: self.db.read()?,
      vanished: &self.vanished,
    };
    let in_window = |created_at| (window.since..=window.until).contains(&created_at);
    let mut documents = BTreeMap::new();
    let mut other = BTreeSet::new();
    for &id in &absent {
      if let Some(row) = reader.doc(id)? {
        if row.seq > max_seq
          || !in_window(row.created_at)
          || reader
            .source_no(&source)
            .is_none_or(|no| !row.sources.contains(&no))
        {
          continue;
        }
        documents.insert(
          id,
          reader.indexed(id)?.context("document without its event")?,
        );
      } else if kind.is_none_or(|kind| kind == 5) {
        other.insert(id);
      }
    }
    // A post that is no longer a document (replaced, or deleted since the snapshot) has nothing
    // left to remove; a post window never reads the kind 5 rows.
    let Some(kind5) = view
      .db
      .kind5_of(&source, window.since, window.until, &other, stop)?
    else {
      return Ok(false);
    };
    let mut state = argus_rules::State::default();
    let mut eligible = Vec::new();
    for id in absent {
      let candidate = if let Some(doc) = documents.remove(&id) {
        let receipt = view.db.receipt(id, &source)?.map(|receipt| Kind5Receipt {
          generation: receipt.generation,
          acquisition_started_at: receipt.acquisition_started_at,
          relay_backfill: receipt.relay_backfill,
        });
        (receipt, Some(doc), None)
      } else if let Some(&(created_at, receipt)) = kind5.get(&id) {
        (Some(receipt), None, Some(created_at))
      } else {
        continue;
      };
      // Received again after the basis: the source still has it (a race with this check).
      if candidate.0.is_some_and(|receipt| {
        receipt.generation > basis.generation
          && (!receipt.relay_backfill
            || receipt
              .acquisition_started_at
              .is_some_and(|started| started >= basis_at))
      }) {
        continue;
      }
      match candidate {
        (_, Some(doc), _) => {
          state.documents.insert(id, doc);
        }
        (_, None, Some(created_at)) => {
          state.kind5.insert((source.clone(), id), created_at);
        }
        _ => continue,
      }
      eligible.push(id);
    }
    let mut batch = Batch::new(&state);
    for id in eligible {
      batch.apply(
        Input::RemoveSource {
          id,
          source: &source,
          checked_at,
        },
        checked_at,
      );
    }
    let operations = batch.into_operations();
    let removed = operations
      .iter()
      .filter(|op| matches!(op, Operation::Meta(MetaOp::Removal { .. })))
      .count();
    crate::with_commit_cause("reconcile", Some(&source), || {
      self.commit_operations(operations, metrics)
    })?;
    metrics
      .sync_deleted_total
      .with_label_values(&[source.expose()])
      .inc_by(removed as u64);
    Ok(true)
  }

  /// Commit `changes`: one batch, unless its deletion requests name more than
  /// [`COMMIT_DELETION_TARGETS`] targets or [`COMMIT_ADDRESS_BYTES`] of addresses. Such a batch
  /// is committed as several, in input order, with every position and cursor in the last one, so
  /// none of them is ever ahead of its rows. A stop between two of them loses the later events
  /// until they are received again, so a part before the last one writes nothing that would keep a
  /// reconciliation from asking for them ([`Held`]).
  pub fn commit(&mut self, mut changes: Changes, now: u64, metrics: &Metrics) -> Result<()> {
    self.vanish(std::mem::take(&mut changes.vanish), metrics)?;
    let mut held = Held::default();
    while let Some(fit) = fitting_prefix(&changes.events) {
      let rest = changes.events.split_off(fit);
      let head = Changes {
        events: std::mem::replace(&mut changes.events, rest),
        ..Changes::default()
      };
      self.commit_part(head, &mut held, false, now, metrics)?;
    }
    self.commit_part(changes, &mut held, true, now, metrics)
  }

  /// Record requests to vanish (NIP-62), before the events they came with: from here on nothing
  /// these authors created up to then is stored. What is stored goes in [`Writer::maintain`].
  fn vanish(&mut self, mut requests: BTreeMap<Pubkey, u64>, metrics: &Metrics) -> Result<()> {
    requests.retain(|pubkey, at| self.vanished.get(pubkey).is_none_or(|old| *at > *old));
    if requests.is_empty() {
      return Ok(());
    }
    let operations = requests
      .iter()
      .map(|(&pubkey, &created_at)| Operation::Meta(MetaOp::Vanish { pubkey, created_at }))
      .collect();
    crate::with_commit_cause("vanish", None, || {
      self.commit_operations(operations, metrics)
    })?;
    tracing::info!(phase = "vanish_recorded", authors = requests.len());
    self.vanished.extend(&requests);
    self.forget_reactions(requests.clone(), metrics)?;
    self.vanish_due.extend(requests);
    Ok(())
  }

  /// Whether documents of authors who vanished may still be stored.
  pub fn vanish_pending(&self) -> bool {
    !self.vanish_due.is_empty()
  }

  /// How many stored documents `requests` would remove, and of how many authors: the dry run.
  /// `Ok(None)` when `stop` asked to give up.
  pub fn vanish_plan(
    &self,
    requests: &BTreeMap<Pubkey, u64>,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<VanishPlan>> {
    let reader = self.store.read()?;
    let mut plan = VanishPlan::default();
    for (pubkey, cutoff) in requests {
      let Some(ids) = vanished_ids(&reader, pubkey, *cutoff, usize::MAX, stop)? else {
        return Ok(None);
      };
      let events = ids.len() as u64;
      plan.events += events;
      plan.authors += u64::from(events > 0);
      plan.largest = plan.largest.max(events);
    }
    Ok(Some(plan))
  }

  /// Remove up to `limit` documents of authors who vanished. Returns whether more may be waiting.
  fn sweep_vanished(
    &mut self,
    limit: usize,
    now: u64,
    stop: &dyn Fn() -> bool,
    metrics: &Metrics,
  ) -> Result<bool> {
    if self.vanish_due.is_empty() {
      return Ok(false);
    }
    let reader = self.store.read()?;
    let mut state = argus_rules::State::default();
    let mut done = Vec::new();
    for (pubkey, cutoff) in &self.vanish_due {
      let room = limit - state.summaries.len();
      let Some(ids) = vanished_ids(&reader, pubkey, *cutoff, room, stop)? else {
        return Ok(false);
      };
      let full = ids.len() == room;
      for id in ids {
        let summary = reader
          .summary(id)?
          .context("by_author row without its document")?;
        state.summaries.insert(id, summary);
      }
      if full {
        break;
      }
      done.push(*pubkey);
    }
    drop(reader);
    let removed = state.summaries.len() as u64;
    let mut batch = Batch::new(&state);
    for &id in state.summaries.keys() {
      batch.apply(Input::Vanished(id), now);
    }
    crate::with_commit_cause("vanish", None, || {
      self.commit_operations(batch.into_operations(), metrics)
    })?;
    for pubkey in done {
      self.vanish_due.remove(&pubkey);
    }
    metrics.ingest_vanish_removed_total.inc_by(removed);
    if removed > 0 {
      tracing::info!(
        phase = "vanish_removed",
        events = removed,
        authors_left = self.vanish_due.len()
      );
    }
    Ok(!self.vanish_due.is_empty())
  }

  fn commit_part(
    &mut self,
    changes: Changes,
    held: &mut Held,
    last: bool,
    now: u64,
    metrics: &Metrics,
  ) -> Result<()> {
    let reader = self.store.read()?;
    let view = View {
      store: &reader,
      db: self.db.read()?,
      vanished: &self.vanished,
    };
    let state = view.for_events(&changes.events, now)?;
    let mut batch = Batch::new(&state);
    let mut results = Vec::with_capacity(changes.events.len());
    for judged in &changes.events {
      let start = batch.operations().len();
      batch.apply(Input::Judged(judged), now);
      results.push(result(judged, &batch.operations()[start..]));
    }
    for (source, update) in &changes.positions {
      let previous = self
        .payload
        .positions
        .get(source)
        .copied()
        .unwrap_or_default();
      batch.apply(
        Input::Position {
          source,
          position: SourcePosition {
            live: previous.live.max(update.live),
            spool: previous.spool.max(update.spool),
          },
        },
        now,
      );
    }
    let mut operations = batch.into_operations();
    operations.extend(self.withdrawn(&reader, &changes.events)?);
    for judged in &changes.events {
      let event = &judged.sourced.event;
      if judged.sourced.via != Via::Spool
        && matches!(
          judged.verdict,
          Verdict::Accept
            | Verdict::Reject {
              reason: Rejection::Denied | Rejection::Future | Rejection::Size,
              ..
            }
        )
      {
        held.receipts.push(Operation::Meta(MetaOp::Receipt {
          id: event.id,
          source: judged.sourced.source_id.clone(),
          kind: event.kind,
          created_at: event.created_at,
          acquisition_started_at: judged.sourced.acquisition_started_at,
          relay_backfill: judged.sourced.via == Via::RelayBackfill,
        }));
      }
    }
    if last {
      // The held rows are older than this part's, which may clear or replace them.
      operations = std::mem::take(&mut held.invalid)
        .into_values()
        .chain(operations)
        .collect();
      operations.append(&mut held.receipts);
    } else {
      held.hold_invalid(&mut operations);
    }
    if let Some((source, position)) = changes.spool {
      operations.push(Operation::Meta(MetaOp::Spool { source, position }));
    }
    operations.extend(
      changes
        .staged
        .into_iter()
        .map(|(source, position)| Operation::Meta(MetaOp::Spool { source, position })),
    );
    // The test kill points of the history walk name a cursor commit "history" and a commit of
    // history rows with no cursor "catchup".
    let (cause, cause_source) = if let Some(source) = changes.history.keys().next() {
      ("history", Some(source.clone()))
    } else if let Some(source) = changes.positions.keys().next() {
      ("position", Some(source.clone()))
    } else {
      (
        "catchup",
        changes
          .events
          .iter()
          .find(|judged| judged.sourced.via == Via::Catchup)
          .map(|judged| judged.sourced.source_id.clone()),
      )
    };
    operations.extend(
      changes
        .history
        .into_iter()
        .map(|(source, low)| Operation::Meta(MetaOp::History { source, low })),
    );
    drop(view);
    drop(reader);
    crate::with_commit_cause(cause, cause_source.as_ref(), || {
      self.commit_operations(operations, metrics)
    })?;
    for (event, result) in changes.events.iter().zip(results) {
      metrics.count_event(event.sourced.source_id.expose(), result);
    }
    Ok(())
  }

  /// Commit one chunk of the score spool (design §5.3–§5.4): an `Annotate` for each record that
  /// changes its document, and the spool position, in one journal record. A record whose document
  /// is gone, or whose versions the document has already, is left out (and counted); of two records
  /// of one id the later wins part by part, as the apply would do.
  pub fn annotate(
    &mut self,
    records: Vec<argus_proto::ScoreRecord>,
    position: SpoolPosition,
    metrics: &Metrics,
  ) -> Result<()> {
    let reader = self.store.read()?;
    // What each id has after the records before it: (ml version, embedding version).
    let mut state = BTreeMap::<EventId, (Option<String>, Option<String>)>::new();
    let mut operations = Vec::with_capacity(records.len() + 1);
    let (mut applied, mut gone, mut same) = (0u64, 0u64, 0u64);
    for mut record in records {
      let current = match state.get(&record.id) {
        Some(current) => current.clone(),
        None => match reader.doc(record.id)? {
          None => {
            gone += 1;
            continue;
          }
          Some(row) => {
            let emb = row
              .emb_v
              .map(|no| {
                reader
                  .emb_version(no)
                  .map(str::to_owned)
                  .context("unknown embedding version number")
              })
              .transpose()?;
            (row.ml.map(|ml| ml.version), emb)
          }
        },
      };
      if record.ml.as_ref().map(|ml| &ml.v) == current.0.as_ref() {
        record.ml = None;
      }
      if record.emb.as_ref().map(|emb| &emb.v) == current.1.as_ref() {
        record.emb = None;
      }
      if record.ml.is_none() && record.emb.is_none() {
        same += 1;
        continue;
      }
      let next = (
        record.ml.as_ref().map(|ml| ml.v.clone()).or(current.0),
        record.emb.as_ref().map(|emb| emb.v.clone()).or(current.1),
      );
      state.insert(record.id, next);
      applied += 1;
      operations.push(Operation::Index(IndexOp::Annotate(Box::new(record))));
    }
    drop(reader);
    operations.push(Operation::Meta(MetaOp::ScoreSpool { position }));
    crate::with_commit_cause("score", None, || {
      self.commit_operations(operations, metrics)
    })?;
    for (result, count) in [
      ("applied", applied),
      ("skipped_gone", gone),
      ("skipped_same", same),
    ] {
      metrics
        .ingest_annotate_total
        .with_label_values(&[result])
        .inc_by(count);
    }
    Ok(())
  }

  /// Expire, deny and allow up to `limit` documents, then drop what expired in the metadata and the
  /// old snapshots. Returns whether more is waiting. `stop` is polled while the store is read, so a
  /// long step does not delay a shutdown; the step it interrupts changes nothing and runs again on
  /// the next call.
  pub fn maintain(
    &mut self,
    denylist: &Denylist,
    version: u64,
    now: u64,
    limit: std::num::NonZeroUsize,
    stop: &dyn Fn() -> bool,
    metrics: &Metrics,
  ) -> Result<bool> {
    if self.sweep_vanished(limit.get(), now, stop, metrics)? {
      return Ok(true);
    }
    let reader = self.store.read()?;
    let view = View {
      store: &reader,
      db: self.db.read()?,
      vanished: &self.vanished,
    };
    let Some((state, actions)) = view.maintenance(denylist, version, now, limit.get(), stop)?
    else {
      return Ok(false);
    };
    let more = actions.len() == limit.get();
    let mut batch = Batch::new(&state);
    for action in actions {
      batch.apply(action, now);
    }
    drop(view);
    drop(reader);
    self.commit_operations(batch.into_operations(), metrics)?;
    if !self.db.prune_expired(now, stop)? {
      return Ok(more);
    }
    self.prune_gone(now)?;
    if self.vanish_due.is_empty() && Instant::now() >= self.vanish_purge_at {
      let started = Instant::now();
      if let Some(rows) = self.db.purge_vanished(stop)? {
        self.vanish_purge_at = Instant::now() + VANISH_PURGE_INTERVAL;
        if rows > 0 {
          tracing::info!(
            phase = "vanish_metadata_purged",
            rows,
            duration_ms = started.elapsed().as_millis() as u64
          );
        }
      }
    }
    Ok(more)
  }

  /// Drop `gone` rows the mirror has written and that are older than the retention, raising the
  /// floor of the log. Without a mirror, by age only.
  fn prune_gone(&mut self, now: u64) -> Result<()> {
    let through = self
      .mirrored
      .as_ref()
      .map_or(u64::MAX, |mirrored| mirrored());
    let before = now.saturating_sub(self.gone_retention.as_secs());
    if let Some(next) = self
      .store
      .prune_gone(&self.payload, through, before, GONE_PRUNE_ROWS)?
    {
      self.payload = next;
    }
    Ok(())
  }

  fn commit_operations(&mut self, operations: Vec<Operation>, metrics: &Metrics) -> Result<()> {
    if operations.is_empty() {
      return Ok(());
    }
    let started = Instant::now();
    let record = BatchRecord {
      number: self
        .payload
        .batch
        .checked_add(1)
        .context("batch number exhausted")?,
      base_seq: self.payload.max_seq,
      operations,
    };
    checkpoint("before_redb");
    self.db.record(&record)?;
    checkpoint("after_redb");
    metrics.ingest_journal_pending.set(1);
    self.apply_record(&record)?;
    crate::armed_failure(record.number)?;
    self.publish_and_prune(Some(record.number), metrics)?;
    metrics
      .ingest_commit_seconds
      .observe(started.elapsed().as_secs_f64());
    metrics.record_io_sizes(&self.opts.root)?;
    Ok(())
  }

  fn apply_record(&mut self, record: &BatchRecord) -> Result<()> {
    self.payload = self.store.apply(&self.payload, record, unix_now())?;
    Ok(())
  }

  /// Tell the mirror, archive the applied journal records, prune them from meta.redb, metrics.
  fn publish_and_prune(&mut self, record: Option<u64>, metrics: &Metrics) -> Result<()> {
    self.committed.send_replace(Committed {
      store_id: self.payload.store_id.clone().unwrap_or_default(),
      batch: self.payload.batch,
      max_seq: self.payload.max_seq,
    });
    if self.archive_journal(metrics) {
      // Only a commit stops here: the prune at open has no new record.
      if record.is_some() {
        checkpoint("before_prune");
      }
      #[cfg(debug_assertions)]
      let trace_prune = std::env::var_os("ARGUS_TEST_TRACE_PRUNE").is_some();
      #[cfg(debug_assertions)]
      if trace_prune {
        trace_prune_marker("begin", self.payload.batch);
      }
      self.db.prune_through(self.payload.batch)?;
      #[cfg(debug_assertions)]
      if trace_prune {
        trace_prune_marker("end", self.payload.batch);
      }
      metrics.ingest_journal_pending.set(0);
    } else {
      // Applied, but kept in meta.redb until the archive has them.
      metrics
        .ingest_journal_pending
        .set(self.payload.batch.saturating_sub(self.archive.last()) as i64);
    }
    metrics.ingest_seq.set(self.payload.max_seq as i64);
    metrics.ingest_batch.set(self.payload.batch as i64);
    metrics
      .ingest_events_schema
      .set(self.payload.schema_version as i64);
    // A kind whose last document went has no row: its gauge falls to 0.
    let counts = self.store.read()?.kind_counts()?;
    for kind in Metrics::COUNTED_KINDS {
      metrics.count_kind(kind, counts.get(&kind).copied().unwrap_or(0) as usize);
    }
    Ok(())
  }

  /// Append the journal records the archive does not have yet, up to the applied batch. False if
  /// that failed: the records then stay in meta.redb's journal and the next commit tries again.
  fn archive_journal(&mut self, metrics: &Metrics) -> bool {
    let batch = self.payload.batch;
    if self
      .archive_retry_at
      .is_some_and(|at| std::time::Instant::now() < at)
    {
      return false;
    }
    let result = (|| -> Result<()> {
      let last = self.archive.last();
      if last >= batch {
        return Ok(());
      }
      let records: Vec<_> = self
        .db
        .read()?
        .pending_after(last)?
        .into_iter()
        .filter(|record| record.number <= batch)
        .collect();
      if records
        .first()
        .is_none_or(|record| record.number != last + 1)
      {
        // Records the archive never got (meta.redb restored or replaced meanwhile): a restore
        // needs a copy newer than this point.
        metrics.journal_archive_gap.set(1);
        tracing::warn!(
          phase = "journal_archive_gap",
          archived = last,
          next = records.first().map(|record| record.number)
        );
      }
      checkpoint("before_archive");
      self.archive.append(&records, unix_now() / 86_400)?;
      checkpoint("after_archive");
      Ok(())
    })();
    match result {
      Ok(()) => {
        self.archive_retry_at = None;
        true
      }
      Err(error) => {
        self.archive_retry_at = Some(std::time::Instant::now() + Duration::from_secs(60));
        metrics.journal_archive_failures_total.inc();
        tracing::warn!(
          phase = "journal_archive_failed",
          error = %format_args!("{error:#}")
        );
        false
      }
    }
  }

  /// Bytes of the journal archive now.
  pub fn archive_bytes(&self) -> u64 {
    self.archive.bytes().unwrap_or(0)
  }

  /// After a verified events copy: drop the archive files only copies older than `older` need.
  pub fn prune_archive(&mut self, older: u64, metrics: &Metrics) {
    if let Err(error) = self.archive.prune(older) {
      tracing::warn!(phase = "journal_archive_prune_failed", error = %format_args!("{error:#}"));
    }
    metrics
      .journal_archive_bytes
      .set(self.archive_bytes() as i64);
  }
}

pub(crate) fn unix_now() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_secs())
}

/// What the parts of a split commit leave to its last one.
#[derive(Default)]
struct Held {
  /// Rows saying that a source's copy of an ID is bad. [`Writer::resolve`] leaves such an ID out
  /// of what a reconciliation asks that source for, and a later part may hold the good copy that
  /// clears the row: written early, a stop in between would hide that copy for `INVALID_TTL`.
  invalid: BTreeMap<(EventId, SourceId), Operation>,
  /// Where a receipt of a kind 5 event goes depends on whether any copy of it was recorded.
  receipts: Vec<Operation>,
}

impl Held {
  /// Take the rows that record an invalid copy out of `operations`. A row that clears one stays,
  /// and drops what is held for it.
  fn hold_invalid(&mut self, operations: &mut Vec<Operation>) {
    operations.retain(|operation| {
      let Operation::Meta(MetaOp::Invalid {
        id,
        source,
        invalid,
      }) = operation
      else {
        return true;
      };
      let key = (*id, source.clone());
      if invalid.is_some() {
        self.invalid.insert(key, operation.clone());
        false
      } else {
        self.invalid.remove(&key);
        true
      }
    });
  }
}

/// The most deletion targets one commit takes, unless a single event names more. A deletion
/// request is limited only by the absolute input limit (about 18,000 targets in 1.3 MB), and every
/// target costs operations in memory, in the journal record and in the metadata transaction, so the
/// number of events does not bound a batch.
///
/// What the deletion requests of one commit make the writer hold is bounded by this and
/// [`COMMIT_ADDRESS_BYTES`]. No document of a target is loaded, only a summary of the signer's
/// own. Measured on top of the events themselves: about 110 MB for 50,000 targets that are all
/// the signer's indexed posts, about 135 MB for 8 MiB of addresses made of characters that JSON
/// escapes sixfold, so at most about 250 MB for both. The other events of a batch are bounded as
/// before, by their number and the size policy.
pub const COMMIT_DELETION_TARGETS: usize = 50_000;

/// The most bytes of `a` identifiers one commit takes, unless a single event has more (it cannot
/// at the default absolute input limit). An identifier has no length limit of its own, and each is
/// kept in an operation, in the journal record and as the key of a tombstone.
pub const COMMIT_ADDRESS_BYTES: usize = 8 << 20;

/// How many of the first `events` one commit takes, when it cannot take them all. A deletion
/// request counts its tags, which are at least as many as its targets, and the bytes of its `a`
/// tags.
fn fitting_prefix(events: &[Judged]) -> Option<usize> {
  let (mut targets, mut address_bytes) = (0, 0);
  events.iter().enumerate().position(|(n, judged)| {
    let event = &judged.sourced.event;
    if event.kind == 5 && judged.verdict == Verdict::Accept {
      targets += event.tags.len();
      address_bytes += event.tag_values("a").map(str::len).sum::<usize>();
    }
    n > 0 && (targets > COMMIT_DELETION_TARGETS || address_bytes > COMMIT_ADDRESS_BYTES)
  })
}

/// The rows naming an author who vanished are dropped at most this often: it reads whole tables,
/// whoever sends the requests.
const VANISH_PURGE_INTERVAL: Duration = Duration::from_secs(3600);

/// What requests to vanish would remove (counts only).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VanishPlan {
  pub events: u64,
  /// Authors with at least one such event.
  pub authors: u64,
  /// The most events of one author.
  pub largest: u64,
}

/// Up to `limit` documents `pubkey` created at or before `cutoff`. `Ok(None)` when `stop` asked to
/// give up.
fn vanished_ids(
  reader: &Reader,
  pubkey: &Pubkey,
  cutoff: u64,
  limit: usize,
  stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<EventId>>> {
  let mut ids = Vec::new();
  let mut rows = 0usize;
  let mut stopped = false;
  if limit > 0 {
    reader.by_author(pubkey, |id| {
      if rows.is_multiple_of(POLL_ROWS) && stop() {
        stopped = true;
        return Ok(false);
      }
      rows += 1;
      let row = reader
        .doc(id)?
        .context("by_author row without its document")?;
      if row.created_at <= cutoff {
        ids.push(id);
      }
      Ok(ids.len() < limit)
    })?;
  }
  Ok((!stopped).then_some(ids))
}

#[derive(Default)]
pub struct Changes {
  /// Requests to vanish (NIP-62) to honour: author -> up to when. Committed before `events`.
  pub vanish: BTreeMap<Pubkey, u64>,
  pub events: Vec<Judged>,
  pub positions: BTreeMap<SourceId, SourcePosition>,
  pub spool: Option<(SourceId, SpoolPosition)>,
  pub staged: BTreeMap<SourceId, SpoolPosition>,
  /// The kind 5 history cursor of each source (`k5_history.low`), committed with this batch. Each
  /// one follows the rows it covers in the input order, so they are in this batch or an earlier
  /// one.
  pub history: BTreeMap<SourceId, u64>,
}

/// Whether `error` says the metadata file has schema 1 (it needs `argus meta-migrate`).
pub(crate) fn schema_one(error: &anyhow::Error) -> bool {
  error.chain().any(|cause| {
    matches!(
      cause.downcast_ref::<argus_meta::Error>(),
      Some(argus_meta::Error::Version(Some(
        argus_meta::legacy::SCHEMA_VERSION
      )))
    )
  })
}

/// Whether the pinned file is a cleanly closed metadata file of schema 1, read from its header
/// without copying it. A file that was not closed cleanly cannot be read without a repair; the
/// copy check tells that one.
pub(crate) fn pinned_schema_one(pinned: &PinnedFile) -> bool {
  matches!(
    pinned.snapshot(),
    Err(argus_meta::Error::Version(Some(
      argus_meta::legacy::SCHEMA_VERSION
    )))
  )
}

/// The store identity meta.redb records (read on a validated copy).
pub(crate) fn meta_identity(path: &Path) -> Result<Option<String>> {
  inspect_metadata(path, |snapshot| Ok(snapshot.identity()?))
}

fn inspect_metadata<T>(path: &Path, inspect: impl FnOnce(Snapshot) -> Result<T>) -> Result<T> {
  let pinned = PinnedFile::open(path, false).context("open metadata for read-only validation")?;
  inspect_pinned(&pinned, path, inspect)
}

/// Validate a copy of the pinned file. The copy is read through the held descriptor, so it is a
/// copy of the very file that the caller goes on to open.
fn inspect_pinned<T>(
  pinned: &PinnedFile,
  path: &Path,
  inspect: impl FnOnce(Snapshot) -> Result<T>,
) -> Result<T> {
  let mut input = pinned
    .reader()
    .context("open metadata for read-only validation")?;
  let mut copy = tempfile::tempfile_in(path.parent().context("metadata directory is missing")?)
    .context("create private metadata validation file")?;
  std::io::copy(&mut input, &mut copy).context("copy metadata for validation")?;
  let copy = MetaDb::validate_copy(copy)?;
  // Reading a damaged copy can panic inside redb; that is corruption, not a crash.
  std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inspect(copy.read()?)))
    .unwrap_or_else(|_| Err(argus_meta::Error::Corrupt.into()))
}

pub(crate) fn inspect_pending(
  pinned: &PinnedFile,
  path: &Path,
  payload: &CommitPayload,
) -> Result<Vec<BatchRecord>> {
  inspect_pinned(pinned, path, |snapshot| pending_records(snapshot, payload))
}

pub(crate) fn pending_records(
  snapshot: Snapshot,
  payload: &CommitPayload,
) -> Result<Vec<BatchRecord>> {
  ensure!(
    snapshot.identity()? == payload.store_id,
    "metadata store identity mismatch"
  );
  let mut batch = payload.batch;
  let mut seq = payload.max_seq;
  let pending = snapshot.pending_after(batch)?;
  for record in &pending {
    ensure!(
      batch.checked_add(1) == Some(record.number) && seq == record.base_seq,
      "metadata journal discontinuity"
    );
    batch = record.number;
    seq = seq
      .checked_add(
        record
          .operations
          .iter()
          .filter(|op| matches!(op, Operation::Index(_)))
          .count() as u64,
      )
      .context("journal sequence exhausted")?;
  }
  ensure!(
    batch == snapshot.last_batch()?,
    "metadata is missing committed batches"
  );
  Ok(pending)
}

/// The replacement rows meta.redb needs: one per event with an address (replaceable and
/// addressable kinds), from events.redb.
fn visible_replacements(reader: &Reader) -> Result<Vec<MetaOp>> {
  let mut rows = Vec::new();
  reader.addressed(|event| {
    if let Some(address) = event.address() {
      rows.push(MetaOp::Replacement {
        address,
        replacement: Replacement::from(&event),
      });
    }
    Ok(true)
  })?;
  Ok(rows)
}

/// Open events.redb, repairing it after an unclean close, with the phases logged.
fn open_events(path: &Path, metrics: &Metrics) -> Result<Store> {
  let started = Instant::now();
  tracing::info!(
    phase = "events_open_started",
    file_bytes = fs::metadata(path).map(|stat| stat.len()).ok()
  );
  let guard = argus_obs::shutdown::OpenGuard::enter();
  guard.exit_allowed(false);
  let repaired = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let observed = Arc::clone(&repaired);
  let store = Store::open(path, move |progress| {
    if !observed.swap(true, Ordering::Relaxed) {
      tracing::info!(
        phase = "events_repair_started",
        note = "events.redb was not closed cleanly; redb scans all of it"
      );
    }
    // A repair under way is an unclean file anyway: a stop may end the process.
    argus_obs::shutdown::set_exit_allowed(progress < 0.9);
    true
  });
  guard.exit_allowed(false);
  let store = store?;
  let repaired = repaired.load(Ordering::Relaxed);
  if repaired {
    metrics.events_repairs_total.inc();
  }
  metrics
    .events_open_seconds
    .set(started.elapsed().as_secs_f64());
  tracing::info!(
    phase = "events_open_finished",
    repaired,
    duration_ms = started.elapsed().as_millis() as u64
  );
  Ok(store)
}

fn result(judged: &Judged, operations: &[Operation]) -> IngestResult {
  if let Verdict::Reject { reason, .. } = judged.verdict {
    return match reason {
      Rejection::Id | Rejection::Signature => IngestResult::RejectedSig,
      Rejection::Future => IngestResult::RejectedFuture,
      Rejection::Size => IngestResult::RejectedSize,
      Rejection::Kind => IngestResult::RejectedKind,
      Rejection::Denied => IngestResult::Denied,
      Rejection::Other => IngestResult::RejectedOther,
    };
  }
  let id = judged.sourced.event.id;
  for operation in operations.iter().rev() {
    match operation {
      Operation::Index(IndexOp::Put(doc)) if doc.event.id == id => {
        return IngestResult::Indexed;
      }
      Operation::Meta(MetaOp::Kind5 {
        id: target,
        seen: true,
        ..
      }) if *target == id => {
        return IngestResult::Deletion;
      }
      Operation::Meta(MetaOp::Exclusion {
        id: target,
        exclusion: Some(exclusion),
      }) if *target == id => match exclusion.reason {
        ExclusionReason::Tombstoned => return IngestResult::Tombstoned,
        ExclusionReason::Expired => return IngestResult::Expired,
        ExclusionReason::Replaced => return IngestResult::Replaced,
        _ => (),
      },
      _ => (),
    }
  }
  IngestResult::Duplicate
}

#[cfg(debug_assertions)]
fn trace_prune_marker(phase: &str, batch: u64) {
  use std::io::Write;
  let _ = std::io::stderr().write_all(format!("argus prune {phase} {batch}\n").as_bytes());
}

#[cfg(all(test, unix))]
mod tests {
  use super::*;
  use argus_nostr::Pubkey;
  use std::{
    io::{Read, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Command, Stdio},
    thread,
  };

  #[test]
  fn initial_commit_keeps_index_writer_while_child_holds_inherited_lock() {
    let root = tempfile::tempdir().unwrap();
    let opts = Options {
      root: root.path().join("data"),
      backup: root.path().join("backup"),
    };
    let metrics = Metrics::new(["source".into()], []).unwrap();
    let (mut parent, mut child) = UnixStream::pair().unwrap();
    parent
      .set_read_timeout(Some(Duration::from_secs(10)))
      .unwrap();
    let mut launch = None;
    let result = Writer::open_with_initial_commit(opts, Recovery::Normal, &metrics, || {
      launch = Some(thread::spawn(move || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--list").stdout(Stdio::null());
        // Only socket reads and writes in the child before exec.
        unsafe {
          command.pre_exec(move || {
            child.write_all(&[1])?;
            child.read_exact(&mut [0])?;
            Ok(())
          });
        }
        command.status().unwrap()
      }));
      parent.read_exact(&mut [0]).unwrap();
    });
    parent.write_all(&[1]).unwrap();
    assert!(launch.unwrap().join().unwrap().success());
    let Startup::Ready(writer) = result.unwrap() else {
      panic!("new store unexpectedly entered safe mode");
    };
    assert!(writer.payload().store_id.is_some());
  }

  const NOW: u64 = 1_700_000_000;

  fn source() -> SourceId {
    argus_nostr::Sensitive::new("relay-a".into())
  }

  fn store(root: &Path, metrics: &Metrics) -> Box<Writer> {
    let Startup::Ready(writer) = Writer::open(
      Options {
        root: root.join("data"),
        backup: root.join("backup"),
      },
      Recovery::Normal,
      metrics,
    )
    .unwrap() else {
      panic!("new store unexpectedly entered safe mode");
    };
    writer
  }

  fn id(n: u8) -> EventId {
    EventId::from_bytes([n; 32])
  }

  fn judged(n: u8, pubkey: Pubkey, kind: u16, tags: Vec<Vec<String>>) -> Judged {
    Judged {
      sourced: argus_proto::SourcedEvent {
        version: Version,
        event: argus_nostr::Event {
          id: id(n),
          pubkey,
          created_at: NOW - 100 + u64::from(n),
          kind,
          tags,
          content: argus_nostr::Sensitive::new(String::new()),
          sig: argus_nostr::Signature::from_bytes([0; 64]),
        },
        source_id: source(),
        received_at: NOW,
        acquisition_started_at: Some(NOW),
        via: Via::Live,
        exact_id: false,
      },
      verdict: Verdict::Accept,
      annotations: Default::default(),
      judge_version: 1,
    }
  }

  /// `e` tags that name the events `ids`.
  fn names(ids: &[u8]) -> Vec<Vec<String>> {
    ids
      .iter()
      .map(|&n| vec!["e".into(), id(n).to_hex()])
      .collect()
  }

  fn commit(writer: &mut Writer, events: Vec<Judged>, now: u64, metrics: &Metrics) {
    let changes = Changes {
      events,
      ..Changes::default()
    };
    writer.commit(changes, now, metrics).unwrap();
  }

  fn indexed(writer: &Writer, n: u8) -> bool {
    writer.store.read().unwrap().contains(id(n)).unwrap()
  }

  fn view<'a>(writer: &Writer, reader: &'a Reader) -> View<'a> {
    View {
      store: reader,
      db: writer.db.read().unwrap(),
      vanished: Box::leak(Box::default()),
    }
  }

  #[test]
  fn a_deletion_removes_and_reads_only_its_signers_targets() {
    let root = tempfile::tempdir().unwrap();
    let metrics = Metrics::new([source().expose().clone()], []).unwrap();
    let mut writer = store(root.path(), &metrics);
    let signer = Pubkey::from_bytes([7; 32]);
    let other = Pubkey::from_bytes([8; 32]);
    let note = |n, author| judged(n, author, 1, vec![]);

    commit(
      &mut writer,
      vec![note(1, signer), note(2, other)],
      NOW,
      &metrics,
    );
    // It names both notes, and one of the other author that arrives only afterwards.
    let deletion = judged(10, signer, 5, names(&[1, 2, 3]));
    commit(&mut writer, vec![deletion], NOW, &metrics);
    commit(&mut writer, vec![note(3, other)], NOW, &metrics);
    assert!(!indexed(&writer, 1));
    assert!(indexed(&writer, 2), "another author's note was removed");
    assert!(indexed(&writer, 3), "another author's late note was hidden");
    let db = writer.db.read().unwrap();
    for n in [1, 2, 3] {
      assert!(db.id_tombstone(id(n), signer).unwrap().is_some());
    }
    assert!(db.exclusion(id(2)).unwrap().is_none());
    drop(db);

    // Only the signer's target is loaded for the state of a deletion.
    commit(&mut writer, vec![note(4, signer)], NOW, &metrics);
    let reader = writer.store.read().unwrap();
    let state = view(&writer, &reader)
      .for_events(&[judged(11, signer, 5, names(&[2, 3, 4]))], NOW)
      .unwrap();
    assert!(
      state.summaries.keys().eq([&id(4)]),
      "another author's document was loaded"
    );
  }

  #[test]
  fn a_deletion_loads_summaries_of_its_targets_not_their_documents() {
    let root = tempfile::tempdir().unwrap();
    let metrics = Metrics::new([source().expose().clone()], []).unwrap();
    let mut writer = store(root.path(), &metrics);
    let signer = Pubkey::from_bytes([7; 32]);
    // 200 KB of tags each, within the size policy of a post: 8 MB of documents.
    let large = || vec!["x".into(), "y".repeat(200_000)];
    let notes: Vec<u8> = (1..=40).collect();
    let mut posts: Vec<_> = notes
      .iter()
      .map(|&n| judged(n, signer, 1, vec![large()]))
      .collect();
    // One that expires before the deletion arrives, and an article named by its address.
    posts.push(judged(
      41,
      signer,
      1,
      vec![large(), vec!["expiration".into(), (NOW + 50).to_string()]],
    ));
    posts.push(judged(
      42,
      signer,
      30023,
      vec![large(), vec!["d".into(), "post".into()]],
    ));
    for post in &mut posts {
      post.judge_version = 1_000 + u64::from(post.sourced.event.id.as_bytes()[0]);
    }
    commit(&mut writer, posts, NOW, &metrics);
    let mut tags = names(&notes);
    tags.extend(names(&[41]));
    tags.push(vec!["a".into(), format!("30023:{}:post", signer.to_hex())]);
    let deletion = judged(100, signer, 5, tags);

    let reader = writer.store.read().unwrap();
    let state = view(&writer, &reader)
      .for_events(std::slice::from_ref(&deletion), NOW + 100)
      .unwrap();
    assert!(state.documents.is_empty(), "a whole document was loaded");
    assert_eq!(state.summaries.len(), 42);
    for (&target, summary) in &state.summaries {
      let stored = reader.indexed(target).unwrap().unwrap();
      assert!(
        *summary == argus_rules::DocumentSummary::from(&stored),
        "the columns do not say what the document says"
      );
    }
    drop(reader);

    commit(&mut writer, vec![deletion], NOW + 100, &metrics);
    let db = writer.db.read().unwrap();
    for n in 1..=42 {
      assert!(!indexed(&writer, n));
      let exclusion = db.exclusion(id(n)).unwrap().unwrap();
      let expected = if n == 41 {
        ExclusionReason::Expired
      } else {
        ExclusionReason::Tombstoned
      };
      assert_eq!(exclusion.reason, expected);
      assert_eq!(exclusion.judge_version, 1_000 + u64::from(n));
    }
  }
}
