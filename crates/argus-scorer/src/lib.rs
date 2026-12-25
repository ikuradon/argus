//! `argus scorer`: selects posts and profiles in OpenSearch, runs Laya (spam/NSFW, posts) and
//! ruri (embeddings, posts and profiles, from mapping 6) and writes the score spool that ingest
//! applies (design §5). It never opens events.redb and never writes to OpenSearch.

pub mod bench;
pub mod config;
pub mod lanes;
pub mod laya;
pub mod metrics;
pub mod pool;
pub mod ruri;
pub mod select;
pub mod spool;
pub mod state;
pub mod version;

use std::{
  path::Path,
  sync::Arc,
  time::{Duration, Instant},
};

use anyhow::Context;

pub use config::ScorerConfig;

use crate::{
  lanes::{Lanes, Settings, Step},
  metrics::Metrics,
  select::{Index, OpenSearch, POST_KINDS, PROFILE_KIND, Versions},
  spool::SpoolWriter,
  state::StateFile,
};

/// How often a cursor that moved over no record is saved at most.
const STATE_SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// How often the mapping version of the event index is looked at (ruri waits for mapping 6).
const MAPPING_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// The first mapping with `emb` and `emb_v` (argus-os `mapping::MAPPING_VERSION` 6).
pub const EMBEDDING_MAPPING: u32 = 6;

/// The process's one ONNX Runtime environment (ort allows one), shared by every session.
pub fn onnx_environment() -> anyhow::Result<&'static ort::environment::Environment> {
  static ENVIRONMENT: std::sync::OnceLock<ort::environment::Environment> =
    std::sync::OnceLock::new();
  static INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
  if let Some(environment) = ENVIRONMENT.get() {
    return Ok(environment);
  }
  let _guard = INIT
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  if let Some(environment) = ENVIRONMENT.get() {
    return Ok(environment);
  }
  let environment = ort::init()
    .with_name("argus-scorer")
    .with_telemetry(false)
    .build()
    .map_err(|error| anyhow::anyhow!("cannot start ONNX Runtime: {error}"))?;
  Ok(ENVIRONMENT.get_or_init(|| environment))
}

fn onnx_error<E: std::fmt::Display>(error: E) -> anyhow::Error {
  anyhow::anyhow!("ONNX Runtime: {error}")
}

/// A session of one intra-op and one inter-op thread, without spinning (design §8.3: one thread
/// per worker), sharing `prepacked` with the other workers of the same graph.
pub(crate) fn onnx_session(
  graph: &Path,
  prepacked: Option<&ort::session::builder::PrepackedWeights>,
) -> anyhow::Result<ort::session::Session> {
  let mut builder = ort::session::Session::builder(onnx_environment()?)
    .map_err(onnx_error)?
    .with_intra_threads(1)
    .map_err(onnx_error)?
    .with_inter_threads(1)
    .map_err(onnx_error)?
    .with_intra_op_spinning(false)
    .map_err(onnx_error)?;
  if let Some(prepacked) = prepacked {
    builder = builder
      .with_prepacked_weights(prepacked)
      .map_err(onnx_error)?;
  }
  builder
    .commit_from_file(graph)
    .map_err(|error| anyhow::anyhow!("cannot load {}: {error}", graph.display()))
}

/// `some avg60` of a PSI file (`/proc/pressure/cpu`): the share of time, in percent, some task
/// waited for a CPU over the last minute.
pub fn cpu_pressure(text: &str) -> Option<f64> {
  text
    .lines()
    .find(|line| line.starts_with("some "))?
    .split_whitespace()
    .find_map(|field| field.strip_prefix("avg60="))?
    .parse()
    .ok()
}

fn sleep_unless_stopping(duration: Duration) {
  let until = Instant::now() + duration;
  while !argus_obs::shutdown::requested() {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
      return;
    }
    std::thread::sleep(left.min(Duration::from_millis(200)));
  }
}

/// Waits for ingest to create the spool directory (it owns `state/`). False if asked to stop.
fn wait_for(directory: &Path) -> bool {
  let mut logged = false;
  while !argus_obs::shutdown::requested() {
    if directory.is_dir() {
      return true;
    }
    if !logged {
      tracing::info!(phase = "scorer_waiting_for_spool_directory");
      logged = true;
    }
    sleep_unless_stopping(Duration::from_secs(5));
  }
  false
}

