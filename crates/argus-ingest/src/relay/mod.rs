use std::{
  collections::{BTreeMap, BTreeSet},
  fs,
  path::PathBuf,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
  },
  thread,
  time::Duration,
};

use anyhow::{Result, anyhow};
use argus_artemis::{
  SourceMessage, SourceSender,
  relay::{Connection, IDS_PER_REQUEST, Incoming, QueryError, RateLimits, Relay},
};
use argus_nostr::{Event, EventId, RelayMessage, Sensitive};
use argus_obs::{Config, MalformedStage, Metrics, SourceTransport};
use argus_proto::{
  Basis, ReconcileRequest, ReconcileSnapshot, Resolution, SourceAction, SourceControl, SourceId,
  SourcedEvent, SpoolPosition, Version, Via, Window,
};
use serde::Deserialize;
use tokio::sync::oneshot;

#[cfg(debug_assertions)]
mod control;
mod hints;
mod monthly;
mod reactions;
mod reconcile;
mod staging;
mod startup;
mod vanish;
mod walk;

use hints::LiveHints;
use startup::{LIVE_ID, Prepared, StartupBarrier};

use reconcile::{IncompleteWindows, PendingRemoval};

const DAY: u64 = 86_400;
const POLL: Duration = Duration::from_millis(25);

#[derive(Deserialize)]
#[serde(default)]
struct Options {
  initial_unix_seconds: Option<u64>,
  count_threshold: u64,
  max_neg_events: usize,
  query_timeout_seconds: u64,
  recovery_deadline_seconds: u64,
  monthly_period_days: u64,
  monthly_night_utc: Option<[u64; 2]>,
  monthly_window_interval_seconds: u64,
  max_window_splits: usize,
  monthly_scan_budget_millis: Option<u64>,
  /// Local rows per window of the re-check of a walked kind 5 range (walk.rs).
  recheck_rows: usize,
  #[cfg(debug_assertions)]
  monthly_dns_gate: Option<PathBuf>,
  /// How often the newest requests to vanish are read (vanish.rs).
  vanish_poll_seconds: u64,
  /// How often new reactions are read, and the pause between two pages of past ones (reactions.rs).
  reactions_poll_seconds: u64,
  reactions_past_page_millis: u64,
  startup_source_bytes: u64,
  startup_total_bytes: u64,
}
impl Default for Options {
  fn default() -> Self {
    Self {
      initial_unix_seconds: None,
      count_threshold: 250_000,
      max_neg_events: 500_000,
      query_timeout_seconds: 15,
      recovery_deadline_seconds: 3600,
      monthly_period_days: 30,
      monthly_night_utc: None,
      monthly_window_interval_seconds: 60,
      max_window_splits: argus_artemis::relay::MAX_WINDOW_SPLITS,
      monthly_scan_budget_millis: None,
      recheck_rows: walk::RECHECK_ROWS,
      #[cfg(debug_assertions)]
      monthly_dns_gate: None,
      vanish_poll_seconds: vanish::POLL_SECONDS,
      reactions_poll_seconds: reactions::POLL_SECONDS,
      reactions_past_page_millis: reactions::PAST_PAGE_MILLIS,
      startup_source_bytes: 64 * 1024 * 1024,
      startup_total_bytes: 256 * 1024 * 1024,
    }
  }
}

struct Clock {
  manual: Option<AtomicU64>,
  calendar: AtomicU64,
  logical_heartbeat: AtomicU64,
}
impl Clock {
  fn now(&self) -> u64 {
    self
      .manual
      .as_ref()
      .map_or_else(super::unix_time, |n| n.load(Ordering::Acquire))
      + self.calendar.load(Ordering::Acquire)
  }

  fn heartbeat(&self) -> u64 {
    self.manual.as_ref().map_or_else(super::unix_time, |_| {
      self.logical_heartbeat.load(Ordering::Acquire)
    })
  }
}

struct Source {
  relay: Relay,
  route: String,
  staging: Mutex<Option<staging::Queue>>,
  negentropy: bool,
  window: u64,
  // A stall detected by the scheduled scan asks the live worker to reconnect.
  reconnect: AtomicBool,
  connected: AtomicBool,
  ready: AtomicBool,
  connection: AtomicU64,
  reconcile_gate: Mutex<()>,
  incomplete_windows: Mutex<IncompleteWindows>,
  schedule: Mutex<Schedule>,
  // IDs of live or startup frames dropped as malformed, and claimed IDs of copies the judge
  // rejected without a durable record: a bounded, expiring, in-memory hint for the hourly
  // pass and the watchdog only. `live_malformed_total` counts the malformed frames seen.
  live_hints: Mutex<LiveHints>,
  live_malformed_total: AtomicU64,
}

