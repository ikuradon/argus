use std::{collections::BTreeSet, io, path::Path, time::Duration};

use argus_minos::Observer;
use argus_nostr::IdForm;
use prometheus::{
  Gauge, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec,
  Opts, Registry, TextEncoder,
};

#[derive(Clone, Copy)]
pub enum IngestResult {
  Indexed,
  Replaced,
  Deletion,
  RejectedOther,
  Duplicate,
  RejectedKind,
  RejectedSig,
  RejectedFuture,
  RejectedSize,
  Denied,
  Tombstoned,
  Expired,
}

impl IngestResult {
  fn label(self) -> &'static str {
    match self {
      Self::RejectedOther => "rejected_other",
      Self::Deletion => "deletion",
      Self::Replaced => "replaced",
      Self::Indexed => "indexed",
      Self::Duplicate => "duplicate",
      Self::RejectedKind => "rejected_kind",
      Self::RejectedSig => "rejected_sig",
      Self::RejectedFuture => "rejected_future",
      Self::RejectedSize => "rejected_size",
      Self::Denied => "denied",
      Self::Tombstoned => "tombstoned",
      Self::Expired => "expired",
    }
  }
}

/// Where an undecodable upstream event was isolated. Fixed label values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MalformedStage {
  /// An exact-ID fetch of a reconciliation window.
  Reconcile,
  /// A live or startup subscription.
  Live,
}

impl MalformedStage {
  pub const fn label(self) -> &'static str {
    match self {
      Self::Reconcile => "reconcile",
      Self::Live => "live",
    }
  }
}

/// Why a metadata export failed. Fixed label values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackupFailure {
  /// The backup volume is full or over its quota.
  NoSpace,
  /// Another I/O failure on the backup volume.
  Io,
  /// The metadata could not be read.
  Metadata,
  /// The export succeeded, but older generations could not be removed.
  Retention,
}

impl BackupFailure {
  const ALL: [Self; 4] = [Self::NoSpace, Self::Io, Self::Metadata, Self::Retention];

  pub const fn label(self) -> &'static str {
    match self {
      Self::NoSpace => "no_space",
      Self::Io => "io",
      Self::Metadata => "metadata",
      Self::Retention => "retention",
    }
  }
}

