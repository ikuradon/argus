//! Live delivery: after a subscription's initial search (bounded to P), each new P of the index
//! brings the documents with `origin_seq` in (position, P], fetched from OpenSearch with their
//! events in ascending order. Their word and quote leaves are answered by the percolator
//! ([`crate::os::LeafRegistry`]); the rest of every subscription's query and its NIP-01
//! conditions are evaluated in Rust ([`argus_os::eval::LiveQuery`]) on the document's indexed
//! fields, and expiry at the time of the step.
//!
//! A step that runs out of time shrinks (down to one document) and, when one document keeps
//! failing, parks its position until the index moves on; parked subscriptions close after
//! `live_park_max`.

use std::{
  collections::{BTreeMap, BTreeSet, HashMap},
  sync::{Arc, Mutex, Weak},
  time::{Duration, Instant},
};

use argus_nostr::{EventId, Filter};
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::{
  Failure, Result,
  metrics::{LivePublication, Metrics, PublicationState},
  os::{LeafTruth, OsBackend},
  resources::{Limits, LiveWorkError, SubscriptionMemory},
  search::{Admission, Budget, Keys, QueryPath, QueryWorkScope, visible},
  view::{View, Views, WORK},
  ws::{Enqueue, VERSION_OUTPUT_LIMIT, Version},
};

/// Documents per step, which is also the size of one feed read: 128 events at the 256 KiB
/// `event_bytes` limit are 32 MiB of `_source`, well inside the client's 64 MiB response cap,
/// so a window of maximal events never fails the read the same way on every retry.
const MAX_DOCUMENTS: usize = 128;
const SUBSCRIPTIONS_PER_JOB: usize = 32;
const SUBSCRIPTION_WORK: Duration = Duration::from_millis(80);
const SUBSCRIPTION_RAW_WORK: usize = 8 * 1024 * 1024;
const MATCH_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREPARATION_BYTES: usize = 2 * 1024 * 1024;
const MIN_PREPARATION_BYTES: usize = 128 * 1024;
const MAX_SHARED_FAILURES: usize = 2;
const MAX_TOTAL: usize = 10_000;
const MAX_INTERRUPTS: usize = 2;
pub(crate) const CATCH_UP: &str = "error: live catch-up unavailable";

/// One filter of a live subscription: its query, its NIP-01 conditions (normalized), the keys and
/// the time it was registered with (relative dates keep that time, as in the initial search).
pub(crate) struct FilterQuery {
  /// Equal for filters that match the same documents (the match cache key).
  pub key: [u8; 32],
  pub bytes: usize,
  /// The query compiled for matching; None if it cannot be translated (then it matches nothing).
  compiled: Option<argus_os::eval::LiveQuery>,
}

impl FilterQuery {
  pub fn new(query: ParsedQuery, mut wire: Filter, keys: &Keys, evaluated: u64) -> Result<Self> {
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
    let keys: Keys = query
      .nip05
      .iter()
      .filter_map(|id| Some((id.clone(), *keys.get(id)?)))
      .collect();
    let named: Vec<_> = query
      .nip05
      .iter()
      .map(|id| (&id.name, &id.domain, keys.get(id)))
      .collect();
    let encoded =
      serde_json::to_vec(&(semantic(&query.ast), &wire, named)).expect("query key serializes");
    let key = Sha256::digest(&encoded).into();
    let values = wire.ids.as_ref().map_or(0, Vec::len)
      + wire.authors.as_ref().map_or(0, Vec::len)
      + wire.kinds.as_ref().map_or(0, Vec::len)
      + wire.tags().map(|(_, values)| values.len()).sum::<usize>();
    // The parsed query (about its canonical form twice), each wire value and the key material.
    let bytes = query.canonical().len() * 4 + values * 256 + encoded.len() * 2 + 1024;
    let context = argus_os::Context {
      now: evaluated,
      keys: &keys,
    };
    // The query was translated when it was registered; a query that cannot be is not live.
    let compiled = argus_os::eval::LiveQuery::new(&query, &wire, &context).ok();
    Ok(Self {
      key,
      bytes,
      compiled,
    })
  }