struct Schedule {
  hourly_at: u64,
  daily_at: u64,
  monthly_at: u64,
  monthly_after: u64,
  monthly_generation: u64,
  monthly_run: Option<u64>,
  monthly_turn: bool,
  approved_in_run: Vec<monthly::TaskWindow>,
  monthly: Option<monthly::Cycle>,
  monthly_approvals: Vec<monthly::TaskWindow>,
  recheck: Vec<monthly::TaskWindow>,
  recheck_turn: bool,
  recovery: Option<Recovery>,
  recovery_running: bool,
  active: bool,
}

#[derive(Clone)]
struct Recovery {
  run: u64,
  trigger: &'static str,
  window: Window,
  deadline: u64,
  retry_at: u64,
  connection: u64,
  pending: Option<Vec<(u16, Window)>>,
}

#[derive(Clone)]
pub(crate) struct Runtime(Arc<Shared>);

struct Shared {
  root: PathBuf,
  clock: Arc<Clock>,
  metrics: Arc<Metrics>,
  options: Options,
  monthly_night_utc: [u64; 2],
  staging_batch_events: usize,
  reads_vanish: bool,
  reads_reactions: bool,
  sources: BTreeMap<SourceId, Arc<Source>>,
  next_run: AtomicU64,
  held_writer: AtomicBool,
  bootstrapped: Arc<AtomicBool>,
  staging_pending: AtomicUsize,
  startup_failed: AtomicBool,
  staging: Mutex<staging::Staging>,
  store: std::sync::OnceLock<String>,
  held_approvals: AtomicBool,
  approval_scan: Mutex<()>,
  dirty_metrics: Arc<AtomicBool>,
  deferred: Mutex<BTreeMap<u64, Vec<PendingRemoval>>>,
  applying_monthly: Mutex<Vec<(SourceId, monthly::TaskWindow)>>,
  deadlines: Mutex<BTreeMap<u64, u64>>,
}

/// The higher bootstrap request rate applies only to the startup kind 5
/// history scan, only while that scan is still pending (the startup fence is
/// not open yet), and only inside the night window.
fn bootstrap_rate_applies(bootstrap_pending: bool, now: u64, night: [u64; 2]) -> bool {
  bootstrap_pending && monthly::night_end(now, night).is_some()
}

fn request_limits(
  source: &argus_obs::SourceConfig,
  metrics: &Arc<Metrics>,
  clock: &Arc<Clock>,
  bootstrapped: &Arc<AtomicBool>,
  dirty_metrics: &Arc<AtomicBool>,
  night: [u64; 2],
) -> RateLimits {
  let normal = source.requests_per_second();
  let gauge = metrics
    .artemis_source_request_rate
    .with_label_values(&[source.id.expose()]);
  gauge.set(i64::from(normal));
  let limits = RateLimits::new(
    source.events_per_second.map_or(1000, |rate| rate.get()),
    normal,
  )
  .with_history_events(source.history_events_per_second());
  let Some(boost) = source.bootstrap_requests_per_second else {
    return limits;
  };
  let boost = boost.get();
  let name = source.id.expose().clone();
  let (clock, bootstrapped, dirty_metrics) = (
    Arc::clone(clock),
    Arc::clone(bootstrapped),
    Arc::clone(dirty_metrics),
  );
  let fence = Arc::clone(&bootstrapped);
  limits.with_boost(
    boost,
    move || bootstrap_rate_applies(!fence.load(Ordering::Acquire), clock.now(), night),
    move |boosted| {
      let rate = if boosted { boost } else { normal };
      gauge.set(i64::from(rate));
      dirty_metrics.store(true, Ordering::Release);
      tracing::info!(
        phase = "request_rate_switched",
        source = name,
        requests_per_second = rate,
        bootstrap_boost = boosted,
        bootstrap_pending = !bootstrapped.load(Ordering::Acquire),
      );
    },
  )
}

