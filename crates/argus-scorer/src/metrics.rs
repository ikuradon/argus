//! `argus_scorer_*` (design §8.3).

use prometheus::{Encoder, GaugeVec, IntCounterVec, IntGauge, Opts, Registry, TextEncoder};

pub const LANES: [&str; 2] = ["new", "backlog"];
pub const RESULTS: [&str; 5] = ["scored", "cached", "empty", "error", "skipped"];
pub const PAUSE_REASONS: [&str; 3] = ["spool", "mirror", "cpu"];

pub struct Metrics {
  registry: Registry,
  /// New lane: how long its oldest unscored post has been searchable. Backlog: the age of the
  /// newest post it is at (seconds since `created_at`).
  pub lag_seconds: GaugeVec,
  pub posts_total: IntCounterVec,
  pub paused: GaugeVec,
  pub coverage_ratio: GaugeVec,
  pub flood_cap_total: IntCounterVec,
  pub spool_pending_bytes: IntGauge,
  pub up: IntGauge,
  /// Unix time of the start of the newest loop turn (also when OpenSearch fails or a lane is
  /// paused): the healthcheck and `ArgusScorerStalled` read it.
  pub heartbeat_timestamp_seconds: IntGauge,
  /// 1 while ruri embeds (enabled and the event index has mapping 6 or later).
  pub ruri_active: IntGauge,
}

impl Metrics {
  pub fn new() -> prometheus::Result<Self> {
    let registry = Registry::new();
    let lag_seconds = GaugeVec::new(
      Opts::new(
        "argus_scorer_lag_seconds",
        "How far each lane is behind, in seconds",
      ),
      &["lane"],
    )?;
    let posts_total = IntCounterVec::new(
      Opts::new(
        "argus_scorer_posts_total",
        "Selected posts by lane and result",
      ),
      &["lane", "result"],
    )?;
    let paused = GaugeVec::new(
      Opts::new(
        "argus_scorer_paused",
        "1 while a back-pressure reason pauses a lane",
      ),
      &["reason"],
    )?;
    let coverage_ratio = GaugeVec::new(
      Opts::new(
        "argus_scorer_coverage_ratio",
        "Documents with the model's version over the documents it covers (laya: posts; ruri: posts and profiles)",
      ),
      &["model"],
    )?;
    let flood_cap_total = IntCounterVec::new(
      Opts::new(
        "argus_scorer_flood_cap_total",
        "New-lane cursor jumps of the flood cap",
      ),
      &["lane"],
    )?;
    let spool_pending_bytes = IntGauge::new(
      "argus_scorer_spool_pending_bytes",
      "Score spool bytes ingest has not consumed",
    )?;
    let up = IntGauge::new("argus_scorer_up", "1 while the scorer loop runs")?;
    let heartbeat_timestamp_seconds = IntGauge::new(
      "argus_scorer_heartbeat_timestamp_seconds",
      "Unix time the newest scorer loop turn started",
    )?;
    let ruri_active = IntGauge::new(
      "argus_scorer_ruri_active",
      "1 while ruri embeds (enabled, and the event index has mapping 6 or later)",
    )?;
    registry.register(Box::new(ruri_active.clone()))?;
    registry.register(Box::new(lag_seconds.clone()))?;
    registry.register(Box::new(posts_total.clone()))?;
    registry.register(Box::new(paused.clone()))?;
    registry.register(Box::new(coverage_ratio.clone()))?;
    registry.register(Box::new(flood_cap_total.clone()))?;
    registry.register(Box::new(spool_pending_bytes.clone()))?;
    registry.register(Box::new(up.clone()))?;
    registry.register(Box::new(heartbeat_timestamp_seconds.clone()))?;
    for lane in LANES {
      lag_seconds.with_label_values(&[lane]).set(0.0);
      for result in RESULTS {
        posts_total.with_label_values(&[lane, result]);
      }
    }
    flood_cap_total.with_label_values(&["new"]);
    for reason in PAUSE_REASONS {
      paused.with_label_values(&[reason]).set(0.0);
    }
    Ok(Self {
      registry,
      lag_seconds,
      posts_total,
      paused,
      coverage_ratio,
      flood_cap_total,
      spool_pending_bytes,
      up,
      heartbeat_timestamp_seconds,
      ruri_active,
    })
  }

  pub fn count(&self, lane: &str, result: &str, n: u64) {
    if n > 0 {
      self
        .posts_total
        .with_label_values(&[lane, result])
        .inc_by(n);
    }
  }

  pub fn encode(&self) -> Option<String> {
    let mut buffer = Vec::new();
    TextEncoder::new()
      .encode(&self.registry.gather(), &mut buffer)
      .ok()?;
    String::from_utf8(buffer).ok()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_series_is_present_before_the_first_post() {
    let metrics = Metrics::new().unwrap();
    let text = metrics.encode().unwrap();
    assert!(text.contains("argus_scorer_posts_total{lane=\"backlog\",result=\"error\"} 0"));
    assert!(text.contains("argus_scorer_paused{reason=\"cpu\"} 0"));
    assert!(text.contains("argus_scorer_lag_seconds{lane=\"new\"} 0"));
  }
}
