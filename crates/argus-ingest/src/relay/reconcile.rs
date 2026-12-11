use super::*;
use argus_artemis::relay::ProtocolDetail;
use std::{sync::TryLockError, time::Instant};

#[derive(Clone)]
pub(super) struct PendingRemoval {
  control: SourceControl,
  trigger: &'static str,
  manifest: Option<PathBuf>,
  expires: u64,
  kind: u16,
}

impl PendingRemoval {
  fn monthly_window(&self) -> Option<monthly::TaskWindow> {
    match self.control.action {
      SourceAction::Reconcile { window, .. }
        if matches!(self.trigger, "monthly" | "monthly_approval") =>
      {
        Some((self.kind, window))
      }
      _ => None,
    }
  }

  fn ids(&self) -> &[EventId] {
    match &self.control.action {
      SourceAction::Reconcile { absent, .. } => absent,
      _ => unreachable!("pending removal action"),
    }
  }

  fn unlink(&self) {
    if let Some(path) = &self.manifest {
      let _ = fs::remove_file(path);
    }
  }
}

#[derive(Deserialize, serde::Serialize)]
struct Approval {
  run: u64,
  source: SourceId,
  since: u64,
  until: u64,
  ids: BTreeSet<EventId>,
}

struct Sweep<'a> {
  worker: &'a Worker,
  run: u64,
  trigger: &'static str,
  excluded: BTreeMap<&'static str, usize>,
  deferred: usize,
  deferred_windows: Vec<monthly::TaskWindow>,
  missing: usize,
  extra: usize,
  monthly_next: u64,
  scan_remaining: Duration,
  night_end: Option<u64>,
  check: WindowCheck,
}

/// Where one attempt at a window spent its time and what it moved, for the
/// `window_checked` log line. Counts only, never IDs.
#[derive(Default)]
struct WindowCheck {
  count: Duration,
  snapshot: Duration,
  local: usize,
  neg: Duration,
  missing: usize,
  extra: usize,
  reloaded: usize,
  fetched: usize,
  resolve: Duration,
  // Set when the fetch starts; `fetch` when it ends with the flush. A window that ends in between
  // logs the time until then.
  fetch_started: Option<Instant>,
  fetch: Option<Duration>,
}

impl Pass {
  fn label(&self) -> &'static str {
    match self {
      Self::Done => "done",
      Self::Deferred(..) => "deferred",
      Self::RetainedExtra => "retained_extra",
      Self::Stalled => "stalled",
      Self::IdsProtocol(_) => "ids_protocol",
      Self::Split(reason) | Self::Incomplete(reason) | Self::Cutoff { reason, .. } => reason,
    }
  }
}

enum Pass {
  Done,
  Deferred(Box<PendingRemoval>, usize),
  RetainedExtra,
  Split(&'static str),
  Incomplete(&'static str),
  IdsProtocol(IdsProtocolFailure),
  Cutoff {
    reason: &'static str,
    attempted: bool,
  },
  Stalled,
}

pub(super) struct SweepReport {
  pub remaining: Vec<monthly::TaskWindow>,
  pub deferred: Vec<monthly::TaskWindow>,
  pub generation: Option<u64>,
  outcome: &'static str,
}

impl SweepReport {
  pub(super) fn log(&self, worker: &Worker, run: u64) {
    if let Some(generation) = self.generation {
      tracing::info!(
        phase = "reconcile_finished",
        run,
        source = worker.name(),
        outcome = self.outcome,
        generation,
        published_at = worker.now()
      );
    }
  }
}

/// A step that ended because of a stop request (a rate wait, a read, the writer gone) is only
/// that: never a split to remember, a cutoff, or a protocol failure to count. Finished work
/// stays finished.
fn after_stop(pass: Pass, stopping: bool) -> Pass {
  if stopping
    && matches!(
      pass,
      Pass::Incomplete(_) | Pass::IdsProtocol(_) | Pass::Split(_)
    )
  {
    Pass::Incomplete("shutdown")
  } else {
    pass
  }
}

/// Whether a monthly window's result moves the monthly cycle on (`monthly_window_completed`).
/// A deferred removal, a split the window comes back to and a night-end cutoff do not, and
/// neither does a window a stop request ended: the next start checks it again.
fn completes_monthly_window(result: &Pass) -> bool {
  !matches!(
    result,
    Pass::Deferred(..)
      | Pass::Split("count_threshold" | "count_limited" | "count_timeout" | "neg_timeout")
      | Pass::Cutoff {
        reason: "night_end",
        ..
      }
      | Pass::Incomplete("shutdown")
  )
}

fn neg_reason(error: QueryError) -> &'static str {
  match error {
    QueryError::Limit => "neg_limit",
    QueryError::Capacity => "neg_capacity",
    QueryError::Disconnected => "neg_disconnected",
    QueryError::Shutdown => "shutdown",
    _ => "neg_protocol",
  }
}

#[derive(Clone, Copy)]
enum IdsStage {
  PositiveFetch,
  AbsenceConfirmation,
}

impl IdsStage {
  fn label(self) -> &'static str {
    match self {
      Self::PositiveFetch => "positive_fetch",
      Self::AbsenceConfirmation => "absence_confirmation",
    }
  }
}

#[derive(Clone, Copy)]
enum IdsDetail {
  Relay(ProtocolDetail),
  LocalWindow,
  FetchedWindow,
}

impl IdsDetail {
  fn label(self) -> &'static str {
    match self {
      Self::Relay(ProtocolDetail::WireType) => "wire_type",
      Self::Relay(ProtocolDetail::WireDecode) => "wire_decode",
      Self::Relay(ProtocolDetail::ResponseFilter) => "response_filter",
      Self::Relay(ProtocolDetail::Other) => "protocol_other",
      Self::LocalWindow => "local_window",
      Self::FetchedWindow => "fetched_window",
    }
  }
}

#[derive(Clone, Copy)]
struct IdsProtocolFailure {
  stage: IdsStage,
  detail: IdsDetail,
}

