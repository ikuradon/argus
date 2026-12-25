//! The weekly stopped-store integrity check, scheduled by ingest itself (D46).
//!
//! The full check never runs beside a running writer. At the configured time in the night window
//! the running ingest records a request in `weekly-check.json`, stops the normal graceful way (a
//! batch boundary, a clean close of `meta.redb`, the data directory lock released) and starts
//! again in place: the `argus` binary executes itself anew. Before the new process opens anything
//! it finds the request and runs the same check as `argus meta-check` on the stopped store, then
//! opens the store as every start does. A failed check leaves the failed marker of
//! `meta-check.json`, so that open takes the full path, which ends in safe mode if the damage is
//! real. Whatever the check found, ingest is started again.
//!
//! `weekly-check.json` keeps the counters and the last results across restarts and reboots (it is
//! in the data directory, not in `/run`), and [`render`] turns it into the
//! `argus_maintenance_meta_check_*` series of the ingest metrics.

use std::{fmt::Write as _, fs, io, path::Path, time::Instant};

use argus_obs::WeeklyMetaCheck;
use serde::{Deserialize, Serialize};

use crate::{files::atomic_write, meta_check::now_unix};

pub const STATE_FILE: &str = "weekly-check.json";
const DAY: u64 = 86_400;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct State {
  /// Steps that ran to a result.
  pub runs: u64,
  /// Steps whose check failed or was interrupted.
  pub failures: u64,
  /// UNIX time of the last check that passed (the install time before the first one).
  pub last_success: u64,
  /// UNIX time the last check finished, whatever its result.
  pub last_run: u64,
  pub last_result: bool,
  /// Seconds the last check took.
  pub last_seconds: u64,
  /// Seconds ingest was down in the last step: from the stop request until it was ready again.
  pub last_down: u64,
  /// UNIX time the current or last step started (the stop request).
  pub started: u64,
  /// A step stopped ingest; the next start checks the stopped store first.
  pub requested: bool,
  /// The check of the requested step began and has not recorded a result.
  pub checking: bool,
  /// Ingest is down for the step: from the stop request until the next `writer_ready`.
  pub in_progress: bool,
}

/// `None` for a missing or unreadable state.
pub fn read(root: &Path) -> Option<State> {
  serde_json::from_slice(&fs::read(root.join(STATE_FILE)).ok()?).ok()
}

fn write(root: &Path, state: &State) -> io::Result<()> {
  atomic_write(root, STATE_FILE, &serde_json::to_vec(state)?)
}

/// The state for a scheduling ingest: the persisted one, or, on a first start, a new one whose last
/// success is `now`, so that a fresh install starts the grace period of the missed-step alert.
pub fn load_or_init(root: &Path, now: u64) -> io::Result<State> {
  if let Some(state) = read(root) {
    return Ok(state);
  }
  let state = State {
    last_success: now,
    last_result: true,
    ..State::default()
  };
  write(root, &state)?;
  Ok(state)
}

/// Whether the running ingest should stop for the step now: inside the window of a scheduled day,
/// and no step started in that window yet.
pub fn due(now: u64, night: [u64; 2], weekly: &WeeklyMetaCheck, state: &State) -> bool {
  !state.requested
    && weekly
      .window(now / DAY, night)
      .is_some_and(|window| window.contains(&now) && state.started < window.start)
}

/// Record the request before the stop: a start that finds it checks the stopped store first.
pub fn request(root: &Path, state: &mut State, now: u64) -> io::Result<()> {
  state.requested = true;
  state.checking = false;
  state.in_progress = true;
  state.started = now;
  write(root, state)
}

/// At the start of `argus ingest`, before the store is opened: run a requested check. `check` is
/// the stopped-store check and returns whether it passed. A check that was interrupted by the end
/// of the process (a kill, a lost host) is counted as a failure and not repeated.
pub fn run_pending(root: &Path, check: impl FnOnce() -> bool) -> io::Result<()> {
  let Some(mut state) = read(root) else {
    return Ok(());
  };
  if !state.requested {
    return Ok(());
  }
  if state.checking {
    tracing::warn!(
      phase = "weekly_check_finished",
      result = "failed",
      reason = "interrupted"
    );
    finish(&mut state, false, now_unix(), 0);
    return write(root, &state);
  }
  state.checking = true;
  write(root, &state)?;
  tracing::info!(phase = "weekly_check_started", requested_at = state.started);
  let begun = Instant::now();
  let passed = check();
  let seconds = begun.elapsed().as_secs();
  finish(&mut state, passed, now_unix(), seconds);
  write(root, &state)?;
  if passed {
    tracing::info!(
      phase = "weekly_check_finished",
      result = "success",
      duration_seconds = seconds
    );
  } else {
    tracing::warn!(
      phase = "weekly_check_finished",
      result = "failed",
      reason = "check_failed",
      duration_seconds = seconds
    );
  }
  Ok(())
}

