use std::{
  collections::{BTreeMap, BTreeSet, HashMap},
  sync::{Arc, Mutex, OnceLock, Weak},
  time::{Duration, Instant},
};

use argus_index::{Fields, IndexDocument};
use argus_nostr::{Event, EventId, Filter};
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tantivy::{
  DocAddress, DocSet, Index, ReloadPolicy, Searcher, TERMINATED, Term, merge_policy::NoMergePolicy,
  schema::IndexRecordOption, termdict::TermMerger,
};
use tokio::sync::Notify;

use crate::{
  Failure, Result,
  generation::{Generation, GenerationManager, Snapshot, WORK},
  metrics::{LivePublication, Metrics, PublicationState},
  resources::{Limits, LiveWorkError, SubscriptionMemory},
  search::{
    Admission, Budget, CompiledQuery, QueryContext, QueryPath, QueryWorkScope, read, visible,
  },
  ws::{Enqueue, VERSION_OUTPUT_LIMIT, Version},
};

const MAX_DOCUMENTS: usize = 256;
const SUBSCRIPTIONS_PER_JOB: usize = 32;
const SUBSCRIPTION_WORK: Duration = Duration::from_millis(80);
const SUBSCRIPTION_CANDIDATES: usize = MAX_DOCUMENTS * 8;
const SUBSCRIPTION_RAW_WORK: usize = 8 * 1024 * 1024;
const MATCH_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREPARATION_BYTES: usize = 2 * 1024 * 1024;
const MIN_PREPARATION_BYTES: usize = 128 * 1024;
const MAX_SHARED_FAILURES: usize = 2;
const MAX_TOTAL: usize = 10_000;
const MAX_INTERRUPTS: usize = 2;
pub(crate) const CATCH_UP: &str = "error: live catch-up unavailable";

pub(crate) struct FilterQuery {
  pub compiled: CompiledQuery,
  pub key: [u8; 32],
  pub bytes: usize,
}

impl FilterQuery {
  pub fn new(
    fields: &Fields,
    query: &ParsedQuery,
    wire: Filter,
    context: &QueryContext<'_>,
  ) -> Result<Self> {
    Self::build(fields, query, wire, context, false)
  }

  /// A subscription of the OpenSearch backend, with percolated word and quote leaves.
  pub fn percolated(
    fields: &Fields,
    query: &ParsedQuery,
    wire: Filter,
    context: &QueryContext<'_>,
  ) -> Result<Self> {
    Self::build(fields, query, wire, context, true)
  }

  fn build(
    fields: &Fields,
    query: &ParsedQuery,
    mut wire: Filter,
    context: &QueryContext<'_>,
    percolated: bool,
  ) -> Result<Self> {
    wire.search = None;
    wire.limit = None;
    if let Some(list) = &mut wire.ids {
      list.sort_unstable();
      list.dedup();
    }
    if let Some(list) = &mut wire.authors {
      list.sort_unstable();
      list.dedup();
    }
    if let Some(list) = &mut wire.kinds {
      list.sort_unstable();
      list.dedup();
    }
    let tags: Vec<_> = wire
      .tags()
      .map(|(name, values)| {
        let mut values = values.to_vec();
        values.sort_unstable();
        values.dedup();
        (char::from(name.as_bytes()[0]), values)
      })
      .collect();
    for (name, values) in tags {
      wire.set_tag(name, values);
    }
    let keys: Vec<_> = query
      .nip05
      .iter()
      .map(|id| (&id.name, &id.domain, context.keys.get(id)))
      .collect();
    let encoded =
      serde_json::to_vec(&(semantic(&query.ast), &wire, keys)).expect("query key serializes");
    let key = Sha256::digest(&encoded).into();
    let values = wire.ids.as_ref().map_or(0, Vec::len)
      + wire.authors.as_ref().map_or(0, Vec::len)
      + wire.kinds.as_ref().map_or(0, Vec::len)
      + wire.tags().map(|(_, values)| values.len()).sum::<usize>();
    let compiled = if percolated {
      CompiledQuery::percolated_subscription(fields, query, wire, context)?
    } else {
      CompiledQuery::subscription(fields, query, wire, context)?
    };
    // The candidate query owns an additional term for each normalized wire value.
    let bytes = compiled.retained_bytes() + values * 256 + encoded.len() * 2;
    Ok(Self {
      compiled,
      key,
      bytes,
    })
  }
}

#[derive(Serialize)]
enum Semantic<'a> {
  Predicate(&'a Predicate),
  Not(Box<Self>),
  And(Vec<Self>),
  Or(Vec<Self>),
}

fn semantic(expr: &Expr) -> Option<Semantic<'_>> {
  Some(match &expr.kind {
    ExprKind::Predicate { predicate } => {
      return (!predicate.ignored()).then_some(Semantic::Predicate(predicate));
    }
    ExprKind::Not { child } => Semantic::Not(Box::new(semantic(child)?)),
    ExprKind::And { children } | ExprKind::Or { children } => {
      let mut children: Vec<_> = children.iter().filter_map(semantic).collect();
      match children.len() {
        0 => return None,
        1 => return children.pop(),
        _ if matches!(expr.kind, ExprKind::And { .. }) => Semantic::And(children),
        _ => Semantic::Or(children),
      }
    }
  })
}

pub(crate) struct QuerySet {
  pub filters: Vec<FilterQuery>,
  pub _memory: Option<SubscriptionMemory>,
  /// The percolator leaves of the filters (OpenSearch backend).
  pub _leaves: Option<crate::os::LeafGuard>,
}

type MatchResult = (u64, std::result::Result<Vec<Admission>, MatchFailure>);

#[derive(Debug)]
enum MatchFailure {
  Cost,
  Failed(Failure),
}

impl From<MatchFailure> for Failure {
  fn from(failure: MatchFailure) -> Self {
    match failure {
      MatchFailure::Cost => Self::EXPENSIVE,
      MatchFailure::Failed(error) => error,
    }
  }
}

struct Subscription {
  version: Weak<Version>,
  filters: Arc<QuerySet>,
  position: u64,
  checked: usize,
  interruptions: usize,
  individual: bool,
  deferred: bool,
  parked_since: Option<Instant>,
}

impl Subscription {
  fn advance(&mut self, next: u64, end: u64, documents: usize) {
    self.position = next;
    self.checked += documents;
    self.interruptions = 0;
    self.individual = false;
    self.deferred = false;
    self.parked_since = None;
    if next == end {
      self.checked = 0;
    }
  }
}

#[derive(PartialEq, Eq)]
struct PreparationRetry {
  raw_limit: usize,
  failed_document: Option<Admission>,
  unidentified_failures: usize,
  read_failures: usize,
}

impl Default for PreparationRetry {
  fn default() -> Self {
    Self {
      raw_limit: MAX_PREPARATION_BYTES,
      failed_document: None,
      unidentified_failures: 0,
      read_failures: 0,
    }
  }
}

impl PreparationRetry {
  /// One more step that ran out of time: shrink the next one, and at one document count the
  /// failure. True when the reader should park.
  fn exhausted(&mut self, admission: Option<Admission>) -> bool {
    if self.raw_limit == 0 {
      return if let Some(admission) = admission {
        self.failed_document.replace(admission) == Some(admission)
      } else {
        self.unidentified_failures += 1;
        self.unidentified_failures >= MAX_SHARED_FAILURES
      };
    }
    let smaller = self.raw_limit / 4;
    self.raw_limit = if smaller >= MIN_PREPARATION_BYTES {
      smaller
    } else {
      0
    };
    false
  }
}