pub struct Metrics {
  registry: Registry,
  sources: BTreeSet<String>,
  judges: BTreeSet<&'static str>,
  events: IntCounterVec,
  id_serialization: IntCounterVec,
  judge_seconds: HistogramVec,
  pub artemis_channel_depth: IntGauge,
  pub ingest_safe_mode: IntGauge,
  pub ingest_commit_seconds: Histogram,
  pub ingest_spool_pending: IntGauge,
  pub ingest_spool_rejected_total: IntCounter,
  /// Bytes of score spool files not yet consumed (design §5.5: 0 before a rollback of the scorer).
  pub ingest_score_spool_pending_bytes: IntGauge,
  pub ingest_score_spool_rejected_total: IntCounter,
  /// Score records by what their annotation did (`applied`, `skipped_gone`, `skipped_same`).
  pub ingest_annotate_total: IntCounterVec,
  /// Requests to vanish (NIP-62) the sources hold, as last read, by what they name:
  /// `all_relays`, `own`, `source` (honoured), `other` (not for Argus), `rejected`.
  pub ingest_vanish_requests: IntGaugeVec,
  /// Stored events the honoured requests would remove (dry run) or still have to (apply).
  pub ingest_vanish_pending_events: IntGauge,
  pub ingest_vanish_removed_total: IntCounter,
  /// When every request each source holds was last read.
  pub ingest_vanish_last_read_timestamp_seconds: IntGaugeVec,
  /// Reactions read, by what became of them: `counted`, `repeated`, `no_post`, `refused`. Totals
  /// only: nothing of a reaction or a person is ever a label.
  pub ingest_reactions_total: IntCounterVec,
  /// Documents whose reaction counts changed since their steps were set.
  pub ingest_reactions_due: IntGauge,
  /// Sources whose past reactions are not read to the end yet.
  pub ingest_reactions_past_unread: IntGauge,
  /// Documents rewritten because a count crossed a step.
  pub ingest_reaction_steps_total: IntCounter,
  /// The format of events.redb (`CommitPayload::schema_version`): 2 once a score spool record was
  /// committed, after which a release before the score spool cannot open the store.
  pub ingest_events_schema: IntGauge,
  pub ingest_pre_rejected_total: IntCounter,
  pub ingest_last_event_age_seconds: IntGauge,
  index_docs: IntGaugeVec,
  index_bytes: IntGauge,
  pub journal_archive_bytes: IntGauge,
  pub journal_archive_failures_total: IntCounter,
  pub journal_archive_gap: IntGauge,
  pub events_copy_last_success_timestamp_seconds: IntGauge,
  pub events_copy_failures_total: IntCounter,
  pub events_copy_seconds: Gauge,
  pub events_open_seconds: Gauge,
  pub events_repairs_total: IntCounter,
  pub ingest_seq: IntGauge,
  pub ingest_batch: IntGauge,
  pub ingest_journal_pending: IntGauge,
  pub meta_open_seconds: Gauge,
  pub meta_validate_seconds: Gauge,
  pub meta_repairs_total: IntCounter,
  pub meta_check_last_success_timestamp_seconds: IntGauge,
  pub meta_check_failed: IntGauge,
  pub meta_check_seconds: Gauge,
  backup_failed_total: IntCounterVec,
  pub backup_last_success_timestamp_seconds: IntGauge,
  pub backup_last_failure_timestamp_seconds: IntGauge,
  pub relay_configured: IntGaugeVec,
  pub artemis_source_rate_limited_total: IntCounterVec,
  pub artemis_source_request_rate: IntGaugeVec,
  pub reconcile_missing: IntGaugeVec,
  pub reconcile_extra: IntGaugeVec,
  pub reconcile_excluded: IntGaugeVec,
  pub reconcile_deferred: IntGaugeVec,
  pub sync_diff: IntGaugeVec,
  pub sync_excluded: IntGaugeVec,
  pub sync_delete_held: IntGaugeVec,
  pub sync_last_success_timestamp: IntGaugeVec,
  pub sync_incomplete_total: IntCounterVec,
  pub sync_ids_protocol_total: IntCounterVec,
  pub sync_incomplete_retries_total: IntCounterVec,
  pub sync_deleted_total: IntCounterVec,
  pub ingest_live_connected: IntGaugeVec,
  pub ingest_live_stall_detected_total: IntCounterVec,
  pub ingest_reconnects_total: IntCounterVec,
  relay_malformed_events_total: IntCounterVec,
}