impl Runtime {
  pub fn new(config: &Config, metrics: Arc<Metrics>) -> Self {
    let options = Options::default();
    #[cfg(debug_assertions)]
    let options = if std::env::var_os("ARGUS_TEST_RELAY_CONTROL").is_some() {
      std::env::var("ARGUS_TEST_RELAY_OPTIONS")
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
    } else {
      options
    };
    let manual = cfg!(debug_assertions) && std::env::var_os("ARGUS_TEST_RELAY_CONTROL").is_some();
    let clock = Arc::new(Clock {
      manual: manual.then(|| {
        AtomicU64::new(
          options
            .initial_unix_seconds
            .unwrap_or_else(super::unix_time),
        )
      }),
      calendar: AtomicU64::new(0),
      logical_heartbeat: AtomicU64::new(0),
    });
    let bootstrapped = Arc::new(AtomicBool::new(false));
    let dirty_metrics = Arc::new(AtomicBool::new(false));
    let monthly_night_utc = options
      .monthly_night_utc
      .unwrap_or(config.monthly_night_utc);
    let sources = config
      .sources
      .iter()
      .filter_map(|config_source| {
        let SourceTransport::Relay { url } = &config_source.transport else {
          return None;
        };
        let id = config_source.id.clone();
        let mut kinds = config_source.kinds.clone();
        if kinds.is_empty() {
          kinds.extend(argus_rules::INDEXED_KINDS);
        }
        kinds.retain(|kind| *kind != 5);
        kinds.sort_unstable();
        kinds.dedup();
        kinds.insert(0, 5);
        let rate_limited = metrics
          .artemis_source_rate_limited_total
          .with_label_values(&[id.expose()]);
        let relay = Relay {
          id: id.clone(),
          url: url::Url::parse(url.expose()).expect("validated source URL"),
          kinds,
          input_bytes: config.absolute_input_bytes,
          neg_control_bytes: config.neg_control_bytes.get(),
          req_limit: config_source.req_limit.map(|n| n.get()),
          limits: request_limits(
            config_source,
            &metrics,
            &clock,
            &bootstrapped,
            &dirty_metrics,
            monthly_night_utc,
          )
          .on_limit(move || rate_limited.inc())
          .stop_on(argus_obs::shutdown::requested),
          clock: {
            let clock = Arc::clone(&clock);
            Arc::new(move || clock.heartbeat())
          },
          timeout: options.query_timeout_seconds.max(1),
          scan_deadline: None,
          scan_calendar: None,
          scan_run: None,
          #[cfg(debug_assertions)]
          monthly_dns_gate: options.monthly_dns_gate.clone(),
        };
        let now = clock.now();
        let route = staging::identity([id.expose(), url.expose()]);
        Some((
          id,
          Arc::new(Source {
            relay,
            route,
            staging: Mutex::default(),
            negentropy: config_source.negentropy,
            window: config_source.window_seconds.map_or(30 * DAY, |n| n.get()),
            reconnect: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            connection: AtomicU64::new(0),
            reconcile_gate: Mutex::default(),
            incomplete_windows: Mutex::default(),
            live_hints: Mutex::default(),
            live_malformed_total: AtomicU64::new(0),
            schedule: Mutex::new(Schedule {
              hourly_at: now + 3600,
              daily_at: now + DAY,
              monthly_at: now + options.monthly_period_days * DAY,
              monthly_after: 0,
              monthly_generation: 0,
              monthly_run: None,
              monthly_turn: true,
              approved_in_run: Vec::new(),
              monthly: None,
              monthly_approvals: Vec::new(),
              recheck: Vec::new(),
              recheck_turn: true,
              recovery: None,
              recovery_running: false,
              active: false,
            }),
          }),
        ))
      })
      .collect();
    Self(Arc::new(Shared {
      root: config.data_dir.clone(),
      clock,
      metrics,
      monthly_night_utc,
      options,
      reads_vanish: config.vanish.mode != argus_obs::VanishMode::Off,
      reads_reactions: config.reactions.enabled,
      staging_batch_events: config.batch_events.min(config.panoptes_capacity).get(),
      sources,
      next_run: AtomicU64::new(
        std::time::SystemTime::now()
          .duration_since(std::time::UNIX_EPOCH)
          .unwrap_or_default()
          .as_micros() as u64,
      ),
      held_writer: AtomicBool::new(false),
      bootstrapped,
      staging_pending: AtomicUsize::new(0),
      startup_failed: AtomicBool::new(false),
      staging: Mutex::default(),
      store: std::sync::OnceLock::new(),
      held_approvals: AtomicBool::new(false),
      approval_scan: Mutex::default(),
      dirty_metrics,
      deferred: Mutex::default(),
      applying_monthly: Mutex::default(),
      deadlines: Mutex::default(),
    }))
  }

  /// The relay sources, whose reactions are read.
  pub fn relay_ids(&self) -> Vec<SourceId> {
    self.0.sources.keys().cloned().collect()
  }
  pub fn has_relays(&self) -> bool {
    !self.0.sources.is_empty()
  }
  pub fn now(&self) -> u64 {
    self.0.clock.now()
  }
  pub fn manual_clock(&self) -> bool {
    self.0.clock.manual.is_some()
  }
  pub fn spool_ready(&self) -> bool {
    self.bootstrap_ready() && self.0.staging_pending.load(Ordering::Acquire) == 0
  }
  fn bootstrap_ready(&self) -> bool {
    !self.has_relays() || self.0.bootstrapped.load(Ordering::Acquire) && !self.startup_failed()
  }
  pub fn startup_failed(&self) -> bool {
    self.0.startup_failed.load(Ordering::Acquire)
  }
  pub fn writer_held(&self) -> bool {
    self.0.held_writer.load(Ordering::Acquire)
  }
  pub fn metrics_changed(&self) -> bool {
    self.0.dirty_metrics.swap(false, Ordering::AcqRel)
  }
  fn dirty(&self) {
    self.0.dirty_metrics.store(true, Ordering::Release);
  }