pub(crate) struct LiveState {
  subscriptions: BTreeMap<u64, Subscription>,
  metrics: Arc<Metrics>,
  generation: Option<Generation>,
  targets: BTreeSet<u64>,
  adoption: Instant,
  publication: LivePublication,
  parked_positions: BTreeSet<u64>,
}

impl LiveState {
  pub fn adopt(&mut self, snapshot: &Snapshot, at: Instant) {
    self.incomplete();
    if !self.parked_positions.is_empty() {
      self.parked_positions.clear();
      self.metrics.live_reader_parked.set(0);
    }
    self.generation = Some(snapshot.generation.clone());
    self.adoption = at;
    self.targets = self
      .subscriptions
      .iter()
      .filter(|(_, sub)| {
        sub.position < snapshot.max_seq
          && sub
            .version
            .upgrade()
            .is_some_and(|version| version.active())
      })
      .map(|(id, _)| *id)
      .collect();
    self.publication = LivePublication {
      batch: snapshot.generation.batch,
      seq: snapshot.max_seq,
      state: if self.targets.is_empty() {
        PublicationState::NoTargets
      } else {
        PublicationState::Pending
      },
      elapsed: Duration::ZERO,
      targets: self.targets.len(),
      http_in_flight: self.metrics.http_search_in_flight(),
      registration_in_flight: self.metrics.registration_in_flight.get(),
      ..self.publication
    };
    self.metrics.set_live_publication(self.publication);
  }

  fn incomplete(&mut self) {
    if self.publication.state == PublicationState::Pending {
      self.publication.incomplete += 1;
      self.publication.state = PublicationState::Incomplete;
      self.targets.clear();
      self.metrics.set_live_publication(self.publication);
    }
  }

  fn remove(&mut self, id: u64) -> Option<Subscription> {
    if self.targets.contains(&id) {
      self.incomplete();
    }
    let removed = self.subscriptions.remove(&id);
    if let Some(sub) = &removed {
      if self.parked_positions.contains(&sub.position)
        && !self
          .subscriptions
          .values()
          .any(|other| other.position == sub.position)
      {
        self.parked_positions.remove(&sub.position);
        self
          .metrics
          .live_reader_parked
          .set(i64::from(!self.parked_positions.is_empty()));
      }
      self.metrics.registered.set(self.subscriptions.len() as i64);
    }
    removed
  }

  fn advanced(&mut self, id: u64, position: u64) {
    if position >= self.publication.seq && self.targets.remove(&id) && self.targets.is_empty() {
      self.publication.state = PublicationState::Complete;
      self.publication.samples += 1;
      self.publication.elapsed = self.adoption.elapsed();
      self.metrics.set_live_publication(self.publication);
    }
  }

  fn current(&self, snapshot: &Snapshot) -> bool {
    self.generation.as_ref() == Some(&snapshot.generation) && snapshot.valid_until(Instant::now())
  }
}

pub(crate) struct LiveHub {
  metrics: Arc<Metrics>,
  state: Arc<Mutex<LiveState>>,
  changed: Notify,
  park_changed: Notify,
  park_max: Duration,
  manager: Arc<GenerationManager>,
  limits: Arc<Limits>,
  /// With the OpenSearch backend, text leaves are matched by the percolator.
  os: Option<Arc<crate::os::OsBackend>>,
  #[cfg(test)]
  pub before_catch_up: Mutex<Option<crate::test_fixture::Gate>>,
  #[cfg(test)]
  pub before_interval_commit: Mutex<Option<crate::test_fixture::Gate>>,
  #[cfg(test)]
  pub before_live_prepare: Mutex<Option<crate::test_fixture::BlockingGate>>,
  #[cfg(test)]
  pub before_live_origin: Mutex<Option<crate::test_fixture::BlockingGate>>,
  #[cfg(test)]
  pub before_live_match: Mutex<Option<crate::test_fixture::BlockingGate>>,
  #[cfg(test)]
  pub before_individual_match: Mutex<Option<(u64, crate::test_fixture::BlockingGate)>>,
  #[cfg(test)]
  pub before_version_remove: Mutex<Option<crate::test_fixture::Gate>>,
  #[cfg(test)]
  pub own_cost_failures: Mutex<Vec<u64>>,
  /// Steps discarded because their generation was replaced while they were prepared or
  /// percolated.
  #[cfg(test)]
  pub stale_steps: std::sync::atomic::AtomicUsize,
}

impl LiveHub {
  pub fn new(
    manager: Arc<GenerationManager>,
    limits: Arc<Limits>,
    metrics: Arc<Metrics>,
    os: Option<Arc<crate::os::OsBackend>>,
  ) -> Self {
    let state = Arc::new(Mutex::new(LiveState {
      subscriptions: BTreeMap::new(),
      metrics: Arc::clone(&metrics),
      generation: None,
      targets: BTreeSet::new(),
      adoption: Instant::now(),
      publication: LivePublication::default(),
      parked_positions: BTreeSet::new(),
    }));
    manager.observe_live(Arc::clone(&state));
    Self {
      metrics,
      state,
      changed: Notify::new(),
      park_changed: Notify::new(),
      park_max: Duration::from_secs(u64::from(limits.config.live_park_max)),
      manager,
      limits,
      os,
      #[cfg(test)]
      before_catch_up: Mutex::default(),
      #[cfg(test)]
      before_interval_commit: Mutex::default(),
      #[cfg(test)]
      before_live_prepare: Mutex::default(),
      #[cfg(test)]
      before_live_origin: Mutex::default(),
      #[cfg(test)]
      before_live_match: Mutex::default(),
      #[cfg(test)]
      before_individual_match: Mutex::default(),
      #[cfg(test)]
      before_version_remove: Mutex::default(),
      #[cfg(test)]
      own_cost_failures: Mutex::default(),
      #[cfg(test)]
      stale_steps: Default::default(),
    }
  }

  pub fn register(&self, version: &Arc<Version>, filters: Arc<QuerySet>, position: u64) {
    if !version.active() {
      return;
    }
    let mut state = self.state.lock().unwrap();
    if !version.active() {
      return;
    }
    let parked_since = state
      .parked_positions
      .contains(&position)
      .then(Instant::now);
    state.subscriptions.insert(
      version.number,
      Subscription {
        version: Arc::downgrade(version),
        filters,
        position,
        checked: 0,
        interruptions: 0,
        individual: false,
        deferred: false,
        parked_since,
      },
    );
    state
      .metrics
      .registered
      .set(state.subscriptions.len() as i64);
    self.changed.notify_one();
    if parked_since.is_some() {
      self.park_changed.notify_one();
    }
  }

  #[cfg(test)]
  pub fn fill_output_budget_for_test(&self, number: u64) {
    self.state.lock().unwrap().subscriptions[&number]
      .version
      .upgrade()
      .unwrap()
      .fill_queue_budget_for_test();
  }

