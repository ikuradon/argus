use super::*;
use std::{io::Read, path::Path};

const VERSION: u8 = 1;
const MAX_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;

pub(super) type TaskWindow = (u16, Window);

pub(super) fn night_end(now: u64, [start, end]: [u64; 2]) -> Option<u64> {
  let seconds = now % DAY;
  (start * 3600..end * 3600)
    .contains(&seconds)
    .then(|| now - seconds + end * 3600)
}

#[derive(Clone, Deserialize, serde::Serialize)]
pub(super) struct Cycle {
  pub range: Window,
  pub pending: Vec<TaskWindow>,
}

impl Cycle {
  pub(super) fn new(until: u64, kinds: &[u16]) -> Self {
    let range = Window { since: 0, until };
    Self {
      range,
      pending: kinds.iter().rev().map(|&kind| (kind, range)).collect(),
    }
  }
}

#[derive(Deserialize, serde::Serialize)]
struct Checkpoint {
  version: u8,
  store_id: String,
  route: String,
  kinds: Vec<u16>,
  generation: u64,
  due: u64,
  retry_at: u64,
  cycle: Option<Cycle>,
  approvals: Vec<TaskWindow>,
}

impl Checkpoint {
  fn valid(&self, source: &Source, store: &str, generation: u64) -> bool {
    let usable = |(kind, window): &TaskWindow| {
      source.relay.kinds.contains(kind) && window.since <= window.until
    };
    self.version == VERSION
      && self.store_id == store
      && self.route == source.route
      && self.kinds == source.relay.kinds
      && self.generation <= generation
      && self.approvals.iter().all(usable)
      && self.cycle.as_ref().is_none_or(|cycle| {
        cycle.range.since == 0
          && !cycle.pending.is_empty()
          && cycle
            .pending
            .iter()
            .all(|window| usable(window) && window.1.until <= cycle.range.until)
      })
  }
}

impl Runtime {
  fn monthly_path(&self, source: &Source) -> PathBuf {
    self
      .0
      .root
      .join("reconcile-schedule")
      .join(source.relay.id.expose())
  }

  pub(super) fn store(&self) -> &str {
    self.0.store.get().expect("initialized store")
  }

  pub(super) fn load_monthly(&self, source: &Source, generation: u64, reset: bool) -> Result<()> {
    let mut schedule = source.schedule.lock().unwrap();
    schedule.monthly_generation = generation;
    if reset {
      schedule.monthly_at = self.now();
      return self.write_monthly(source, generation, schedule.monthly_at, 0, None, &[]);
    }
    let path = self.monthly_path(source);
    let file = match fs::File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        return self.write_monthly(source, generation, schedule.monthly_at, 0, None, &[]);
      }
      Err(error) => return Err(error.into()),
    };
    let mut data = Vec::new();
    file.take(MAX_CHECKPOINT_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 <= MAX_CHECKPOINT_BYTES {
      if let Ok(due) = std::str::from_utf8(&data)
        .unwrap_or_default()
        .trim()
        .parse::<u64>()
      {
        schedule.monthly_at = due;
        return Ok(());
      }
      if let Ok(state) = serde_json::from_slice::<Checkpoint>(&data)
        && state.valid(source, self.store(), generation)
      {
        schedule.monthly_at = state.due;
        schedule.monthly_after = state.retry_at;
        schedule.monthly = state.cycle;
        schedule.recheck = state.approvals.clone();
        schedule.monthly_approvals = state.approvals;
        return Ok(());
      }
    }
    tracing::warn!(
      phase = "monthly_checkpoint_invalid",
      source = source.relay.id.expose()
    );
    schedule.monthly_at = self.now();
    Ok(())
  }

  fn write_monthly(
    &self,
    source: &Source,
    generation: u64,
    due: u64,
    retry_at: u64,
    cycle: Option<Cycle>,
    approvals: &[TaskWindow],
  ) -> Result<()> {
    let state = Checkpoint {
      version: VERSION,
      store_id: self.store().to_owned(),
      route: source.route.clone(),
      kinds: source.relay.kinds.clone(),
      generation,
      due,
      retry_at,
      cycle,
      approvals: approvals.to_vec(),
    };
    durable_json(&self.monthly_path(source), &state)
  }
}