fn ids_failure(stage: IdsStage, error: QueryError) -> Pass {
  Pass::Incomplete(match error {
    QueryError::Timeout | QueryError::Subscription => "ids_timeout",
    QueryError::Limit | QueryError::Capacity => "ids_limit",
    QueryError::Closed => "ids_closed",
    QueryError::Disconnected => "ids_disconnected",
    QueryError::Protocol(detail) => {
      return Pass::IdsProtocol(IdsProtocolFailure {
        stage,
        detail: IdsDetail::Relay(detail),
      });
    }
    QueryError::Unconfirmed => "ids_unconfirmed",
    QueryError::Shutdown => "shutdown",
  })
}

fn check_event_window(
  kind: u16,
  window: Window,
  event_kind: u16,
  created_at: u64,
  detail: IdsDetail,
) -> Result<(), IdsProtocolFailure> {
  if event_kind != kind || !(window.since..=window.until).contains(&created_at) {
    return Err(IdsProtocolFailure {
      stage: IdsStage::PositiveFetch,
      detail,
    });
  }
  Ok(())
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct WindowKey {
  trigger: &'static str,
  kind: u16,
  since: u64,
  until: u64,
}

#[derive(Default)]
pub(super) struct IncompleteWindows(BTreeMap<WindowKey, (u64, u64)>);

impl IncompleteWindows {
  fn count(&mut self, key: WindowKey, run: u64, attempted: bool) -> u64 {
    const MAX_TRACKED: usize = 4096;
    if !attempted {
      return self.0.get(&key).map_or(0, |&(count, _)| count);
    }
    if self.0.len() == MAX_TRACKED
      && !self.0.contains_key(&key)
      && let Some(oldest) = self
        .0
        .iter()
        .min_by_key(|(_, (_, last))| *last)
        .map(|(&key, _)| key)
    {
      self.0.remove(&oldest);
    }
    let (count, last) = self.0.entry(key).or_default();
    *count = count.saturating_add(1);
    *last = run;
    *count
  }

  fn clear(&mut self, key: WindowKey) {
    self.0.remove(&key);
  }
}

struct IncompleteAttempt {
  reason: &'static str,
  protocol: Option<IdsProtocolFailure>,
  consecutive_failures: u64,
  attempted: bool,
}

fn record_incomplete(
  metrics: &Metrics,
  source: &str,
  key: WindowKey,
  run: u64,
  attempt: IncompleteAttempt,
) {
  let IncompleteAttempt {
    reason,
    protocol,
    consecutive_failures,
    attempted,
  } = attempt;
  if let Some(protocol) = protocol {
    metrics
      .sync_ids_protocol_total
      .with_label_values(&[source, protocol.stage.label(), protocol.detail.label()])
      .inc();
  }
  if attempted && consecutive_failures > 1 {
    metrics
      .sync_incomplete_retries_total
      .with_label_values(&[source])
      .inc();
  }
  tracing::warn!(
    phase = "window_incomplete",
    run,
    source,
    reason,
    since = key.since,
    until = key.until,
    kind = key.kind,
    ids_stage = protocol.map(|value| value.stage.label()),
    ids_detail = protocol.map(|value| value.detail.label()),
    consecutive_failures
  );
  metrics
    .sync_incomplete_total
    .with_label_values(&[source, reason])
    .inc();
}

impl Worker {
  pub(super) fn reconcile(
    &self,
    run: u64,
    trigger: &'static str,
    window: Window,
    deadline: Option<u64>,
    kinds: &[u16],
  ) -> bool {
    let windows = kinds.iter().rev().map(|&kind| (kind, window)).collect();
    self
      .reconcile_windows(run, trigger, window, deadline, windows)
      .is_empty()
  }

  pub(super) fn reconcile_windows(
    &self,
    run: u64,
    trigger: &'static str,
    window: Window,
    deadline: Option<u64>,
    windows: Vec<(u16, Window)>,
  ) -> Vec<(u16, Window)> {
    let report = self.scan(run, trigger, window, deadline, windows, None);
    report.log(self, run);
    report.remaining
  }

  pub(super) fn scan(
    &self,
    run: u64,
    trigger: &'static str,
    window: Window,
    deadline: Option<u64>,
    mut windows: Vec<monthly::TaskWindow>,
    cancelled: Option<&AtomicBool>,
  ) -> SweepReport {
    let night_end = deadline.filter(|_| matches!(trigger, "monthly" | "monthly_approval"));
    let basis_generation = if night_end.is_some() {
      // Diagnostic lower bound. Each window takes its own removal
      // basis after admission, subject to the scan deadline.
      self.source.schedule.lock().unwrap().monthly_generation
    } else {
      let Ok(basis) = self.basis() else {
        return SweepReport {
          remaining: windows,
          deferred: Vec::new(),
          generation: None,
          outcome: "incomplete",
        };
      };
      basis.generation
    };
    let original = windows.clone();
    tracing::info!(
      phase = "reconcile_started",
      run,
      trigger,
      source = self.name(),
      since = window.since,
      until = window.until,
      basis_generation,
      deadline_at = deadline
    );
    let mut sweep = Sweep {
      worker: self,
      run,
      trigger,
      excluded: BTreeMap::new(),
      deferred: 0,
      deferred_windows: Vec::new(),
      missing: 0,
      extra: 0,
      monthly_next: 0,
      check: WindowCheck::default(),
      scan_remaining: if trigger == "monthly" {
        self
          .runtime
          .0
          .options
          .monthly_scan_budget_millis
          .map(Duration::from_millis)
      } else {
        None
      }
      .unwrap_or(argus_artemis::relay::WINDOW_SCAN_BUDGET),
      night_end,
    };
    let mut remaining = Vec::new();
    let mut splits = 0;
    let mut stalled = false;
    while let Some((kind, window)) = windows.pop() {
      // After a stop request nothing more is attempted, flushed or reported complete: the scan
      // ends as if it was cancelled, and every window stays where it was.
      if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Acquire))
        || self.source.relay.stopping()
      {
        return SweepReport {
          remaining: original,
          deferred: Vec::new(),
          generation: None,
          outcome: "incomplete",
        };
      }
      let key = WindowKey {
        trigger,
        kind,
        since: window.since,
        until: window.until,
      };
      let result = sweep.pass(window, kind);
      let reason = match result {
        Pass::Done => {
          self.source.incomplete_windows.lock().unwrap().clear(key);
          continue;
        }
        Pass::Deferred(pending, ceiling) => {
          self.source.incomplete_windows.lock().unwrap().clear(key);
          // The proposal was confirmed under the gate. Persist
          // it after the gate has been released.
          sweep.defer_removal(window, *pending, ceiling);
          sweep.completed_window(window, kind);
          continue;
        }
        Pass::RetainedExtra => {
          self.source.incomplete_windows.lock().unwrap().clear(key);
          tracing::info!(
            phase = "kind5_extra_retained",
            run,
            source = self.name(),
            since = window.since,
            until = window.until
          );
          continue;
        }
        Pass::Stalled => {
          self.source.incomplete_windows.lock().unwrap().clear(key);
          stalled = true;
          break;
        }
        Pass::Split(reason)
          if window.since < window.until
            && !self.output.is_closed()
            && splits < self.runtime.0.options.max_window_splits =>
        {
          self.source.incomplete_windows.lock().unwrap().clear(key);
          splits += 1;
          tracing::info!(
            phase = "window_split",
            run,
            source = self.name(),
            reason,
            since = window.since,
            until = window.until,
            kind
          );
          let mid = window.since + (window.until - window.since) / 2;
          windows.extend([
            (
              kind,
              Window {
                since: mid + 1,
                until: window.until,
              },
            ),
            (
              kind,
              Window {
                since: window.since,
                until: mid,
              },
            ),
          ]);
          continue;
        }
        Pass::Split(_) if window.since < window.until => "split_budget",
        Pass::Split(reason) | Pass::Incomplete(reason) | Pass::Cutoff { reason, .. } => reason,
        Pass::IdsProtocol(_) => "ids_protocol",
      };
      let protocol = match result {
        Pass::IdsProtocol(failure) => Some(failure),
        _ => None,
      };
      let attempted = !matches!(
        result,
        Pass::Cutoff {
          attempted: false,
          ..
        }
      );
      let consecutive_failures = self
        .source
        .incomplete_windows
        .lock()
        .unwrap()
        .count(key, run, attempted);
      record_incomplete(
        &self.runtime.0.metrics,
        self.name(),
        key,
        run,
        IncompleteAttempt {
          reason,
          protocol,
          consecutive_failures,
          attempted,
        },
      );
      self.runtime.dirty();
      if let Pass::Cutoff { attempted, .. } = result {
        // The checkpoint is a stack. Keep untouched work in pop
        // order and put windows that used a turn behind it.
        if !attempted {
          windows.push((kind, window));
        }
        let mut unvisited: Vec<_> = windows.drain(..).rev().collect();
        unvisited.append(&mut remaining);
        remaining = unvisited;
        if attempted {
          remaining.push((kind, window));
        }
        break;
      }
      remaining.push((kind, window));
    }
    let complete = remaining.is_empty();
    let outcome = if stalled {
      "stalled"
    } else if !complete {
      "incomplete"
    } else if sweep.deferred > 0 {
      "approval_required"
    } else {
      "complete"
    };
    if complete && !stalled {
      self
        .runtime
        .0
        .metrics
        .sync_last_success_timestamp
        .with_label_values(&[self.name(), trigger])
        .set(self.now() as i64);
    }
    sweep.publish_metrics();
    self.runtime.check_deadlines();
    // pass() has released the gate. Submitted writes remain ordered on
    // the writer and must be durable before advancing the checkpoint.
    let generation = self.flush().ok();
    remaining.reverse();
    SweepReport {
      remaining: if generation.is_some() {
        remaining
      } else {
        original
      },
      deferred: sweep.deferred_windows,
      generation,
      outcome,
    }
  }

  fn confirm_before(
    &self,
    ids: &BTreeSet<EventId>,
    relay: &Relay,
  ) -> Result<BTreeSet<EventId>, QueryError> {
    let mut absent = ids.clone();
    let list: Vec<_> = ids.iter().copied().collect();
    for chunk in list.chunks(relay.confirm_limit()) {
      if relay.scan_expired() {
        return Err(QueryError::Timeout);
      }
      let present = relay.fetch(chunk.to_vec())?;
      for event in present {
        absent.remove(&event.id);
      }
    }
    if !absent.is_empty() && relay.req_limit.is_none() {
      return Err(QueryError::Unconfirmed);
    }
    Ok(absent)
  }

  fn removal(
    &self,
    window: Window,
    kind: u16,
    basis: Basis,
    max_seq: u64,
    basis_at: u64,
    absent: Vec<EventId>,
  ) -> SourceControl {
    SourceControl {
      version: Version,
      source_id: self.source.relay.id.clone(),
      action: SourceAction::Reconcile {
        window,
        kind: Some(kind),
        basis,
        max_seq,
        basis_at,
        absent,
        checked_at: self.now(),
      },
    }
  }
}