  pub fn remove(&self, number: u64) {
    self.state.lock().unwrap().remove(number);
    self.changed.notify_one();
  }

  pub async fn run(&self) {
    tokio::join!(self.run_catch_up(), self.expire_parked());
  }

  pub fn observe_park_age(&self) {
    let state = self.state.lock().unwrap();
    let elapsed = state
      .subscriptions
      .values()
      .filter_map(|sub| {
        let since = sub.parked_since?;
        sub.version.upgrade()?.active().then_some(since)
      })
      .min()
      .map_or(0., |since| since.elapsed().as_secs_f64());
    state.metrics.live_park_oldest.set(elapsed);
  }

  async fn expire_parked(&self) {
    loop {
      let (next, expired, metrics, batch) = {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        let mut next = None;
        let mut due = Vec::new();
        for (&id, sub) in &state.subscriptions {
          if let Some(since) = sub.parked_since {
            let deadline = since + self.park_max;
            if deadline <= now {
              due.push((id, deadline));
            } else {
              next = Some(next.map_or(deadline, |next: Instant| next.min(deadline)));
            }
          }
        }
        let expired: Vec<_> = due
          .into_iter()
          .filter_map(|(id, deadline)| {
            let sub = state.remove(id)?;
            let version = sub.version.upgrade()?;
            version
              .claim_park_expiry()
              .then_some((sub.position, deadline, version))
          })
          .collect();
        (
          next,
          expired,
          Arc::clone(&state.metrics),
          state.publication.batch,
        )
      };
      let mut closed = BTreeMap::<u64, u64>::new();
      let mut connections = HashMap::<_, (_, Instant)>::new();
      for (position, deadline, version) in expired {
        version.finish_park_expiry();
        *closed.entry(position).or_default() += 1;
        if let Some(target) = version.park_close_target() {
          connections
            .entry(Arc::as_ptr(&target).addr())
            .and_modify(|(_, first)| *first = (*first).min(deadline))
            .or_insert((target, deadline));
        }
      }
      for (position, subscriptions) in closed {
        metrics.live_park_expired.inc_by(subscriptions);
        tracing::warn!(phase = "live_park_expired", batch, position, subscriptions);
      }
      for (target, deadline) in connections.into_values() {
        target.schedule(deadline);
      }
      tokio::select! {
          _ = self.park_changed.notified() => {},
          _ = async {
              if let Some(next) = next {
                  tokio::time::sleep_until(next.into()).await;
              } else {
                  std::future::pending::<()>().await;
              }
          } => {},
      }
    }
  }

  async fn run_catch_up(&self) {
    let mut updates = self.manager.updates();
    let mut worker = self.limits.live.updates();
    let mut round = BTreeSet::new();
    let mut evaluation = None::<(Generation, u64)>;
    let mut retries = BTreeMap::<u64, PreparationRetry>::new();
    loop {
      let busy = worker.borrow_and_update().busy;
      if !busy && let Ok(snapshot) = self.manager.selected(Instant::now()) {
        let now = match &evaluation {
          Some((generation, now)) if generation == &snapshot.generation => *now,
          _ => {
            if self.os.is_some() {
              // A step can outlive its generation while it is prepared or percolated (large
              // documents, a slow or loaded OpenSearch, a generation per second): keep how far it was shrunk and its timeout
              // count, or it would start over, be discarded again and never deliver. Read
              // failures count per generation, as on tantivy.
              for retry in retries.values_mut() {
                retry.read_failures = 0;
              }
            } else {
              retries.clear();
            }
            let now = self.manager.now();
            evaluation = Some((snapshot.generation.clone(), now));
            now
          }
        };
        if let Some((start, jobs)) = self.jobs(&snapshot, &mut round, &mut retries) {
          let mut retry = retries.remove(&start).unwrap_or_default();
          #[cfg(test)]
          {
            let gate = self.before_catch_up.lock().unwrap().take();
            if let Some(gate) = gate {
              gate.stop().await;
            }
          }
          self.catch_up(snapshot, start, jobs, now, &mut retry).await;
          if retry != PreparationRetry::default() {
            retries.insert(start, retry);
          }
          continue;
        }
      }
      tokio::select! {
          _ = self.changed.notified() => {},
          _ = updates.changed() => {},
          _ = worker.changed() => {},
      }
    }
  }

  fn jobs(
    &self,
    snapshot: &Snapshot,
    round: &mut BTreeSet<u64>,
    retries: &mut BTreeMap<u64, PreparationRetry>,
  ) -> Option<(u64, Vec<LiveMatchJob>)> {
    let mut state = self.state.lock().unwrap();
    if !state.current(snapshot) {
      return None;
    }
    let end = snapshot.max_seq;
    let gone: Vec<_> = state
      .subscriptions
      .iter()
      .filter(|(_, sub)| {
        sub
          .version
          .upgrade()
          .is_none_or(|version| !version.active())
      })
      .map(|(id, _)| *id)
      .collect();
    for id in gone {
      state.remove(id);
    }
    round.retain(|id| {
      state
        .subscriptions
        .get(id)
        .is_some_and(|sub| sub.position < end && !state.parked_positions.contains(&sub.position))
    });
    let pending = state
      .subscriptions
      .iter()
      .filter(|(_, sub)| sub.position < end && !state.parked_positions.contains(&sub.position));
    if !retries.is_empty() {
      // Parked positions keep theirs: after the next adoption they resume where they were (shrunk
      // step, failure counts), not at full size.
      let positions: BTreeSet<_> = state
        .subscriptions
        .values()
        .filter(|sub| sub.position < end)
        .map(|sub| sub.position)
        .collect();
      retries.retain(|position, _| positions.contains(position));
    }
    if round.is_empty() {
      round.extend(pending.clone().map(|(id, _)| *id));
    }
    let priority = |sub: &Subscription| (sub.deferred, sub.individual, sub.position);
    let group = pending
      .clone()
      .filter(|(id, _)| round.contains(id))
      .map(|(_, sub)| priority(sub))
      .min()?;
    let jobs: Vec<_> = pending
      .filter(|(id, sub)| priority(sub) == group && round.remove(id))
      .map(|(id, sub)| LiveMatchJob {
        version: *id,
        filters: Arc::clone(&sub.filters),
        individual: sub.individual,
        remaining: MAX_TOTAL.saturating_sub(sub.checked),
      })
      .collect();
    Some((group.2, jobs))
  }