  /// Hint the claimed IDs of copies the judge rejected for their ID or signature without a durable
  /// `Invalid` row: the hourly pass and the watchdog do not take such an ID for a live gap,
  /// and the next NEG still fetches it by exact ID, which decides. A source that is no relay (a
  /// spool) has no hint. Nothing is logged: the count is in `argus_ingest_events_total`.
  pub fn note_rejected(&self, rejected: impl IntoIterator<Item = (SourceId, EventId)>) {
    let now = self.now();
    for (source, id) in rejected {
      if let Some(source) = self.0.sources.get(&source) {
        source.live_hints.lock().unwrap().note(id, now);
      }
    }
  }

  pub fn start(
    &self,
    output: SourceSender,
    store: &str,
    generation: u64,
    positions: &BTreeMap<SourceId, SpoolPosition>,
  ) -> Result<()> {
    self.clear_stale_manifests()?;
    #[cfg(debug_assertions)]
    control::start(self.clone(), output.clone())?;
    for source in self.0.sources.keys() {
      self
        .0
        .metrics
        .relay_configured
        .with_label_values(&[source.expose()])
        .set(1);
    }
    self
      .0
      .store
      .set(store.to_owned())
      .expect("start called once");
    let dir = self.0.root.join("startup-staging");
    argus_artemis::spool::ensure_directory(&self.0.root, &dir)?;
    let active = self
      .0
      .sources
      .values()
      .map(|source| staging::identity([store, &source.route]))
      .collect();
    let mut staging = staging::Staging::initialize(&dir, &active)?;
    for source in self.0.sources.values() {
      *source.staging.lock().unwrap() =
        Some(staging.open(&dir, &source.route, store, positions)?);
    }
    *self.0.staging.lock().unwrap() = staging;
    argus_artemis::spool::ensure_directory(&self.0.root, &self.0.root.join("reconcile-schedule"))?;
    let reset = self.0.root.join("reconcile-schedule-reset");
    let reset_monthly = reset.try_exists()?;
    for source in self.0.sources.values().filter(|source| source.negentropy) {
      self.load_monthly(source, generation, reset_monthly)?;
    }
    if reset_monthly {
      fs::remove_file(reset)?;
      fs::File::open(&self.0.root)?.sync_all()?;
    }
    self.dirty();
    self
      .0
      .staging_pending
      .store(self.0.sources.len(), Ordering::Release);
    let barrier = Arc::new(Mutex::new(StartupBarrier::new(self.0.sources.len())));
    for source in self.0.sources.values().cloned() {
      let barrier = barrier.clone();
      let output = output.clone();
      let runtime = self.clone();
      thread::spawn(move || {
        let worker = Worker {
          runtime,
          source,
          output,
        };
        let socket = worker.prepare_bootstrap(&barrier);
        worker.listen(socket);
      });
    }
    let lanes = [
      (self.0.reads_vanish, Worker::read_vanish_requests as fn(&_)),
      (self.0.reads_reactions, Worker::read_reactions),
    ];
    for (_, read) in lanes.into_iter().filter(|(on, _)| *on) {
      for source in self.0.sources.values().cloned() {
        let worker = Worker {
          runtime: self.clone(),
          source,
          output: output.clone(),
        };
        thread::spawn(move || read(&worker));
      }
    }
    let runtime = self.clone();
    thread::spawn(move || {
      let mut prune_at = 0;
      while !output.is_closed() {
        runtime.check_deadlines();
        if runtime.now() >= prune_at {
          runtime.prune_pending();
          prune_at = runtime.now() + 60;
        }
        runtime.schedule(&output);
        if !runtime.0.held_approvals.load(Ordering::Acquire) {
          runtime.poll_approvals(&output);
        }
        thread::sleep(POLL);
      }
    });
    Ok(())
  }

  fn allocate_run(&self) -> u64 {
    self.0.next_run.fetch_add(1, Ordering::Relaxed)
  }

  fn check_deadlines(&self) {
    let now = self.now();
    self.0.deadlines.lock().unwrap().retain(|run, deadline| {
      if now > *deadline {
        tracing::warn!(
          phase = "recovery_deadline_missed",
          run,
          now,
          deadline_at = deadline
        );
        false
      } else {
        true
      }
    });
  }