pub(super) fn durable_json(path: &Path, data: &impl serde::Serialize) -> Result<()> {
  use std::io::Write;
  let directory = path.parent().expect("reconciliation checkpoint directory");
  let encoded = serde_json::to_vec(data)?;
  anyhow::ensure!(
    encoded.len() as u64 <= MAX_CHECKPOINT_BYTES,
    "reconciliation checkpoint too large"
  );
  let mut file = tempfile::NamedTempFile::new_in(directory)?;
  file.write_all(&encoded)?;
  file.as_file().sync_all()?;
  file.persist(path)?;
  fs::File::open(directory)?.sync_all()?;
  Ok(())
}

impl Worker {
  pub(super) fn run_monthly(&self, run: u64, cycle: Cycle, recheck: bool, night_end: u64) {
    let trigger = if recheck {
      "monthly_approval"
    } else {
      "monthly"
    };
    let report = self.scan(
      run,
      trigger,
      cycle.range,
      Some(night_end),
      cycle.pending.clone(),
      None,
    );
    let mut schedule = self.source.schedule.lock().unwrap();
    let options = &self.runtime.0.options;
    let now = self.now();
    let retry_at = now.saturating_add(options.monthly_window_interval_seconds);
    schedule.monthly_after = retry_at;
    schedule.monthly_run = None;
    let approved = std::mem::take(&mut schedule.approved_in_run);
    let Some(generation) = report.generation else {
      return;
    };
    let generation = generation.max(schedule.monthly_generation);
    let mut due = schedule.monthly_at;
    let mut active = schedule.monthly.clone();
    let mut approvals = schedule.monthly_approvals.clone();
    let mut pending_recheck = schedule.recheck.clone();
    if recheck {
      approvals.retain(|item| !cycle.pending.contains(item));
      pending_recheck.clone_from(&report.remaining);
      approvals.extend(report.remaining.iter().copied());
    } else if report.remaining.is_empty() {
      active = None;
      due = now.saturating_add(options.monthly_period_days.saturating_mul(DAY));
    } else {
      active = Some(Cycle {
        range: cycle.range,
        pending: report.remaining.clone(),
      });
    }
    for &item in &report.deferred {
      if !approved.contains(&item) && !approvals.contains(&item) {
        approvals.push(item);
      }
    }
    match self.runtime.write_monthly(
      &self.source,
      generation,
      due,
      retry_at,
      active.clone(),
      &approvals,
    ) {
      Ok(()) => {
        schedule.monthly = active;
        schedule.monthly_at = due;
        schedule.monthly_generation = generation;
        schedule.monthly_approvals = approvals;
        schedule.recheck = pending_recheck;
        report.log(self, run);
      }
      Err(error) => {
        tracing::warn!(phase = "monthly_checkpoint_write_failed", source = self.name(), %error)
      }
    }
  }

  pub(super) fn retire_monthly_approval(&self, run: u64, item: TaskWindow, generation: u64) {
    let mut schedule = self.source.schedule.lock().unwrap();
    // An approval can finish before its monthly scan saves the checkpoint.
    if schedule.monthly_run == Some(run) {
      schedule.approved_in_run.push(item);
    }
    if !schedule.monthly_approvals.contains(&item) || self.has_pending_monthly(item) {
      return;
    }
    let mut approvals = schedule.monthly_approvals.clone();
    approvals.retain(|window| *window != item);
    let generation = generation.max(schedule.monthly_generation);
    if let Err(error) = self.runtime.write_monthly(
      &self.source,
      generation,
      schedule.monthly_at,
      schedule.monthly_after,
      schedule.monthly.clone(),
      &approvals,
    ) {
      tracing::warn!(phase = "monthly_checkpoint_write_failed", source = self.name(), %error);
    } else {
      schedule.monthly_generation = generation;
      schedule.monthly_approvals = approvals;
      schedule.recheck.retain(|window| *window != item);
    }
  }
}
