//! The OpenSearch mirror of published generations (`argus mirror`).
//!
//! It reads the generations Panoptes publishes read-only, as serve does, and keeps the OpenSearch
//! event index equal to them (see [`mirror`]). OpenSearch being down only delays the mirror.

mod build;
mod generation;
mod limits;
mod metrics;
mod mirror;
mod target;
#[cfg(test)]
mod tests;

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use argus_obs::shutdown;
use argus_os::{Client, Config};

use crate::{metrics::Metrics, mirror::Mirror};

/// The least a request may take: a bulk request of a few megabytes is analysed in one, which takes
/// longer than the search timeout.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Options {
  /// The `snapshots` directory of the data directory; read only.
  pub snapshots: PathBuf,
  /// The OpenSearch base URL.
  pub url: String,
  /// The configured request timeout; raised to what a bulk request needs.
  pub timeout: Duration,
  /// Where `/metrics` listens.
  pub metrics_listen: SocketAddr,
  /// Build a new index from the current generation first.
  pub backfill: bool,
}

/// Follow the published generations until a shutdown is requested.
pub fn run(options: Options) -> Result<()> {
  let tuning = limits::tuning(|name| std::env::var_os(name))?;
  let client = Client::new(Config {
    url: options.url,
    timeout: options.timeout.max(WRITE_TIMEOUT),
    connect_timeout: Duration::from_secs(2),
  })
  .context("invalid OpenSearch settings")?;
  let metrics = Arc::new(Metrics::new()?);
  metrics::listen(options.metrics_listen, Arc::clone(&metrics))
    .context("cannot listen for metrics")?;
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()?;
  runtime.block_on(async {
    let mut mirror = Mirror::new(client, options.snapshots, metrics, tuning, options.backfill);
    tracing::info!("mirror started");
    // A stop needs no cleanup: the state never claims more than OpenSearch holds.
    tokio::select! {
      () = mirror.follow() => {}
      () = async {
        while !shutdown::requested() {
          tokio::time::sleep(Duration::from_millis(100)).await;
        }
      } => tracing::info!("mirror stopped"),
    }
  });
  Ok(())
}