  fn schedule(&self, output: &SourceSender) {
    let now = self.now();
    for source in self.0.sources.values() {
      // Notice the start or end of the bootstrap rate without a request.
      source.relay.limits.observe();
    }
    for source in self.0.sources.values() {
      if !source.negentropy || !source.connected.load(Ordering::Acquire) {
        continue;
      }
      let mut schedule = source.schedule.lock().unwrap();
      let worker = Worker {
        runtime: self.clone(),
        source: source.clone(),
        output: output.clone(),
      };
      if schedule.recovery_running {
        continue;
      }
      if let Some(recovery) = schedule.recovery.as_ref().filter(|r| now >= r.retry_at) {
        let recovery = recovery.clone();
        schedule.recovery_running = true;
        thread::spawn(move || worker.recover(recovery));
        continue;
      }
      if schedule.active {
        continue;
      }
      let monthly_due = schedule.monthly_run.is_none()
        && now >= schedule.monthly_after
        && (now >= schedule.monthly_at || !schedule.recheck.is_empty());
      let short_due = now >= schedule.daily_at.min(schedule.hourly_at);
      if monthly_due
        && (!short_due || schedule.monthly_turn)
        && let Some(night_end) = monthly::night_end(now, self.0.monthly_night_utc)
      {
        let recheck =
          !schedule.recheck.is_empty() && (now < schedule.monthly_at || schedule.recheck_turn);
        schedule.recheck_turn = !recheck;
        let cycle = if recheck {
          monthly::Cycle {
            range: Window {
              since: 0,
              until: schedule.recheck.iter().map(|(_, w)| w.until).max().unwrap(),
            },
            pending: schedule.recheck.clone(),
          }
        } else {
          schedule
            .monthly
            .clone()
            .unwrap_or_else(|| monthly::Cycle::new(now, &source.relay.kinds))
        };
        schedule.monthly_turn = false;
        let run = self.allocate_run();
        schedule.monthly_run = Some(run);
        thread::spawn(move || worker.run_monthly(run, cycle, recheck, night_end));
        continue;
      }
      let (trigger, since) = if now >= schedule.daily_at {
        schedule.daily_at = now + DAY;
        schedule.hourly_at = now + 3600;
        ("daily", now.saturating_sub(source.window))
      } else if now >= schedule.hourly_at {
        schedule.hourly_at = now + 3600;
        ("hourly", now.saturating_sub(DAY))
      } else {
        continue;
      };
      schedule.active = true;
      schedule.monthly_turn = true;
      let run = self.allocate_run();
      thread::spawn(move || {
        worker.reconcile(
          run,
          trigger,
          Window { since, until: now },
          None,
          &worker.source.relay.kinds,
        );
        worker.source.schedule.lock().unwrap().active = false;
      });
    }
  }
}

#[derive(Clone)]
struct Worker {
  runtime: Runtime,
  source: Arc<Source>,
  output: SourceSender,
}

impl Worker {
  fn name(&self) -> &str {
    self.source.relay.id.expose()
  }
  fn now(&self) -> u64 {
    self.runtime.now()
  }

  /// Record IDs a source delivered as events Argus cannot decode, so the same
  /// IDs are not fetched again until the record expires, and count them. The
  /// record is only a rejection for this source: it is never absence, never a
  /// deletion and never a reason to remove an original.
  fn record_malformed(&self, ids: Vec<EventId>, relay: &Relay) -> Result<()> {
    if ids.is_empty() {
      return Ok(());
    }
    self.count_malformed(MalformedStage::Reconcile, ids.len());
    // The durable record supersedes the live hint.
    self.source.live_hints.lock().unwrap().forget(&ids);
    tracing::warn!(
      phase = "malformed_event_isolated",
      source = self.name(),
      stage = MalformedStage::Reconcile.label(),
      count = ids.len()
    );
    self.send_before(
      SourceMessage::Control(SourceControl {
        version: Version,
        source_id: self.source.relay.id.clone(),
        action: SourceAction::Malformed {
          ids,
          recorded_at: self.now(),
        },
      }),
      relay,
    )
  }

  fn count_malformed(&self, stage: MalformedStage, count: usize) {
    self
      .runtime
      .0
      .metrics
      .count_malformed(self.name(), stage, count);
    self.runtime.dirty();
  }

  /// A frame the live or startup subscription could not decode. Count it,
  /// drop it and go on: the connection stays up.
  ///
  /// Nothing durable is written here and nothing is excluded: the event may
  /// be a valid one on an exact-ID fetch (a kind 5 deletion included), and
  /// that fetch is the only place that decides. A readable ID is kept as a
  /// bounded in-memory hint so the hourly pass does not reconnect every hour
  /// for an ID the relay lists and this process could not decode.
  fn drop_malformed(&self, id: Option<EventId>) {
    self.count_malformed(MalformedStage::Live, 1);
    let total = self
      .source
      .live_malformed_total
      .fetch_add(1, Ordering::Relaxed)
      + 1;
    // A relay can flood malformed frames: log at powers of two only.
    if total.is_power_of_two() {
      tracing::warn!(
        phase = "malformed_event_isolated",
        source = self.name(),
        stage = MalformedStage::Live.label(),
        count = total
      );
    }
    if let Some(id) = id {
      self.source.live_hints.lock().unwrap().note(id, self.now());
    }
  }

  /// Whether the live or startup lane already failed to decode this ID, or the judge rejected a
  /// copy of it from a lane other than an exact-ID reply.
  fn live_hinted(&self, id: &EventId) -> bool {
    self
      .source
      .live_hints
      .lock()
      .unwrap()
      .contains(id, self.now())
  }