impl Sweep<'_> {
  fn pass(&mut self, window: Window, kind: u16) -> Pass {
    let worker = self.worker;
    let options = &worker.runtime.0.options;
    let result = loop {
      if worker.output.is_closed() {
        return Pass::Incomplete("writer");
      }
      if self.night_end.is_some_and(|end| worker.now() >= end) {
        return Pass::Cutoff {
          reason: "night_end",
          attempted: false,
        };
      }
      let gate = &worker.source.reconcile_gate;
      let locked = if self.is_monthly() {
        match gate.try_lock() {
          Ok(locked) => Some(locked),
          Err(TryLockError::WouldBlock) => None,
          Err(TryLockError::Poisoned(error)) => panic!("{error}"),
        }
      } else {
        Some(gate.lock().unwrap())
      };
      if let Some(_gate) = locked {
        let now = worker.now();
        if self.night_end.is_some_and(|end| now >= end) {
          return Pass::Cutoff {
            reason: "night_end",
            attempted: false,
          };
        }
        if !self.is_monthly()
          || now >= self.monthly_next && worker.source.connected.load(Ordering::Acquire) && {
            let schedule = worker.source.schedule.lock().unwrap();
            !schedule.active
              && !schedule.recovery_running
              && schedule.recovery.as_ref().is_none_or(|r| now < r.retry_at)
          }
        {
          if self.scan_remaining.is_zero() {
            return Pass::Cutoff {
              reason: "scan_budget",
              attempted: false,
            };
          }
          let started = Instant::now();
          let night = self
            .night_end
            .map(|end| started + Duration::from_secs(end - now));
          let budget_end = started + self.scan_remaining;
          let deadline = night.map_or(budget_end, |end| end.min(budget_end));
          // Only the startup kind 5 history scan may use the bootstrap rate.
          let base = if history_scan(self.trigger, kind) {
            worker.source.relay.history_scan()
          } else {
            worker.source.relay.clone()
          };
          let mut relay = base.before(deadline);
          relay.scan_run = Some(self.run);
          if let Some(end) = self.night_end {
            let clock = Arc::clone(&worker.runtime.0.clock);
            relay = relay.before_calendar(end, Arc::new(move || clock.now()));
          }
          self.check = WindowCheck::default();
          let pass = after_stop(self.query_window(window, kind, &relay), relay.stopping());
          self.scan_remaining = self.scan_remaining.saturating_sub(started.elapsed());
          let pass = if !matches!(pass, Pass::Incomplete("shutdown"))
            && matches!(
              pass,
              Pass::Incomplete(_) | Pass::IdsProtocol(_) | Pass::Split(_)
            ) {
            if self.night_end.is_some_and(|end| worker.now() >= end)
              || night.is_some_and(|end| end <= budget_end && Instant::now() >= end)
            {
              Pass::Cutoff {
                reason: "night_end",
                attempted: true,
              }
            } else if Instant::now() >= budget_end {
              Pass::Cutoff {
                reason: "scan_budget",
                attempted: true,
              }
            } else {
              pass
            }
          } else {
            pass
          };
          self.log_check(window, kind, &pass, started.elapsed());
          break pass;
        }
      }
      thread::sleep(POLL);
    };
    if self.is_monthly() && completes_monthly_window(&result) {
      self.completed_window(window, kind);
    } else if self.is_monthly() {
      self.monthly_next = worker.now() + options.monthly_window_interval_seconds;
    }
    result
  }

  fn completed_window(&mut self, window: Window, kind: u16) {
    let now = self.worker.now();
    self.monthly_next = now
      + self
        .worker
        .runtime
        .0
        .options
        .monthly_window_interval_seconds;
    tracing::info!(
      phase = "monthly_window_completed",
      run = self.run,
      source = self.worker.name(),
      now,
      since = window.since,
      until = window.until,
      kind
    );
  }

  fn log_check(&self, window: Window, kind: u16, pass: &Pass, total: Duration) {
    let check = &self.check;
    let ms = |duration: Duration| duration.as_millis() as u64;
    tracing::info!(
      phase = "window_checked",
      run = self.run,
      source = self.worker.name(),
      trigger = self.trigger,
      kind,
      since = window.since,
      until = window.until,
      result = pass.label(),
      total_ms = ms(total),
      count_ms = ms(check.count),
      snapshot_ms = ms(check.snapshot),
      local = check.local,
      neg_ms = ms(check.neg),
      missing = check.missing,
      extra = check.extra,
      reloaded = check.reloaded,
      fetched = check.fetched,
      resolve_ms = ms(check.resolve),
      fetch_ms = ms(
        check
          .fetch
          .or_else(|| check.fetch_started.map(|started| started.elapsed()))
          .unwrap_or_default()
      )
    );
  }

  fn is_monthly(&self) -> bool {
    matches!(self.trigger, "monthly" | "monthly_approval")
  }

  fn query_window(&mut self, window: Window, kind: u16, relay: &Relay) -> Pass {
    let worker = self.worker;
    let options = &worker.runtime.0.options;
    let started = Instant::now();
    let count = relay.count(window, kind);
    self.check.count = started.elapsed();
    if relay.scan_expired() {
      return Pass::Incomplete("scan_budget");
    }
    match count {
      Ok(count) if count.limited == Some(true) || count.approximate == Some(true) => {
        return Pass::Split("count_limited");
      }
      Ok(count) if count.count > options.count_threshold => {
        return Pass::Split("count_threshold");
      }
      Ok(_) => (),
      Err(QueryError::Shutdown) => return Pass::Incomplete("shutdown"),
      Err(QueryError::Timeout) => return Pass::Split("count_timeout"),
      Err(_) => return Pass::Incomplete("count_failed"),
    }
    if self.is_monthly() {
      tracing::info!(
        phase = "monthly_window_started",
        run = self.run,
        source = worker.name(),
        now = worker.now(),
        since = window.since,
        until = window.until,
        kind
      );
    }
    let basis_at = worker.now();
    let started = Instant::now();
    let snapshot = worker.snapshot_before(window, Some(kind), Some(options.max_neg_events), relay);
    self.check.snapshot = started.elapsed();
    let Ok(snapshot) = snapshot else {
      return Pass::Incomplete("snapshot");
    };
    // Over the limit the writer stops one row past it and sends no rows.
    self.check.local = if snapshot.over_limit {
      options.max_neg_events + 1
    } else {
      snapshot.items.len()
    };
    if self.check.local > options.max_neg_events {
      Pass::Split("local_limit")
    } else {
      self.negotiate(window, kind, snapshot, basis_at, relay)
    }
  }

  fn negotiate(
    &mut self,
    window: Window,
    kind: u16,
    snapshot: ReconcileSnapshot,
    basis_at: u64,
    relay: &Relay,
  ) -> Pass {
    if relay.scan_expired() {
      return Pass::Incomplete("scan_budget");
    }
    let worker = self.worker;
    let max_events = worker.runtime.0.options.max_neg_events;
    let started = Instant::now();
    let difference = relay.negotiate(window, kind, &snapshot.items, max_events);
    self.check.neg = started.elapsed();
    let difference = match difference {
      Ok(difference) => difference,
      Err(QueryError::Capacity) => return Pass::Split("neg_capacity"),
      Err(QueryError::Timeout) => return Pass::Split("neg_timeout"),
      Err(error) => return Pass::Incomplete(neg_reason(error)),
    };
    self.check.missing = difference.missing.len();
    self.check.extra = difference.extra.len();
    let resolving = Instant::now();
    let resolved =
      worker.resolve_before(difference.missing.iter().copied().collect(), false, relay);
    self.check.resolve = resolving.elapsed();
    let Ok(Resolution {
      known, excluded, ..
    }) = resolved
    else {
      return Pass::Incomplete("snapshot");
    };
    self.check.reloaded = known.len();
    let fetching = Instant::now();
    self.check.fetch_started = Some(fetching);
    let mut needed = difference.missing;
    for id in &known {
      needed.remove(id);
    }
    for (id, _) in &excluded {
      needed.remove(id);
    }
    // An ID the live lane already failed to decode is not a live gap: it is
    // still fetched by exact ID below, so a valid result is ingested and a
    // malformed one is recorded, but it does not ask for a reconnect.
    let live_gap = !known.is_empty() || needed.iter().any(|id| !worker.live_hinted(id));
    if self.trigger == "hourly" && live_gap {
      tracing::debug!(
        phase = "watchdog_checked",
        source = worker.name(),
        trigger = "hourly",
        now = worker.now(),
        eligible_gap = true
      );
      worker.stalled("hourly");
      return Pass::Stalled;
    }
    self.missing += needed.len() + known.len();
    self.extra += difference.extra.len();
    self.count_excluded(&excluded);
    self.publish_metrics();

    let acquired = worker.now();
    let via = if matches!(self.trigger, "initial" | "reconnect" | "bootstrap") {
      Via::Catchup
    } else {
      Via::Reconcile
    };
    for chunk in known.chunks(IDS_PER_REQUEST) {
      if relay.scan_expired() {
        return Pass::Incomplete("scan_budget");
      }
      let Ok(resolved) = worker.resolve_before(chunk.to_vec(), true, relay) else {
        return Pass::Incomplete("snapshot");
      };
      self.count_excluded(&resolved.excluded);
      let skip: BTreeSet<_> = resolved
        .excluded
        .into_iter()
        .map(|(id, _)| id)
        .chain(resolved.known)
        .collect();
      for &id in chunk {
        if !skip.contains(&id) {
          // Another commit removed this local original. It was
          // present in the remote diff, so fetch it by ID below.
          needed.insert(id);
        }
      }
      self.missing -= skip.len();
      for event in resolved.originals {
        if relay.scan_expired() {
          return Pass::Incomplete("scan_budget");
        }
        if let Err(error) = check_event_window(
          kind,
          window,
          event.kind,
          event.created_at,
          IdsDetail::LocalWindow,
        ) {
          return Pass::IdsProtocol(error);
        }
        if worker.emit_with(relay, event, acquired, via).is_err() {
          return Pass::Incomplete("writer");
        }
      }
    }
    let list: Vec<_> = needed.iter().copied().collect();
    // A full response to an exact-ID request completes that batch. The
    // outstanding IDs determine whether the window can confirm absence.
    for chunk in list.chunks(relay.fetch_limit()) {
      if relay.scan_expired() {
        return Pass::Incomplete("scan_budget");
      }
      let response = match relay.fetch_positive(chunk) {
        Ok(response) => response,
        Err(error) => return ids_failure(IdsStage::PositiveFetch, error),
      };
      for event in response.events {
        if relay.scan_expired() {
          return Pass::Incomplete("scan_budget");
        }
        if let Err(error) = check_event_window(
          kind,
          window,
          event.kind,
          event.created_at,
          IdsDetail::FetchedWindow,
        ) {
          return Pass::IdsProtocol(error);
        }
        needed.remove(&event.id);
        self.check.fetched += 1;
        if worker.emit_exact(relay, event, acquired, via).is_err() {
          return Pass::Incomplete("writer");
        }
      }
      // An undecodable event the relay was asked for is resolved on its own:
      // recorded and counted, never absent and never applied.
      for id in &response.malformed {
        needed.remove(id);
      }
      if worker
        .record_malformed(response.malformed.into_iter().collect(), relay)
        .is_err()
      {
        return Pass::Incomplete("writer");
      }
    }
    if !needed.is_empty() {
      return Pass::Incomplete("ids_missing");
    }
    let flushed = worker.flush_before(relay);
    self.check.fetch = Some(fetching.elapsed());
    if flushed.is_err() {
      return Pass::Incomplete("writer");
    }
    if let Ok(resolved) = worker.resolve_before(list.clone(), false, relay) {
      self.count_excluded(&resolved.excluded);
    }
    self.missing -= list.len();

    let absent = match worker.confirm_before(&difference.extra, relay) {
      Ok(absent) => absent,
      Err(QueryError::Unconfirmed)
        if self.trigger == "bootstrap" && kind == 5 && !relay.scan_expired() =>
      {
        return Pass::RetainedExtra;
      }
      Err(error) => return ids_failure(IdsStage::AbsenceConfirmation, error),
    };
    if relay.scan_expired() {
      return Pass::Incomplete("scan_budget");
    }
    let ceiling = snapshot.items.len().div_ceil(100).max(10);
    if absent.len() > ceiling {
      self.extra -= difference.extra.len();
      let pending = PendingRemoval {
        control: worker.removal(
          window,
          kind,
          snapshot.basis,
          snapshot.max_seq,
          basis_at,
          absent.into_iter().collect(),
        ),
        trigger: self.trigger,
        manifest: None,
        expires: worker.now() + 7 * DAY,
        kind,
      };
      if self.is_monthly() {
        return Pass::Deferred(Box::new(pending), ceiling);
      }
      self.defer_removal(window, pending, ceiling);
      return Pass::Done;
    }
    if !absent.is_empty()
      && worker
        .send_before(
          SourceMessage::Control(worker.removal(
            window,
            kind,
            snapshot.basis,
            snapshot.max_seq,
            basis_at,
            absent.into_iter().collect(),
          )),
          relay,
        )
        .is_err()
    {
      return Pass::Incomplete("writer");
    }
    self.extra -= difference.extra.len();
    Pass::Done
  }

  fn defer_removal(&mut self, window: Window, mut pending: PendingRemoval, ceiling: usize) {
    let worker = self.worker;
    let candidates = pending.ids().len();
    self.deferred += candidates;
    self.deferred_windows.push((pending.kind, window));
    pending.manifest = worker
      .write_manifest(self.run, window, pending.kind, pending.ids())
      .ok();
    if pending.manifest.is_none() {
      tracing::warn!(
        phase = "removal_manifest_unavailable",
        run = self.run,
        source = worker.name(),
      );
    }
    tracing::warn!(
      phase = "removal_deferred",
      run = self.run,
      source = worker.name(),
      since = window.since,
      until = window.until,
      ceiling,
      candidates
    );
    worker.runtime.defer(self.run, pending);
  }

  fn count_excluded(&mut self, excluded: &[(EventId, argus_proto::SkipReason)]) {
    for (_, reason) in excluded {
      *self.excluded.entry(reason.label()).or_default() += 1;
    }
  }

  fn publish_metrics(&self) {
    let worker = self.worker;
    let metrics = &worker.runtime.0.metrics;
    let source = worker.name();
    metrics
      .reconcile_excluded
      .with_label_values(&[source])
      .set(self.excluded.values().sum::<usize>() as i64);
    metrics
      .reconcile_extra
      .with_label_values(&[source])
      .set(self.extra as i64);
    metrics
      .reconcile_missing
      .with_label_values(&[source])
      .set(self.missing as i64);
    for (direction, value) in [("missing", self.missing), ("extra", self.extra)] {
      metrics
        .sync_diff
        .with_label_values(&[source, self.trigger, direction])
        .set(value as i64);
    }
    for reason in [
      "future",
      "size",
      "kind",
      "denied",
      "other",
      "expired",
      "tombstoned",
      "replaced",
      "invalid_id",
      "invalid_signature",
      "malformed",
    ] {
      metrics
        .sync_excluded
        .with_label_values(&[source, self.trigger, reason])
        .set(self.excluded.get(reason).copied().unwrap_or(0) as i64);
    }
    worker.runtime.pending_metrics(&worker.source.relay.id);
    worker.runtime.dirty();
  }
}

