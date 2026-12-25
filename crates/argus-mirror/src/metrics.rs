//! The mirror's Prometheus metrics (`argus_mirror_*`) and their `/metrics` listener.

use std::sync::{
  Arc,
  atomic::{AtomicU64, Ordering},
};

use prometheus::{Gauge, IntCounter, IntGauge, Registry, TextEncoder};

/// Where the store and the mirror are, shared by the writer's notifications, the mirror and the
/// metrics. The lag is computed when the metrics are read, so a mirror that hangs shows a growing
/// lag rather than a frozen one.
#[derive(Default)]
pub struct Progress {
  pub committed_batch: AtomicU64,
  pub committed_seq: AtomicU64,
  pub acked_batch: AtomicU64,
  pub acked_seq: AtomicU64,
  /// UNIX ms of the oldest commit the mirror has not written; 0 when caught up.
  pub behind_since_ms: AtomicU64,
  /// UNIX seconds of the last state the mirror wrote.
  pub last_ack: AtomicU64,
}

impl Progress {
  /// A commit: the store is at `batch`, `max_seq`.
  pub fn committed(&self, batch: u64, max_seq: u64) {
    self.committed_batch.store(batch, Ordering::Release);
    self.committed_seq.store(max_seq, Ordering::Release);
    if max_seq > self.acked_seq.load(Ordering::Acquire) {
      let _ =
        self
          .behind_since_ms
          .compare_exchange(0, unix_ms(), Ordering::AcqRel, Ordering::Acquire);
    }
  }

  /// The mirror wrote a state at `batch`, `max_seq`.
  pub fn acked(&self, batch: u64, max_seq: u64) {
    self.acked_batch.store(batch, Ordering::Release);
    self.acked_seq.store(max_seq, Ordering::Release);
    self.last_ack.store(unix_ms() / 1000, Ordering::Release);
    if max_seq >= self.committed_seq.load(Ordering::Acquire) {
      self.behind_since_ms.store(0, Ordering::Release);
    }
  }

  pub fn caught_up(&self) -> bool {
    self.acked_seq.load(Ordering::Acquire) >= self.committed_seq.load(Ordering::Acquire)
  }
}

pub(crate) fn unix_ms() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

pub struct Metrics {
  registry: Registry,
  pub progress: Arc<Progress>,
  pub generation: IntGauge,
  pub lag_seconds: Gauge,
  pub lag_generations: IntGauge,
  pub last_ack: IntGauge,
  pub indexed: IntCounter,
  pub deleted: IntCounter,
  pub rejected: IntCounter,
  pub reconciles: IntCounter,
  pub held_dropped: IntCounter,
  pub bulk_errors: IntCounter,
  pub restarts: IntCounter,
  pub opensearch_up: IntGauge,
  pub rebuilding: IntGauge,
}