fn finish(state: &mut State, passed: bool, now: u64, seconds: u64) {
  state.runs += 1;
  state.last_run = now;
  state.last_seconds = seconds;
  state.requested = false;
  state.checking = false;
  state.last_result = passed;
  if passed {
    state.last_success = now;
  } else {
    state.failures += 1;
  }
}

/// At `writer_ready`: the step that stopped ingest is over.
pub fn ready(root: &Path, now: u64) -> io::Result<()> {
  match read(root) {
    Some(mut state) if state.in_progress && !state.requested => {
      state.in_progress = false;
      state.last_down = now.saturating_sub(state.started);
      write(root, &state)
    }
    _ => Ok(()),
  }
}

/// The `argus_maintenance_*` series (the names of the host script this replaces, so the alert
/// rules keep working).
pub fn render(state: &State) -> String {
  let mut out = String::new();
  for (name, kind, help, value) in [
    (
      "argus_maintenance_meta_check_runs_total",
      "counter",
      "Weekly stopped-store metadata checks that ran to a result.",
      state.runs,
    ),
    (
      "argus_maintenance_meta_check_failures_total",
      "counter",
      "Weekly checks that failed or were interrupted.",
      state.failures,
    ),
    (
      "argus_maintenance_meta_check_last_success_timestamp_seconds",
      "gauge",
      "UNIX time of the last weekly check that passed (the install time before the first one).",
      state.last_success,
    ),
    (
      "argus_maintenance_meta_check_last_run_timestamp_seconds",
      "gauge",
      "UNIX time the last weekly check finished (any result).",
      state.last_run,
    ),
    (
      "argus_maintenance_meta_check_last_result",
      "gauge",
      "1 if the last weekly check passed, 0 if it failed.",
      u64::from(state.last_result),
    ),
    (
      "argus_maintenance_meta_check_last_duration_seconds",
      "gauge",
      "Seconds the last weekly check of the stopped store took.",
      state.last_seconds,
    ),
    (
      "argus_maintenance_ingest_down_seconds",
      "gauge",
      "Seconds ingest was down in the last weekly step (stop until ready again).",
      state.last_down,
    ),
    (
      "argus_maintenance_meta_check_in_progress",
      "gauge",
      "1 while a weekly step has ingest stopped (from the stop until it is ready again).",
      u64::from(state.in_progress),
    ),
    (
      "argus_maintenance_meta_check_started_timestamp_seconds",
      "gauge",
      "UNIX time the current or last weekly step started.",
      state.started,
    ),
  ] {
    let _ = write!(
      out,
      "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}\n"
    );
  }
  out
}

/// The body of `GET /metrics` of `argus ingest`: `ingest.prom` as the writer last published it,
/// the time it was published (`argus_ingest_metrics_file_mtime_seconds`, which stops moving when
/// the writer does) and the weekly step. `None` when `ingest.prom` exists but cannot be read.
pub fn ingest_metrics(root: &Path) -> Option<String> {
  let mut body = String::new();
  match fs::File::open(root.join("ingest.prom")) {
    Ok(mut file) => {
      let mtime = file
        .metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
      io::Read::read_to_string(&mut file, &mut body).ok()?;
      if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
      }
      let name = "argus_ingest_metrics_file_mtime_seconds";
      let _ = write!(
        body,
        "# HELP {name} UNIX time ingest last published its metrics (stops while ingest is stopped or stuck).\n\
         # TYPE {name} gauge\n{name} {mtime}\n"
      );
    }
    // Before the first publication (a start that is still opening the store).
    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
    Err(_) => return None,
  }
  if let Some(state) = read(root) {
    body.push_str(&render(&state));
  }
  Some(body)
}