  fn send(&self, message: SourceMessage) -> Result<()> {
    self
      .output
      .blocking_send(message)
      .map_err(|_| anyhow!("ingest writer stopped"))
  }

  fn send_before(&self, mut message: SourceMessage, relay: &Relay) -> Result<()> {
    use tokio::sync::mpsc::error::TrySendError;

    if relay.scan_calendar.is_none() {
      return self.send(message);
    }
    while !relay.scan_expired() {
      match self.output.try_send(message) {
        Ok(()) => return Ok(()),
        Err(TrySendError::Full(pending)) => message = pending,
        Err(TrySendError::Closed(_)) => return Err(anyhow!("ingest writer stopped")),
      }
      thread::sleep(POLL);
    }
    Err(QueryError::Timeout.into())
  }

  fn receive_before<T>(mut reply: oneshot::Receiver<T>, relay: &Relay) -> Result<T> {
    use oneshot::error::TryRecvError;

    if relay.scan_calendar.is_none() {
      return Ok(reply.blocking_recv()?);
    }
    while !relay.scan_expired() {
      match reply.try_recv() {
        Ok(result) if !relay.scan_expired() => return Ok(result),
        Ok(_) => break,
        Err(TryRecvError::Empty) => thread::sleep(POLL),
        Err(error) => return Err(error.into()),
      }
    }
    Err(QueryError::Timeout.into())
  }

  fn snapshot(&self, window: Window, kind: Option<u16>) -> Result<ReconcileSnapshot> {
    self.snapshot_before(window, kind, None, &self.source.relay)
  }

  /// The writer's snapshot of a window. With `limit`, a window holding more local rows comes back
  /// `over_limit` and empty, as soon as the writer knows it.
  fn snapshot_before(
    &self,
    window: Window,
    kind: Option<u16>,
    limit: Option<usize>,
    relay: &Relay,
  ) -> Result<ReconcileSnapshot> {
    let (reply, receive) = oneshot::channel();
    self.send_before(
      SourceMessage::Snapshot {
        request: ReconcileRequest {
          version: Version,
          source_id: self.source.relay.id.clone(),
          window,
          kind,
          limit,
        },
        reply,
      },
      relay,
    )?;
    Self::receive_before(receive, relay)?
      .map_err(|_| anyhow!("reconciliation snapshot unavailable"))
  }

  fn basis(&self) -> Result<Basis> {
    Ok(self.snapshot(Window { since: 1, until: 0 }, Some(5))?.basis)
  }

  fn flush(&self) -> Result<u64> {
    let (reply, receive) = oneshot::channel();
    self.send(SourceMessage::Flush(reply))?;
    Ok(receive.blocking_recv()?)
  }

  fn flush_before(&self, relay: &Relay) -> Result<()> {
    let (reply, receive) = oneshot::channel();
    self.send_before(SourceMessage::Flush(reply), relay)?;
    Self::receive_before(receive, relay)?;
    Ok(())
  }

  fn resolve_before(
    &self,
    ids: Vec<EventId>,
    load_originals: bool,
    relay: &Relay,
  ) -> Result<Resolution> {
    let (reply, receive) = oneshot::channel();
    self.send_before(
      SourceMessage::Resolve {
        source: self.source.relay.id.clone(),
        ids,
        load_originals,
        reply,
      },
      relay,
    )?;
    Self::receive_before(receive, relay)
  }

  fn emit(&self, event: Event, acquired: u64, via: Via) -> Result<()> {
    self.emit_with(&self.source.relay, event, acquired, via)
  }

  fn emit_with(&self, relay: &Relay, event: Event, acquired: u64, via: Via) -> Result<()> {
    self.emit_copy(relay, event, acquired, via, false)
  }

  /// A copy the relay delivered in answer to a request for its exact ID (`fetch_positive`,
  /// `fetch`): only such a copy can make the judge record `Invalid`.
  fn emit_exact(&self, relay: &Relay, event: Event, acquired: u64, via: Via) -> Result<()> {
    self.emit_copy(relay, event, acquired, via, true)
  }

  fn emit_copy(
    &self,
    relay: &Relay,
    event: Event,
    acquired: u64,
    via: Via,
    exact_id: bool,
  ) -> Result<()> {
    relay.admit_event()?;
    if via == Via::Live {
      tracing::debug!(phase = "live_input_pending", source = self.name());
      if self.output.capacity() == 0 {
        tracing::info!(
          phase = "live_backpressure",
          source = self.name(),
          depth = self.output.max_capacity(),
          capacity = self.output.max_capacity()
        );
      }
    }
    let sourced = SourcedEvent {
      version: Version,
      event,
      source_id: self.source.relay.id.clone(),
      received_at: self.now(),
      acquisition_started_at: Some(acquired),
      via,
      exact_id,
    };
    self.send_before(
      if via == Via::Live {
        SourceMessage::Live(sourced)
      } else {
        SourceMessage::Event(sourced)
      },
      relay,
    )?;
    Ok(())
  }

