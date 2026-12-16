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
    #[arg(long)]
    accept_meta_loss: bool,
  },
  /// Mirror published generations into OpenSearch (`[opensearch]`), following them
  Mirror {
    /// Build a new index from the current generation first, then follow
    #[arg(long)]
    backfill: bool,
    /// Where `/metrics` listens (internal network only)
    #[arg(
      long,
      env = "ARGUS_MIRROR_METRICS_ADDR",
      default_value = "0.0.0.0:19191"
    )]
    metrics_listen: SocketAddr,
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
    Command::Serve => argus_serve::run(
      &config.serve,
      &config.opensearch,
      &config.data_dir,
      config.signal_socket.as_deref(),
      config.snapshot_retention_seconds,
    )?,
    Command::Ingest {
      once,
      restore_meta,
      accept_meta_loss,
    } => {
      let recovery = if let Some(path) = restore_meta.as_deref() {
        Recovery::Restore(path)
      } else if accept_meta_loss {
        Recovery::AcceptLoss
      } else {
        Recovery::Normal
      };
      signals::install(
        Duration::from_secs(config.shutdown_seconds.get()),
        once || !matches!(recovery, Recovery::Normal),
      )?;
      argus_ingest::run(&config, recovery, once, None)?;
    }
    Command::Mirror {
      backfill,
      metrics_listen,
    } => {
      signals::install(Duration::from_secs(config.shutdown_seconds.get()), false)?;
      argus_mirror::run(argus_mirror::Options {
        snapshots: config.data_dir.join("snapshots"),
        url: config.opensearch.url.clone(),
        timeout: Duration::from_millis(config.opensearch.timeout_ms),
        metrics_listen,
        backfill,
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

fn main() -> ExitCode {
  let cli = Cli::parse();
  tracing::subscriber::set_global_default(json_logger()).expect("global logger initialized once");
  if let Err(error) = run(cli) {
    tracing::error!(error = %format_args!("{error:#}"), "Argus operation failed");
    return ExitCode::FAILURE;
  }
  ExitCode::SUCCESS
}