/// Runs until a shutdown is requested.
pub fn run(
  config: &ScorerConfig,
  opensearch: argus_os::Config,
  metrics: Arc<Metrics>,
) -> anyhow::Result<()> {
  let spool_dir = config
    .spool_dir
    .clone()
    .context("[scorer] spool_dir is not set")?;
  let laya_shared = config
    .laya
    .enabled
    .then(|| laya::Shared::new(&config.laya.dir, config.laya.precision, config.laya.max_len))
    .transpose()?;
  let laya_version = laya_shared
    .as_ref()
    .map(|shared| version::laya(&shared.graph(), config.laya.max_len, config.laya.precision))
    .transpose()
    .context("cannot read the Laya graph")?;
  let ruri_shared = config
    .ruri
    .enabled
    .then(|| ruri::Shared::new(&config.ruri.dir, config.ruri.precision));
  let ruri_version = ruri_shared
    .as_ref()
    .map(|shared| version::ruri(&shared.graph(), &config.ruri.size, config.ruri.precision))
    .transpose()
    .context("cannot read the ruri graph")?;
  tracing::info!(
    phase = "scorer_models",
    laya = laya_version.as_deref().unwrap_or("off"),
    ruri = ruri_version.as_deref().unwrap_or("off"),
    workers = config.workers,
    vnni = version::vnni(),
  );
  if let Some(shared) = &ruri_shared {
    // Another model size gives vectors the event index does not take: the mirror would leave them
    // out and nothing would be found by meaning.
    let dimensions = shared.embedder()?.embed("検索")?.len();
    anyhow::ensure!(
      dimensions == argus_os::mapping::EMB_DIMENSIONS,
      "[scorer.ruri] the model gives {dimensions} dimensions, the event index takes {}",
      argus_os::mapping::EMB_DIMENSIONS
    );
  }
  let mut pool = pool::Pool::new(laya_shared.as_ref(), ruri_shared.as_ref(), config.workers)?;
  let configured = Versions {
    laya: laya_version.clone(),
    ruri: ruri_version.clone(),
  };
  if !wait_for(&spool_dir) {
    return Ok(());
  }
  let state_file = StateFile::new(&config.state_dir);
  let mut state = state_file
    .load()
    .context("cannot read the scorer state.json")?;
  let mut writer = SpoolWriter::open(
    &spool_dir,
    state.spool_counter,
    config.spool_roll_records,
    Duration::from_millis(config.spool_roll_millis),
  )
  .context("cannot open the score spool")?;
  let mut index = OpenSearch::new(opensearch)?;
  // ruri waits for mapping 6: an older index has no `emb_v` to select by.
  let mut lanes = Lanes::new(Settings {
    versions: Versions {
      ruri: None,
      ..configured.clone()
    },
    new_lane_size: config.new_lane_size,
    new_lane_max_lag: Duration::from_secs(config.new_lane_max_lag_seconds),
    backlog_page: config.backlog_page,
    backlog_chunk: config.workers * 4,
    in_flight: Duration::from_secs(config.in_flight_seconds),
    cache_entries: config.cache_entries,
    backlog_rest: Duration::from_secs(60),
  });
  let interval = Duration::from_millis(config.new_lane_interval_millis);
  let mut last_new_lane: Option<Instant> = None;
  let mut last_coverage: Option<Instant> = None;
  let mut last_mapping_check: Option<Instant> = None;
  let mut pressure_warned = false;
  let mut saved = state.clone();
  let mut saved_at = Instant::now();
  metrics.up.set(1);
  while !argus_obs::shutdown::requested() {
    metrics.heartbeat_timestamp_seconds.set(
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64),
    );
    let pending = writer.pending_bytes().unwrap_or(0);
    metrics.spool_pending_bytes.set(pending as i64);
    let spool_full = pending > config.spool_max_bytes;
    metrics
      .paused
      .with_label_values(&["spool"])
      .set(f64::from(u8::from(spool_full)));
    let mirror = match index.mirror() {
      Ok(mirror) => mirror,
      Err(error) => {
        tracing::warn!(phase = "scorer_opensearch_unavailable", error = %format_args!("{error:#}"));
        // The open file is published on time also while OpenSearch is away.
        writer.tick()?;
        sleep_unless_stopping(Duration::from_secs(5));
        continue;
      }
    };
    if configured.ruri.is_some()
      && last_mapping_check.is_none_or(|last| last.elapsed() >= MAPPING_CHECK_INTERVAL)
    {
      last_mapping_check = Some(Instant::now());
      match index.mapping_version() {
        Ok(mapped) => {
          let ready = mapped.is_some_and(|version| version >= EMBEDDING_MAPPING);
          if ready != lanes.settings.versions.ruri.is_some() {
            tracing::info!(
              phase = if ready {
                "scorer_ruri_on"
              } else {
                "scorer_ruri_waiting_for_mapping"
              },
              mapping_version = mapped,
              required = EMBEDDING_MAPPING,
            );
            lanes.settings.versions.ruri = configured.ruri.clone().filter(|_| ready);
          }
          metrics.ruri_active.set(i64::from(ready));
        }
        Err(error) => {
          tracing::warn!(phase = "scorer_mapping_unknown", error = %format_args!("{error:#}"))
        }
      }
    }
    let now = Instant::now();
    let mut worked = false;
    let mut published = false;
    if let Some(mirror) = &mirror
      && !spool_full
      && last_new_lane.is_none_or(|last| now.duration_since(last) >= interval)
    {
      last_new_lane = Some(now);
      let step = lanes.new_lane(&mut index, &mut pool, &metrics, mirror, &mut state, now);
      match step {
        Ok(Step { records, .. }) => {
          worked |= !records.is_empty();
          for record in &records {
            writer.write(record)?;
          }
          if !records.is_empty() {
            // Published before the cursor is saved: a crash between the two scores again. A
            // cursor that moved over no record needs no publication.
            writer.publish()?;
            published = true;
          }
        }
        Err(error) => {
          tracing::warn!(phase = "scorer_new_lane_failed", error = %format_args!("{error:#}"))
        }
      }
    }
    let mirror_behind = mirror
      .as_ref()
      .is_some_and(|mirror| mirror.lag_seconds() > config.mirror_max_lag_seconds);
    metrics
      .paused
      .with_label_values(&["mirror"])
      .set(f64::from(u8::from(mirror_behind)));
    let cpu_busy = match std::fs::read_to_string(&config.cpu_pressure_path)
      .ok()
      .as_deref()
      .and_then(cpu_pressure)
    {
      Some(avg60) => avg60 > config.cpu_pressure_max,
      None => {
        if !pressure_warned {
          tracing::warn!(phase = "scorer_cpu_pressure_unreadable");
          pressure_warned = true;
        }
        false
      }
    };
    metrics
      .paused
      .with_label_values(&["cpu"])
      .set(f64::from(u8::from(cpu_busy)));
    if config.backlog && mirror.is_some() && !spool_full && !mirror_behind && !cpu_busy {
      match lanes.backlog_step(&mut index, &mut pool, &metrics, Instant::now()) {
        Ok(step) => {
          worked |= !step.records.is_empty();
          for record in &step.records {
            writer.write(record)?;
          }
        }
        Err(error) => {
          tracing::warn!(phase = "scorer_backlog_failed", error = %format_args!("{error:#}"))
        }
      }
    }
    writer.tick()?;
    state.spool_counter = writer.last();
    // After a publication at once (the cursor covers its records); a cursor that only moved, at
    // most every few seconds (going back after a crash re-selects finished posts, which are skipped).
    if state != saved && (published || saved_at.elapsed() >= STATE_SAVE_INTERVAL) {
      saved_at = Instant::now();
      state_file
        .save(&state)
        .context("cannot save the scorer state.json")?;
      saved = state.clone();
    }
    if last_coverage
      .is_none_or(|last| last.elapsed() >= Duration::from_secs(config.coverage_seconds))
    {
      last_coverage = Some(Instant::now());
      let mut profiles_and_posts = POST_KINDS.to_vec();
      profiles_and_posts.push(PROFILE_KIND);
      let models = [
        ("laya", "ml", laya_version.as_deref(), POST_KINDS.to_vec()),
        (
          "ruri",
          "emb_v",
          lanes.settings.versions.ruri.as_deref(),
          profiles_and_posts,
        ),
      ];
      for (model, field, version, kinds) in models {
        let Some(version) = version else { continue };
        let counted = index
          .count(&select::done_query(&kinds, field, version))
          .and_then(|done| Ok((done, index.count(&select::eligible_query(&kinds))?)));
        match counted {
          Ok((done, total)) if total > 0 => metrics
            .coverage_ratio
            .with_label_values(&[model])
            .set(done as f64 / total as f64),
          Ok(_) => metrics.coverage_ratio.with_label_values(&[model]).set(0.0),
          Err(error) => {
            tracing::warn!(phase = "scorer_coverage_failed", model, error = %format_args!("{error:#}"))
          }
        }
      }
    }
    if !worked {
      sleep_unless_stopping(interval);
    }
  }
  writer.publish()?;
  state.spool_counter = writer.last();
  state_file.save(&state)?;
  metrics.up.set(0);
  tracing::info!(phase = "scorer_stopped");
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn cpu_pressure_reads_some_avg60() {
    let text = "some avg10=3.00 avg60=42.51 avg300=2.00 total=1000000\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    assert_eq!(cpu_pressure(text), Some(42.51));
    assert_eq!(cpu_pressure("full avg60=1.0"), None);
  }
}