impl Runtime {
  pub(super) fn clear_stale_manifests(&self) -> Result<()> {
    let directory = self.0.root.join("reconcile-pending");
    let entries = match fs::read_dir(directory) {
      Ok(entries) => entries,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
      Err(error) => return Err(error.into()),
    };
    for entry in entries {
      let entry = entry?;
      let path = entry.path();
      if entry.file_type()?.is_file()
        && path.extension().is_some_and(|suffix| suffix == "json")
        && path
          .file_stem()
          .and_then(|stem| stem.to_str())
          .is_some_and(|stem| {
            let parts: Vec<_> = stem.split('-').collect();
            matches!(parts.len(), 4 | 5) && parts.iter().all(|part| part.parse::<u64>().is_ok())
          })
      {
        fs::remove_file(path)?;
      }
    }
    Ok(())
  }

  fn defer(&self, run: u64, pending: PendingRemoval) {
    let source = pending.control.source_id.clone();
    {
      let mut queue = self.0.deferred.lock().unwrap();
      queue.retain(|_, records| {
        records.retain(|previous| {
          let replace = previous.kind == pending.kind
            && previous.control.source_id == source
            && previous.ids() == pending.ids();
          if replace {
            previous.unlink();
          }
          !replace
        });
        !records.is_empty()
      });
      queue.entry(run).or_default().push(pending);
      let mut windows = 0;
      let mut candidates = 0;
      queue.retain(|_, records| {
        records.retain(|previous| {
          if previous.control.source_id != source {
            return true;
          }
          windows += 1;
          candidates += previous.ids().len();
          let keep = windows <= 128 && candidates <= 500_000;
          if !keep {
            previous.unlink();
          }
          keep
        });
        !records.is_empty()
      });
    }
    self.pending_metrics(&source);
  }

