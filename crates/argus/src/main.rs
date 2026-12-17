use std::{net::SocketAddr, path::PathBuf, process::ExitCode, time::Duration};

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
  },
  /// Ask ingest's OpenSearch mirror for a rebuild or an id reconcile (it runs inside ingest)
  Mirror {
    /// Build a new event index from events.redb and swap the alias to it
    #[arg(long, conflicts_with = "reconcile")]
    rebuild: bool,
    /// Compare the ids of the event index with events.redb and mend the difference
    #[arg(long)]
    reconcile: bool,
  },
  /// Convert a stopped store from the tantivy index (state/index) to state/events.redb, check
  /// it, and take its first copy
  EventsMigrate {
    /// Where the temporary bucket files go (about half the index size)
    #[arg(long)]
    spill_dir: Option<PathBuf>,
    /// Threads reading the index
    #[arg(long, default_value_t = 6)]
    readers: usize,
    /// Only take the first copy of an events.redb converted before
    #[arg(long)]
    copy_only: bool,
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
    Command::Mirror { rebuild, reconcile } => {
      let name = if rebuild {
        argus_mirror::REBUILD_REQUEST
      } else if reconcile {
        argus_mirror::RECONCILE_REQUEST
      } else {
        anyhow::bail!(
          "the mirror runs inside ingest since R3: use `argus mirror --rebuild` or `--reconcile`"
        );
      };
      argus_mirror::request(&config.data_dir, name)?;
      tracing::info!(request = name, "mirror request written");
    }
    Command::EventsMigrate {
      spill_dir,
      readers,
      copy_only,
    } => {
      argus_panoptes::migrate_events(&argus_panoptes::MigrateOptions {
        root: config.data_dir.clone(),
        backup: config
          .backup_dir
          .clone()
          .unwrap_or_else(|| config.data_dir.with_extension("backup")),
        spill: spill_dir,
        readers,
        copy_only,
      })?;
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
    } => {
      let report = if let (Some(source), Some(since), Some(until)) = (source, since, until) {
        argus_backfill::spool_relay(&config, &source, argus_proto::Window { since, until })?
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
    // events-migrate: the store is converted and in place, only its first copy is missing.
    if error
      .downcast_ref::<argus_panoptes::FirstCopyFailed>()
      .is_some()
    {
      return ExitCode::from(2);
    }
    return ExitCode::FAILURE;
  }
  ExitCode::SUCCESS
}