  fn bootstrap_status(&self, mark: bool) -> Result<bool> {
    let (reply, receive) = oneshot::channel();
    self.send(SourceMessage::Bootstrap {
      source: self.source.relay.id.clone(),
      mark,
      reply,
    })?;
    Ok(receive.blocking_recv()?)
  }

  fn listen(&self, mut prepared: Option<Prepared>) {
    if !self.runtime.bootstrap_ready() || self.output.is_closed() {
      return;
    }
    if self.drain_staging().is_err() {
      self.drain_failed();
      return;
    }
    // Each source drains its finite startup backlog before freeing the spool.
    self
      .runtime
      .0
      .staging_pending
      .fetch_sub(1, Ordering::AcqRel);
    let mut first = true;
    let id = Sensitive::new(LIVE_ID.into());
    while !self.output.is_closed() {
      let mut socket = if let Some(prepared) = prepared.take() {
        prepared.socket
      } else {
        let Ok(mut socket) = self.source.relay.connect() else {
          thread::sleep(Duration::from_millis(100));
          continue;
        };
        socket.isolate_events([id.clone()]);
        if self.source.relay.subscribe(&mut socket, &id).is_err()
          || !self.await_eose(&mut socket, &id)
        {
          continue;
        }
        socket
      };

      let Ok(basis) = self.basis() else {
        return;
      };
      let now = self.now();
      tracing::info!(phase = "relay_connected", source = self.name(), now,
          basis_generation = basis.generation,
          position = %serde_json::to_string(&basis.position).expect("serializable position"),
      );
      self
        .runtime
        .0
        .metrics
        .ingest_live_connected
        .with_label_values(&[self.name()])
        .set(1);
      self.runtime.dirty();

      let trigger = if first { "initial" } else { "reconnect" };
      if self.source.negentropy {
        let mut schedule = self.source.schedule.lock().unwrap();
        let connection = self.source.connection.fetch_add(1, Ordering::AcqRel) + 1;
        let window = Window {
          since: now.saturating_sub(self.source.window),
          until: now,
        };
        if let Some(recovery) = &mut schedule.recovery {
          recovery.window.since = recovery.window.since.min(window.since);
          recovery.window.until = recovery.window.until.max(window.until);
          recovery.retry_at = now;
          recovery.connection = connection;
          recovery.pending = None;
        } else {
          let run = self.runtime.allocate_run();
          let deadline = now + self.runtime.0.options.recovery_deadline_seconds;
          self
            .runtime
            .0
            .deadlines
            .lock()
            .unwrap()
            .insert(run, deadline);
          schedule.recovery = Some(Recovery {
            run,
            trigger,
            window,
            deadline,
            retry_at: now,
            connection,
            pending: None,
          });
        }
      } else {
        self.mark_ready();
      }
      self.source.connected.store(true, Ordering::Release);
      first = false;
      let reason = self.live_stream(&mut socket, &id);
      self.source.connected.store(false, Ordering::Release);
      self
        .runtime
        .0
        .metrics
        .ingest_live_connected
        .with_label_values(&[self.name()])
        .set(0);
      self
        .runtime
        .0
        .metrics
        .ingest_reconnects_total
        .with_label_values(&[self.name(), reason])
        .inc();
      self.runtime.dirty();
      tracing::info!(
        phase = "relay_disconnected",
        source = self.name(),
        reason,
        now = self.now()
      );
      thread::sleep(Duration::from_millis(100));
    }
  }

  fn recover(&self, recovery: Recovery) {
    let intervals = recovery.pending.unwrap_or_else(|| {
      self
        .source
        .relay
        .kinds
        .iter()
        .rev()
        .map(|&kind| (kind, recovery.window))
        .collect()
    });
    let remaining = self.reconcile_windows(
      recovery.run,
      recovery.trigger,
      recovery.window,
      Some(recovery.deadline),
      intervals,
    );
    let mut schedule = self.source.schedule.lock().unwrap();
    schedule.recovery_running = false;
    let Some(pending) = &mut schedule.recovery else {
      return;
    };
    if pending.connection != recovery.connection {
      pending.retry_at = self.now();
    } else if remaining.is_empty() {
      schedule.recovery = None;
      self
        .runtime
        .0
        .deadlines
        .lock()
        .unwrap()
        .remove(&recovery.run);
      self.mark_ready();
    } else {
      pending.pending = Some(remaining);
      pending.retry_at = self.now() + 60;
    }
  }

  fn mark_ready(&self) {
    if !self.source.ready.swap(true, Ordering::AcqRel) {
      tracing::info!(phase = "source_ready", source = self.name());
    }
  }