  pub(super) fn prune_pending(&self) {
    let now = self.now();
    let mut affected = BTreeSet::new();
    self.0.deferred.lock().unwrap().retain(|_, records| {
      records.retain(|pending| {
        if pending.expires > now {
          return true;
        }
        pending.unlink();
        affected.insert(pending.control.source_id.clone());
        false
      });
      !records.is_empty()
    });
    for source in affected {
      self.pending_metrics(&source);
    }
  }

  fn pending_metrics(&self, source: &SourceId) {
    let queue = self.0.deferred.lock().unwrap();
    let mut counts = BTreeMap::new();
    for pending in queue
      .values()
      .flatten()
      .filter(|pending| &pending.control.source_id == source)
    {
      *counts.entry(pending.trigger).or_insert(0i64) += pending.ids().len() as i64;
    }
    self
      .0
      .metrics
      .reconcile_deferred
      .with_label_values(&[source.expose()])
      .set(counts.values().sum());
    for trigger in [
      "initial",
      "reconnect",
      "manual",
      "hourly",
      "daily",
      "monthly",
      "bootstrap",
    ] {
      self
        .0
        .metrics
        .sync_delete_held
        .with_label_values(&[source.expose(), trigger])
        .set(counts.get(trigger).copied().unwrap_or(0));
    }
    self.dirty();
  }

