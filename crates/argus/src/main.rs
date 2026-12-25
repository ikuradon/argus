use std::{net::SocketAddr, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::Context as _;
use argus_obs::{Config, json_logger};
use argus_panoptes::Recovery;
use clap::{Parser, Subcommand};

mod signals;

#[derive(Parser)]
#[command(about = "Argus Nostr search", version)]
struct Cli {
  #[arg(long, env = "ARGUS_CONFIG", global = true)]
  config: Option<PathBuf>,
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Serve search requests
  #[command(visible_alias = "pythia")]
  Serve,
  /// Ingest and synchronize events
  #[command(visible_alias = "panoptes")]
  Ingest {
    /// Drain pending spool and exit
    #[arg(long)]
    once: bool,
    /// Restore from a metadata export: the .jsonl.zst of a generation, with its manifest beside
    /// it, or an uncompressed export of an earlier release
    #[arg(long, conflicts_with = "accept_meta_loss")]
    restore_meta: Option<PathBuf>,
    /// Allow ingestion after loss of metadata
    #[arg(long, conflicts_with = "restore_events")]
    accept_meta_loss: bool,
    /// Restore events.redb from a copy (its manifest `.json` or its `.redb`), then replay the
    /// journal archive and meta.redb's journal
    #[arg(long, conflicts_with_all = ["restore_meta", "accept_meta_loss"])]
    restore_events: Option<PathBuf>,
    /// Serve `ingest.prom` and the weekly check at `/metrics` here (the monitoring network only)
    #[arg(long, env = "ARGUS_INGEST_METRICS_ADDR")]
    metrics_listen: Option<SocketAddr>,
    /// Answer the `argus_opensearch_*` series of this file (OpenSearch's healthcheck writes its
    /// container memory there) with ingest's metrics
    #[arg(long, env = "ARGUS_OPENSEARCH_METRICS_FILE")]
    opensearch_metrics_file: Option<PathBuf>,
  },
  /// Ask ingest's OpenSearch mirror for a rebuild or an id reconcile (it runs inside ingest), or
  /// go back to the index before the last rebuild
  #[command(group = clap::ArgGroup::new("action").args(["rebuild", "reconcile", "drop_previous", "rollback"]))]
  Mirror {
    /// Build a new event index from events.redb and swap the alias to it
    #[arg(long)]
    rebuild: bool,
    /// Compare the ids of the event index with events.redb and mend the difference
    #[arg(long)]
    reconcile: bool,
    /// Delete the index kept after the last rebuild
    #[arg(long)]
    drop_previous: bool,
    /// With ingest stopped: point the alias back at the index kept after the last rebuild, or give
    /// up a rebuild that has not swapped it yet
    #[arg(long)]
    rollback: bool,
  },
  /// Score posts (spam, NSFW) into the score spool ingest applies (`[scorer]`)
  Scorer {
    /// Run the synthetic benchmark (Laya fp32 and int8, ruri when present; with the scorer
    /// stopped) and print its JSON report instead
    #[arg(long)]
    bench: bool,
    /// Synthetic posts per benchmark run
    #[arg(long, default_value_t = 400, requires = "bench")]
    bench_posts: usize,
    /// Worker counts to measure (comma separated)
    #[arg(long, value_delimiter = ',', default_values_t = [2, 4], requires = "bench")]
    bench_workers: Vec<usize>,
  },
  /// Check meta.redb on a copy and record the result. The store must be stopped
  MetaCheck,
  /// Migrate a stopped store's meta.redb to the current metadata schema, keeping the old file
  MetaMigrate,
  /// Fetch historical events for ingestion
  Backfill {
    /// Event JSONL input
    #[arg(
      value_name = "JSONL",
      required_unless_present = "source",
      conflicts_with = "source"
    )]
    input: Option<PathBuf>,
    /// Relay source ID from configuration
    #[arg(long, requires_all = ["since", "until"])]
    source: Option<String>,
    /// Inclusive start of the relay window, in UNIX seconds
    #[arg(long, requires = "source")]
    since: Option<u64>,
    /// Inclusive end of the relay window, in UNIX seconds
    #[arg(long, requires = "source")]
    until: Option<u64>,
    /// Fetch only these kinds (comma separated, indexed kinds), not the source's kinds and their
    /// deletions
    #[arg(long, requires = "source", value_delimiter = ',')]
    kinds: Option<Vec<u16>>,
  },
}