impl Metrics {
  /// Source IDs and judge names come from local configuration, not messages.
  pub fn new(
    sources: impl IntoIterator<Item = String>,
    judges: impl IntoIterator<Item = &'static str>,
  ) -> Result<Self, prometheus::Error> {
    let registry = Registry::new_custom(Some("argus".into()), None)?;
    let events = IntCounterVec::new(
      Opts::new("ingest_events_total", "Ingest outcomes"),
      &["source", "result"],
    )?;
    let id_serialization = IntCounterVec::new(
      Opts::new(
        "ingest_id_serialization_total",
        "Verified event IDs by canonical form",
      ),
      &["form"],
    )?;
    let judge_seconds = HistogramVec::new(
      HistogramOpts::new("minos_judge_seconds", "Time spent in each judge"),
      &["judge"],
    )?;
    let artemis_channel_depth = IntGauge::new("artemis_channel_depth", "Queued source messages")?;
    let ingest_safe_mode = IntGauge::new("ingest_safe_mode", "Metadata safety mode active")?;
    registry.register(Box::new(ingest_safe_mode.clone()))?;
    let ingest_commit_seconds = Histogram::with_opts(HistogramOpts::new(
      "ingest_commit_seconds",
      "Duration of an ingest commit",
    ))?;
    registry.register(Box::new(ingest_commit_seconds.clone()))?;
    let ingest_spool_pending =
      IntGauge::new("ingest_spool_pending", "Published spool files pending")?;
    registry.register(Box::new(ingest_spool_pending.clone()))?;
    let ingest_spool_rejected_total = IntCounter::new(
      "ingest_spool_rejected_total",
      "Malformed or oversized spool records",
    )?;
    registry.register(Box::new(ingest_spool_rejected_total.clone()))?;
    let ingest_score_spool_pending_bytes = IntGauge::new(
      "ingest_score_spool_pending_bytes",
      "Bytes of score spool files not yet consumed",
    )?;
    registry.register(Box::new(ingest_score_spool_pending_bytes.clone()))?;
    let ingest_score_spool_rejected_total = IntCounter::new(
      "ingest_score_spool_rejected_total",
      "Malformed or oversized score spool records",
    )?;
    registry.register(Box::new(ingest_score_spool_rejected_total.clone()))?;
    let ingest_annotate_total = IntCounterVec::new(
      Opts::new(
        "ingest_annotate_total",
        "Score records by what their annotation did",
      ),
      &["result"],
    )?;
    registry.register(Box::new(ingest_annotate_total.clone()))?;
    for result in ["applied", "skipped_gone", "skipped_same"] {
      ingest_annotate_total.with_label_values(&[result]);
    }
    let ingest_vanish_requests = IntGaugeVec::new(
      Opts::new(
        "ingest_vanish_requests",
        "Requests to vanish (NIP-62) read from the sources, by what they name",
      ),
      &["result"],
    )?;
    registry.register(Box::new(ingest_vanish_requests.clone()))?;
    for result in ["all_relays", "own", "source", "other", "rejected"] {
      ingest_vanish_requests.with_label_values(&[result]);
    }
    let ingest_vanish_pending_events = IntGauge::new(
      "ingest_vanish_pending_events",
      "Stored events the honoured requests to vanish cover",
    )?;
    registry.register(Box::new(ingest_vanish_pending_events.clone()))?;
    let ingest_vanish_removed_total = IntCounter::new(
      "ingest_vanish_removed_total",
      "Events removed for requests to vanish",
    )?;
    registry.register(Box::new(ingest_vanish_removed_total.clone()))?;
    let ingest_vanish_last_read_timestamp_seconds = IntGaugeVec::new(
      Opts::new(
        "ingest_vanish_last_read_timestamp_seconds",
        "When every request to vanish of a source was last read",
      ),
      &["source"],
    )?;
    registry.register(Box::new(ingest_vanish_last_read_timestamp_seconds.clone()))?;
    let ingest_reactions_total = IntCounterVec::new(
      Opts::new(
        "ingest_reactions_total",
        "Reactions read, by what became of them",
      ),
      &["result"],
    )?;
    registry.register(Box::new(ingest_reactions_total.clone()))?;
    for result in ["counted", "repeated", "no_post", "refused"] {
      ingest_reactions_total.with_label_values(&[result]);
    }
    let ingest_reactions_due = IntGauge::new(
      "ingest_reactions_due",
      "Documents whose reaction counts wait to be compared with their steps",
    )?;
    registry.register(Box::new(ingest_reactions_due.clone()))?;
    let ingest_reactions_past_unread = IntGauge::new(
      "ingest_reactions_past_unread",
      "Sources whose past reactions are not read to the end",
    )?;
    registry.register(Box::new(ingest_reactions_past_unread.clone()))?;
    let ingest_reaction_steps_total = IntCounter::new(
      "ingest_reaction_steps_total",
      "Documents rewritten because a reaction count crossed a step",
    )?;
    registry.register(Box::new(ingest_reaction_steps_total.clone()))?;
    let ingest_events_schema = IntGauge::new("ingest_events_schema", "The format of events.redb")?;
    registry.register(Box::new(ingest_events_schema.clone()))?;
    let ingest_pre_rejected_total = IntCounter::new(
      "ingest_pre_rejected_total",
      "Events rejected before judgement",
    )?;
    registry.register(Box::new(ingest_pre_rejected_total.clone()))?;
    let ingest_last_event_age_seconds = IntGauge::new(
      "ingest_last_event_age_seconds",
      "Age of the last live input",
    )?;
    registry.register(Box::new(ingest_last_event_age_seconds.clone()))?;
    let index_docs = IntGaugeVec::new(
      Opts::new("index_docs", "Documents in events.redb"),
      &["kind_group"],
    )?;
    registry.register(Box::new(index_docs.clone()))?;
    let index_bytes = IntGauge::new("index_bytes", "Bytes of events.redb")?;
    registry.register(Box::new(index_bytes.clone()))?;
    let journal_archive_bytes = IntGauge::new(
      "ingest_journal_archive_bytes",
      "Bytes of the journal archive (state/journal-archive)",
    )?;
    registry.register(Box::new(journal_archive_bytes.clone()))?;
    let journal_archive_failures_total = IntCounter::new(
      "ingest_journal_archive_failures_total",
      "Journal records that could not be archived (the journal was not pruned)",
    )?;
    registry.register(Box::new(journal_archive_failures_total.clone()))?;
    let journal_archive_gap = IntGauge::new(
      "ingest_journal_archive_gap",
      "1 while the archive has a gap behind the newest events copy",
    )?;
    registry.register(Box::new(journal_archive_gap.clone()))?;
    let events_copy_last_success_timestamp_seconds = IntGauge::new(
      "ingest_events_copy_last_success_timestamp_seconds",
      "UNIX time of the newest verified events.redb copy; 0 if none",
    )?;
    registry.register(Box::new(events_copy_last_success_timestamp_seconds.clone()))?;
    let events_copy_failures_total = IntCounter::new(
      "ingest_events_copy_failures_total",
      "events.redb copies that failed or were stopped",
    )?;
    registry.register(Box::new(events_copy_failures_total.clone()))?;
    let events_copy_seconds = Gauge::new(
      "ingest_events_copy_seconds",
      "Seconds the last events.redb copy took",
    )?;
    registry.register(Box::new(events_copy_seconds.clone()))?;
    let events_open_seconds = Gauge::new(
      "ingest_events_open_seconds",
      "Seconds the last events.redb open took",
    )?;
    registry.register(Box::new(events_open_seconds.clone()))?;
    let events_repairs_total = IntCounter::new(
      "ingest_events_repairs_total",
      "events.redb opens that ran a repair after an unclean stop",
    )?;
    registry.register(Box::new(events_repairs_total.clone()))?;
    let ingest_seq = IntGauge::new("ingest_seq", "Latest committed sequence")?;
    let ingest_batch = IntGauge::new("ingest_batch", "Latest committed batch")?;
    let ingest_journal_pending =
      IntGauge::new("ingest_journal_pending", "Pending journal batches")?;
    registry.register(Box::new(events.clone()))?;
    registry.register(Box::new(id_serialization.clone()))?;
    registry.register(Box::new(judge_seconds.clone()))?;
    registry.register(Box::new(artemis_channel_depth.clone()))?;
    registry.register(Box::new(ingest_seq.clone()))?;
    registry.register(Box::new(ingest_batch.clone()))?;
    registry.register(Box::new(ingest_journal_pending.clone()))?;
    let meta_open_seconds = Gauge::new(
      "meta_open_seconds",
      "Seconds the last metadata database open took",
    )?;
    registry.register(Box::new(meta_open_seconds.clone()))?;
    let meta_validate_seconds = Gauge::new(
      "meta_validate_seconds",
      "Seconds the last isolated metadata validation (copy and integrity check) took",
    )?;
    registry.register(Box::new(meta_validate_seconds.clone()))?;
    let meta_repairs_total = IntCounter::new(
      "meta_repairs_total",
      "Metadata database opens that ran a repair after an unclean stop",
    )?;
    registry.register(Box::new(meta_repairs_total.clone()))?;
    let meta_check_last_success_timestamp_seconds = IntGauge::new(
      "meta_check_last_success_timestamp_seconds",
      "UNIX time of the last successful full metadata integrity check on a copy; 0 if none",
    )?;
    registry.register(Box::new(meta_check_last_success_timestamp_seconds.clone()))?;
    let meta_check_failed = IntGauge::new(
      "meta_check_failed",
      "1 while the latest metadata integrity check failed and no later check succeeded",
    )?;
    registry.register(Box::new(meta_check_failed.clone()))?;
    let meta_check_seconds = Gauge::new(
      "meta_check_seconds",
      "Seconds the last metadata integrity check on a copy took",
    )?;
    registry.register(Box::new(meta_check_seconds.clone()))?;
    let backup_last_success_timestamp_seconds = IntGauge::new(
      "backup_last_success_timestamp_seconds",
      "UNIX time of the newest complete metadata export; 0 if none",
    )?;
    registry.register(Box::new(backup_last_success_timestamp_seconds.clone()))?;
    let backup_last_failure_timestamp_seconds = IntGauge::new(
      "backup_last_failure_timestamp_seconds",
      "UNIX time of the last failed metadata export or removal; 0 if none since the start",
    )?;
    registry.register(Box::new(backup_last_failure_timestamp_seconds.clone()))?;
    for form in ["tao", "nip01_literal"] {
      id_serialization.with_label_values(&[form]);
    }
    let gauge = |name, help, labels: &[&str]| {
      let meter = IntGaugeVec::new(Opts::new(name, help), labels)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let counter = |name, help, labels: &[&str]| {
      let meter = IntCounterVec::new(Opts::new(name, help), labels)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let backup_failed_total = counter(
      "backup_failed_total",
      "Failed metadata exports and failed removals of old ones",
      &["reason"],
    )?;
    // Every series from the start, so a first failure is an increase.
    for reason in BackupFailure::ALL {
      backup_failed_total.with_label_values(&[reason.label()]);
    }
    Ok(Self {
      backup_failed_total,
      backup_last_success_timestamp_seconds,
      backup_last_failure_timestamp_seconds,
      artemis_source_rate_limited_total: counter(
        "artemis_source_rate_limited_total",
        "Source operations delayed by their quota",
        &["source"],
      )?,
      relay_configured: gauge("relay_configured", "Configured relay sources", &["source"])?,
      reconcile_missing: gauge("reconcile_missing", "Missing IDs", &["source"])?,
      reconcile_extra: gauge("reconcile_extra", "Extra IDs", &["source"])?,
      reconcile_excluded: gauge("reconcile_excluded", "Excluded remote IDs", &["source"])?,
      reconcile_deferred: gauge(
        "reconcile_deferred",
        "Deferred source removals",
        &["source"],
      )?,
      sync_diff: gauge(
        "sync_diff",
        "Current reconciliation differences",
        &["source", "window", "direction"],
      )?,
      sync_excluded: gauge(
        "sync_excluded",
        "Remote IDs excluded during reconciliation",
        &["source", "window", "reason"],
      )?,
      sync_delete_held: gauge(
        "sync_delete_held",
        "Removals awaiting approval",
        &["source", "window"],
      )?,
      sync_last_success_timestamp: gauge(
        "sync_last_success_timestamp",
        "Last successful reconciliation",
        &["source", "window"],
      )?,
      sync_incomplete_total: counter(
        "sync_incomplete_total",
        "Incomplete reconciliation windows",
        &["source", "reason"],
      )?,
      artemis_source_request_rate: gauge(
        "artemis_source_request_rate",
        "Request rate limit per second of the source: the total (startup history scan plus ordinary requests) while the bootstrap boost applies, else the configured rate",
        &["source"],
      )?,
      sync_ids_protocol_total: counter(
        "sync_ids_protocol_total",
        "Exact-ID protocol failures by reconciliation stage and detail",
        &["source", "stage", "reason"],
      )?,
      sync_incomplete_retries_total: counter(
        "sync_incomplete_retries_total",
        "Repeated incomplete attempts of reconciliation windows tracked in this process",
        &["source"],
      )?,
      sync_deleted_total: counter(
        "sync_deleted_total",
        "Committed source removals",
        &["source"],
      )?,
      ingest_live_connected: gauge(
        "ingest_live_connected",
        "Relay live connection is open",
        &["source"],
      )?,
      ingest_live_stall_detected_total: counter(
        "ingest_live_stall_detected_total",
        "Live stalls detected",
        &["source", "how"],
      )?,
      ingest_reconnects_total: counter(
        "ingest_reconnects_total",
        "Live reconnects by cause",
        &["source", "reason"],
      )?,
      relay_malformed_events_total: counter(
        "relay_malformed_events_total",
        "Upstream events that failed the strict decode and were isolated",
        &["source", "stage"],
      )?,
      registry,
      sources: sources.into_iter().collect(),
      judges: judges.into_iter().collect(),
      events,
      id_serialization,
      judge_seconds,
      artemis_channel_depth,
      ingest_safe_mode,
      ingest_commit_seconds,
      ingest_spool_pending,
      ingest_spool_rejected_total,
      ingest_score_spool_pending_bytes,
      ingest_score_spool_rejected_total,
      ingest_annotate_total,
      ingest_vanish_requests,
      ingest_vanish_pending_events,
      ingest_vanish_removed_total,
      ingest_vanish_last_read_timestamp_seconds,
      ingest_reactions_total,
      ingest_reactions_due,
      ingest_reactions_past_unread,
      ingest_reaction_steps_total,
      ingest_events_schema,
      ingest_pre_rejected_total,
      ingest_last_event_age_seconds,
      index_docs,
      index_bytes,
      journal_archive_bytes,
      journal_archive_failures_total,
      journal_archive_gap,
      events_copy_last_success_timestamp_seconds,
      events_copy_failures_total,
      events_copy_seconds,
      events_open_seconds,
      events_repairs_total,
      ingest_seq,
      ingest_batch,
      ingest_journal_pending,
      meta_open_seconds,
      meta_validate_seconds,
      meta_repairs_total,
      meta_check_last_success_timestamp_seconds,
      meta_check_failed,
      meta_check_seconds,
    })
  }

  /// Count a failure at `now` (UNIX seconds).
  pub fn count_backup_failure(&self, reason: BackupFailure, now: u64) {
    self.backup_last_failure_timestamp_seconds.set(now as i64);
    self
      .backup_failed_total
      .with_label_values(&[reason.label()])
      .inc();
  }

  pub fn count_event(&self, source: &str, result: IngestResult) {
    if self.sources.contains(source) {
      self
        .events
        .with_label_values(&[source, result.label()])
        .inc();
    }
  }

  /// Count undecodable upstream events isolated from one source. Only the
  /// configured source and a fixed stage are labels; nothing from the event.
  pub fn count_malformed(&self, source: &str, stage: MalformedStage, count: usize) {
    if self.sources.contains(source) {
      self
        .relay_malformed_events_total
        .with_label_values(&[source, stage.label()])
        .inc_by(count as u64);
    }
  }

  /// The kinds `argus_index_docs` has a label for.
  pub const COUNTED_KINDS: [u16; 10] = [0, 1, 3, 20, 42, 1111, 30000, 30023, 31890, 39089];

  pub fn count_kind(&self, kind: u16, count: usize) {
    let label = match kind {
      0 => "profile",
      1 => "note",
      3 => "follow",
      20 => "media",
      42 => "channel",
      1111 => "comment",
      30000 => "follow_set",
      30023 => "article",
      31890 => "feed",
      39089 => "starter_pack",
      _ => return,
    };
    self
      .index_docs
      .with_label_values(&[label])
      .set(count as i64);
  }

  /// The size of events.redb in `root`.
  pub fn record_io_sizes(&self, root: &Path) -> io::Result<()> {
    self
      .index_bytes
      .set(std::fs::metadata(root.join("events.redb"))?.len() as i64);
    Ok(())
  }

  pub fn encode(&self) -> Result<String, prometheus::Error> {
    TextEncoder::new().encode_to_string(&self.registry.gather())
  }
}

impl Observer for Metrics {
  fn verified(&self, form: IdForm) {
    let label = match form {
      IdForm::Tao => "tao",
      IdForm::Nip01Literal => "nip01_literal",
    };
    self.id_serialization.with_label_values(&[label]).inc();
  }

  fn judged(&self, judge: &'static str, elapsed: Duration) {
    if self.judges.contains(judge) {
      self
        .judge_seconds
        .with_label_values(&[judge])
        .observe(elapsed.as_secs_f64());
    }
  }
}