  pub(super) fn poll_approvals(&self, output: &SourceSender) {
    let Ok(_scan) = self.0.approval_scan.try_lock() else {
      return;
    };
    let Ok(entries) = fs::read_dir(self.0.root.join("reconcile-approvals")) else {
      return;
    };
    for entry in entries.flatten() {
      if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
        continue;
      }
      let path = entry.path();
      if path.extension().is_none_or(|ext| ext != "json") {
        continue;
      }
      let Some(run) = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse::<u64>().ok())
      else {
        continue;
      };
      let approval = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Approval>(&bytes).ok(),
        Err(_) => {
          tracing::warn!(phase = "approval_unreadable", run);
          continue;
        }
      };
      if fs::remove_file(&path).is_err() {
        continue;
      }
      let pending = approval.as_ref().and_then(|approval| {
                if approval.run != run || approval.ids.is_empty() || !self.0.sources.contains_key(&approval.source) {
                    return None;
                }
                let mut deferred = self.0.deferred.lock().unwrap();
                let entries = deferred.get_mut(&run)?;
                let index = entries.iter().position(|pending| {
                    let control = &pending.control;
                    pending.expires > self.now() && control.source_id == approval.source
                        && matches!(&control.action,
                        SourceAction::Reconcile { window, absent, .. } if
                            window.since == approval.since && window.until == approval.until &&
                            approval.ids.len() == absent.len() && absent.iter().all(|id| approval.ids.contains(id)))
                })?;
                let pending = entries.swap_remove(index);
                if entries.is_empty() {
                    deferred.remove(&run);
                }
                if let Some(item) = pending.monthly_window() {
                    self.0.applying_monthly.lock().unwrap().push((approval.source.clone(), item));
                }
                Some(pending)
            });
      let Some((approval, pending)) = approval.zip(pending) else {
        tracing::warn!(phase = "approval_rejected", run);
        continue;
      };
      let Some(source) = self.0.sources.get(&approval.source) else {
        continue;
      };
      let worker = Worker {
        runtime: self.clone(),
        source: source.clone(),
        output: output.clone(),
      };
      thread::spawn(move || {
        let item = pending.monthly_window();
        let result = worker.apply_approval(run, pending, approval.ids);
        if let Some(item) = item {
          let key = (approval.source, item);
          let mut applying = worker.runtime.0.applying_monthly.lock().unwrap();
          let index = applying.iter().position(|entry| *entry == key).unwrap();
          applying.swap_remove(index);
        }
        match result {
          Ok(generation) => {
            if let Some(item) = item {
              worker.retire_monthly_approval(run, item, generation);
            }
            tracing::info!(phase = "approval_applied", run, generation);
          }
          Err(_) => tracing::warn!(phase = "approval_rejected", run),
        }
      });
    }
  }
}