fn run(cli: Cli) -> anyhow::Result<()> {
  let config = Config::load(cli.config.as_deref())?;
  match cli.command {
    Command::Serve => argus_serve::run(&config.serve, &config.opensearch)?,
    Command::Ingest {
      once,
      restore_meta,
      accept_meta_loss,
      restore_events,
      metrics_listen,
      opensearch_metrics_file,
    } => {
      let recovery = if let Some(path) = restore_meta.as_deref() {
        Recovery::Restore(path)
      } else if let Some(path) = restore_events.as_deref() {
        Recovery::RestoreEvents(path)
      } else if accept_meta_loss {
        Recovery::AcceptLoss
      } else {
        Recovery::Normal
      };
      let long_running = matches!(recovery, Recovery::Normal) && !once;
      // The mirror's metrics are answered with ingest's.
      let mirror_metrics = std::sync::Arc::new(argus_mirror::Metrics::new()?);
      let mirrored = config.opensearch.mirror_enabled();
      // Only a long-running ingest is scraped. A one-shot run beside it (a restore, a `--once`
      // drain started with `docker compose run`) must not fight it for the address.
      if let Some(address) = metrics_listen.filter(|_| long_running) {
        // Before the check and the open, so a scrape sees a weekly step in progress.
        let root = config.data_dir.clone();
        let mirror_metrics = std::sync::Arc::clone(&mirror_metrics);
        let bound = argus_obs::metrics_http::listen(address, "ingest-metrics", move || {
          let mut text = argus_panoptes::weekly_check::ingest_metrics(&root)?;
          if mirrored && let Ok(mirror) = mirror_metrics.encode() {
            text.push_str(&mirror);
          }
          if let Some(path) = &opensearch_metrics_file {
            text.push_str(&argus_panoptes::weekly_check::opensearch_metrics(path));
          }
          Some(text)
        })?;
        tracing::info!(%bound, "ingest metrics listening");
      }
      if long_running {
        // The weekly step (D46): the previous process stopped for it. The store is stopped and
        // its lock free; check it before anything opens it. No signal handler yet, so a stop
        // during the check ends the process at once (it leaves the failed marker of meta-check).
        argus_panoptes::weekly_check::run_pending(&config.data_dir, || {
          argus_panoptes::check_stopped_store(&config.data_dir) == argus_panoptes::Verdict::Success
        })?;
      }
      signals::install(
        Duration::from_secs(config.shutdown_seconds.get()),
        once || !matches!(recovery, Recovery::Normal),
      )?;
      argus_ingest::run(&config, recovery, once, None, mirror_metrics)?;
      if argus_obs::shutdown::restart_requested() {
        restart()?;
      }
    }
    Command::Mirror { rollback: true, .. } => {
      argus_mirror::roll_back(
        &config.opensearch.url,
        config.opensearch.credentials_file.as_deref(),
        Duration::from_secs(60),
        &config.data_dir,
      )?;
    }
    Command::Mirror {
      rebuild,
      reconcile,
      drop_previous,
      rollback: false,
    } => {
      let name = if rebuild {
        argus_mirror::REBUILD_REQUEST
      } else if reconcile {
        argus_mirror::RECONCILE_REQUEST
      } else if drop_previous {
        argus_mirror::DROP_PREVIOUS_REQUEST
      } else {
        anyhow::bail!(
          "the mirror runs inside ingest: use `argus mirror --rebuild`, `--reconcile`, \
           `--drop-previous` or `--rollback`"
        );
      };
      argus_mirror::request(&config.data_dir, name)?;
      tracing::info!(request = name, "mirror request written");
    }
    Command::Scorer {
      bench,
      bench_posts,
      bench_workers,
    } => {
      let scorer = argus_scorer::ScorerConfig::from_section(config.scorer.as_ref())?;
      if bench {
        anyhow::ensure!(
          bench_posts > 0 && bench_workers.iter().all(|&w| (1..=64).contains(&w)),
          "--bench-posts must be positive and --bench-workers 1 to 64"
        );
        let report = argus_scorer::bench::run(&argus_scorer::bench::Options {
          laya_dir: scorer.laya.dir.clone(),
          max_len: scorer.laya.max_len,
          ruri_dir: Some(scorer.ruri.dir.clone()).filter(|dir| dir.is_dir()),
          ruri_size: scorer.ruri.size.clone(),
          posts: bench_posts,
          workers: bench_workers,
        })?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
      }
      let metrics = std::sync::Arc::new(argus_scorer::metrics::Metrics::new()?);
      if let Some(address) = scorer.metrics_listen {
        let metrics = std::sync::Arc::clone(&metrics);
        let bound =
          argus_obs::metrics_http::listen(address, "scorer-metrics", move || metrics.encode())?;
        tracing::info!(%bound, "scorer metrics listening");
      }
      let credentials = config
        .opensearch
        .credentials_file
        .as_deref()
        .map(argus_os::Credentials::read)
        .transpose()
        .context("cannot read the OpenSearch account")?;
      signals::install(Duration::from_secs(30), false)?;
      argus_scorer::run(
        &scorer,
        argus_os::Config {
          url: config.opensearch.url.clone(),
          credentials,
          timeout: Duration::from_secs(30),
          ..argus_os::Config::default()
        },
        metrics,
      )?;
    }
    Command::MetaCheck => {
      if argus_panoptes::check_stopped_store(&config.data_dir) != argus_panoptes::Verdict::Success {
        anyhow::bail!("metadata integrity check did not succeed");
      }
    }
    // It reports its result itself, before it releases the data directory lock.
    Command::MetaMigrate => {
      argus_panoptes::migrate_stopped_store(&config.data_dir)?;
    }
    Command::Backfill {
      input,
      source,
      since,
      until,
      kinds,
    } => {
      let report = if let (Some(source), Some(since), Some(until)) = (source, since, until) {
        argus_backfill::spool_relay(
          &config,
          &source,
          argus_proto::Window { since, until },
          kinds.as_deref(),
        )?
      } else {
        argus_backfill::spool(
          &input.expect("JSONL or relay source required by CLI"),
          &config.data_dir,
          &config.spool_dir(),
          config.backfill_source,
          config.absolute_input_bytes,
          config.backfill_threads,
        )?
      };
      tracing::info!(
        written = report.written,
        rejected = report.rejected,
        malformed = report.malformed,
        "backfill spool published"
      );
    }
  }
  Ok(())
}