  async fn catch_up(
    &self,
    snapshot: Arc<Snapshot>,
    position: u64,
    jobs: Vec<LiveMatchJob>,
    now: u64,
    retry: &mut PreparationRetry,
  ) {
    let end = snapshot.max_seq;
    let singleton = (retry.raw_limit == 0).then(|| Arc::new(OnceLock::new()));
    let worker = MatchInterval {
      percolate: self.os.is_some(),
      fields: self.manager.fields.clone(),
      snapshot: Arc::clone(&snapshot),
      start: position,
      end,
      now,
      raw_limit: retry.raw_limit,
      singleton: singleton.clone(),
      #[cfg(test)]
      before_read: self.before_live_prepare.lock().unwrap().take(),
      #[cfg(test)]
      before_origin: self.before_live_origin.lock().unwrap().take(),
      limit: jobs
        .iter()
        .map(|job| job.remaining.max(1))
        .min()
        .unwrap_or(MAX_DOCUMENTS)
        .min(MAX_DOCUMENTS),
    };
    let preparation = Instant::now();
    let result = self
      .limits
      .live
      .run(Arc::clone(&snapshot), move |budget| worker.build(budget))
      .await;
    self
      .metrics
      .live_stages
      .with_label_values(&["prepare"])
      .inc_by(preparation.elapsed().as_secs_f64());
    let current = || self.manager.is_selected(&snapshot);
    let interval = match result {
      Ok(interval) if interval.end > position && current() => interval,
      Err(error)
        if current()
          && (matches!(error, LiveWorkError::WorkerDeadline(_))
            || matches!(error, LiveWorkError::Failed(error) if error.code == Failure::EXPENSIVE.code)) =>
      {
        let admission = match error {
          LiveWorkError::WorkerDeadline(deadline) => singleton
            .as_deref()
            .and_then(OnceLock::get)
            .filter(|(_, identified)| *identified < deadline)
            .map(|(admission, _)| *admission),
          _ => None,
        };
        self.preparation_exhausted(&snapshot, position, &jobs, retry, admission);
        return;
      }
      Err(LiveWorkError::Failed(_)) | Ok(_) if current() => {
        self.shared_read_failed(&snapshot, position, &jobs, retry);
        return;
      }
      Ok(interval) if self.os.is_some() && interval.end > position => {
        // The generation moved on while the step was prepared: as after a percolate.
        let admission = singleton
          .as_deref()
          .and_then(OnceLock::get)
          .map(|(admission, _)| *admission);
        self.stale_step(position, &jobs, retry, admission);
        return;
      }
      Err(error)
        if self.os.is_some()
          && !current()
          && (matches!(
            error,
            LiveWorkError::WorkerDeadline(_) | LiveWorkError::LeaseExpired
          ) || matches!(error, LiveWorkError::Failed(error) if error.code == Failure::EXPENSIVE.code)) =>
      {
        // Preparation ran out of time, or its lease ended, after the generation moved on.
        let admission = singleton
          .as_deref()
          .and_then(OnceLock::get)
          .map(|(admission, _)| *admission);
        self.stale_step(position, &jobs, retry, admission);
        return;
      }
      _ => return,
    };

    let next = interval.end;
    let mut index = interval.index;
    if let (Some(os), Some(index)) = (&self.os, &mut index) {
      let started = Instant::now();
      let percolation = os.leaves.percolate(&interval.percolated).await;
      self
        .metrics
        .live_stages
        .with_label_values(&["percolate"])
        .inc_by(started.elapsed().as_secs_f64());
      let admission = || {
        singleton
          .as_deref()
          .and_then(OnceLock::get)
          .map(|(admission, _)| *admission)
      };
      match percolation {
        Ok(_) if !current() => {
          // The generation moved on while the step was percolated: the step is discarded.
          // Its rows are cached, so the retry is cheap; count it as a timeout too, so a step
          // that never fits shrinks and, at one document, parks.
          self.stale_step(position, &jobs, retry, admission());
          return;
        }
        Ok(truth) => index.texts = Some(truth),
        Err(error) => {
          os.error(crate::os::error_kind(&error));
          if matches!(error, argus_os::Error::Timeout) {
            if current() {
              // Large documents: shrink the step as when preparation runs out of budget, down
              // to one document, so a document that cannot be percolated in time is isolated.
              self.preparation_exhausted(&snapshot, position, &jobs, retry, admission());
            } else {
              self.stale_step(position, &jobs, retry, admission());
            }
          } else if current() {
            self.shared_read_failed(&snapshot, position, &jobs, retry);
          }
          return;
        }
      }
    }
    let source = index.map(Arc::new);
    let step: Vec<_> = jobs.clone();
    let mut jobs = self.ready_to_match(&snapshot, jobs, interval.documents);
    let mut discarded = false;
    while !jobs.is_empty() && current() {
      let count = if jobs[0].individual {
        1
      } else {
        jobs
          .iter()
          .take(SUBSCRIPTIONS_PER_JOB)
          .take_while(|job| !job.individual)
          .count()
      };
      let batch: Vec<_> = jobs.drain(..count).collect();
      let started = Arc::new(OnceLock::new());
      let started_at = Instant::now();
      let matched = self
        .match_batch(
          source.as_ref(),
          &snapshot,
          &batch,
          now,
          Arc::clone(&started),
        )
        .await;
      self
        .metrics
        .live_stages
        .with_label_values(&["roundtrip"])
        .inc_by(started_at.elapsed().as_secs_f64());
      match matched {
        Ok(mut matched) => {
          let read_failure = matched
            .iter()
            .any(|(_, result)| matches!(result, Err(MatchFailure::Failed(_))));
          if read_failure {
            matched.retain(|(_, result)| !matches!(result, Err(MatchFailure::Failed(_))));
          }
          discarded |= !self
            .commit(&snapshot, position, next, interval.documents, matched)
            .await;
          if read_failure {
            self.shared_read_failed(&snapshot, position, &batch, retry);
            return;
          }
        }
        Err(reason @ (LiveWorkError::WorkerDeadline(_) | LiveWorkError::LeaseExpired)) => {
          let attributable = batch[0].individual
            && matches!(reason, LiveWorkError::WorkerDeadline(end)
                            if started.get().is_some_and(|started| *started < end));
          self.interrupted(position, &batch, attributable, interval.documents);
          return;
        }
        Err(LiveWorkError::Unstarted) => return,
        Err(LiveWorkError::Failed(_)) if !current() => return,
        Err(LiveWorkError::Failed(_)) => {
          self.shared_read_failed(&snapshot, position, &batch, retry);
          return;
        }
      }
    }
    if self.os.is_some() && (discarded || !jobs.is_empty()) && !current() {
      // The generation moved on while the step was matched: what was not committed is
      // discarded, as after a percolate.
      let admission = singleton
        .as_deref()
        .and_then(OnceLock::get)
        .map(|(admission, _)| *admission);
      self.stale_step(position, &step, retry, admission);
    }
  }

  fn preparation_exhausted(
    &self,
    snapshot: &Snapshot,
    position: u64,
    jobs: &[LiveMatchJob],
    retry: &mut PreparationRetry,
    admission: Option<Admission>,
  ) {
    if !self.defer_shared(snapshot, position, jobs) {
      return;
    }
    if retry.raw_limit == 0 {
      if retry.exhausted(admission) {
        self.park_reader(snapshot, position);
      }
      return;
    }
    retry.exhausted(admission);
    tracing::debug!(
      phase = "live_preparation_deferred",
      batch = snapshot.generation.batch,
      position,
      subscriptions = jobs.len(),
      "live preparation exhausted its work budget"
    );
  }

  /// A step at `position` timed out, or finished preparing or percolating, after its generation
  /// was replaced (OpenSearch backend): count it against the generation now selected, like
  /// [`Self::preparation_exhausted`]. When that generation is not adopted yet, only the retry
  /// state changes.
  fn stale_step(
    &self,
    position: u64,
    jobs: &[LiveMatchJob],
    retry: &mut PreparationRetry,
    admission: Option<Admission>,
  ) {
    #[cfg(test)]
    self
      .stale_steps
      .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match self.manager.selected(Instant::now()) {
      Ok(current) if self.defer_shared(&current, position, jobs) => {
        if retry.exhausted(admission) {
          self.park_reader(&current, position);
        }
      }
      _ => {
        retry.exhausted(admission);
      }
    }
  }