impl Worker {
  pub(super) fn has_pending_monthly(&self, item: monthly::TaskWindow) -> bool {
    let deferred = self.runtime.0.deferred.lock().unwrap();
    deferred.values().flatten().any(|pending| {
      pending.control.source_id == self.source.relay.id && pending.monthly_window() == Some(item)
    }) || self
      .runtime
      .0
      .applying_monthly
      .lock()
      .unwrap()
      .iter()
      .any(|(source, window)| *source == self.source.relay.id && *window == item)
  }

  fn write_manifest(
    &self,
    run: u64,
    window: Window,
    kind: u16,
    ids: &[EventId],
  ) -> Result<PathBuf> {
    let directory = self.runtime.0.root.join("reconcile-pending");
    fs::create_dir_all(&directory)?;
    let destination = directory.join(format!(
      "{run}-{kind}-{}-{}-{}.json",
      window.since,
      window.until,
      self.runtime.allocate_run()
    ));
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    let manifest = Approval {
      run,
      source: self.source.relay.id.clone(),
      since: window.since,
      until: window.until,
      ids: ids.iter().copied().collect(),
    };
    serde_json::to_writer(file.as_file_mut(), &manifest)?;
    file.as_file().sync_all()?;
    file.persist(&destination).map_err(|error| error.error)?;
    Ok(destination)
  }

  fn apply_approval(
    &self,
    run: u64,
    pending: PendingRemoval,
    ids: BTreeSet<EventId>,
  ) -> Result<u64> {
    let absent = match self.confirm_before(&ids, &self.source.relay) {
      Ok(absent) => absent,
      Err(error) => {
        self.runtime.defer(run, pending);
        return Err(error.into());
      }
    };
    let SourceAction::Reconcile {
      window,
      basis,
      max_seq,
      basis_at,
      ..
    } = pending.control.action
    else {
      unreachable!();
    };
    self.send(SourceMessage::Control(self.removal(
      window,
      pending.kind,
      basis,
      max_seq,
      basis_at,
      absent.into_iter().collect(),
    )))?;
    self.runtime.pending_metrics(&self.source.relay.id);
    let generation = self.flush()?;
    if let Some(manifest) = pending.manifest {
      let _ = fs::remove_file(manifest);
    }
    Ok(generation)
  }
}