/// Start this ingest again in place after its graceful stop for the weekly step: the same binary,
/// arguments and environment, a fresh process image (every descriptor is close-on-exec, so the data
/// directory lock is free). Only returns on failure; the container's restart policy then starts it.
fn restart() -> anyhow::Result<()> {
  use std::os::unix::process::CommandExt;
  let mut args = std::env::args_os();
  let mut command = std::process::Command::new("/proc/self/exe");
  if let Some(name) = args.next() {
    command.arg0(name);
  }
  tracing::info!(phase = "weekly_check_restart");
  let error = command.args(args).exec();
  Err(anyhow::Error::new(error).context("cannot start ingest again for the weekly check"))
}

fn main() -> ExitCode {
  let cli = Cli::parse();
  tracing::subscriber::set_global_default(json_logger()).expect("global logger initialized once");
  if let Err(error) = run(cli) {
    tracing::error!(error = %format_args!("{error:#}"), "Argus operation failed");
    return ExitCode::FAILURE;
  }
  ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
  use clap::Parser;

  use super::{Cli, Command};

  fn kinds(args: &[&str]) -> Result<Option<Vec<u16>>, clap::Error> {
    let cli = Cli::try_parse_from(["argus", "backfill"].iter().chain(args))?;
    match cli.command {
      Command::Backfill { kinds, .. } => Ok(kinds),
      _ => unreachable!(),
    }
  }

  #[test]
  fn backfill_kinds_are_a_comma_list_of_a_relay_window() {
    let window = ["--source", "main", "--since", "1", "--until", "2"];
    assert_eq!(kinds(&window).unwrap(), None);
    let mut with = window.to_vec();
    with.extend(["--kinds", "3,0"]);
    assert_eq!(kinds(&with).unwrap(), Some(vec![3, 0]));
    assert!(
      kinds(&["--kinds", "3", "events.jsonl"]).is_err(),
      "needs --source"
    );
    with.extend(["--kinds", "x"]);
    assert!(kinds(&with).is_err());
  }
}