  /// Whether the document `document` of event `id` matches, its text leaves answered by `truth`.
  fn matches(&self, id: &EventId, document: &serde_json::Value, truth: &LeafTruth) -> bool {
    let leaf = |leaf: &argus_os::LeafId| truth.get(leaf).is_some_and(|ids| ids.contains(id));
    self
      .compiled
      .as_ref()
      .is_some_and(|compiled| compiled.matches(document, &leaf))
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
  /// The percolator leaves of the filters.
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

/// How the steps at one position fared: how far they shrank, and their failures.
#[derive(PartialEq, Eq)]
struct PreparationRetry {
  raw_limit: usize,
  /// The `origin_seq` of the one document the last step at one document ran out of time on.
  failed_document: Option<u64>,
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
  fn exhausted(&mut self, document: Option<u64>) -> bool {
    if self.raw_limit == 0 {
      return if let Some(document) = document {
        self.failed_document.replace(document) == Some(document)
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
  /// The store, batch and P of the view adopted last.
  store: Option<String>,
  batch: u64,
  seq: u64,
  targets: BTreeSet<u64>,
  adoption: Instant,
  publication: LivePublication,
  parked_positions: BTreeSet<u64>,
}

impl LiveState {
  /// Adopt a view of a new mirrored batch (or a new store). Parked positions are retried: the
  /// batch may have replaced what they failed on. Subscriptions of another store end: their
  /// positions mean nothing in this one.
  fn adopt(&mut self, view: &View, at: Instant) -> Vec<Arc<Version>> {
    if self.store.as_deref() == Some(view.store_id.as_str())
      && (self.batch, self.seq) == (view.batch, view.max_seq)
    {
      return Vec::new();
    }
    let mut ended = Vec::new();
    if self
      .store
      .as_ref()
      .is_some_and(|store| *store != view.store_id)
    {
      let ids: Vec<_> = self.subscriptions.keys().copied().collect();
      ended = ids
        .into_iter()
        .filter_map(|id| self.remove(id)?.version.upgrade())
        .collect();
      tracing::warn!(
        phase = "live_store_changed",
        subscriptions = ended.len(),
        "the index belongs to another store; live subscriptions end"
      );
    }
    self.incomplete();
    if !self.parked_positions.is_empty() {
      self.parked_positions.clear();
      self.metrics.live_reader_parked.set(0);
    }
    self.store = Some(view.store_id.clone());
    self.batch = view.batch;
    self.seq = view.max_seq;
    self.adoption = at;
    self.targets = self
      .subscriptions
      .iter()
      .filter(|(_, sub)| {
        sub.position < view.max_seq
          && sub
            .version
            .upgrade()
            .is_some_and(|version| version.active())
      })
      .map(|(id, _)| *id)
      .collect();
    self.publication = LivePublication {
      batch: view.batch,
      seq: view.max_seq,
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
    ended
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

  /// Whether a step for `view` still applies: the same store (a later P only adds documents).
  fn current(&self, view: &View) -> bool {
    self.store.as_deref() == Some(view.store_id.as_str())
  }
}

pub(crate) struct LiveHub {
  metrics: Arc<Metrics>,
  state: Arc<Mutex<LiveState>>,
  changed: Notify,
  park_changed: Notify,
  park_max: Duration,
  views: Arc<Views>,
  limits: Arc<Limits>,
  os: Arc<OsBackend>,
  #[cfg(test)]
  pub before_catch_up: Mutex<Option<crate::test_fixture::Gate>>,
  #[cfg(test)]
  pub before_interval_commit: Mutex<Option<crate::test_fixture::Gate>>,
  /// Blocks the live worker as it starts to prepare a step's fetched documents.
  #[cfg(test)]
  pub before_live_prepare: Mutex<Option<crate::test_fixture::BlockingGate>>,
  /// Blocks a step's fetch (before any document is known).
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
  /// Evaluating this subscription takes this long (an expensive query).
  #[cfg(test)]
  pub slow_match: Mutex<Option<(u64, Duration)>>,
}

impl LiveHub {
  pub fn new(
    views: Arc<Views>,
    limits: Arc<Limits>,
    metrics: Arc<Metrics>,
    os: Arc<OsBackend>,
  ) -> Self {
    let state = Arc::new(Mutex::new(LiveState {
      subscriptions: BTreeMap::new(),
      metrics: Arc::clone(&metrics),
      store: None,
      batch: 0,
      seq: 0,
      targets: BTreeSet::new(),
      adoption: Instant::now(),
      publication: LivePublication::default(),
      parked_positions: BTreeSet::new(),
    }));
    Self {
      metrics,
      state,
      changed: Notify::new(),
      park_changed: Notify::new(),
      park_max: Duration::from_secs(u64::from(limits.config.live_park_max)),
      views,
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
      slow_match: Mutex::default(),
    }
  }

  /// Continue `version` live from `position` of `store` (where its initial search ended).
  pub fn register(
    &self,
    version: &Arc<Version>,
    filters: Arc<QuerySet>,
    position: u64,
    store: &str,
  ) {
    if !version.active() {
      return;
    }
    let mut state = self.state.lock().unwrap();
    if !version.active() {
      return;
    }
    // The hub adopted another store while the initial search ran: the position means nothing there.
    if state
      .store
      .as_deref()
      .is_some_and(|adopted| adopted != store)
    {
      drop(state);
      version.fail(CATCH_UP);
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
    let mut updates = self.views.updates();
    let mut worker = self.limits.live.updates();
    let mut round = BTreeSet::new();
    let mut retries = BTreeMap::<u64, PreparationRetry>::new();
    let mut seq = None;
    loop {
      let latest = updates.borrow_and_update().clone();
      if let Some(view) = &latest {
        let ended = self.state.lock().unwrap().adopt(view, Instant::now());
        if !ended.is_empty() {
          retries.clear();
          round.clear();
        }
        for version in ended {
          version.fail(CATCH_UP);
        }
      }
      let busy = worker.borrow_and_update().busy;
      if !busy && let Ok(view) = self.views.selected() {
        let adopted = (view.batch, view.max_seq);
        if seq.replace(adopted) != Some(adopted) {
          // Read failures count per mirrored batch: a new one retries them. How far a position's
          // steps shrank stays, or a step too large for its time would start over and never
          // deliver.
          for retry in retries.values_mut() {
            retry.read_failures = 0;
          }
        }
        if let Some((start, jobs)) = self.jobs(&view, &mut round, &mut retries) {
          let mut retry = retries.remove(&start).unwrap_or_default();
          #[cfg(test)]
          {
            let gate = self.before_catch_up.lock().unwrap().take();
            if let Some(gate) = gate {
              gate.stop().await;
            }
          }
          self.catch_up(&view, start, jobs, &mut retry).await;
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
    view: &View,
    round: &mut BTreeSet<u64>,
    retries: &mut BTreeMap<u64, PreparationRetry>,
  ) -> Option<(u64, Vec<LiveMatchJob>)> {
    let mut state = self.state.lock().unwrap();
    if !state.current(view) {
      return None;
    }
    let end = view.max_seq;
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
      // Parked positions keep theirs: after the next P they resume where they were (shrunk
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

  /// One step from `position`: fetch, prepare, percolate, match and commit.
  async fn catch_up(
    &self,
    view: &View,
    position: u64,
    jobs: Vec<LiveMatchJob>,
    retry: &mut PreparationRetry,
  ) {
    let limit = if retry.raw_limit == 0 {
      1
    } else {
      jobs
        .iter()
        .map(|job| job.remaining.max(1))
        .min()
        .unwrap_or(MAX_DOCUMENTS)
        .min(MAX_DOCUMENTS)
    };
    let preparation = Instant::now();
    #[cfg(test)]
    {
      // Hold the live worker before any document of the step is known.
      let gate = self.before_live_origin.lock().unwrap().take();
      if let Some(gate) = gate {
        let held = self
          .limits
          .live
          .run(move |_| {
            gate.stop_for(WORK * 4);
            Ok(())
          })
          .await;
        match held {
          Ok(()) => {}
          Err(LiveWorkError::WorkerDeadline(_)) => {
            self.preparation_exhausted(view, position, &jobs, retry, None);
            return;
          }
          Err(_) => return,
        }
      }
    }
    let fetched = crate::os::within(
      preparation + WORK,
      self.os.index.feed(position, view.max_seq, limit),
    )
    .await;
    let documents = match fetched {
      Ok(Ok(documents)) => documents,
      Ok(Err(error)) => {
        self.os.error(crate::os::error_kind(&error));
        if matches!(error, argus_os::Error::Timeout) {
          self.preparation_exhausted(view, position, &jobs, retry, None);
        } else {
          self.shared_read_failed(view, position, &jobs, retry);
        }
        return;
      }
      Err(_) => {
        self.preparation_exhausted(view, position, &jobs, retry, None);
        return;
      }
    };
    // The one document of a step shrunk to one, for attributing its failures.
    let single = (retry.raw_limit == 0)
      .then(|| documents.first().map(|document| document.origin_seq))
      .flatten();
    let work = StepWork {
      documents,
      start: position,
      end: view.max_seq,
      limit,
      raw_limit: retry.raw_limit,
      now: self.views.now(),
      #[cfg(test)]
      before_read: self.before_live_prepare.lock().unwrap().take(),
    };
    let result = self.limits.live.run(move |budget| work.build(budget)).await;
    self
      .metrics
      .live_stages
      .with_label_values(&["prepare"])
      .inc_by(preparation.elapsed().as_secs_f64());
    let mut step = match result {
      Ok(step) if step.end > position => step,
      Err(LiveWorkError::WorkerDeadline(_)) => {
        self.preparation_exhausted(view, position, &jobs, retry, single);
        return;
      }
      Err(LiveWorkError::Failed(error)) if error.code == Failure::EXPENSIVE.code => {
        self.preparation_exhausted(view, position, &jobs, retry, single);
        return;
      }
      Err(LiveWorkError::Unstarted) => return,
      Ok(_) | Err(LiveWorkError::Failed(_)) => {
        self.shared_read_failed(view, position, &jobs, retry);
        return;
      }
    };
    if !step.percolated.is_empty() {
      let started = Instant::now();
      let percolation = self.os.leaves.percolate(&step.percolated).await;
      self
        .metrics
        .live_stages
        .with_label_values(&["percolate"])
        .inc_by(started.elapsed().as_secs_f64());
      match percolation {
        Ok(truth) => step.truth = truth,
        Err(error) => {
          self.os.error(crate::os::error_kind(&error));
          if matches!(error, argus_os::Error::Timeout) {
            // Large documents: shrink the step as when preparation runs out of budget, down to
            // one document, so a document that cannot be percolated in time is isolated. Its
            // rows of the requests that answered are cached, so the retry is cheaper.
            self.preparation_exhausted(view, position, &jobs, retry, single);
          } else {
            self.shared_read_failed(view, position, &jobs, retry);
          }
          return;
        }
      }
    }
    let next = step.end;
    let documents = step.documents;
    let step = Arc::new(step);
    let mut jobs = self.ready_to_match(view, jobs, documents);
    while !jobs.is_empty() {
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
      let started = Arc::new(std::sync::OnceLock::new());
      let started_at = Instant::now();
      let matched = self.match_batch(&step, &batch, Arc::clone(&started)).await;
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
          if !self.commit(view, position, next, documents, matched).await {
            return;
          }
          if read_failure {
            self.shared_read_failed(view, position, &batch, retry);
            return;
          }
        }
        Err(LiveWorkError::WorkerDeadline(end)) => {
          let attributable =
            batch[0].individual && started.get().is_some_and(|started| *started < end);
          self.interrupted(position, &batch, attributable, documents);
          return;
        }
        Err(LiveWorkError::Unstarted) => return,
        Err(LiveWorkError::Failed(_)) => {
          self.shared_read_failed(view, position, &batch, retry);
          return;
        }
      }
    }
  }

  fn preparation_exhausted(
    &self,
    view: &View,
    position: u64,
    jobs: &[LiveMatchJob],
    retry: &mut PreparationRetry,
    document: Option<u64>,
  ) {
    if !self.defer_shared(view, position, jobs) {
      return;
    }
    if retry.raw_limit == 0 {
      if retry.exhausted(document) {
        self.park_reader(view, position);
      }
      return;
    }
    retry.exhausted(document);
    tracing::debug!(
      phase = "live_preparation_deferred",
      batch = view.batch,
      position,
      subscriptions = jobs.len(),
      "live preparation exhausted its work budget"
    );
  }

  fn shared_read_failed(
    &self,
    view: &View,
    position: u64,
    jobs: &[LiveMatchJob],
    retry: &mut PreparationRetry,
  ) {
    if !self.defer_shared(view, position, jobs) {
      return;
    }
    retry.read_failures += 1;
    if retry.read_failures >= MAX_SHARED_FAILURES {
      self.park_reader(view, position);
    } else {
      tracing::debug!(
        phase = "live_read_retry",
        batch = view.batch,
        position,
        subscriptions = jobs.len(),
      );
    }
  }

  fn defer_shared(&self, view: &View, position: u64, jobs: &[LiveMatchJob]) -> bool {
    let mut state = self.state.lock().unwrap();
    if !state.current(view) {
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

  fn park_reader(&self, view: &View, position: u64) {
    let mut state = self.state.lock().unwrap();
    if !state.current(view) {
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
      batch = view.batch,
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
    view: &View,
    mut jobs: Vec<LiveMatchJob>,
    documents: usize,
  ) -> Vec<LiveMatchJob> {
    let mut exhausted = Vec::new();
    {
      let state = self.state.lock().unwrap();
      if !state.current(view) {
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
    self.end_jobs(view, exhausted);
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

  /// Commit matched results; false when the store was replaced first (nothing more is
  /// committed).
  async fn commit(
    &self,
    view: &View,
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
        if !state.current(view) {
          return false;
        }
        (|| {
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
          sub.advance(next, view.max_seq, documents);
          state.advanced(id, next);
          None
        })()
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
    step: &Arc<Step>,
    batch: &[LiveMatchJob],
    started: Arc<std::sync::OnceLock<Instant>>,
  ) -> std::result::Result<Vec<MatchResult>, LiveWorkError> {
    if step.items.is_empty() {
      return Ok(
        batch
          .iter()
          .map(|job| (job.version, Ok(Vec::new())))
          .collect(),
      );
    }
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
    #[cfg(test)]
    let slow = *self.slow_match.lock().unwrap();
    let batch: Vec<_> = batch
      .iter()
      .map(|job| (job.version, Arc::clone(&job.filters)))
      .collect();
    let step = Arc::clone(step);
    let matched = self
      .limits
      .live
      .run(move |budget| {
        budget.check()?;
        let _work = QueryWorkScope::enter(&metrics, QueryPath::Live);
        #[cfg(test)]
        if let Some(gate) = shared {
          gate.stop_for(WORK * 4);
        }
        Ok(step.match_batch(&batch, budget, &metrics, |_version| {
          let _ = started.set(Instant::now());
          #[cfg(test)]
          if let Some(gate) = individual.take() {
            gate.stop_for(WORK * 4);
          }
          #[cfg(test)]
          if let Some((slow, duration)) = slow
            && slow == _version
          {
            std::thread::sleep(duration);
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

  fn end_jobs(&self, view: &View, ids: Vec<u64>) {
    if ids.is_empty() {
      return;
    }
    let versions: Vec<_> = {
      let mut state = self.state.lock().unwrap();
      if !state.current(view) {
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

/// The fetched documents of a step, to be prepared on the live worker.
struct StepWork {
  documents: Vec<argus_os::FeedDoc>,
  start: u64,
  /// P.
  end: u64,
  /// How many documents were asked for.
  limit: usize,
  /// The most event bytes the step takes (0: one document).
  raw_limit: usize,
  /// Expiry is checked at this time.
  now: u64,
  #[cfg(test)]
  before_read: Option<crate::test_fixture::BlockingGate>,
}

/// One step of live delivery: the documents in (start, `end`], those still visible prepared for
/// delivery and matching.
struct Step {
  end: u64,
  /// Documents consumed (visible or not).
  documents: usize,
  /// Each visible document: what is delivered and what queries are evaluated against.
  items: Vec<(Admission, serde_json::Value)>,
  /// The percolate documents of `items`.
  percolated: Vec<(EventId, serde_json::Value)>,
  /// Per word or quote leaf, the documents it matches.
  truth: LeafTruth,
  memo: Mutex<MatchCache>,
}

impl StepWork {
  fn build(self, budget: &mut Budget) -> Result<Step> {
    #[cfg(test)]
    if let Some(gate) = self.before_read {
      gate.stop_for(WORK * 4);
    }
    let fetched = self.documents.len();
    let mut items = Vec::new();
    let mut percolated = Vec::new();
    let mut raw = 0;
    let mut documents = 0;
    let mut latest = self.start;
    let mut stopped = false;
    for document in self.documents {
      budget.check()?;
      if document.origin_seq <= latest || document.origin_seq > self.end {
        // The feed is ascending and within (start, end].
        return Err(Failure::UNAVAILABLE);
      }
      let admission = Admission::new(&document.event, document.origin_seq)?;
      let size = admission.event.json.len();
      budget.charge(size)?;
      if documents > 0 && raw + size > self.raw_limit {
        stopped = true;
        break;
      }
      raw += size;
      documents += 1;
      latest = document.origin_seq;
      if !visible(&document.event, self.now) {
        continue;
      }
      let fields = argus_os::match_document(&document.event, document.origin_seq)
        .map_err(|_| Failure::UNAVAILABLE)?;
      percolated.push((
        document.event.id,
        argus_os::percolate_document(&document.event),
      ));
      items.push((admission, fields));
    }
    // Fewer documents than asked for: none are left up to P.
    let end = if stopped || fetched >= self.limit {
      latest
    } else {
      self.end
    };
    Ok(Step {
      end,
      documents,
      items,
      percolated,
      truth: LeafTruth::new(),
      memo: Mutex::default(),
    })
  }
}

#[derive(Default)]
struct MatchCache {
  entries: HashMap<[u8; 32], Vec<usize>>,
  bytes: usize,
}

impl Step {
  fn match_batch(
    &self,
    batch: &[(u64, Arc<QuerySet>)],
    parent: &Budget,
    metrics: &Metrics,
    mut before: impl FnMut(u64),
  ) -> Vec<MatchResult> {
    let mut memo = self.memo.lock().unwrap();
    batch
      .iter()
      .map(|(version, plan)| {
        if let Err(error) = parent.check() {
          return (*version, Err(MatchFailure::Failed(error)));
        }
        let mut budget = parent.subtask(SUBSCRIPTION_WORK, SUBSCRIPTION_RAW_WORK);
        before(*version);
        let matches = self
          .match_subscription(plan, &mut budget, &mut memo, metrics)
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
    budget: &mut Budget,
    memo: &mut MatchCache,
    metrics: &Metrics,
  ) -> Result<Vec<Admission>> {
    let mut matched = BTreeSet::new();
    for filter in &plan.filters {
      budget.check()?;
      if let Some(cached) = memo.entries.get(&filter.key) {
        metrics.live_cache.with_label_values(&["hit"]).inc();
        matched.extend(cached.iter().copied());
        continue;
      }
      metrics.live_cache.with_label_values(&["miss"]).inc();
      let mut hits = Vec::new();
      for (i, (admission, document)) in self.items.iter().enumerate() {
        budget.check()?;
        budget.charge(admission.event.json.len())?;
        if filter.matches(&admission.id, document, &self.truth) {
          hits.push(i);
        }
      }
      matched.extend(hits.iter().copied());
      let bytes = 32 + std::mem::size_of::<Vec<usize>>() + hits.capacity() * 8;
      if memo.bytes + bytes <= MATCH_CACHE_BYTES {
        memo.bytes += bytes;
        memo.entries.insert(filter.key, hits);
      } else {
        metrics.live_cache.with_label_values(&["full"]).inc();
      }
    }
    budget.check()?;
    // In `origin_seq` order, each document once.
    Ok(
      matched
        .into_iter()
        .map(|i| self.items[i].0.clone())
        .collect(),
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_fixture::event;

  fn filter(text: &str, wire: serde_json::Value, evaluated: u64) -> FilterQuery {
    let wire: Filter = serde_json::from_value(wire).unwrap();
    FilterQuery::new(
      argus_query::parse(text).unwrap(),
      wire,
      &Keys::new(),
      evaluated,
    )
    .unwrap()
  }

  #[test]
  fn live_keys_share_equivalent_filters_and_ignore_spans() {
    let one = filter(
      "sample kind:1",
      serde_json::json!({"#t": ["z", "a", "z"], "limit": 1, "search": "sample kind:1"}),
      200,
    );
    let two = filter(
      "  (sample kind:1)  ",
      serde_json::json!({"#t": ["a", "z"], "limit": 100, "search": "  (sample kind:1)  "}),
      300,
    );
    assert_eq!(one.key, two.key);
    let different = filter("sample kind:2", serde_json::json!({"#t": ["a", "z"]}), 200);
    assert_ne!(one.key, different.key);
  }

  /// A step takes the documents in order up to its byte limit (at least one), skips the expired
  /// ones, and ends at P when the feed had fewer than asked for.
  #[test]
  fn steps_shrink_skip_expired_and_end_at_p() {
    let documents = |events: &[argus_nostr::Event]| -> Vec<argus_os::FeedDoc> {
      events
        .iter()
        .zip([3, 5, 9])
        .map(|(event, origin_seq)| argus_os::FeedDoc {
          origin_seq,
          event: event.clone(),
        })
        .collect()
    };
    let events = [
      event("a", 1, 100, &[]),
      event("b", 1, 100, &[&["expiration", "150"]]),
      event("c", 1, 100, &[]),
    ];
    let budget = &mut Budget::new(Instant::now() + WORK);
    let work = |limit, raw_limit| StepWork {
      documents: documents(&events),
      start: 1,
      end: 12,
      limit,
      raw_limit,
      now: 200,
      before_read: None,
    };
    let step = work(256, MAX_PREPARATION_BYTES).build(budget).unwrap();
    assert_eq!((step.end, step.documents), (12, 3));
    let ids: Vec<_> = step.items.iter().map(|(a, _)| a.id).collect();
    assert_eq!(ids, vec![events[0].id, events[2].id]);
    assert_eq!(step.percolated.len(), 2);
    // As many as asked for: there may be more before P.
    let step = work(3, MAX_PREPARATION_BYTES).build(budget).unwrap();
    assert_eq!((step.end, step.documents), (9, 3));
    // A byte limit below one event: one document.
    let step = work(256, 0).build(budget).unwrap();
    assert_eq!((step.end, step.documents), (3, 1));
  }

  /// Matching takes the percolator's word answers and the Rust evaluation of the rest, keeps
  /// `origin_seq` order, and delivers a document matched by two filters once.
  #[test]
  fn matching_combines_leaves_and_conditions() {
    let events = [
      event("雪 cats", 1, 100, &[&["t", "cats"]]),
      event("雪 dogs", 1, 100, &[]),
      event("rain", 1, 100, &[&["t", "cats"]]),
    ];
    let step = StepWork {
      documents: events
        .iter()
        .zip([1, 2, 3])
        .map(|(event, origin_seq)| argus_os::FeedDoc {
          origin_seq,
          event: event.clone(),
        })
        .collect(),
      start: 0,
      end: 3,
      limit: 256,
      raw_limit: MAX_PREPARATION_BYTES,
      now: 200,
      before_read: None,
    };
    let budget = &mut Budget::new(Instant::now() + WORK);
    let mut step = step.build(budget).unwrap();
    // The percolator: "雪" matches the first two.
    step.truth.insert(
      argus_os::leaf_id("雪"),
      [events[0].id, events[1].id].into_iter().collect(),
    );
    let plan = |filters| {
      Arc::new(QuerySet {
        filters,
        _memory: None,
        _leaves: None,
      })
    };
    let jobs = vec![
      (
        1,
        plan(vec![filter("雪 t:cats", serde_json::json!({}), 200)]),
      ),
      (
        2,
        plan(vec![
          filter("雪", serde_json::json!({"kinds": [1]}), 200),
          filter("t:cats", serde_json::json!({}), 200),
        ]),
      ),
      (
        3,
        plan(vec![filter("雪 -t:cats", serde_json::json!({}), 200)]),
      ),
      (
        4,
        plan(vec![filter(
          "t:cats",
          serde_json::json!({"kinds": [30023]}),
          200,
        )]),
      ),
    ];
    let matched = step.match_batch(&jobs, budget, &Metrics::new().unwrap(), |_| {});
    let ids = |n: usize| -> Vec<EventId> {
      matched[n]
        .1
        .as_ref()
        .unwrap()
        .iter()
        .map(|admission| admission.id)
        .collect()
    };
    assert_eq!(ids(0), vec![events[0].id]);
    assert_eq!(ids(1), vec![events[0].id, events[1].id, events[2].id]);
    assert_eq!(ids(2), vec![events[1].id]);
    assert_eq!(ids(3), Vec::<EventId>::new());
  }
}
