use std::{
  fs::{self, File, TryLockError},
  io::{BufReader, BufWriter, Seek, Write},
  num::NonZeroUsize,
  path::{Path, PathBuf},
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use argus_artemis::spool::ensure_directory;
use argus_nostr::{Event, read_jsonl};
use argus_proto::{SourceId, SourcedEvent, Version, Via};
use argus_rules::is_ingest_kind;
use rayon::prelude::*;

pub struct Report {
  pub written: u64,
  pub rejected: u64,
  /// Upstream events the relay listed but delivered in a shape Argus cannot
  /// decode. They are skipped and are not in the spool. Relay backfill only.
  pub malformed: u64,
  pub file: PathBuf,
}

/// Preprocess one JSONL file. Minos authenticates the events during ingestion.
pub fn spool(
  input: &Path,
  data_dir: &Path,
  directory: &Path,
  source: SourceId,
  absolute_bytes: usize,
  threads: NonZeroUsize,
) -> Result<Report> {
  let input = File::open(input).context("cannot open backfill JSONL")?;
  let size = input.metadata()?.len();
  let mut input = BufReader::new(input);
  let started = SystemTime::now().duration_since(UNIX_EPOCH)?;
  let (directory, mut file, destination) = prepare(data_dir, directory, started.as_nanos())?;
  let directory = directory.as_path();
  let pool = rayon::ThreadPoolBuilder::new()
    .num_threads(threads.get())
    .build()
    .context("cannot create backfill workers")?;
  progress(directory, 0.0)?;
  let mut next_progress = Instant::now() + Duration::from_secs(1);
  let mut written = 0;
  let mut rejected = 0;
  {
    let mut writer = BufWriter::new(file.as_file_mut());
    loop {
      let mut lines = Vec::with_capacity(64);
      while lines.len() < 64 {
        match read_jsonl(&mut input, absolute_bytes)? {
          Some(Ok(line)) => lines.push(line),
          Some(Err(_)) => rejected += 1,
          None => break,
        }
      }
      if lines.is_empty() {
        break;
      }
      let results: Vec<_> = pool.install(|| {
        lines
          .par_iter()
          .map(|line| {
            let event = Event::from_json(line, absolute_bytes).ok()?;
            if !is_ingest_kind(event.kind) {
              return None;
            }
            let sourced = SourcedEvent {
              version: Version,
              source_id: source.clone(),
              received_at: started.as_secs(),
              acquisition_started_at: Some(started.as_secs()),
              via: Via::Spool,
              exact_id: false,
              event,
            };
            let encoded = serde_json::to_vec(&sourced).ok()?;
            (encoded.len() <= absolute_bytes).then_some(encoded)
          })
          .collect()
      });
      for result in results {
        match result {
          Some(record) => {
            writer.write_all(&record)?;
            writer.write_all(b"\n")?;
            written += 1;
          }
          None => rejected += 1,
        }
      }
      if Instant::now() >= next_progress {
        if size != 0 {
          let fraction = input.stream_position()? as f64 / size as f64;
          progress(directory, fraction.min(0.999))?;
        }
        next_progress = Instant::now() + Duration::from_secs(1);
      }
      #[cfg(debug_assertions)]
      if std::env::var_os("ARGUS_TEST_PAUSE").as_deref() == Some("backfill_writing".as_ref()) {
        writer.flush()?;
        tracing::info!(phase = "backfill_writing", "test checkpoint");
        loop {
          std::thread::park();
        }
      }
    }
    writer.flush()?;
  }
  publish(directory, file, destination, written, rejected, 0)
}

fn prepare(
  data_dir: &Path,
  directory: &Path,
  nonce: u128,
) -> Result<(PathBuf, tempfile::NamedTempFile, PathBuf)> {
  let directory = ensure_directory(data_dir, directory)?;
  let file = staging_file(&directory)?;
  let name = format!(
    "{}-{}",
    nonce,
    file
      .path()
      .file_stem()
      .and_then(|name| name.to_str())
      .context("invalid temporary filename")?
      .trim_start_matches(".backfill-")
  );
  let destination = directory.join(format!("{name}.jsonl"));
  Ok((directory, file, destination))
}

fn publish(
  directory: &Path,
  file: tempfile::NamedTempFile,
  destination: PathBuf,
  written: u64,
  rejected: u64,
  malformed: u64,
) -> Result<Report> {
  file.as_file().sync_all()?;
  file.persist(&destination).map_err(|error| error.error)?;
  let dir = File::open(directory)?;
  dir.sync_all()?;
  progress(directory, 1.0)?;
  dir.sync_all()?;
  Ok(Report {
    written,
    rejected,
    malformed,
    file: destination,
  })
}

pub fn spool_relay(
  config: &argus_obs::Config,
  source_id: &str,
  window: argus_proto::Window,
) -> Result<Report> {
  use argus_artemis::relay::{
    MAX_WINDOW_SPLITS, QueryError, RateLimits, Relay, WINDOW_SCAN_BUDGET,
  };
  use argus_obs::SourceTransport;
  use argus_proto::Window;
  anyhow::ensure!(window.since <= window.until, "invalid backfill window");
  let source = config
    .sources
    .iter()
    .find(|source| source.id.expose() == source_id)
    .context("relay source not configured")?;
  let SourceTransport::Relay { url } = &source.transport else {
    anyhow::bail!("backfill source must be a relay");
  };
  anyhow::ensure!(source.negentropy, "relay backfill requires negentropy");
  let mut kinds = source.kinds.clone();
  if kinds.is_empty() {
    kinds.extend(argus_rules::INDEXED_KINDS);
  }
  kinds.push(5);
  kinds.sort_unstable_by_key(|kind| (*kind != 5, *kind));
  kinds.dedup();
  let now = || {
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
  };
  let (directory, mut file, destination) =
    prepare(&config.data_dir, &config.spool_dir(), now().as_nanos())?;
  let relay = Relay {
    id: source.id.clone(),
    url: url::Url::parse(url.expose()).context("invalid relay URL")?,
    kinds,
    input_bytes: config.absolute_input_bytes,
    neg_control_bytes: config.neg_control_bytes.get(),
    req_limit: source.req_limit.map(|n| n.get()),
    timeout: 15,
    scan_deadline: None,
    scan_calendar: None,
    scan_run: None,
    #[cfg(debug_assertions)]
    monthly_dns_gate: None,
    clock: std::sync::Arc::new(move || now().as_secs()),
    limits: RateLimits::new(
      source.events_per_second.map_or(1000, |rate| rate.get()),
      source.requests_per_second.map_or(10, |rate| rate.get()),
    ),
  };
  progress(&directory, 0.0)?;
  let deadline = Instant::now() + WINDOW_SCAN_BUDGET;
  let relay = relay.before(deadline);
  let mut splits = 0;
  let mut written = 0;
  let mut rejected = 0;
  let mut malformed = 0;
  {
    let mut writer = BufWriter::new(file.as_file_mut());
    for (i, &kind) in relay.kinds.iter().enumerate() {
      let mut windows = vec![window];
      while let Some(window) = windows.pop() {
        anyhow::ensure!(
          Instant::now() < deadline,
          "relay backfill window scan timed out"
        );
        let count = relay.count(window, kind);
        let safe = match count {
          Ok(count) => {
            count.count <= 250_000 && count.limited != Some(true) && count.approximate != Some(true)
          }
          Err(QueryError::Timeout) => false,
          Err(error) => return Err(error.into()),
        };
        if !safe {
          anyhow::ensure!(
            splits < MAX_WINDOW_SPLITS,
            "relay backfill split budget exhausted"
          );
          splits += 1;
          anyhow::ensure!(
            window.since < window.until,
            "backfill window cannot be verified"
          );
          let mid = window.since + (window.until - window.since) / 2;
          windows.push(Window {
            since: window.since,
            until: mid,
          });
          windows.push(Window {
            since: mid + 1,
            until: window.until,
          });
          continue;
        }
        let ids = match relay.negotiate(window, kind, &[], 500_000) {
          Ok(diff) => diff.missing,
          Err(QueryError::Capacity) if window.since < window.until => {
            anyhow::ensure!(
              splits < MAX_WINDOW_SPLITS,
              "relay backfill split budget exhausted"
            );
            splits += 1;
            let mid = window.since + (window.until - window.since) / 2;
            windows.push(Window {
              since: window.since,
              until: mid,
            });
            windows.push(Window {
              since: mid + 1,
              until: window.until,
            });
            continue;
          }
          Err(err) => return Err(err.into()),
        };
        let ids: Vec<_> = ids.into_iter().collect();
        for batch in ids.chunks(relay.fetch_limit()) {
          anyhow::ensure!(
            Instant::now() < deadline,
            "relay backfill window scan timed out"
          );
          let acquired_at = now().as_secs();
          let fetched = relay.fetch_positive(batch)?;
          anyhow::ensure!(
            fetched.len() == batch.len(),
            "incomplete backfill acquisition"
          );
          // Skip an undecodable event on its own. It is neither written nor
          // a failure of the run.
          malformed += fetched.malformed.len() as u64;
          if !fetched.malformed.is_empty() {
            tracing::warn!(
              phase = "malformed_event_isolated",
              source = source_id,
              stage = "backfill",
              count = fetched.malformed.len()
            );
          }
          for event in fetched.events {
            anyhow::ensure!(
              event.kind == kind
                && is_ingest_kind(event.kind)
                && (window.since..=window.until).contains(&event.created_at),
              "backfill response does not match the requested window"
            );
            relay.admit_event()?;
            let sourced = SourcedEvent {
              version: Version,
              event,
              source_id: source.id.clone(),
              received_at: now().as_secs(),
              acquisition_started_at: Some(acquired_at),
              via: Via::RelayBackfill,
              exact_id: false,
            };
            let line = serde_json::to_vec(&sourced)?;
            if line.len() <= config.absolute_input_bytes {
              writer.write_all(&line)?;
              writer.write_all(b"\n")?;
              written += 1;
            } else {
              rejected += 1;
            }
          }
        }
      }
      progress(
        &directory,
        (i + 1) as f64 / relay.kinds.len() as f64 * 0.999,
      )?;
    }
    anyhow::ensure!(
      Instant::now() < deadline,
      "relay backfill window scan timed out"
    );
    writer.flush()?;
  }
  publish(&directory, file, destination, written, rejected, malformed)
}

/// Serialize discovery and creation only. Active producers keep a lock on
/// their own temporary file and may continue processing concurrently.
fn staging_file(directory: &Path) -> Result<tempfile::NamedTempFile> {
  let guard = File::open(directory)?;
  guard.lock()?;
  remove_stale(directory, &guard)?;
  let file = tempfile::Builder::new()
    .prefix(".backfill-")
    .suffix(".tmp")
    .tempfile_in(directory)?;
  file.as_file().lock()?;
  Ok(file)
}

/// Clean abandoned backfill files without interrupting active producers.
pub fn cleanup_staging(directory: &Path) -> Result<()> {
  let guard = File::open(directory)?;
  guard.lock()?;
  remove_stale(directory, &guard)
}

fn remove_stale(directory: &Path, guard: &File) -> Result<()> {
  let mut removed = false;
  for entry in fs::read_dir(directory)? {
    let entry = entry?;
    let name = entry.file_name();
    let name = name.as_encoded_bytes();
    if !name.starts_with(b".backfill-") || !name.ends_with(b".tmp") || !entry.file_type()?.is_file()
    {
      continue;
    }
    let stale = match File::open(entry.path()) {
      Ok(file) => file,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => return Err(error.into()),
    };
    match stale.try_lock() {
      Ok(()) => match fs::remove_file(entry.path()) {
        Ok(()) => removed = true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
      },
      Err(TryLockError::WouldBlock) => (),
      Err(TryLockError::Error(error)) => return Err(error.into()),
    }
  }
  if removed {
    guard.sync_all()?;
  }
  Ok(())
}

fn progress(directory: &Path, fraction: f64) -> std::io::Result<()> {
  let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
  writeln!(
    temporary,
    "# HELP argus_backfill_progress Fraction of the JSONL input processed"
  )?;
  writeln!(temporary, "# TYPE argus_backfill_progress gauge")?;
  writeln!(temporary, "argus_backfill_progress {fraction}")?;
  temporary
    .persist(directory.join("backfill.prom"))
    .map_err(|error| error.error)?;
  Ok(())
}