  fn shared_read_failed(
    &self,
    snapshot: &Snapshot,
    position: u64,
    jobs: &[LiveMatchJob],
    retry: &mut PreparationRetry,
  ) {
    if !self.defer_shared(snapshot, position, jobs) {
      return;
    }
    retry.read_failures += 1;
    if retry.read_failures >= MAX_SHARED_FAILURES {
      self.park_reader(snapshot, position);
    } else {
      tracing::debug!(
        phase = "live_read_retry",
        batch = snapshot.generation.batch,
        position,
        subscriptions = jobs.len(),
      );
    }
  }

  fn defer_shared(&self, snapshot: &Snapshot, position: u64, jobs: &[LiveMatchJob]) -> bool {
    let mut state = self.state.lock().unwrap();
    if !state.current(snapshot) {
      return false;
    }
    let mut pending = false;
    for job in jobs {
      if let Some(sub) = state.subscriptions.get_mut(&job.version)
        && sub.position == position
        && sub
          .version
          .upgrade()
          .is_some_and(|version| version.active())
      {
        sub.deferred = true;
        pending = true;
      }
    }
    pending
  }

  fn park_reader(&self, snapshot: &Snapshot, position: u64) {
    let mut state = self.state.lock().unwrap();
    if !state.current(snapshot) {
      return;
    }
    let now = Instant::now();
    let state = &mut *state;
    let mut subscriptions = 0;
    let mut target = false;
    for (&id, sub) in &mut state.subscriptions {
      if sub.position == position
        && sub
          .version
          .upgrade()
          .is_some_and(|version| version.active())
      {
        sub.parked_since.get_or_insert(now);
        target |= state.targets.contains(&id);
        subscriptions += 1;
      }
    }
    if subscriptions == 0 {
      return;
    }
    state.parked_positions.insert(position);
    state.metrics.live_reader_parked.set(1);
    if target {
      state.incomplete();
    }
    tracing::warn!(
      phase = "live_reader_parked",
      batch = snapshot.generation.batch,
      position,
      subscriptions,
    );
    self.park_changed.notify_one();
  }

  fn account_interruption(
    &self,
    position: u64,
    jobs: &[LiveMatchJob],
    mut update: impl FnMut(&mut Subscription, &LiveMatchJob) -> bool,
  ) {
    let failures: Vec<_> = {
      let mut state = self.state.lock().unwrap();
      jobs
        .iter()
        .filter_map(|job| {
          let sub = state.subscriptions.get_mut(&job.version)?;
          let version = sub.version.upgrade()?;
          if sub.position == position && version.active() && update(sub, job) {
            state.remove(job.version);
            return Some(version);
          }
          None
        })
        .collect()
    };
    for version in failures {
      version.fail(CATCH_UP);
    }
  }

  fn ready_to_match(
    &self,
    snapshot: &Snapshot,
    mut jobs: Vec<LiveMatchJob>,
    documents: usize,
  ) -> Vec<LiveMatchJob> {
    let mut exhausted = Vec::new();
    {
      let state = self.state.lock().unwrap();
      if !state.current(snapshot) {
        return Vec::new();
      }
      jobs.retain(|job| {
        let Some(sub) = state.subscriptions.get(&job.version) else {
          return false;
        };
        if sub.checked + documents > MAX_TOTAL {
          exhausted.push(job.version);
          return false;
        }
        true
      });
    }
    self.end_jobs(snapshot, exhausted);
    jobs
  }

  fn interrupted(
    &self,
    position: u64,
    jobs: &[LiveMatchJob],
    attributable: bool,
    documents: usize,
  ) {
    self.account_interruption(position, jobs, |sub, job| {
      sub.individual = true;
      sub.deferred = job.individual;
      if attributable {
        sub.interruptions += 1;
        sub.checked += documents;
      }
      attributable && sub.interruptions >= MAX_INTERRUPTS
    });
  }

  /// Commit matched results; false when the generation was replaced first (nothing more is
  /// committed).
  async fn commit(
    &self,
    snapshot: &Snapshot,
    position: u64,
    next: u64,
    documents: usize,
    matched: Vec<MatchResult>,
  ) -> bool {
    for (id, matches) in matched {
      #[cfg(test)]
      {
        let gate = self.before_interval_commit.lock().unwrap().take();
        if let Some(gate) = gate {
          gate.stop().await;
        }
      }
      let started_at = Instant::now();
      let failure = {
        let mut state = self.state.lock().unwrap();
        if state.generation.as_ref() != Some(&snapshot.generation) {
          return false;
        }
        let Some(failure) = snapshot.with_lease(Instant::now() + WORK, || {
          let sub = state.subscriptions.get_mut(&id)?;
          let version = sub.version.upgrade()?;
          if sub.position != position
            || !version.active()
            || sub
              .parked_since
              .is_some_and(|since| since.elapsed() >= self.park_max)
          {
            return None;
          }
          let enqueue = match matches {
            Ok(matches) => version.live(matches),
            Err(_) => return state.remove(id).map(|_| (version, CATCH_UP, false)),
          };
          let reason = if matches!(enqueue, Enqueue::VersionFull) {
            VERSION_OUTPUT_LIMIT
          } else {
            CATCH_UP
          };
          if enqueue != Enqueue::Queued || !version.active() {
            return state
              .remove(id)
              .map(|_| (version, reason, enqueue == Enqueue::OutputFull));
          }
          sub.advance(next, snapshot.max_seq, documents);
          state.advanced(id, next);
          None
        }) else {
          return false;
        };
        failure
      };
      self
        .metrics
        .live_stages
        .with_label_values(&["enqueue"])
        .inc_by(started_at.elapsed().as_secs_f64());
      if let Some((version, reason, slow)) = failure {
        version.fail(reason);
        if slow {
          version.slow();
        }
      }
    }
    true
  }

  async fn match_batch(
    &self,
    source: Option<&Arc<LiveIndex>>,
    snapshot: &Arc<Snapshot>,
    batch: &[LiveMatchJob],
    now: u64,
    started: Arc<OnceLock<Instant>>,
  ) -> std::result::Result<Vec<MatchResult>, LiveWorkError> {
    let Some(source) = source.cloned() else {
      return Ok(
        batch
          .iter()
          .map(|job| (job.version, Ok(Vec::new())))
          .collect(),
      );
    };
    let metrics = Arc::clone(&self.metrics);
    #[cfg(test)]
    let (shared, mut individual) = {
      let shared = self.before_live_match.lock().unwrap().take();
      let mut individual = self.before_individual_match.lock().unwrap();
      let individual = (batch.len() == 1
        && batch[0].individual
        && individual
          .as_ref()
          .is_some_and(|gate| gate.0 == batch[0].version))
      .then(|| individual.take().unwrap().1);
      (shared, individual)
    };
    let batch: Vec<_> = batch
      .iter()
      .map(|job| (job.version, Arc::clone(&job.filters)))
      .collect();
    let matched = self
      .limits
      .live
      .run(Arc::clone(snapshot), move |budget| {
        budget.check()?;
        let _work = QueryWorkScope::enter(&metrics, QueryPath::Live);
        #[cfg(test)]
        if let Some(gate) = shared {
          gate.stop_for(WORK * 4);
        }
        Ok(source.match_batch(&batch, now, budget, &metrics, || {
          let _ = started.set(Instant::now());
          #[cfg(test)]
          if let Some(gate) = individual.take() {
            gate.stop_for(WORK * 4);
          }
        }))
      })
      .await?;
    #[cfg(test)]
    self
      .own_cost_failures
      .lock()
      .unwrap()
      .extend(matched.iter().filter_map(|(version, result)| {
        result
          .as_ref()
          .is_err_and(|error| matches!(error, MatchFailure::Cost))
          .then_some(*version)
      }));
    Ok(matched)
  }