impl Metrics {
  pub fn new() -> Result<Self, prometheus::Error> {
    let registry = Registry::new_custom(Some("argus".into()), None)?;
    let gauge = |name, help| {
      let meter = IntGauge::new(name, help)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let counter = |name, help| {
      let meter = IntCounter::new(name, help)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let lag_seconds = Gauge::new(
      "mirror_lag_seconds",
      "Seconds since the oldest commit not yet in OpenSearch; 0 if none",
    )?;
    registry.register(Box::new(lag_seconds.clone()))?;
    Ok(Self {
      progress: Arc::new(Progress::default()),
      generation: gauge("mirror_generation", "The last batch the event index holds")?,
      lag_seconds,
      lag_generations: gauge(
        "mirror_lag_generations",
        "Committed batches the event index does not hold yet",
      )?,
      last_ack: gauge(
        "mirror_last_ack_timestamp_seconds",
        "UNIX time of the last mirror state written; 0 if none",
      )?,
      indexed: counter("mirror_indexed_total", "Documents indexed into OpenSearch")?,
      deleted: counter("mirror_deleted_total", "Documents deleted from OpenSearch")?,
      rejected: counter(
        "mirror_rejected_total",
        "Documents OpenSearch refused for good and the mirror skipped",
      )?,
      reconciles: counter("mirror_reconcile_total", "Id reconciliations run")?,
      held_dropped: counter(
        "mirror_held_dropped_total",
        "Times the mirror gave up its position after OpenSearch kept failing",
      )?,
      bulk_errors: counter(
        "mirror_bulk_errors_total",
        "Bulk requests that failed or had items to retry",
      )?,
      restarts: counter(
        "mirror_restarts_total",
        "Times the mirror task ended with an error or a panic and was started again",
      )?,
      opensearch_up: gauge(
        "mirror_opensearch_up",
        "1 if the last OpenSearch request was answered",
      )?,
      rebuilding: gauge(
        "mirror_rebuilding",
        "1 while a new event index is filled beside the searched one",
      )?,
      registry,
    })
  }

  /// Set the lag gauges from [`Progress`].
  pub fn refresh_lag(&self) {
    let progress = &self.progress;
    let acked = progress.acked_batch.load(Ordering::Acquire);
    self.generation.set(acked.min(i64::MAX as u64) as i64);
    let committed = progress.committed_batch.load(Ordering::Acquire);
    self
      .lag_generations
      .set(committed.saturating_sub(acked).min(i64::MAX as u64) as i64);
    let since = progress.behind_since_ms.load(Ordering::Acquire);
    self.lag_seconds.set(if since == 0 || progress.caught_up() {
      0.0
    } else {
      unix_ms().saturating_sub(since) as f64 / 1000.0
    });
    self
      .last_ack
      .set(progress.last_ack.load(Ordering::Acquire) as i64);
  }

  /// Count a document skipped for good, and say which and why.
  pub fn reject(&self, id: &str, reason: &str) {
    self.rejected.inc();
    tracing::warn!(id, reason = %unquoted(reason), "document skipped");
  }

  pub fn encode(&self) -> Result<String, prometheus::Error> {
    self.refresh_lag();
    TextEncoder::new().encode_to_string(&self.registry.gather())
  }
}

/// A rejection reason up to the first quoted part, which may be a piece of the content.
fn unquoted(reason: &str) -> String {
  let end = reason.find(['\'', '[']).unwrap_or(reason.len());
  let kind_end = reason.find(':').map_or(0, |colon| colon + 1);
  reason[..end.max(kind_end)].chars().take(300).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rejection_reasons_are_logged_without_quoted_content() {
    let reason =
      "mapper_parsing_exception: failed to parse field [content] of type [text]. Preview: 'secret'";
    assert_eq!(
      unquoted(reason),
      "mapper_parsing_exception: failed to parse field "
    );
    let term = "illegal_argument_exception: immense term, prefix is: '[115, 101]...'";
    assert_eq!(
      unquoted(term),
      "illegal_argument_exception: immense term, prefix is: "
    );
    assert_eq!(unquoted("x_exception: plain"), "x_exception: plain");
  }

  #[test]
  fn metrics_have_their_contract_names_and_the_lag_is_read_live() {
    let metrics = Metrics::new().unwrap();
    metrics.indexed.inc_by(3);
    let text = metrics.encode().unwrap();
    assert!(text.contains("\nargus_mirror_indexed_total 3\n"));
    for name in [
      "argus_mirror_generation",
      "argus_mirror_lag_seconds",
      "argus_mirror_lag_generations",
      "argus_mirror_last_ack_timestamp_seconds",
      "argus_mirror_deleted_total",
      "argus_mirror_rejected_total",
      "argus_mirror_reconcile_total",
      "argus_mirror_held_dropped_total",
      "argus_mirror_bulk_errors_total",
      "argus_mirror_restarts_total",
      "argus_mirror_opensearch_up",
      "argus_mirror_rebuilding",
    ] {
      assert!(text.contains(&format!("\n{name} 0\n")), "{name}");
    }
    metrics.progress.committed(4, 10);
    metrics
      .progress
      .behind_since_ms
      .store(unix_ms() - 5_000, Ordering::Release);
    metrics.refresh_lag();
    assert_eq!(metrics.lag_generations.get(), 4);
    assert!(metrics.lag_seconds.get() >= 5.0);
    metrics.progress.acked(4, 10);
    metrics.refresh_lag();
    assert_eq!(metrics.lag_generations.get(), 0);
    assert_eq!(metrics.lag_seconds.get(), 0.0);
    assert_eq!(metrics.generation.get(), 4);
  }
}