/// The series OpenSearch's healthcheck writes about its own container (the cgroup's anonymous
/// memory and limit, design §8.3) for ingest to answer with its own: only `argus_opensearch_*`
/// samples and their comments are kept, and `argus_opensearch_metrics_file_mtime_seconds` (which
/// stops moving when the healthcheck does) is added. Empty when the file is missing or unreadable:
/// the stale alert then fires on the absent series.
pub fn opensearch_metrics(path: &Path) -> String {
  const PREFIX: &str = "argus_opensearch_";
  let Ok(mut file) = fs::File::open(path) else {
    return String::new();
  };
  let Some(mtime) = file
    .metadata()
    .and_then(|metadata| metadata.modified())
    .ok()
    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|age| age.as_secs())
  else {
    return String::new();
  };
  let mut text = String::new();
  // A healthcheck output is a few hundred bytes; more is not ours.
  if io::Read::read_to_string(&mut io::Read::take(&mut file, 16 * 1024), &mut text).is_err() {
    return String::new();
  }
  let mut body = String::new();
  for line in text.lines() {
    let sample = line.strip_prefix(PREFIX).is_some_and(|rest| {
      rest.split_once(' ').is_some_and(|(name, value)| {
        !name.is_empty()
          && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
          && value.trim().parse::<f64>().is_ok_and(f64::is_finite)
      })
    });
    let comment = ["# HELP ", "# TYPE "].iter().any(|head| {
      line
        .strip_prefix(head)
        .is_some_and(|rest| rest.starts_with(PREFIX))
    });
    if sample || comment {
      body.push_str(line);
      body.push('\n');
    }
  }
  let name = "argus_opensearch_metrics_file_mtime_seconds";
  let _ = write!(
    body,
    "# HELP {name} UNIX time OpenSearch's healthcheck last wrote its memory metrics.\n\
     # TYPE {name} gauge\n{name} {mtime}\n"
  );
  body
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_obs::Weekday;

  #[test]
  fn opensearch_metrics_keep_only_their_own_finite_samples_and_add_the_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.prom");
    assert_eq!(opensearch_metrics(&path), "");
    fs::write(
      &path,
      "# HELP argus_opensearch_memory_anon_bytes Anonymous memory.\n\
       # TYPE argus_opensearch_memory_anon_bytes gauge\n\
       argus_opensearch_memory_anon_bytes 1717986918\n\
       argus_opensearch_memory_limit_bytes 9663676416\n\
       argus_ingest_safe_mode 1\n\
       argus_opensearch_memory_bad NaN\n\
       argus_opensearch_memory_empty \n\
       argus_opensearch_Upper 1\n",
    )
    .unwrap();
    let body = opensearch_metrics(&path);
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(
      lines[..4],
      [
        "# HELP argus_opensearch_memory_anon_bytes Anonymous memory.",
        "# TYPE argus_opensearch_memory_anon_bytes gauge",
        "argus_opensearch_memory_anon_bytes 1717986918",
        "argus_opensearch_memory_limit_bytes 9663676416",
      ]
    );
    assert!(lines[6].starts_with("argus_opensearch_metrics_file_mtime_seconds "));
    assert_eq!(lines.len(), 7, "{body}");
  }

  const SUNDAY: u64 = 20_807; // 2026-12-20
  const NIGHT: [u64; 2] = [17, 20];
  const WEEKLY: WeeklyMetaCheck = WeeklyMetaCheck {
    weekday_utc: Weekday::Sun,
    start_delay_seconds: 300,
    margin_seconds: 5400,
  };

  fn at(day: u64, hour: u64, minute: u64) -> u64 {
    day * DAY + hour * 3600 + minute * 60
  }

  #[test]
  fn due_once_per_window_on_the_scheduled_day() {
    let fresh = State::default();
    assert!(!due(at(SUNDAY, 17, 4), NIGHT, &WEEKLY, &fresh));
    assert!(due(at(SUNDAY, 17, 5), NIGHT, &WEEKLY, &fresh));
    assert!(due(at(SUNDAY, 18, 29), NIGHT, &WEEKLY, &fresh));
    assert!(!due(at(SUNDAY, 18, 30), NIGHT, &WEEKLY, &fresh));
    assert!(!due(at(SUNDAY + 1, 17, 5), NIGHT, &WEEKLY, &fresh));
    assert!(due(at(SUNDAY + 7, 17, 5), NIGHT, &WEEKLY, &fresh));
    let done = State {
      started: at(SUNDAY, 17, 5),
      ..State::default()
    };
    assert!(!due(at(SUNDAY, 17, 30), NIGHT, &WEEKLY, &done));
    assert!(due(at(SUNDAY + 7, 17, 5), NIGHT, &WEEKLY, &done));
    let pending = State {
      requested: true,
      ..State::default()
    };
    assert!(!due(at(SUNDAY, 17, 5), NIGHT, &WEEKLY, &pending));
  }

  #[test]
  fn a_requested_check_runs_once_and_ready_ends_the_step() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Nothing requested, nothing persisted: no check.
    run_pending(root, || panic!("not requested")).unwrap();
    assert_eq!(read(root), None);

    let mut state = load_or_init(root, 1000).unwrap();
    assert_eq!(state.last_success, 1000);
    assert!(state.last_result);
    request(root, &mut state, 2000).unwrap();
    assert!(read(root).unwrap().in_progress);
    let mut ran = 0;
    run_pending(root, || {
      ran += 1;
      read(root).unwrap().checking
    })
    .unwrap();
    assert_eq!(ran, 1);
    let state = read(root).unwrap();
    assert_eq!((state.runs, state.failures), (1, 0));
    assert!(state.last_result && state.last_success >= 2000);
    assert!(!state.requested && !state.checking && state.in_progress);
    // A second start does not check again.
    run_pending(root, || panic!("already checked")).unwrap();
    ready(root, 2300).unwrap();
    let state = read(root).unwrap();
    assert!(!state.in_progress);
    assert_eq!(state.last_down, 300);
  }

  #[test]
  fn a_failed_or_interrupted_check_counts_as_a_failure_and_is_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut state = load_or_init(root, 1000).unwrap();
    request(root, &mut state, 2000).unwrap();
    run_pending(root, || false).unwrap();
    let state = read(root).unwrap();
    assert_eq!((state.runs, state.failures), (1, 1));
    assert!(!state.last_result);
    assert_eq!(state.last_success, 1000);

    // The process died during the check: the next start records it and opens without checking.
    let mut state = read(root).unwrap();
    request(root, &mut state, 3000).unwrap();
    state.checking = true;
    write(root, &state).unwrap();
    run_pending(root, || panic!("not repeated")).unwrap();
    let state = read(root).unwrap();
    assert_eq!((state.runs, state.failures), (2, 2));
    assert!(!state.requested && !state.checking && state.in_progress);
  }

  #[test]
  fn ready_leaves_a_pending_request_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut state = load_or_init(root, 1000).unwrap();
    request(root, &mut state, 2000).unwrap();
    // `ingest --once` has no pending check run; the step is not over.
    ready(root, 2100).unwrap();
    assert!(read(root).unwrap().in_progress);
  }

  #[test]
  fn ingest_metrics_add_the_publication_time_and_the_weekly_series() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert_eq!(ingest_metrics(root).as_deref(), Some(""));
    fs::write(root.join("ingest.prom"), "argus_ingest_safe_mode 0").unwrap();
    let body = ingest_metrics(root).unwrap();
    assert!(
      body.starts_with("argus_ingest_safe_mode 0\n# HELP "),
      "{body}"
    );
    let mtime = fs::metadata(root.join("ingest.prom"))
      .unwrap()
      .modified()
      .unwrap()
      .duration_since(std::time::UNIX_EPOCH)
      .unwrap()
      .as_secs();
    assert!(body.contains(&format!(
      "\nargus_ingest_metrics_file_mtime_seconds {mtime}\n"
    )));
    assert!(!body.contains("argus_maintenance_"));
    load_or_init(root, 1000).unwrap();
    let body = ingest_metrics(root).unwrap();
    for line in [
      "argus_maintenance_meta_check_runs_total 0",
      "argus_maintenance_meta_check_failures_total 0",
      "argus_maintenance_meta_check_last_success_timestamp_seconds 1000",
      "argus_maintenance_meta_check_last_result 1",
      "argus_maintenance_meta_check_in_progress 0",
      "argus_maintenance_meta_check_started_timestamp_seconds 0",
      "argus_maintenance_ingest_down_seconds 0",
      "argus_maintenance_meta_check_last_duration_seconds 0",
      "argus_maintenance_meta_check_last_run_timestamp_seconds 0",
    ] {
      assert!(body.contains(&format!("\n{line}\n")), "{line}");
    }
    assert!(body.contains("# TYPE argus_maintenance_meta_check_runs_total counter\n"));
  }

  #[test]
  fn the_healthcheck_can_see_a_step_in_progress() {
    // deploy/compose.yaml greps the compact JSON for this exact text.
    let state = State {
      in_progress: true,
      ..State::default()
    };
    let json = String::from_utf8(serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(json.contains("\"in_progress\":true"), "{json}");
  }
}
