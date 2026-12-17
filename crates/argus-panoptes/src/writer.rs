use std::{
  collections::{BTreeMap, BTreeSet, btree_map::Entry},
  fs::{self, File, OpenOptions},
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use argus_index::{CommitPayload, Fields, IndexDocument};
use argus_meta::{BatchRecord, Kind5Receipt, MetaDb, PinnedFile, Snapshot};
use argus_nostr::EventId;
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
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, index::SegmentId};

use crate::{
  backup, checkpoint,
  export::{self, Backup, ExportJob},
  open::open_metadata,
  publication,
  state::{View, id_term, locate},
};

pub struct Options {
  pub root: PathBuf,
  pub backup: PathBuf,
  pub signal: PathBuf,
  pub retention: Duration,
}

#[derive(Default)]
pub enum Recovery<'a> {
  #[default]
  Normal,
  Restore(&'a Path),
  AcceptLoss,
}

pub enum Startup {
  Ready(Box<Writer>),
  Safe { _lock: File },
}

/// How many rows (or IDs) a long writer request reads between two polls of its stop condition.
pub(crate) const POLL_ROWS: usize = 256;

pub struct Writer {
  opts: Options,
  fields: Fields,
  reader: IndexReader,
  writer: IndexWriter<IndexDocument>,
  db: MetaDb,
  payload: CommitPayload,
  /// The export this process restored the metadata from.
  restored_from: Option<PathBuf>,
  // Release process ownership after Tantivy and redb finish dropping.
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
    let working = opts.root.join("index");
    let snapshots = opts.root.join("snapshots");
    let meta = opts.root.join("meta.redb");
    let safety = opts.root.join("SAFE_MODE");
    let fields = Fields::default();
    let published = publication::current(&snapshots)?;
    let index_exists = working.join("meta.json").try_exists()?;
    if !index_exists && (published.is_some() || meta.try_exists()?) {
      bail!("working index is missing; rebuild from source");
    }
    if !index_exists && !matches!(recovery, Recovery::Normal) {
      bail!("metadata recovery requires a working index");
    }
    let index = if index_exists {
      Index::open(crate::directory::WorkingDirectory::open(&working)?)?
    } else {
      fs::create_dir_all(&working)?;
      let index = Index::create(
        crate::directory::WorkingDirectory::open(&working)?,
        fields.schema.clone(),
        Default::default(),
      )?;
      publication::sync_dir(&opts.root)?;
      index
    };
    fields.register(&index)?;
    let mut payload = CommitPayload::read(&index)?;
    ensure!(
      published.is_none_or(|g| g <= payload.batch),
      "working index is older than CURRENT"
    );
    let reader: IndexReader = index
      .reader_builder()
      .reload_policy(ReloadPolicy::Manual)
      .try_into()?;
    let latched = safety.try_exists()?;
    if latched && matches!(recovery, Recovery::Normal) {
      return Self::safe(&opts.root, lock, metrics);
    }
    let initialized = payload.store_id.is_some();
    let id = payload
      .store_id
      .clone()
      .unwrap_or_else(|| SegmentId::generate_random().uuid_string());

