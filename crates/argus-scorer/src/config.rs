//! `[scorer]` of argus.toml, checked strictly here (ingest reads only `spool_dir`).

use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::laya::Precision;

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScorerConfig {
  /// The score spool ingest reads (shared with `[scorer] spool_dir` of ingest).
  pub spool_dir: Option<PathBuf>,
  /// The scorer's own volume: `state.json` (the new lane's cursor).
  pub state_dir: PathBuf,
  /// `/metrics` (the monitoring network only). Env: `ARGUS_SCORER_METRICS_ADDR`.
  pub metrics_listen: Option<SocketAddr>,
  /// Inference workers, one intra-op thread each (design §8.3: as many as the CPU cap).
  pub workers: usize,
  /// The new lane: posts after the cursor, every `new_lane_interval_millis`.
  pub new_lane_size: usize,
  pub new_lane_interval_millis: u64,
  /// Flood cap: the cursor jumps to the newest when its oldest unscored post is this far behind.
  pub new_lane_max_lag_seconds: u64,
  /// The backlog lane (backfill and re-scoring); off leaves only the new lane.
  pub backlog: bool,
  pub backlog_page: usize,
  /// Back-pressure (design §8.3): unconsumed spool bytes (both lanes), mirror lag and host CPU
  /// pressure (backlog only).
  pub spool_max_bytes: u64,
  pub mirror_max_lag_seconds: u64,
  pub cpu_pressure_max: f64,
  pub cpu_pressure_path: PathBuf,
  /// Spool files roll after this many records or milliseconds.
  pub spool_roll_records: usize,
  pub spool_roll_millis: u64,
  /// Entries of the content-hash cache (BLAKE3 of the model input).
  pub cache_entries: usize,
  /// How long a spooled post is not selected again while it waits for ingest and the mirror.
  pub in_flight_seconds: u64,
  /// `argus_scorer_coverage_ratio` is counted this often.
  pub coverage_seconds: u64,
  pub laya: LayaConfig,
  pub ruri: RuriConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayaConfig {
  pub enabled: bool,
  /// The exported multilingual directory: `model.onnx` (and `.data`), `model.int8.onnx`,
  /// `tokenizer/tokenizer.json`, `rl_agent_config.json`.
  pub dir: PathBuf,
  pub precision: Precision,
  /// Tokens of the whole sequence (design §5.2: 256).
  pub max_len: usize,
}

/// ruri-v3 (semantic search). The scorer embeds only while the event index has
/// mapping 6 or later (`emb_v`); before it, Laya runs alone.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuriConfig {
  pub enabled: bool,
  pub dir: PathBuf,
  /// `130m`, `310m`, ...: part of the version.
  pub size: String,
  pub precision: Precision,
}

impl Default for ScorerConfig {
  fn default() -> Self {
    Self {
      spool_dir: None,
      state_dir: "/var/lib/argus-scorer".into(),
      metrics_listen: None,
      workers: 4,
      new_lane_size: 256,
      new_lane_interval_millis: 1000,
      new_lane_max_lag_seconds: 600,
      backlog: true,
      backlog_page: 512,
      spool_max_bytes: 64 << 20,
      mirror_max_lag_seconds: 60,
      cpu_pressure_max: 40.0,
      cpu_pressure_path: "/proc/pressure/cpu".into(),
      spool_roll_records: 1000,
      spool_roll_millis: 2000,
      cache_entries: 1 << 20,
      in_flight_seconds: 600,
      coverage_seconds: 600,
      laya: LayaConfig::default(),
      ruri: RuriConfig::default(),
    }
  }
}

impl Default for LayaConfig {
  fn default() -> Self {
    Self {
      enabled: true,
      dir: "/usr/share/argus/models/laya".into(),
      precision: Precision::Fp32,
      max_len: 256,
    }
  }
}

impl Default for RuriConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      dir: "/usr/share/argus/models/ruri".into(),
      size: "130m".into(),
      precision: Precision::Fp32,
    }
  }
}

impl ScorerConfig {
  /// From argus.toml's `[scorer]` (absent: the defaults, which have no spool and are refused).
  pub fn from_section(section: Option<&argus_obs::ScorerSection>) -> anyhow::Result<Self> {
    let mut table = section
      .map(|section| section.rest.clone())
      .unwrap_or_default();
    if let Some(spool) = section.and_then(|section| section.spool_dir.as_ref()) {
      table.insert(
        "spool_dir".into(),
        toml::Value::String(spool.to_string_lossy().into_owned()),
      );
    }
    let mut config: Self = toml::Value::Table(table)
      .try_into()
      .context("invalid [scorer] in the configuration")?;
    if let Ok(address) = std::env::var("ARGUS_SCORER_METRICS_ADDR")
      && !address.is_empty()
    {
      config.metrics_listen = Some(
        address
          .parse()
          .context("invalid ARGUS_SCORER_METRICS_ADDR")?,
      );
    }
    config.check()?;
    Ok(config)
  }

  pub fn check(&self) -> anyhow::Result<()> {
    if self.spool_dir.is_none() {
      bail!("[scorer] spool_dir is not set: the scorer has nowhere to write");
    }
    if !(1..=64).contains(&self.workers) {
      bail!("[scorer] workers must be 1 to 64");
    }
    if self.new_lane_size == 0 || self.backlog_page == 0 || self.spool_roll_records == 0 {
      bail!("[scorer] sizes must be positive");
    }
    if !(16..=1024).contains(&self.laya.max_len) {
      bail!("[scorer.laya] max_len must be 16 to 1024");
    }
    if !self.laya.enabled && !self.ruri.enabled {
      bail!("[scorer] has no model enabled");
    }
    if !(self.cpu_pressure_max > 0.0 && self.cpu_pressure_max <= 100.0) {
      bail!("[scorer] cpu_pressure_max must be in (0, 100]");
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn section(text: &str) -> argus_obs::ScorerSection {
    toml::from_str(text).unwrap()
  }

  #[test]
  fn defaults_need_only_the_spool() {
    let config =
      ScorerConfig::from_section(Some(&section("spool_dir = \"/var/lib/argus/score-spool\"")))
        .unwrap();
    assert_eq!(config.workers, 4);
    assert_eq!(config.laya.max_len, 256);
    assert!(config.laya.enabled && !config.ruri.enabled);
    assert!(ScorerConfig::from_section(None).is_err(), "no spool");
  }

  #[test]
  fn unknown_keys_are_refused_and_ruri_can_be_enabled() {
    let base = "spool_dir = \"/s\"\n";
    assert!(ScorerConfig::from_section(Some(&section(&format!("{base}wokers = 2")))).is_err());
    let ruri =
      ScorerConfig::from_section(Some(&section(&format!("{base}[ruri]\nenabled = true")))).unwrap();
    assert!(ruri.ruri.enabled && ruri.laya.enabled);
    assert!(
      ScorerConfig::from_section(Some(&section(&format!(
        "{base}[laya]\nenabled = false\n[ruri]\nenabled = false"
      ))))
      .is_err(),
      "no model"
    );
    let int8 = ScorerConfig::from_section(Some(&section(&format!(
      "{base}workers = 2\n[laya]\nprecision = \"int8\""
    ))))
    .unwrap();
    assert_eq!(int8.laya.precision, Precision::Int8);
    assert_eq!(int8.workers, 2);
  }
}