  fn end_jobs(&self, snapshot: &Snapshot, ids: Vec<u64>) {
    if ids.is_empty() {
      return;
    }
    let versions: Vec<_> = {
      let mut state = self.state.lock().unwrap();
      if !state.current(snapshot) {
        return;
      }
      ids
        .into_iter()
        .filter_map(|id| state.remove(id)?.version.upgrade())
        .collect()
    };
    for version in versions {
      version.fail(CATCH_UP);
    }
  }
}

#[derive(Clone)]
struct LiveMatchJob {
  version: u64,
  filters: Arc<QuerySet>,
  individual: bool,
  remaining: usize,
}

struct MatchInterval {
  fields: Fields,
  snapshot: Arc<Snapshot>,
  start: u64,
  end: u64,
  now: u64,
  limit: usize,
  raw_limit: usize,
  singleton: Option<Arc<OnceLock<(Admission, Instant)>>>,
  /// Also build the OpenSearch documents of the visible events.
  percolate: bool,
  #[cfg(test)]
  before_read: Option<crate::test_fixture::BlockingGate>,
  #[cfg(test)]
  before_origin: Option<crate::test_fixture::BlockingGate>,
}

struct Interval {
  end: u64,
  documents: usize,
  index: Option<LiveIndex>,
  /// OpenSearch documents of the visible events, for the percolator.
  percolated: Vec<(EventId, serde_json::Value)>,
}

/// The percolate document of `event`: only `content` (leaf queries touch `content.*` alone; the
/// rest of the query is evaluated in Rust).
fn percolated_document(event: &Event) -> (EventId, serde_json::Value) {
  (event.id, argus_os::percolate_document(event))
}

pub(crate) type LiveEvents = HashMap<u64, (Event, usize)>;

struct LiveIndex {
  searcher: Searcher,
  documents: LiveDocuments,
  memo: Mutex<MatchCache>,
  /// The percolated leaf truth of the documents (OpenSearch backend).
  texts: Option<crate::os::LeafTruth>,
}

enum LiveDocuments {
  Ram {
    docs: Vec<Vec<Option<Admission>>>,
    events: LiveEvents,
  },
  Published(Box<PublishedDocument>),
}

struct PublishedDocument {
  address: DocAddress,
  admission: Admission,
  event: Event,
  size: usize,
}

#[derive(Default)]
struct MatchCache {
  entries: HashMap<[u8; 32], CachedMatch>,
  bytes: usize,
}

struct CachedMatch {
  hits: Vec<Admission>,
  candidates: usize,
  raw_work: usize,
}

impl LiveIndex {
  fn match_batch(
    &self,
    batch: &[(u64, Arc<QuerySet>)],
    now: u64,
    parent: &Budget,
    metrics: &Metrics,
    mut before: impl FnMut(),
  ) -> Vec<MatchResult> {
    let mut memo = self.memo.lock().unwrap();
    batch
      .iter()
      .map(|(version, plan)| {
        if let Err(error) = parent.check() {
          return (*version, Err(MatchFailure::Failed(error)));
        }
        before();
        let mut budget = parent.subtask(
          SUBSCRIPTION_WORK,
          SUBSCRIPTION_CANDIDATES,
          SUBSCRIPTION_RAW_WORK,
        );
        let matches = self
          .match_subscription(plan, now, &mut budget, &mut memo, metrics)
          .map_err(|error| {
            if error.code == Failure::EXPENSIVE.code && parent.check().is_ok() {
              MatchFailure::Cost
            } else {
              MatchFailure::Failed(error)
            }
          });
        (*version, matches)
      })
      .collect()
  }

  fn match_subscription(
    &self,
    plan: &QuerySet,
    now: u64,
    budget: &mut Budget,
    memo: &mut MatchCache,
    metrics: &Metrics,
  ) -> Result<Vec<Admission>> {
    let mut unique = Vec::new();
    for filter in &plan.filters {
      budget.check()?;
      if let Some(cached) = memo.entries.get(&filter.key) {
        metrics.live_cache.with_label_values(&["hit"]).inc();
        budget.candidates += cached.candidates;
        budget.raw_bytes += cached.raw_work;
        budget.check()?;
        unique.extend_from_slice(&cached.hits);
        continue;
      }
      metrics.live_cache.with_label_values(&["miss"]).inc();
      let start_candidates = budget.candidates;
      let start_raw = budget.raw_bytes;
      let query = &filter.compiled;
      let hits = match &self.documents {
        LiveDocuments::Ram { docs, events } => query.live_matches(
          &self.searcher,
          docs,
          events,
          now,
          self.texts.as_ref(),
          budget,
        )?,
        LiveDocuments::Published(doc) => query
          .live_match_at(
            &self.searcher,
            doc.address,
            &doc.event,
            doc.size,
            now,
            self.texts.as_ref(),
            budget,
          )?
          .then_some(doc.admission)
          .into_iter()
          .collect(),
      };
      unique.extend_from_slice(&hits);
      let bytes = std::mem::size_of::<CachedMatch>()
        + 32
        + hits.capacity() * std::mem::size_of::<Admission>();
      if memo.bytes + bytes <= MATCH_CACHE_BYTES {
        memo.bytes += bytes;
        memo.entries.insert(
          filter.key,
          CachedMatch {
            hits,
            candidates: budget.candidates - start_candidates,
            raw_work: budget.raw_bytes - start_raw,
          },
        );
      } else {
        metrics.live_cache.with_label_values(&["full"]).inc();
      }
    }
    if plan.filters.len() > 1 {
      unique.sort_unstable_by_key(|admission| (admission.origin, admission.id));
      unique.dedup();
    }
    budget.check()?;
    Ok(unique)
  }
}

#[cfg(test)]
pub(crate) fn measure_ram(
  fields: &Fields,
  snapshot: &Arc<Snapshot>,
  start: u64,
  now: u64,
  jobs: Arc<BTreeMap<u64, Arc<QuerySet>>>,
  budget: &mut Budget,
) -> Result<Vec<(u64, Vec<Admission>)>> {
  let interval = MatchInterval {
    percolate: false,
    fields: fields.clone(),
    snapshot: Arc::clone(snapshot),
    start,
    end: snapshot.max_seq,
    now,
    limit: MAX_DOCUMENTS,
    raw_limit: MAX_PREPARATION_BYTES,
    singleton: None,
    before_read: None,
    before_origin: None,
  }
  .build(budget)?;
  if interval.end != snapshot.max_seq {
    return Err(Failure::EXPENSIVE);
  }
  let jobs: Vec<_> = jobs
    .iter()
    .map(|(id, job)| (*id, Arc::clone(job)))
    .collect();
  let Some(index) = interval.index else {
    return Ok(jobs.into_iter().map(|(id, _)| (id, Vec::new())).collect());
  };
  index
    .match_batch(&jobs, now, budget, &Metrics::new().unwrap(), || {})
    .into_iter()
    .map(|(id, matches)| Ok((id, matches?)))
    .collect()
}