/// Whether a window is part of the startup kind 5 history scan.
fn history_scan(trigger: &str, kind: u16) -> bool {
  trigger == "bootstrap" && kind == 5
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::{BufRead, BufReader, Seek};

  #[test]
  fn only_the_startup_kind_5_scan_is_the_history_scan() {
    assert!(history_scan("bootstrap", 5));
    assert!(!history_scan("bootstrap", 1));
    for trigger in [
      "initial",
      "reconnect",
      "manual",
      "hourly",
      "daily",
      "monthly",
    ] {
      assert!(!history_scan(trigger, 5), "{trigger}");
    }
    assert!(!history_scan("monthly_approval", 5));
  }

  fn failures() -> Vec<Pass> {
    vec![
      Pass::Split("count_timeout"),
      Pass::Split("neg_timeout"),
      Pass::Split("neg_capacity"),
      Pass::Split("count_threshold"),
      Pass::Incomplete("writer"),
      Pass::Incomplete("snapshot"),
      Pass::Incomplete("neg_disconnected"),
      Pass::Incomplete("shutdown"),
      ids_failure(
        IdsStage::AbsenceConfirmation,
        QueryError::Protocol(ProtocolDetail::Other),
      ),
    ]
  }

  #[test]
  // Whatever a step returned when it ended because of a stop request, the window is only
  // stopped: never a split to remember, a cutoff, or a protocol failure to count.
  fn a_step_ended_by_a_stop_is_only_a_shutdown() {
    for pass in failures() {
      let label = pass.label();
      assert!(
        matches!(after_stop(pass, true), Pass::Incomplete("shutdown")),
        "{label}"
      );
    }
    for pass in failures() {
      let label = pass.label();
      assert_eq!(after_stop(pass, false).label(), label);
    }
    // Finished work is still finished.
    assert!(matches!(after_stop(Pass::Done, true), Pass::Done));
    assert!(matches!(
      after_stop(Pass::RetainedExtra, true),
      Pass::RetainedExtra
    ));
  }

  #[test]
  // A monthly window ended by a stop is not logged as completed: the next start checks it again.
  fn a_stopped_monthly_window_is_not_completed() {
    assert!(!completes_monthly_window(&after_stop(
      Pass::Incomplete("writer"),
      true
    )));
    assert!(!completes_monthly_window(&Pass::Incomplete("shutdown")));
    for reason in [
      "count_threshold",
      "count_limited",
      "count_timeout",
      "neg_timeout",
    ] {
      assert!(!completes_monthly_window(&Pass::Split(reason)), "{reason}");
    }
    assert!(!completes_monthly_window(&Pass::Cutoff {
      reason: "night_end",
      attempted: true
    }));
    // Unchanged: an attempted window moves the monthly cycle on, finished or not.
    assert!(completes_monthly_window(&Pass::Done));
    assert!(completes_monthly_window(&Pass::Incomplete("writer")));
    assert!(completes_monthly_window(&Pass::Cutoff {
      reason: "scan_budget",
      attempted: true
    }));
  }

  fn window_key() -> WindowKey {
    WindowKey {
      trigger: "bootstrap",
      kind: 5,
      since: 10,
      until: 20,
    }
  }

  #[test]
  fn ids_protocol_details_are_counted_and_logs_use_only_fixed_fields() {
    let metrics = Metrics::new(["source-a".into()], []).unwrap();
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
      .json()
      .without_time()
      .with_target(false)
      .with_writer(log.try_clone().unwrap())
      .finish();
    let key = window_key();
    let window = Window {
      since: key.since,
      until: key.until,
    };
    let details = [
      (ProtocolDetail::WireType, "wire_type"),
      (ProtocolDetail::WireDecode, "wire_decode"),
      (ProtocolDetail::ResponseFilter, "response_filter"),
      (ProtocolDetail::Other, "protocol_other"),
    ];
    let mut expected = Vec::new();
    tracing::subscriber::with_default(subscriber, || {
      for (stage, label) in [
        (IdsStage::PositiveFetch, "positive_fetch"),
        (IdsStage::AbsenceConfirmation, "absence_confirmation"),
      ] {
        for (detail, description) in details {
          let Pass::IdsProtocol(protocol) = ids_failure(stage, QueryError::Protocol(detail)) else {
            panic!("expected a classified protocol outcome");
          };
          expected.push((label, description));
          record_incomplete(
            &metrics,
            "source-a",
            key,
            1,
            IncompleteAttempt {
              reason: "ids_protocol",
              protocol: Some(protocol),
              consecutive_failures: 1,
              attempted: true,
            },
          );
        }
      }
      assert!(check_event_window(5, window, 5, window.until, IdsDetail::FetchedWindow).is_ok());
      for (result, label) in [
        (
          check_event_window(5, window, 1, 10, IdsDetail::LocalWindow),
          "local_window",
        ),
        (
          check_event_window(5, window, 5, 21, IdsDetail::FetchedWindow),
          "fetched_window",
        ),
      ] {
        let Err(protocol) = result else {
          panic!("expected a window mismatch")
        };
        expected.push(("positive_fetch", label));
        record_incomplete(
          &metrics,
          "source-a",
          key,
          1,
          IncompleteAttempt {
            reason: "ids_protocol",
            protocol: Some(protocol),
            consecutive_failures: 1,
            attempted: true,
          },
        );
      }
    });

    let allowed: BTreeSet<_> = [
      "phase",
      "run",
      "source",
      "reason",
      "since",
      "until",
      "kind",
      "ids_stage",
      "ids_detail",
      "consecutive_failures",
    ]
    .into();
    log.rewind().unwrap();
    let rows: Vec<serde_json::Value> = BufReader::new(log)
      .lines()
      .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
      .collect();
    assert_eq!(rows.len(), expected.len());
    for (row, (stage, detail)) in rows.iter().zip(&expected) {
      let fields = row["fields"].as_object().unwrap();
      assert_eq!(
        fields.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        allowed
      );
      assert_eq!(fields["phase"], "window_incomplete");
      assert_eq!(fields["reason"], "ids_protocol");
      assert_eq!(fields["ids_stage"], *stage);
      assert_eq!(fields["ids_detail"], *detail);
      assert_eq!(fields["consecutive_failures"], 1);
      assert_eq!(
        metrics
          .sync_ids_protocol_total
          .with_label_values(&["source-a", stage, detail])
          .get(),
        1
      );
    }
    assert_eq!(
      metrics
        .sync_incomplete_total
        .with_label_values(&["source-a", "ids_protocol"])
        .get(),
      10
    );
    assert!(matches!(
      ids_failure(IdsStage::PositiveFetch, QueryError::Capacity),
      Pass::Incomplete("ids_limit")
    ));
    assert!(matches!(
      ids_failure(IdsStage::AbsenceConfirmation, QueryError::Unconfirmed),
      Pass::Incomplete("ids_unconfirmed")
    ));
  }

  #[test]
  fn window_retries_are_counted_without_window_labels() {
    // The first caller of record_incomplete can set the process-wide callsite
    // interest from its thread-local subscriber. Keep this caller scoped too
    // so it cannot cache `never` before the parallel log-capture test runs.
    let _subscriber = tracing::subscriber::set_default(
      tracing_subscriber::fmt()
        .with_writer(std::io::sink)
        .finish(),
    );
    let metrics = Metrics::new(["source-a".into()], []).unwrap();
    let mut tracked = IncompleteWindows::default();
    let key = window_key();
    let other = WindowKey { since: 11, ..key };
    for (run, key, attempted, expected) in [
      (1, key, true, 1),
      (2, key, false, 1),
      (3, other, true, 1),
      (3, key, true, 2),
      (4, key, false, 2),
      (5, key, true, 3),
    ] {
      let consecutive_failures = tracked.count(key, run, attempted);
      assert_eq!(consecutive_failures, expected);
      record_incomplete(
        &metrics,
        "source-a",
        key,
        run,
        IncompleteAttempt {
          reason: "scan_budget",
          protocol: None,
          consecutive_failures,
          attempted,
        },
      );
    }
    tracked.clear(key);
    assert_eq!(tracked.count(key, 6, true), 1);
    assert_eq!(tracked.count(other, 6, true), 2);
    assert!(
      metrics
        .encode()
        .unwrap()
        .lines()
        .any(|line| line == r#"argus_sync_incomplete_retries_total{source="source-a"} 2"#)
    );
  }
}