  fn live_stream(&self, socket: &mut Connection, id: &Sensitive<String>) -> &'static str {
    let clock = &self.runtime.0.clock;
    let mut last_pong = clock.heartbeat();
    let mut next_ping = last_pong + 30;
    let mut last_ping = None;
    let mut next_probe = self.now() + 300;
    while !self.output.is_closed() {
      if self.source.reconnect.swap(false, Ordering::AcqRel) {
        return "live_stalled";
      }
      let remaining = 60u64.saturating_sub(clock.heartbeat().saturating_sub(last_pong));
      if remaining == 0 {
        return "pong_timeout";
      }
      let deadline =
        std::time::Instant::now() + Duration::from_secs(remaining.min(self.source.relay.timeout));
      match socket.read_until(deadline) {
        Ok(Some(Incoming::Nostr(RelayMessage::Event(reply, event))))
          if (reply == *id && self.source.relay.kinds.contains(&event.kind))
            || (reply.expose() == "kind5-startup" && event.kind == 5) =>
        {
          if self.emit(event, self.now(), Via::Live).is_err() {
            return "writer_closed";
          }
        }
        Ok(Some(Incoming::Pong(payload)))
          if last_ping.is_some_and(|nonce: u64| payload == nonce.to_be_bytes()) =>
        {
          last_pong = clock.heartbeat();
          last_ping = None;
          tracing::debug!(
            phase = "relay_pong_received",
            source = self.name(),
            now = self.now()
          );
        }
        Ok(Some(Incoming::Malformed(frame))) => self.drop_malformed(frame.id),
        Ok(Some(Incoming::Nostr(RelayMessage::Closed(reply, _)))) if reply == *id => {
          return "subscription_closed";
        }
        Err(QueryError::Timeout) if clock.heartbeat() >= last_pong + 60 => {
          return "pong_timeout";
        }
        Err(_) => return "transport",
        _ => (),
      }
      let heartbeat = clock.heartbeat();
      if heartbeat >= last_pong + 60 {
        return "pong_timeout";
      }
      if heartbeat >= next_ping {
        if socket.ping(heartbeat).is_err() {
          return "transport";
        }
        last_ping = Some(heartbeat);
        next_ping = heartbeat + 30;
      }
      let now = self.now();
      if self.source.negentropy && now >= next_probe {
        next_probe = now + 300;
        let worker = self.clone();
        thread::spawn(move || worker.watchdog(now));
      }
    }
    "writer_closed"
  }

  fn watchdog(&self, now: u64) {
    let since = now.saturating_sub(self.source.window.min(30 * DAY));
    let mut until = Some(now);
    let mut gap = false;
    // The top probe is intentionally capped at one. Continue below it
    // even if that result was excluded or already published.
    let mut checked_eligible = 0;
    for _ in 0..16 {
      let Ok(event) = self.source.relay.latest(since, until) else {
        return;
      };
      let Some(event) = event else {
        break;
      };
      until = event.created_at.checked_sub(1);
      let Ok(resolved) = self.resolve_before(vec![event.id], false, &self.source.relay) else {
        return;
      };
      // An ID the live lane failed to decode is not a gap either: the hourly
      // pass fetches it by exact ID and decides what it is.
      if resolved.excluded.is_empty() && !self.live_hinted(&event.id) {
        let Ok(snapshot) = self.snapshot(
          Window {
            since: event.created_at,
            until: event.created_at,
          },
          Some(event.kind),
        ) else {
          return;
        };
        if !snapshot.items.iter().any(|(_, id)| *id == event.id) {
          gap = true;
          break;
        }
        checked_eligible += 1;
      }
      if until.is_none_or(|end| end < since) || checked_eligible == 2 {
        break;
      }
    }
    tracing::debug!(
      phase = "watchdog_checked",
      source = self.name(),
      trigger = "latest",
      now,
      eligible_gap = gap
    );
    if gap {
      self.stalled("latest");
    }
  }

  fn stalled(&self, how: &'static str) {
    self
      .runtime
      .0
      .metrics
      .ingest_live_stall_detected_total
      .with_label_values(&[self.name(), how])
      .inc();
    tracing::warn!(phase = "live_stalled", source = self.name(), trigger = how);
    self.source.reconnect.store(true, Ordering::Release);
  }
}

#[cfg(test)]
mod rate_tests {
  use super::*;

  const NIGHT: [u64; 2] = [17, 20];
  const HOUR: u64 = 3600;

  #[test]
  fn bootstrap_rate_needs_an_open_fence_and_the_night_window() {
    let day = 20_000 * DAY;
    for (offset, inside) in [
      (0, false),
      (17 * HOUR - 1, false),
      (17 * HOUR, true),
      (18 * HOUR, true),
      (20 * HOUR - 1, true),
      // The end of the window is exclusive.
      (20 * HOUR, false),
      (23 * HOUR, false),
    ] {
      assert_eq!(
        bootstrap_rate_applies(true, day + offset, NIGHT),
        inside,
        "fence open at +{offset}s"
      );
      assert!(
        !bootstrap_rate_applies(false, day + offset, NIGHT),
        "fence closed at +{offset}s"
      );
    }
  }
}