impl MatchInterval {
  fn build(self, budget: &mut Budget) -> Result<Interval> {
    #[cfg(test)]
    let mut before_read = self.before_read;
    #[cfg(test)]
    if let Some(gate) = self.before_origin {
      gate.stop_for(WORK * 4);
    }
    let source = &self.snapshot.searcher;
    let segments = source.segment_readers();
    let inverted = segments
      .iter()
      .map(|segment| read(segment.inverted_index(self.fields.origin_seq)))
      .collect::<Result<Vec<_>>>()?;
    let lower = Term::from_field_u64(self.fields.origin_seq, self.start);
    let upper = Term::from_field_u64(self.fields.origin_seq, self.end);
    let streams = inverted
      .iter()
      .map(|index| {
        read(
          index
            .terms()
            .range()
            .gt(lower.serialized_value_bytes())
            .le(upper.serialized_value_bytes())
            .into_stream(),
        )
      })
      .collect::<Result<Vec<_>>>()?;
    let mut merger = TermMerger::new(streams);
    let mut ram = None;
    let mut events = LiveEvents::new();
    let mut percolated = Vec::new();
    let mut raw = 0;
    let mut documents = 0;
    let mut latest = self.start;
    let mut stopped = false;
    while merger.advance() {
      budget.check()?;
      let origin = u64::from_be_bytes(merger.key().try_into().map_err(|_| Failure::UNAVAILABLE)?);
      let mut selected = None;
      for (ord, info) in merger.current_segment_ords_and_term_infos() {
        let mut postings =
          read(inverted[ord].read_postings_from_terminfo(&info, IndexRecordOption::Basic))?;
        while postings.doc() != TERMINATED {
          budget.check()?;
          let doc = postings.doc();
          postings.advance();
          if segments[ord].is_deleted(doc) {
            continue;
          }
          if selected.replace(DocAddress::new(ord as u32, doc)).is_some() {
            return Err(Failure::UNAVAILABLE);
          }
        }
      }
      let Some(doc) = selected else { continue };
      if documents == self.limit {
        stopped = true;
        break;
      }
      if let Some(singleton) = &self.singleton {
        let keys = read(segments[doc.segment_ord as usize].fast_fields().bytes("id"))?
          .ok_or(Failure::UNAVAILABLE)?;
        let ord = keys
          .term_ords(doc.doc_id)
          .next()
          .ok_or(Failure::UNAVAILABLE)?;
        let mut key = Vec::new();
        if !read(keys.ord_to_bytes(ord, &mut key))? {
          return Err(Failure::UNAVAILABLE);
        }
        let id = EventId::from_bytes(
          key
            .as_slice()
            .try_into()
            .map_err(|_| Failure::UNAVAILABLE)?,
        );
        // Recorded by the running worker, before decoding the stored document.
        let _ = singleton.set((Admission { id, origin }, Instant::now()));
      }
      #[cfg(test)]
      if let Some(gate) = before_read.take() {
        gate.stop_for(WORK * 4);
      }
      let (event, size) = read(self.fields.stored_indexed_event_with_size(source, doc))?;
      budget.raw_bytes = budget.raw_bytes.saturating_add(size);
      budget.check()?;
      if raw + size > self.raw_limit {
        if documents == 0 {
          // One document can exceed the cap or take too long to
          // reindex. Use its existing postings for this slice.
          let event = event.event;
          let visible = visible(&event, self.now);
          let percolated = if self.percolate && visible {
            vec![percolated_document(&event)]
          } else {
            Vec::new()
          };
          return Ok(Interval {
            end: origin,
            documents: 1,
            index: visible.then(|| LiveIndex {
              searcher: source.clone(),
              documents: LiveDocuments::Published(Box::new(PublishedDocument {
                address: doc,
                admission: Admission {
                  origin,
                  id: event.id,
                },
                event,
                size,
              })),
              memo: Mutex::default(),
              texts: None,
            }),
            percolated,
          });
        }
        stopped = true;
        break;
      }
      let seq = read(
        source
          .segment_reader(doc.segment_ord)
          .fast_fields()
          .u64("seq"),
      )?
      .first(doc.doc_id)
      .ok_or(Failure::UNAVAILABLE)?;
      raw += size;
      documents += 1;
      latest = origin;
      if !visible(&event.event, self.now) {
        continue;
      }
      if ram.is_none() {
        let index = Index::create_in_ram(self.fields.schema.clone());
        read(self.fields.register(&index))?;
        let writer = read(index.writer_with_num_threads::<IndexDocument>(1, 15_000_000))?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        ram = Some((index, writer));
      }
      let (_, writer) = ram.as_ref().unwrap();
      read(writer.add_document(read(self.fields.document(&event, seq, origin))?))?;
      if self.percolate {
        percolated.push(percolated_document(&event.event));
      }
      events.insert(origin, (event.event, size));
    }
    let index = if let Some((index, mut writer)) = ram {
      read(writer.commit())?;
      read(writer.wait_merging_threads())?;
      let reader: tantivy::IndexReader = read(
        index
          .reader_builder()
          .reload_policy(ReloadPolicy::Manual)
          .try_into(),
      )?;
      let searcher = reader.searcher();
      let mut docs = Vec::new();
      for segment in searcher.segment_readers() {
        let origins = read(segment.fast_fields().u64("origin_seq"))?;
        docs.push(
          (0..segment.max_doc())
            .map(|doc| {
              let origin = origins.first(doc)?;
              let (event, _) = events.get(&origin)?;
              Some(Admission {
                origin,
                id: event.id,
              })
            })
            .collect(),
        );
      }
      Some(LiveIndex {
        searcher,
        documents: LiveDocuments::Ram { docs, events },
        memo: Mutex::default(),
        texts: None,
      })
    } else {
      None
    };
    Ok(Interval {
      end: if stopped { latest } else { self.end },
      documents,
      index,
      percolated,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    search::Keys,
    test_fixture::{event, published},
  };
  use std::collections::BTreeSet;

  #[test]
  fn live_keys_share_equivalent_filters_and_ignore_spans() {
    let keys = Keys::new();
    let one: Filter = serde_json::from_value(serde_json::json!({
        "#t": ["z", "a", "z"], "limit": 1, "search": "sample kind:1",
    }))
    .unwrap();
    let two: Filter = serde_json::from_value(serde_json::json!({
        "#t": ["a", "z"], "limit": 100, "search": "  (sample kind:1)  ",
    }))
    .unwrap();
    let fields = Fields::default();
    let context = QueryContext {
      now: 200,
      keys: &keys,
    };
    let query = argus_query::parse("sample kind:1").unwrap();
    let spaced = argus_query::parse("  (sample kind:1)  ").unwrap();
    assert_ne!(query.ast.span, spaced.ast.span);
    let one = FilterQuery::new(&fields, &query, one, &context).unwrap();
    let two_key = FilterQuery::new(&fields, &spaced, two.clone(), &context)
      .unwrap()
      .key;
    assert_eq!(one.key, two_key);
    let different = FilterQuery::new(
      &fields,
      &argus_query::parse("sample kind:2").unwrap(),
      two,
      &context,
    )
    .unwrap();
    assert_ne!(one.key, different.key);
  }

  /// Live subscriptions with quotes deliver exactly what they delivered
  /// when every document was a quote candidate, in RAM ranges.
  #[test]
  fn ram_quote_matches_equal_the_all_candidates_path() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let hazards = [
      "", "\u{301}", "\u{3099}", "\u{ff9e}", "\u{fe0f}", "\u{200d}", "\u{600}", "\u{1161}", "x",
      "日", " ", "ｶ",
    ];
    let mut events = Vec::new();
    for phrase in [
      "今日は寒い",
      "ずんだもん",
      "Argus",
      "yabu.me",
      "おはようございます",
    ] {
      for hazard in hazards {
        events.push(event(&format!("{hazard}{phrase}"), 1, 100, &[]));
        events.push(event(
          &format!("{phrase}{hazard}"),
          1,
          100,
          &[&["t", "rust"]],
        ));
      }
    }
    events.push(event("今日は寒い", 1, 100, &[&["expiration", "150"]]));
    let snapshot = Arc::new(published(
      &fields,
      root.path(),
      3,
      events.iter().cloned().zip(1..),
    ));
    let keys = Keys::new();
    let context = QueryContext {
      now: 200,
      keys: &keys,
    };
    for text in [
      "\"今日は寒い\"",
      "\"ずんだもん\"",
      "\"Argus\"",
      "\"yabu.me\"",
      "\"おはようございます\"",
      "\"は寒\" -t:rust",
      "\"今日は寒い\" OR \"Argus\"",
      "-\"今日は寒い\" kind:1",
    ] {
      let query = argus_query::parse(text).unwrap();
      let narrowed = FilterQuery::new(&fields, &query, Filter::default(), &context).unwrap();
      let oracle = FilterQuery {
        compiled: crate::search::CompiledQuery::all_candidates(
          &fields,
          &query,
          Filter::default(),
          &context,
          crate::search::Ranking::default(),
          true,
        )
        .unwrap(),
        key: [0xff; 32],
        bytes: 0,
      };
      assert_ne!(narrowed.key, oracle.key);
      let jobs: Vec<_> = [narrowed, oracle]
        .into_iter()
        .enumerate()
        .map(|(n, filter)| {
          (
            n as u64,
            Arc::new(QuerySet {
              filters: vec![filter],
              _memory: None,
              _leaves: None,
            }),
          )
        })
        .collect();
      let budget = &mut Budget::new(Instant::now() + WORK);
      let mut delivered = [Vec::new(), Vec::new()];
      let mut position = 0;
      while position < snapshot.max_seq {
        let work = MatchInterval {
          percolate: false,
          fields: fields.clone(),
          snapshot: Arc::clone(&snapshot),
          start: position,
          end: snapshot.max_seq,
          now: 200,
          limit: 16,
          raw_limit: MAX_PREPARATION_BYTES,
          singleton: None,
          before_read: None,
          before_origin: None,
        };
        let interval = work.build(budget).unwrap();
        assert!(interval.end > position);
        if let Some(index) = interval.index {
          for (n, result) in index.match_batch(&jobs, 200, budget, &Metrics::new().unwrap(), || {})
          {
            delivered[n as usize].extend(result.unwrap().into_iter().map(|admission| admission.id));
          }
        }
        position = interval.end;
      }
      assert_eq!(delivered[0], delivered[1], "{text}");
      if let Some(literal) = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .filter(|t| !t.contains('"'))
      {
        let expected: Vec<_> = events
          .iter()
          .filter(|e| {
            visible(e, 200)
              && argus_text::quote_matches(e.content.expose(), &argus_text::fold_quote(literal))
          })
          .map(|e| e.id)
          .collect();
        assert_eq!(delivered[0], expected, "{text}");
      }
    }
  }

  #[test]
  fn ram_ranges_match_disk_with_holes_duplicate_filters_and_same_evaluation_time() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let first = event("雪が降った", 1, 100, &[&["t", "first"]]);
    let second = event("雪が降る", 1, 101, &[&["t", "second"]]);
    let expired = event("雪が降る", 1, 102, &[&["expiration", "200"]]);
    let unrelated = event("雪が溶けた", 1, 102, &[]);
    let snapshot = Arc::new(published(
      &fields,
      root.path(),
      3,
      [
        (first.clone(), 100),
        (second.clone(), 3_000_000),
        (expired, 3_000_500),
        (unrelated, 3_004_001),
      ],
    ));
    let keys = Keys::new();
    let parse = || argus_query::parse("\"雪が降\" -t:excluded").unwrap();
    let context = QueryContext {
      now: 200,
      keys: &keys,
    };
    let filter = || FilterQuery::new(&fields, &parse(), Filter::default(), &context).unwrap();
    let jobs = Arc::new(BTreeMap::from([
      (
        1,
        Arc::new(QuerySet {
          filters: vec![filter(), filter()],
          _memory: None,
          _leaves: None,
        }),
      ),
      (
        2,
        Arc::new(QuerySet {
          filters: vec![filter()],
          _memory: None,
          _leaves: None,
        }),
      ),
    ]));
    let budget = &mut Budget::new(Instant::now() + WORK);
    let disk = CompiledQuery::new(
      &fields,
      &parse(),
      Filter::default(),
      &QueryContext {
        now: 200,
        keys: &keys,
      },
    )
    .unwrap()
    .search(
      &fields,
      &snapshot.searcher,
      &QueryContext {
        now: 200,
        keys: &keys,
      },
      200,
      false,
      budget,
    )
    .unwrap()
    .into_iter()
    .map(|hit| hit.admission.id)
    .collect::<BTreeSet<_>>();
    let mut position = 0;
    let mut result = Vec::new();
    while position < snapshot.max_seq {
      let work = MatchInterval {
        percolate: false,
        fields: fields.clone(),
        snapshot: Arc::clone(&snapshot),
        start: position,
        end: snapshot.max_seq,
        now: 200,
        limit: 1,
        raw_limit: MAX_PREPARATION_BYTES,
        singleton: None,
        before_read: None,
        before_origin: None,
      };
      let interval = work.build(budget).unwrap();
      assert!(interval.end > position);
      if let Some(index) = interval.index {
        let jobs: Vec<_> = jobs
          .iter()
          .map(|(id, job)| (*id, Arc::clone(job)))
          .collect();
        let matches = index.match_batch(&jobs, 200, budget, &Metrics::new().unwrap(), || {});
        let first = matches[0].1.as_ref().unwrap();
        let second = matches[1].1.as_ref().unwrap();
        assert_eq!(first, second);
        result.extend(first.iter().map(|admission| admission.id));
      }
      position = interval.end;
    }
    assert_eq!(result, vec![first.id, second.id]);
    assert_eq!(result.into_iter().collect::<BTreeSet<_>>(), disk);
  }
}