    let initial_writer = if !initialized {
      ensure!(
        payload.batch == 0 && published.is_none(),
        "working index has no store identity"
      );
      match inspect_metadata(&meta, |snapshot| {
        Ok((snapshot.identity()?, snapshot.last_batch()?))
      }) {
        Ok((Some(prior), 0)) => payload.store_id = Some(prior),
        _ if !meta.try_exists()? || matches!(recovery, Recovery::AcceptLoss) => {
          backup::initialize(&opts.root, &id, 0, None, [])?;
          payload.store_id = Some(id.clone());
        }
        _ => return Self::safe(&opts.root, lock, metrics),
      }
      let mut writer = index.writer_with_num_threads(2, 96_000_000)?;
      save_payload(&mut writer, &payload)?;
      after_initial_commit();
      Some(writer)
    } else {
      None
    };
    let mut restored_from = None;
    let (db, pending) = match open_metadata(
      &meta,
      &payload,
      metrics,
      matches!(recovery, Recovery::Normal),
    ) {
      Ok(state) => state,
      // A schema 1 store is not damaged: it needs `argus meta-migrate`, offline. Neither safe mode
      // nor a failed check record would say that.
      Err(error) if matches!(recovery, Recovery::Normal) && schema_one(&error) => {
        return Err(error.context(
          "meta.redb has metadata schema 1: stop ingest and run `argus meta-migrate` \
           (docs/operations.md)",
        ));
      }
      Err(error) if matches!(recovery, Recovery::Normal) => {
        tracing::warn!(error = %format_args!("{error:#}"), "cannot validate ingest metadata");
        return Self::safe(&opts.root, lock, metrics);
      }
      Err(error) => {
        publication::atomic_write(&opts.root, "SAFE_MODE", b"1\n")?;
        tracing::warn!(error = %format_args!("{error:#}"), "replacing unusable ingest metadata");
        let backup = match recovery {
          Recovery::Restore(path) => Some(path),
          Recovery::AcceptLoss => {
            tracing::warn!("metadata loss accepted; deletions absent from the source may be lost");
            None
          }
          Recovery::Normal => unreachable!(),
        };
        let searcher = reader.searcher();
        let replacements = visible_replacements(&fields, &searcher);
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
          replacements.chain(positions),
        )?;
        restored_from = backup.map(Path::to_owned);
        open_metadata(&meta, &payload, metrics, false)?
      }
    };

    // The existing commit may be visible after a process died between
    // Tantivy renaming meta.json and synchronizing the working directory.
    publication::sync_dir(&working).context("sync adopted working index directory")?;
    let writer = match initial_writer {
      Some(writer) => writer,
      None => index.writer_with_num_threads(2, 96_000_000)?,
    };
    if !pending.is_empty() {
      // An interrupted commit can leave a delete component whose
      // deterministic filename will be regenerated during replay.
      let collected = writer.garbage_collect_files().wait()?;
      ensure!(
        collected.failed_to_delete_files.is_empty(),
        "cannot clean up uncommitted working index components"
      );
    }
    fs::create_dir_all(&snapshots)?;
    publication::sync_dir(&opts.root)?;
    let mut state = Self {
      opts,
      _lock: lock,
      fields,
      reader,
      writer,
      db,
      payload,
      restored_from,
    };
    metrics.ingest_journal_pending.set(pending.len() as i64);
    for record in pending {
      state.apply_record(&record)?;
    }
    state.publish_and_prune(metrics)?;
    if safety.try_exists()? {
      fs::remove_file(safety)?;
      publication::sync_dir(&state.opts.root)?;
    }
    metrics.ingest_safe_mode.set(0);
    metrics.record_io_sizes(&state.opts.root, state.payload.batch)?;
    Ok(Startup::Ready(Box::new(state)))
  }

  fn safe(root: &Path, lock: File, metrics: &Metrics) -> Result<Startup> {
    publication::atomic_write(root, "SAFE_MODE", b"1\n")?;
    metrics.ingest_safe_mode.set(1);
    tracing::warn!(
      argus_ingest_safe_mode = 1,
      "metadata unavailable; restore an export or explicitly accept metadata loss"
    );
    Ok(Startup::Safe { _lock: lock })
  }

  pub fn payload(&self) -> &CommitPayload {
    &self.payload
  }

  /// Release the writer in the order that leaves a clean store behind: the index writer first,
  /// then the metadata file, which redb marks as cleanly closed so the next open does not repair
  /// it, and the data directory lock last. Every commit is already durable and published, so
  /// nothing is flushed here and no batch is half done.
  pub fn close(self) -> Result<()> {
    let Self {
      opts: _,
      fields: _,
      reader,
      writer,
      db,
      payload: _,
      restored_from: _,
      _lock,
    } = self;
    drop(writer);
    drop(reader);
    checkpoint("shutdown_close");
    let started = Instant::now();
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
  /// window, sorted, and the exclusions of the window. Posts come from Tantivy, kind 5 events from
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
    let searcher = self.reader.searcher();
    if request.kind != Some(5) {
      use std::ops::Bound::Included;
      use tantivy::{
        Term,
        collector::{Count, DocSetCollector},
        query::{BooleanQuery, Occur, Query, RangeQuery, TermQuery},
        schema::IndexRecordOption::Basic,
      };
      let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![
        (
          Occur::Must,
          Box::new(TermQuery::new(
            Term::from_field_text(self.fields.source, request.source_id.expose()),
            Basic,
          )),
        ),
        (
          Occur::Must,
          Box::new(RangeQuery::new(
            Included(Term::from_field_u64(
              self.fields.created_at,
              request.window.since,
            )),
            Included(Term::from_field_u64(
              self.fields.created_at,
              request.window.until,
            )),
          )),
        ),
      ];
      if let Some(kind) = request.kind {
        clauses.push((
          Occur::Must,
          Box::new(TermQuery::new(
            Term::from_field_u64(self.fields.kind, kind.into()),
            Basic,
          )),
        ));
      }
      let query = BooleanQuery::new(clauses);
      // The count reads only the postings, not a stored document.
      if searcher.search(&query, &Count)? > limit {
        return over(snapshot);
      }
      let addresses = searcher.search(&query, &DocSetCollector)?;
      for (row, address) in addresses.into_iter().enumerate() {
        if row % POLL_ROWS == 0 && stop() {
          return Ok(None);
        }
        let event = self.fields.stored_event(&searcher, address)?;
        snapshot.items.push((event.created_at, event.id));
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
    let searcher = self.reader.searcher();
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
      } else if let Some(doc) = locate(&searcher, &self.fields, id)? {
        result.known.push(id);
        if load_originals {
          result
            .originals
            .push(self.fields.stored_event(&searcher, doc)?);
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
    let searcher = self.reader.searcher();
    let view = View {
      fields: &self.fields,
      searcher: &searcher,
      db: self.db.read()?,
    };
    let in_window = |created_at| (window.since..=window.until).contains(&created_at);
    let mut documents = BTreeMap::new();
    let mut other = BTreeSet::new();
    for &id in &absent {
      if let Some(address) = locate(&searcher, &self.fields, id)? {
        let doc = self.fields.stored_indexed_event(&searcher, address)?;
        let seq = searcher
          .segment_reader(address.segment_ord)
          .fast_fields()
          .u64("seq")?
          .first(address.doc_id)
          .context("missing document sequence")?;
        if seq > max_seq || !in_window(doc.event.created_at) || !doc.sources.contains(&source) {
          continue;
        }
        documents.insert(id, doc);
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

  fn commit_part(
    &mut self,
    changes: Changes,
    held: &mut Held,
    last: bool,
    now: u64,
    metrics: &Metrics,
  ) -> Result<()> {
    let searcher = self.reader.searcher();
    let view = View {
      fields: &self.fields,
      searcher: &searcher,
      db: self.db.read()?,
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
    drop(searcher);
    crate::with_commit_cause(cause, cause_source.as_ref(), || {
      self.commit_operations(operations, metrics)
    })?;
    for (event, result) in changes.events.iter().zip(results) {
      metrics.count_event(event.sourced.source_id.expose(), result);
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
    let searcher = self.reader.searcher();
    let view = View {
      fields: &self.fields,
      searcher: &searcher,
      db: self.db.read()?,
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
    drop(searcher);
    self.commit_operations(batch.into_operations(), metrics)?;
    if !self.db.prune_expired(now, stop)? {
      return Ok(more);
    }
    publication::collect(&self.opts.root.join("snapshots"), self.opts.retention, stop)?;
    Ok(more)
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
    self.publish_and_prune(metrics)?;
    metrics
      .ingest_commit_seconds
      .observe(started.elapsed().as_secs_f64());
    metrics.record_io_sizes(&self.opts.root, self.payload.batch)?;
    Ok(())
  }

  fn apply_record(&mut self, record: &BatchRecord) -> Result<()> {
    let mut next = self.payload.clone();
    ensure!(
      next.batch.checked_add(1) == Some(record.number) && next.max_seq == record.base_seq,
      "journal does not follow index commit"
    );
    next.batch = record.number;
    let searcher = self.reader.searcher();
    let mut origins = BTreeMap::<EventId, u64>::new();
    for operation in &record.operations {
      match operation {
        Operation::Index(op) => {
          next.max_seq = next.max_seq.checked_add(1).context("sequence exhausted")?;
          match op {
            IndexOp::Remove(id) => {
              self.writer.delete_term(id_term(&self.fields, *id));
            }
            IndexOp::Put(doc) => {
              let id = doc.event.id;
              let origin = match origins.entry(id) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                  let previous = locate(&searcher, &self.fields, id)?
                    .map(|address| -> Result<u64> {
                      searcher
                        .segment_reader(address.segment_ord)
                        .fast_fields()
                        .u64("origin_seq")?
                        .first(address.doc_id)
                        .context("missing origin sequence")
                    })
                    .transpose()?
                    .unwrap_or(next.max_seq);
                  *entry.insert(previous)
                }
              };
              self.writer.delete_term(id_term(&self.fields, id));
              self
                .writer
                .add_document(self.fields.document(doc, next.max_seq, origin)?)?;
            }
          }
        }
        Operation::Meta(MetaOp::Position { source, position }) => {
          next.positions.insert(source.clone(), *position);
        }
        Operation::Meta(MetaOp::Spool { source, position }) => {
          next.spool.insert(source.clone(), position.clone());
        }
        Operation::Meta(_) => (),
      }
    }
    checkpoint("before_commit");
    save_payload(&mut self.writer, &next)?;
    checkpoint("after_commit");
    self.payload = next;
    self.reader.reload()?;
    Ok(())
  }

  fn publish_and_prune(&self, metrics: &Metrics) -> Result<()> {
    let snapshots = self.opts.root.join("snapshots");
    publication::publish(
      &self.reader,
      &self.opts.root.join("index"),
      &snapshots,
      &self.payload,
      &self.opts.signal,
    )?;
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
    metrics.ingest_seq.set(self.payload.max_seq as i64);
    let searcher = self.reader.searcher();
    for kind in argus_rules::INDEXED_KINDS {
      let query = tantivy::query::TermQuery::new(
        tantivy::Term::from_field_u64(self.fields.kind, kind.into()),
        tantivy::schema::IndexRecordOption::Basic,
      );
      metrics.count_kind(kind, searcher.search(&query, &tantivy::collector::Count)?);
    }
    Ok(())
  }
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

#[derive(Default)]
pub struct Changes {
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

fn save_payload(writer: &mut IndexWriter<IndexDocument>, payload: &CommitPayload) -> Result<()> {
  let mut prepared = writer.prepare_commit()?;
  prepared.set_payload(&serde_json::to_string(payload)?);
  prepared.commit()?;
  Ok(())
}

fn visible_replacements<'a>(
  fields: &'a Fields,
  searcher: &'a Searcher,
) -> impl Iterator<Item = Result<MetaOp, argus_meta::Error>> + 'a {
  searcher
    .segment_readers()
    .iter()
    .enumerate()
    .flat_map(move |(ord, segment)| {
      segment.doc_ids_alive().filter_map(move |doc| {
        let event = match fields.stored_event(searcher, tantivy::DocAddress::new(ord as u32, doc)) {
          Ok(event) => event,
          Err(_) => return Some(Err(argus_meta::Error::Encoding)),
        };
        Some(Ok(MetaOp::Replacement {
          address: event.address()?,
          replacement: Replacement::from(&event),
        }))
      })
    })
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
      signal: root.path().join("signal"),
      retention: Duration::from_secs(10),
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
        signal: root.join("signal"),
        retention: Duration::from_secs(10),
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
    locate(&writer.reader.searcher(), &writer.fields, id(n))
      .unwrap()
      .is_some()
  }

  fn view<'a>(writer: &'a Writer, searcher: &'a Searcher) -> View<'a> {
    View {
      fields: &writer.fields,
      searcher,
      db: writer.db.read().unwrap(),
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
    let searcher = writer.reader.searcher();
    let state = view(&writer, &searcher)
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

    let searcher = writer.reader.searcher();
    let state = view(&writer, &searcher)
      .for_events(std::slice::from_ref(&deletion), NOW + 100)
      .unwrap();
    assert!(state.documents.is_empty(), "a whole document was loaded");
    assert_eq!(state.summaries.len(), 42);
    for (&target, summary) in &state.summaries {
      let address = locate(&searcher, &writer.fields, target).unwrap().unwrap();
      let stored = writer
        .fields
        .stored_indexed_event(&searcher, address)
        .unwrap();
      assert!(
        *summary == argus_rules::DocumentSummary::from(&stored),
        "the columns do not say what the document says"
      );
    }
    drop(searcher);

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
