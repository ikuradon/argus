//! The OpenSearch backend (`search_backend = "opensearch"`, docs/api.md).
//!
//! - Searches go to OpenSearch, bounded to `origin_seq <= P` where P is the smaller of the mirror's
//!   published `max_seq` and serve's own snapshot. Each hit is rechecked in serve's pinned tantivy
//!   generation (alive, visible, NIP-01 wire filter, raw); a dropped hit is consumed and the search
//!   continues with `search_after`, at most [`MAX_EXTRA_PAGES`] more pages, then answers with what
//!   it has. Drops are never an error.
//! - Live subscriptions start at P. Their word/quote leaves are stored in the percolator index
//!   ([`LeafRegistry`]); each live step percolates the step's documents once and feeds the leaf
//!   truth into the subscription's tree.

use std::{
  collections::{HashMap, HashSet},
  sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
  },
  time::{Duration, Instant},
};

use argus_index::Fields;
use argus_nostr::{Event, EventId, Filter};
use argus_os::{Client, Error as OsError, LeafId, MirrorState, Pit, SearchHit, Sort, TextLeaf};
use tantivy::{DocAddress, DocSet, TERMINATED, Term, schema::IndexRecordOption};
use tokio::sync::{Notify, RwLock};

use crate::{
  Failure, Result,
  generation::Snapshot,
  metrics::Metrics,
  search::{Admission, Budget, read, visible},
};

pub(crate) const SEARCH_UNAVAILABLE: Failure =
  Failure::new(503, "search_unavailable", "error: search unavailable");
pub(crate) const INDEX_BEHIND: Failure =
  Failure::new(503, "search_index_behind", "error: search index behind");
const EMPTY_LEAF: Failure =
  Failure::new(400, "empty_analysis", "invalid: query term has no tokens");

/// Pages fetched after the first one when rechecks drop hits.
pub(crate) const MAX_EXTRA_PAGES: usize = 3;
/// How long a relevance PIT is kept between pages (the cursor lifetime).
pub(crate) const PIT_KEEP_ALIVE: Duration = crate::generation::CURSOR;
/// PITs serve keeps open at once, in use by a request or kept for a cursor (OpenSearch allows
/// 1000, deploy/opensearch/opensearch.yml). Past it the oldest kept one is closed (its cursor gets
/// `cursor_expired`); when every one is in use, a new relevance search is unavailable.
pub(crate) const MAX_OPEN_PITS: usize = 512;
const STATE_POLL: Duration = Duration::from_secs(1);
/// Documents per percolate request; a larger live step is split.
pub(crate) const PERCOLATE_CHUNK: usize = 32;
/// Content bytes per percolate request; a larger document goes alone.
pub(crate) const PERCOLATE_BYTES: usize = 256 * 1024;
/// Percolate requests of one step in flight at once.
pub(crate) const PERCOLATE_IN_FLIGHT: usize = 8;

/// The hits requested per OpenSearch page for a result of `limit`.
pub(crate) fn page_size(limit: usize) -> usize {
  (2 * limit).max(20)
}

/// What a search may be bounded to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Bound {
  /// P: `origin_seq <= P`. None when the mirror state is unknown or belongs to another store; a
  /// one-shot search then runs unbounded (the recheck still holds) and a live REQ is refused.
  pub p: Option<u64>,
  /// The mirror is behind (see [`Lag`]), or its state is unknown or another store's.
  pub behind: bool,
}

/// When the mirror counts as behind: serve's generation is past P, and the mirror's last state
/// write is older than `seconds` (a state without `updated_at` counts as old) or P trails serve
/// by more than `seq` sequence numbers. Both are read from the state, so a restarted serve sees
/// a dead mirror at once.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lag {
  pub seconds: u64,
  pub seq: u64,
}

impl Lag {
  fn behind(&self, state: &MirrorState, p: u64, max_seq: u64, now: u64) -> bool {
    let stale = state.updated_at == 0 || now.saturating_sub(state.updated_at) > self.seconds;
    max_seq > p && (stale || max_seq - p > self.seq)
  }
}

pub(crate) struct OsBackend {
  pub client: Client,
  state: Mutex<Option<MirrorState>>,
  lag: Lag,
  pub leaves: LeafRegistry,
  pits: Mutex<Pits>,
  /// [`MAX_OPEN_PITS`]; tests lower it.
  pit_cap: std::sync::atomic::AtomicUsize,
  metrics: Arc<Metrics>,
}

/// The PITs serve opened and has not closed, by reference (cursors carry the reference: PIT ids
/// are long and the token is bounded). References grow, so the first is the oldest.
#[derive(Default)]
struct Pits {
  next: u64,
  open: std::collections::BTreeMap<u64, OpenPit>,
}

struct OpenPit {
  /// Empty while it is being opened.
  id: String,
  /// Kept for a cursor until then; None while the first page's request holds it.
  kept_until: Option<Instant>,
}

impl Pits {
  /// Remove the kept PITs whose cursors have expired, and the oldest kept one while more than
  /// `room` are open. Returns the ids to close.
  fn make_room(&mut self, room: usize, now: Instant) -> Vec<String> {
    let mut closing = Vec::new();
    self.open.retain(|_, pit| {
      let expired = pit.kept_until.is_some_and(|until| until <= now);
      if expired {
        closing.push(std::mem::take(&mut pit.id));
      }
      !expired
    });
    while self.open.len() > room {
      let Some(oldest) = self
        .open
        .iter()
        .find(|(_, pit)| pit.kept_until.is_some())
        .map(|(reference, _)| *reference)
      else {
        break;
      };
      closing.extend(self.open.remove(&oldest).map(|pit| pit.id));
    }
    closing
  }
}

/// The PIT of a first relevance page. Dropped before [`Self::keep`], it closes the PIT.
pub(crate) struct PitLease {
  os: Arc<OsBackend>,
  reference: u64,
  runtime: tokio::runtime::Handle,
  kept: bool,
}

impl PitLease {
  pub fn reference(&self) -> u64 {
    self.reference
  }

  /// Hand the PIT to the next cursor: it stays open as long as a cursor can live.
  pub fn keep(mut self) {
    let until = Instant::now() + crate::generation::CURSOR + crate::generation::CURSOR;
    if let Some(pit) = self.os.pits.lock().unwrap().open.get_mut(&self.reference) {
      pit.kept_until = Some(until);
    }
    self.kept = true;
  }
}

impl Drop for PitLease {
  fn drop(&mut self) {
    if !self.kept {
      let _runtime = self.runtime.enter();
      self.os.forget_pit(self.reference);
    }
  }
}

impl OsBackend {
  pub fn new(client: Client, lag: Lag, metrics: Arc<Metrics>) -> Self {
    Self {
      leaves: LeafRegistry::new(client.clone(), metrics.os_rejected_documents.clone()),
      client,
      state: Mutex::new(None),
      lag,
      pits: Mutex::default(),
      pit_cap: MAX_OPEN_PITS.into(),
      metrics,
    }
  }

  pub fn error(&self, kind: &'static str) {
    self.metrics.os_errors.with_label_values(&[kind]).inc();
  }

  pub fn os_failure(&self, error: &OsError) -> Failure {
    self.error(error_kind(error));
    SEARCH_UNAVAILABLE
  }

  /// P for `snapshot`, and whether the mirror is behind at `now` (Unix seconds).
  pub fn bound(&self, snapshot: &Snapshot, now: u64) -> Bound {
    let bound = match &*self.state.lock().unwrap() {
      Some(state) if snapshot.generation.store_id.as_deref() == Some(state.store_id.as_str()) => {
        let p = state.max_seq.min(snapshot.max_seq);
        Bound {
          p: Some(p),
          behind: self.lag.behind(state, p, snapshot.max_seq, now),
        }
      }
      _ => Bound {
        p: None,
        behind: true,
      },
    };
    self.metrics.mirror_behind.set(i64::from(bound.behind));
    bound
  }

  #[cfg(test)]
  pub fn set_state_for_test(&self, state: Option<MirrorState>) {
    *self.state.lock().unwrap() = state;
  }

  /// Poll the mirror state every second.
  pub async fn run(&self) {
    let mut poll = tokio::time::interval(STATE_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
      poll.tick().await;
      match self.client.get_state().await {
        Ok(state) => *self.state.lock().unwrap() = state,
        // Keep the last state: a search fails on its own when OpenSearch is down.
        Err(error) => self.error(error_kind(&error)),
      }
    }
  }

  /// The empty-leaf check of a translated query (the tantivy path's `empty_analysis`).
  pub async fn check_leaves(&self, leaves: &[TextLeaf]) -> Result<()> {
    match self.client.find_empty_leaf(leaves).await {
      Ok(None) => Ok(()),
      Ok(Some(leaf)) => Err(EMPTY_LEAF.at(leaf.span)),
      Err(error) => Err(self.os_failure(&error)),
    }
  }

  /// One page of hits. `exhausted` when OpenSearch returned fewer than `size`.
  pub async fn page(
    &self,
    translation: &argus_os::Translation,
    sort: Sort,
    size: usize,
    after: Option<&argus_os::SortKey>,
    pit: Option<&Pit>,
    from: usize,
  ) -> std::result::Result<Page, OsError> {
    let mut body = argus_os::search_body(translation, sort, size, after, pit);
    // `offset:` (bounded by MAX_DEPTH): the first page skips; later pages continue with search_after
    if from > 0 && after.is_none() {
      body["from"] = from.into();
    }
    let index = pit.is_none().then_some(argus_os::mapping::EVENTS_ALIAS);
    let response = self.client.search(index, &body).await?;
    Ok(Page {
      exhausted: response.hits.len() < size,
      hits: response.hits,
      pit_id: response.pit_id,
    })
  }

  /// NIP-45 COUNT: documents of the event alias any of `translations` matches. OpenSearch counts
  /// what the index holds; hits the selected generation would drop on recheck (expired, deleted,
  /// not yet published) are included, so the answer is approximate.
  pub async fn count(
    &self,
    translations: &[argus_os::Translation],
  ) -> std::result::Result<u64, OsError> {
    let query = serde_json::json!({"bool": {
      "should": translations.iter().map(|t| t.query.clone()).collect::<Vec<_>>(),
      "minimum_should_match": 1,
    }});
    self
      .client
      .count(argus_os::mapping::EVENTS_ALIAS, &query)
      .await
  }

  pub fn dropped(&self, count: usize) {
    self.metrics.os_dropped_hits.inc_by(count as u64);
  }

  pub fn overfetched(&self) {
    self.metrics.os_overfetch_pages.inc();
  }

  /// Close PITs in the background; failure only leaves them to their keep-alive.
  fn close_pits(self: &Arc<Self>, ids: Vec<String>) {
    for id in ids.into_iter().filter(|id| !id.is_empty()) {
      let this = Arc::clone(self);
      tokio::spawn(async move {
        let pit = Pit {
          id,
          keep_alive: PIT_KEEP_ALIVE,
        };
        if let Err(error) = this.client.close_pit(&pit).await {
          this.error(error_kind(&error));
        }
      });
    }
  }

  /// Open a PIT on the event alias for a first relevance page, within the request deadline.
  pub async fn open_pit(self: &Arc<Self>, end: Instant) -> Result<(PitLease, Pit)> {
    let cap = self.pit_cap.load(std::sync::atomic::Ordering::Relaxed);
    let (reference, closing) = {
      let mut pits = self.pits.lock().unwrap();
      let closing = pits.make_room(cap - 1, Instant::now());
      if pits.open.len() >= cap {
        drop(pits);
        self.close_pits(closing);
        self.error("pit_limit");
        return Err(SEARCH_UNAVAILABLE);
      }
      pits.next += 1;
      let reference = pits.next;
      pits.open.insert(
        reference,
        OpenPit {
          id: String::new(),
          kept_until: None,
        },
      );
      (reference, closing)
    };
    self.close_pits(closing);
    let lease = PitLease {
      os: Arc::clone(self),
      reference,
      runtime: tokio::runtime::Handle::current(),
      kept: false,
    };
    let pit = within(end, async {
      self
        .client
        .open_pit(argus_os::mapping::EVENTS_ALIAS, PIT_KEEP_ALIVE)
        .await
        .map_err(|error| self.os_failure(&error))
    })
    .await??;
    self.renew_pit(reference, pit.id.clone());
    Ok((lease, pit))
  }

  /// The PIT kept for a cursor's reference; None once closed or expired.
  pub fn kept_pit(&self, reference: u64) -> Option<Pit> {
    let pits = self.pits.lock().unwrap();
    let pit = pits.open.get(&reference)?;
    pit
      .kept_until
      .is_some_and(|until| until > Instant::now())
      .then(|| Pit {
        id: pit.id.clone(),
        keep_alive: PIT_KEEP_ALIVE,
      })
  }

  /// Replace the id behind a reference (OpenSearch may renew a PIT id).
  pub fn renew_pit(&self, reference: u64, id: String) {
    if let Some(pit) = self.pits.lock().unwrap().open.get_mut(&reference) {
      pit.id = id;
    }
  }

  /// Close a PIT no cursor will use again.
  pub fn forget_pit(self: &Arc<Self>, reference: u64) {
    let removed = self.pits.lock().unwrap().open.remove(&reference);
    self.close_pits(removed.map(|pit| pit.id).into_iter().collect());
  }

  #[cfg(test)]
  pub fn set_pit_cap(&self, cap: usize) {
    self
      .pit_cap
      .store(cap, std::sync::atomic::Ordering::Relaxed);
  }

  /// PITs open (in use or kept).
  #[cfg(test)]
  pub fn open_pits(&self) -> usize {
    self.pits.lock().unwrap().open.len()
  }
}

pub(crate) struct Page {
  pub hits: Vec<SearchHit>,
  pub exhausted: bool,
  pub pit_id: Option<String>,
}

pub(crate) fn error_kind(error: &OsError) -> &'static str {
  match error {
    OsError::Url => "url",
    OsError::Unreachable => "unreachable",
    OsError::Timeout => "timeout",
    OsError::Status { .. } => "status",
    OsError::Decode => "decode",
    OsError::Incomplete => "incomplete",
    OsError::SentinelMissing => "sentinel",
  }
}

/// The request's budget (deadline, lease or raw bytes) ran out during the recheck, or the request
/// ran out of time waiting for a worker to run it: on the OpenSearch path that is
/// `search_unavailable`, not `query_too_expensive` (the recheck's cost does not depend on the
/// query's matches).
pub(crate) fn unavailable_when_spent(error: Failure) -> Failure {
  if error.code == Failure::EXPENSIVE.code {
    SEARCH_UNAVAILABLE
  } else {
    error
  }
}

/// The tantivy address and `origin_seq` of each id's live document in `snapshot`.
pub(crate) fn resolve(
  fields: &Fields,
  snapshot: &Snapshot,
  ids: &[EventId],
  budget: &Budget,
) -> Result<Vec<Option<(DocAddress, u64)>>> {
  let mut found = vec![None; ids.len()];
  for (ord, segment) in snapshot.searcher.segment_readers().iter().enumerate() {
    budget.check().map_err(unavailable_when_spent)?;
    let index = read(segment.inverted_index(fields.id))?;
    let origins = read(segment.fast_fields().u64("origin_seq"))?;
    for (id, slot) in ids.iter().zip(&mut found) {
      if slot.is_some() {
        continue;
      }
      let term = Term::from_field_bytes(fields.id, id.as_bytes());
      let Some(mut docs) = read(index.read_postings(&term, IndexRecordOption::Basic))? else {
        continue;
      };
      while docs.doc() != TERMINATED {
        let doc = docs.doc();
        if !segment.is_deleted(doc) {
          let origin = origins.first(doc).ok_or(Failure::UNAVAILABLE)?;
          *slot = Some((DocAddress::new(ord as u32, doc), origin));
          break;
        }
        docs.advance();
      }
    }
  }
  Ok(found)
}

/// The recheck of one hit: alive in `snapshot`, visible at `now` and matching the wire filter.
pub(crate) fn recheck(
  fields: &Fields,
  snapshot: &Snapshot,
  id: EventId,
  found: Option<(DocAddress, u64)>,
  wire: &Filter,
  now: u64,
  budget: &mut Budget,
) -> Result<Option<(Admission, Event)>> {
  let Some((address, origin)) = found else {
    return Ok(None);
  };
  let event = budget
    .stored(fields, &snapshot.searcher, address)
    .map_err(unavailable_when_spent)?;
  if event.id != id {
    return Err(Failure::UNAVAILABLE);
  }
  Ok((visible(&event, now) && wire.matches(&event)).then_some((Admission { id, origin }, event)))
}

/// The outcome of walking fetched hits in order.
pub(crate) struct Selection<T> {
  pub accepted: Vec<T>,
  pub dropped: usize,
  /// The fetched hits ran out before `limit + 1` were accepted while OpenSearch may have more.
  pub short: bool,
}

/// Accept up to `limit` hits that pass `check`, and look one accepted hit ahead.
pub(crate) fn select<T>(
  hits: &[SearchHit],
  exhausted: bool,
  limit: usize,
  mut check: impl FnMut(usize, &SearchHit) -> Result<Option<T>>,
) -> Result<Selection<T>> {
  let mut accepted = Vec::new();
  let mut dropped = 0;
  for (i, hit) in hits.iter().enumerate() {
    match check(i, hit)? {
      Some(_) if accepted.len() == limit => {
        return Ok(Selection {
          accepted,
          dropped,
          short: false,
        });
      }
      Some(value) => accepted.push(value),
      None => dropped += 1,
    }
  }
  Ok(Selection {
    accepted,
    dropped,
    short: !exhausted,
  })
}

/// Distinct word/quote leaves stored in the percolator index, shared by every live subscription.
///
/// Stores and deletes hold `io` for writing; a percolate holds it for reading, so the number of
/// stored leaves it asks for (`stored + 1` with the sentinel) is exact for the request.
pub(crate) struct LeafRegistry {
  client: Client,
  io: RwLock<()>,
  /// One registration flush at a time: it stores every pending leaf in one bulk, and the
  /// registrations queued behind it find their leaves stored (or its failure) without a bulk.
  flush: tokio::sync::Mutex<()>,
  state: Mutex<Leaves>,
  released: Notify,
  /// Percolate requests given up (a client timeout, a lost connection or a dropped step), and how
  /// many of them OpenSearch was last seen to have finished: see [`Self::drain`].
  abandoned: AtomicU64,
  drained: AtomicU64,
  /// Percolate requests of this process in flight.
  in_flight: AtomicUsize,
  /// Documents OpenSearch could not percolate.
  rejected: prometheus::IntCounter,
}

/// The longest a live step waits for abandoned percolates (see [`LeafRegistry::drain`]): a step's
/// work bound, as its generation lease.
const DRAIN_MAX: Duration = crate::generation::WORK;

/// How often [`LeafRegistry::drain`] asks whether abandoned percolates still run.
const DRAIN_POLL: Duration = Duration::from_millis(250);

/// One percolate request in flight; dropped before [`Flight::answered`], it is abandoned.
struct Flight<'a> {
  registry: &'a LeafRegistry,
  answered: bool,
}

impl<'a> Flight<'a> {
  fn start(registry: &'a LeafRegistry) -> Self {
    registry.in_flight.fetch_add(1, Ordering::AcqRel);
    Self {
      registry,
      answered: false,
    }
  }

  /// OpenSearch answered (an error status too): the request no longer runs there.
  fn answered<T>(mut self, result: &std::result::Result<T, OsError>) {
    self.answered = !matches!(result, Err(OsError::Timeout | OsError::Unreachable));
  }
}

impl Drop for Flight<'_> {
  fn drop(&mut self) {
    if !self.answered {
      self.registry.abandoned.fetch_add(1, Ordering::AcqRel);
    }
    self.registry.in_flight.fetch_sub(1, Ordering::AcqRel);
  }
}

#[derive(Default)]
struct Leaves {
  entries: HashMap<LeafId, Entry>,
  /// The sentinel of this process's last reset of the percolator index, which then holds exactly
  /// the stored entries. None: reset before the next use.
  sentinel: Option<String>,
  /// Registration flushes started.
  flushes: u64,
  /// The number of the last registration flush that failed (0: none).
  failed_flush: u64,
  /// Bulk stores sent (tests count them).
  #[cfg(test)]
  bulks: usize,
  /// Bumped whenever a leaf is stored or the index is reset: a percolate row is valid only for
  /// the epoch it was computed in.
  epoch: u64,
  /// Percolate rows of recent documents for the current epoch.
  rows: PercolateCache,
}

/// Bytes of percolate rows kept across live steps.
const PERCOLATE_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Per event id, the leaves its document matched, least recently used first out. A live step
/// discarded because the generation moved on (percolating took longer than the generation
/// interval) is retried in the next generation; the retry percolates only documents not cached,
/// so it is cheap and the step completes.
#[derive(Default)]
struct PercolateCache {
  rows: HashMap<EventId, (u64, Arc<[LeafId]>)>,
  order: std::collections::BTreeMap<u64, EventId>,
  tick: u64,
  bytes: usize,
}

impl PercolateCache {
  fn row_bytes(leaves: &[LeafId]) -> usize {
    // The id, the map and order entries, and per leaf its 64-byte hex id with its String.
    128 + leaves.len() * (64 + std::mem::size_of::<LeafId>())
  }

  fn get(&mut self, id: &EventId) -> Option<Arc<[LeafId]>> {
    let (tick, leaves) = self.rows.get_mut(id)?;
    self.order.remove(tick);
    self.tick += 1;
    *tick = self.tick;
    self.order.insert(self.tick, *id);
    Some(Arc::clone(leaves))
  }

  fn insert(&mut self, id: EventId, leaves: Arc<[LeafId]>) {
    if let Some((tick, old)) = self.rows.remove(&id) {
      self.order.remove(&tick);
      self.bytes -= Self::row_bytes(&old);
    }
    self.bytes += Self::row_bytes(&leaves);
    self.tick += 1;
    self.order.insert(self.tick, id);
    self.rows.insert(id, (self.tick, leaves));
    while self.bytes > PERCOLATE_CACHE_BYTES
      && let Some((_, oldest)) = self.order.pop_first()
      && let Some((_, old)) = self.rows.remove(&oldest)
    {
      self.bytes -= Self::row_bytes(&old);
    }
  }

  #[cfg(test)]
  fn len(&self) -> usize {
    self.rows.len()
  }
}

impl Leaves {
  /// The stored leaves changed (a store or a reset): cached percolate rows are void.
  fn changed(&mut self) {
    self.epoch += 1;
    self.rows = PercolateCache::default();
  }

  /// The index is this process's and holds every one of `ids`.
  fn ready(&self, ids: &[LeafId]) -> bool {
    self.sentinel.is_some()
      && ids
        .iter()
        .all(|id| self.entries.get(id).is_some_and(|entry| entry.stored))
  }
}

struct Entry {
  text: String,
  references: usize,
  /// A store of it succeeded: the index holds it.
  stored: bool,
  /// A store of it was sent: the index may hold it (the collector deletes it when idle).
  written: bool,
}

/// The leaves of one live subscription; dropping it releases them.
pub(crate) struct LeafGuard {
  registry: Arc<OsBackend>,
  ids: Vec<LeafId>,
}

impl Drop for LeafGuard {
  fn drop(&mut self) {
    let leaves = &self.registry.leaves;
    let mut state = leaves.state.lock().unwrap();
    let mut idle = false;
    for id in &self.ids {
      if let Some(entry) = state.entries.get_mut(id) {
        entry.references -= 1;
        idle |= entry.references == 0;
      }
    }
    drop(state);
    if idle {
      leaves.released.notify_one();
    }
  }
}

impl LeafRegistry {
  fn new(client: Client, rejected: prometheus::IntCounter) -> Self {
    Self {
      client,
      io: RwLock::new(()),
      flush: tokio::sync::Mutex::new(()),
      state: Mutex::default(),
      released: Notify::new(),
      abandoned: AtomicU64::new(0),
      drained: AtomicU64::new(0),
      in_flight: AtomicUsize::new(0),
      rejected,
    }
  }

  /// After a percolate request was given up, wait until OpenSearch runs no more percolates than
  /// this process has in flight. An abandoned percolate is not stopped by its cancellation (see
  /// [`Client::percolates_running`]): sending more while it runs only lengthens the search queue,
  /// so every later request times out too and live never catches up on a slow cluster. The wait
  /// ends at `deadline`: the step then sends nothing and fails with [`OsError::Timeout`], which
  /// live counts as a percolate timeout (the step shrinks, and at one document parks). When the
  /// count cannot be read, percolates go on as before.
  async fn drain(&self, deadline: Instant) -> std::result::Result<(), OsError> {
    loop {
      let abandoned = self.abandoned.load(Ordering::Acquire);
      if self.drained.load(Ordering::Acquire) >= abandoned {
        return Ok(());
      }
      match self.client.percolates_running().await {
        Ok(running) if running > self.in_flight.load(Ordering::Acquire) => {
          if Instant::now() + DRAIN_POLL >= deadline {
            return Err(OsError::Timeout);
          }
          tokio::time::sleep(DRAIN_POLL).await;
        }
        _ => {
          self.drained.fetch_max(abandoned, Ordering::AcqRel);
        }
      }
    }
  }

  /// The sentinel of the current percolator index, if this process reset it.
  #[cfg(test)]
  pub fn sentinel(&self) -> Option<String> {
    self.state.lock().unwrap().sentinel.clone()
  }

  /// Hold the registration flush (registrations queue behind it).
  #[cfg(test)]
  pub async fn hold_flush(&self) -> tokio::sync::MutexGuard<'_, ()> {
    self.flush.lock().await
  }

  /// Bulk stores sent so far.
  #[cfg(test)]
  pub fn bulks(&self) -> usize {
    self.state.lock().unwrap().bulks
  }

  /// Number of distinct leaves currently referenced (stored or about to be).
  #[cfg(test)]
  pub fn referenced(&self) -> usize {
    let state = self.state.lock().unwrap();
    state
      .entries
      .values()
      .filter(|entry| entry.references > 0)
      .count()
  }

  /// Reset the index when this process has not, then store every referenced leaf not stored.
  /// Holds `io` for writing.
  async fn sync(&self) -> std::result::Result<(), OsError> {
    let ready = self.state.lock().unwrap().sentinel.is_some();
    if !ready {
      let live = self.client.reset_live().await?;
      let mut state = self.state.lock().unwrap();
      state.entries.retain(|_, entry| entry.references > 0);
      for entry in state.entries.values_mut() {
        entry.stored = false;
      }
      state.sentinel = Some(live.sentinel);
      state.changed();
    }
    let pending: Vec<_> = {
      let state = self.state.lock().unwrap();
      state
        .entries
        .iter()
        .filter(|(_, entry)| !entry.stored && entry.references > 0)
        .map(|(id, entry)| (id.clone(), entry.text.clone()))
        .collect()
    };
    if !pending.is_empty() {
      {
        let mut state = self.state.lock().unwrap();
        for (id, _) in &pending {
          if let Some(entry) = state.entries.get_mut(id) {
            entry.written = true;
          }
        }
        #[cfg(test)]
        {
          state.bulks += 1;
        }
      }
      if let Err(error) = self.client.put_leaves(&pending).await {
        if error.is_live_index_lost() {
          self.invalidate();
        }
        return Err(error);
      }
      let mut state = self.state.lock().unwrap();
      for (id, _) in &pending {
        if let Some(entry) = state.entries.get_mut(id) {
          entry.stored = true;
        }
      }
      state.changed();
    }
    Ok(())
  }

  /// The stored leaves were lost (index deleted, replaced, or reset by someone else): reset
  /// before the next use.
  pub fn invalidate(&self) {
    let mut state = self.state.lock().unwrap();
    state.sentinel = None;
    state.changed();
  }

  /// Cached percolate rows (tests).
  #[cfg(test)]
  pub fn cached_rows(&self) -> usize {
    self.state.lock().unwrap().rows.len()
  }

  /// Percolate `documents` (event id, percolate document) against every stored leaf: per leaf,
  /// the ids of the documents it matches. Documents percolated before in the same leaf epoch are
  /// answered from the cache.
  pub async fn percolate(
    &self,
    documents: &[(EventId, serde_json::Value)],
  ) -> std::result::Result<LeafTruth, OsError> {
    self.drain(Instant::now() + DRAIN_MAX).await?;
    loop {
      {
        let _read = self.io.read().await;
        let (sentinel, pending, stored) = {
          let state = self.state.lock().unwrap();
          let stored = state.entries.values().filter(|e| e.stored).count();
          let pending = state
            .entries
            .values()
            .any(|e| !e.stored && e.references > 0);
          (state.sentinel.clone(), pending, stored)
        };
        if let Some(sentinel) = sentinel
          && !pending
        {
          let result = self.percolate_cached(documents, stored, &sentinel).await;
          if result.as_ref().is_err_and(OsError::is_live_index_lost) {
            self.invalidate();
          }
          return result;
        }
      }
      let _write = self.io.write().await;
      self.sync().await?;
    }
  }

  /// The cached rows of `documents`, and the rest percolated: one request per
  /// [`PERCOLATE_CHUNK`] documents, at most [`PERCOLATE_IN_FLIGHT`] at once, each checking its own
  /// sentinel. Each request's rows are cached when it returns, so a failed or discarded step keeps
  /// what it got; but any failure fails the whole step (no partial truth). Runs under `io` read,
  /// so the epoch holds.
  async fn percolate_cached(
    &self,
    documents: &[(EventId, serde_json::Value)],
    stored: usize,
    sentinel: &str,
  ) -> std::result::Result<LeafTruth, OsError> {
    use futures_util::{StreamExt, TryStreamExt};

    let mut rows = Vec::with_capacity(documents.len());
    let (epoch, missing) = {
      let mut state = self.state.lock().unwrap();
      let missing: Vec<_> = documents
        .iter()
        .filter_map(|(id, document)| match state.rows.get(id) {
          Some(leaves) => {
            rows.push((*id, leaves));
            None
          }
          None => Some((*id, document.clone())),
        })
        .collect();
      (state.epoch, missing)
    };
    let sizes: Vec<usize> = missing
      .iter()
      .map(|(_, document)| document_bytes(document))
      .collect();
    let missing = &missing;
    let parts: Vec<Vec<(EventId, Arc<[LeafId]>)>> = futures_util::stream::iter(chunks(&sizes))
      .map(|range| async move {
        let part = &missing[range];
        let part_rows = match self.percolate_part(part, stored, sentinel).await {
          Err(error) if error.is_document_rejected() && part.len() == 1 => {
            vec![self.rejected_document(part[0].0, &error)]
          }
          Err(error) if error.is_document_rejected() => {
            // One document OpenSearch cannot analyse fails its whole request: percolate them one
            // by one (a single document is analysed differently and often passes).
            let mut rows = Vec::with_capacity(part.len());
            for document in part {
              match self
                .percolate_part(std::slice::from_ref(document), stored, sentinel)
                .await
              {
                Err(error) if error.is_document_rejected() => {
                  rows.push(self.rejected_document(document.0, &error));
                }
                result => rows.extend(result?),
              }
            }
            rows
          }
          result => result?,
        };
        let mut state = self.state.lock().unwrap();
        if state.epoch == epoch {
          for (id, leaves) in &part_rows {
            state.rows.insert(*id, Arc::clone(leaves));
          }
        }
        Ok::<_, OsError>(part_rows)
      })
      .buffer_unordered(PERCOLATE_IN_FLIGHT)
      .try_collect()
      .await?;
    rows.extend(parts.into_iter().flatten());
    let mut truth = LeafTruth::new();
    for (id, leaves) in rows {
      for leaf in leaves.iter() {
        truth.entry(leaf.clone()).or_default().insert(id);
      }
    }
    Ok(truth)
  }

  /// A document OpenSearch could not percolate on its own matches no word or quote leaf; its
  /// step goes on without it.
  fn rejected_document(&self, id: EventId, error: &OsError) -> (EventId, Arc<[LeafId]>) {
    self.rejected.inc();
    tracing::warn!(
      phase = "live_percolate_rejected",
      event = %id,
      error = %error,
      "OpenSearch could not percolate a live document; it matches no word or quote",
    );
    (id, Arc::from([]))
  }

  /// One percolate request for `part`: per document, the leaves it matches.
  async fn percolate_part(
    &self,
    part: &[(EventId, serde_json::Value)],
    stored: usize,
    sentinel: &str,
  ) -> std::result::Result<Vec<(EventId, Arc<[LeafId]>)>, OsError> {
    let documents: Vec<_> = part.iter().map(|(_, document)| document.clone()).collect();
    let flight = Flight::start(self);
    let percolation = self.client.percolate(&documents, stored, sentinel).await;
    flight.answered(&percolation);
    Ok(
      part
        .iter()
        .map(|(id, _)| *id)
        .zip(slot_rows(percolation?, part.len()))
        .collect(),
    )
  }

  /// Delete stored leaves nobody references. Runs for the life of the server.
  pub async fn collect(&self) {
    loop {
      self.released.notified().await;
      let _write = self.io.write().await;
      let idle: Vec<_> = {
        let mut state = self.state.lock().unwrap();
        state
          .entries
          .iter_mut()
          .filter(|(_, entry)| entry.references == 0)
          .map(|(id, entry)| {
            // A registration that references it again from now on must store it again: the
            // delete below may remove it.
            entry.stored = false;
            (id.clone(), entry.written)
          })
          .collect()
      };
      // Every leaf a store was sent for, also one that failed or whose caller went away: the
      // store may have landed, and deleting an absent leaf is harmless.
      let written: Vec<_> = idle
        .iter()
        .filter(|(_, written)| *written)
        .map(|(id, _)| id.clone())
        .collect();
      if !written.is_empty() && self.client.delete_leaves(&written).await.is_err() {
        // The index may now hold more leaves than counted: reset it before the next percolate.
        self.invalidate();
      }
      let mut state = self.state.lock().unwrap();
      for (id, _) in idle {
        if state.entries.get(&id).is_some_and(|e| e.references == 0) {
          state.entries.remove(&id);
        }
      }
    }
  }
}

impl OsBackend {
  /// Reference `leaves` and make sure they are stored (with `refresh=true`) before returning.
  /// Leaves already stored need no lock; others wait for one registration flush (see
  /// [`LeafRegistry::flush`]). Dropping the future releases the references; a store in flight
  /// finishes on its own and the collector deletes what nobody references.
  pub async fn acquire(self: &Arc<Self>, leaves: &[TextLeaf]) -> Result<LeafGuard> {
    let mut ids: Vec<LeafId> = leaves.iter().map(TextLeaf::id).collect();
    ids.sort_unstable();
    ids.dedup();
    let registry = &self.leaves;
    let (ready, registered) = {
      let mut state = registry.state.lock().unwrap();
      for leaf in leaves {
        let id = leaf.id();
        if !ids.contains(&id) {
          continue;
        }
        state.entries.entry(id).or_insert_with(|| Entry {
          text: leaf.text.clone(),
          references: 0,
          stored: false,
          written: false,
        });
      }
      for id in &ids {
        state
          .entries
          .get_mut(id)
          .expect("entry was inserted")
          .references += 1;
      }
      (state.ready(&ids), state.flushes)
    };
    // From here on the guard releases the references, also on failure.
    let guard = LeafGuard {
      registry: Arc::clone(self),
      ids,
    };
    if ready {
      return Ok(guard);
    }
    // The store runs in its own task: a caller that goes away (CLOSE, a replaced REQ, a
    // disconnect, the deadline) does not cut a bulk in flight, so the collector, which waits for
    // the lock, can only delete after the store has finished.
    let this = Arc::clone(self);
    let ids = guard.ids.clone();
    match tokio::spawn(async move { this.store(&ids, registered).await }).await {
      Ok(result) => result.map(|()| guard),
      Err(_) => Err(SEARCH_UNAVAILABLE),
    }
  }

  /// Wait for a registration flush that stores `ids`, referenced when `registered` flushes had
  /// started: a later flush stored every leaf referenced before it began.
  async fn store(&self, ids: &[LeafId], registered: u64) -> Result<()> {
    let registry = &self.leaves;
    let _flush = registry.flush.lock().await;
    let flush = {
      let mut state = registry.state.lock().unwrap();
      if state.ready(ids) {
        return Ok(());
      }
      if state.failed_flush > registered {
        // A flush that included these leaves has just failed: share its answer.
        return Err(SEARCH_UNAVAILABLE);
      }
      state.flushes += 1;
      state.flushes
    };
    let _write = registry.io.write().await;
    registry.sync().await.map_err(|error| {
      registry.state.lock().unwrap().failed_flush = flush;
      self.os_failure(&error)
    })
  }
}

/// The content bytes of a percolate document.
fn document_bytes(document: &serde_json::Value) -> usize {
  document["content"].as_str().map_or(0, str::len)
}

/// The document ranges of the percolate requests for documents of `sizes` bytes: at most
/// [`PERCOLATE_CHUNK`] documents and [`PERCOLATE_BYTES`] bytes each; a larger document alone.
pub(crate) fn chunks(sizes: &[usize]) -> Vec<std::ops::Range<usize>> {
  let mut ranges = Vec::new();
  let mut start = 0;
  let mut bytes = 0;
  for (i, &size) in sizes.iter().enumerate() {
    if i > start && (i - start == PERCOLATE_CHUNK || bytes + size > PERCOLATE_BYTES) {
      ranges.push(start..i);
      start = i;
      bytes = 0;
    }
    bytes += size;
  }
  if start < sizes.len() {
    ranges.push(start..sizes.len());
  }
  ranges
}

/// Per document slot of one percolate request, the leaves it matches.
pub(crate) fn slot_rows(percolation: argus_os::Percolation, slots: usize) -> Vec<Arc<[LeafId]>> {
  let mut rows = vec![Vec::new(); slots];
  for (leaf, matched) in percolation.matches {
    for slot in matched {
      if let Some(row) = rows.get_mut(slot) {
        row.push(leaf.clone());
      }
    }
  }
  rows.into_iter().map(Arc::from).collect()
}

/// Per leaf, the ids of the step documents it matches.
pub(crate) type LeafTruth = HashMap<LeafId, HashSet<EventId>>;

/// The background work of the backend: the mirror state poll and the leaf collector.
pub(crate) async fn run(os: Option<&OsBackend>) {
  match os {
    Some(os) => {
      tokio::join!(os.run(), os.leaves.collect());
    }
    None => std::future::pending().await,
  }
}

/// `future` within the request deadline `end`; past it the search is unavailable.
pub(crate) async fn within<T>(end: Instant, future: impl Future<Output = T>) -> Result<T> {
  tokio::time::timeout_at(end.into(), future)
    .await
    .map_err(|_| SEARCH_UNAVAILABLE)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_fixture::{event, published};

  fn hit(n: u8) -> SearchHit {
    SearchHit {
      id: EventId::from_bytes([n; 32]),
      key: argus_os::SortKey {
        score: None,
        created_at: 1000 - u64::from(n),
        id: EventId::from_bytes([n; 32]),
      },
    }
  }

  #[test]
  fn selection_consumes_drops_and_looks_one_accepted_hit_ahead() {
    let hits: Vec<_> = (1..=6).map(hit).collect();
    // Odd hits are dropped.
    let keep =
      |_: usize, hit: &SearchHit| Ok(hit.id.as_bytes()[0].is_multiple_of(2).then_some(hit.id));
    let full = select(&hits, false, 2, keep).unwrap();
    assert_eq!(full.accepted, vec![hits[1].id, hits[3].id]);
    // Hits 1, 3 and 5 are dropped before the lookahead (hit 6) is found.
    assert_eq!((full.dropped, full.short), (3, false));
    // Three wanted, only three pass, OpenSearch may have more: short (fetch another page).
    let short = select(&hits, false, 3, keep).unwrap();
    assert_eq!(short.accepted.len(), 3);
    assert_eq!((short.dropped, short.short), (3, true));
    // The same with nothing more in OpenSearch: the page is complete.
    let done = select(&hits, true, 3, keep).unwrap();
    assert!(!done.short);
    // Dropping every hit is never an error.
    let none = select(&hits, true, 5, |_, _| Ok(None::<EventId>)).unwrap();
    assert_eq!((none.accepted.len(), none.dropped), (0, 6));
    assert_eq!(page_size(1), 20);
    assert_eq!(page_size(100), 200);
  }

  fn backend(seconds: u64, seq: u64) -> OsBackend {
    let client = Client::new(argus_os::Config::default()).unwrap();
    OsBackend::new(
      client,
      Lag { seconds, seq },
      Arc::new(Metrics::new().unwrap()),
    )
  }

  fn state(store_id: &str, max_seq: u64, updated_at: u64) -> MirrorState {
    MirrorState {
      store_id: store_id.into(),
      index_uuid: "uuid".into(),
      generation: 1,
      max_seq,
      updated_at,
    }
  }

  #[test]
  fn bound_is_the_smaller_position_of_the_same_store() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let snapshot = published(
      &fields,
      root.path(),
      1,
      [(event("a", 1, 1, &[]), 5), (event("b", 1, 1, &[]), 9)],
    );
    assert_eq!(snapshot.max_seq, 9);
    let now = 1_000_000;
    let os = backend(60, 10_000);
    assert_eq!(
      os.bound(&snapshot, now),
      Bound {
        p: None,
        behind: true
      }
    );
    os.set_state_for_test(Some(state("other", 5, now)));
    assert_eq!(os.bound(&snapshot, now).p, None);
    os.set_state_for_test(Some(state("fixture", 5, now)));
    assert_eq!(
      os.bound(&snapshot, now),
      Bound {
        p: Some(5),
        behind: false
      }
    );
    os.set_state_for_test(Some(state("fixture", 12, now)));
    assert_eq!(os.bound(&snapshot, now).p, Some(9));
  }

  #[test]
  fn behind_is_read_from_the_state_age_and_the_seq_gap() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let snapshot = published(
      &fields,
      root.path(),
      1,
      [(event("a", 1, 1, &[]), 5), (event("b", 1, 1, &[]), 9)],
    );
    let now = 1_000_000;
    // A fresh process (no history of its own) with a state written long ago is behind at once.
    let os = backend(60, 10_000);
    os.set_state_for_test(Some(state("fixture", 5, now - 61)));
    assert!(os.bound(&snapshot, now).behind);
    os.set_state_for_test(Some(state("fixture", 5, now - 60)));
    assert!(!os.bound(&snapshot, now).behind);
    // A state without updated_at (an older mirror) counts as old.
    os.set_state_for_test(Some(state("fixture", 5, 0)));
    assert!(os.bound(&snapshot, now).behind);
    // An old state that has everything serve has is not behind.
    os.set_state_for_test(Some(state("fixture", 9, now - 3600)));
    assert!(!os.bound(&snapshot, now).behind);
    os.set_state_for_test(Some(state("fixture", 9, 0)));
    assert!(!os.bound(&snapshot, now).behind);
    // A recent state that trails by more than the seq limit is behind.
    let tight = backend(60, 3);
    tight.set_state_for_test(Some(state("fixture", 5, now)));
    assert!(tight.bound(&snapshot, now).behind, "9 - 5 > 3");
    tight.set_state_for_test(Some(state("fixture", 6, now)));
    assert!(!tight.bound(&snapshot, now).behind, "9 - 6 = 3");
  }

  #[test]
  fn recheck_confirms_liveness_expiry_and_the_wire_filter() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let live = event("live", 1, 50, &[&["t", "x"]]);
    let other_kind = event("kind", 42, 50, &[]);
    let expired = event("gone", 1, 50, &[&["expiration", "99"]]);
    let missing = event("missing", 1, 50, &[]);
    let snapshot = published(
      &fields,
      root.path(),
      1,
      [
        (live.clone(), 3),
        (other_kind.clone(), 4),
        (expired.clone(), 5),
      ],
    );
    let ids = [live.id, other_kind.id, expired.id, missing.id];
    let mut budget = Budget::new(Instant::now() + Duration::from_secs(5));
    let found = resolve(&fields, &snapshot, &ids, &budget).unwrap();
    assert_eq!(found[0].map(|f| f.1), Some(3));
    assert!(found[3].is_none());
    let mut check = |i: usize, wire: &Filter| {
      recheck(&fields, &snapshot, ids[i], found[i], wire, 100, &mut budget)
        .unwrap()
        .map(|(admission, event)| (admission.origin, event.id))
    };
    let all = Filter::default();
    assert_eq!(check(0, &all), Some((3, live.id)));
    assert_eq!(check(1, &all), Some((4, other_kind.id)));
    assert_eq!(check(2, &all), None, "expired at 99");
    assert_eq!(check(3, &all), None, "not in the generation");
    let mut kinds = Filter::default();
    kinds.kinds = Some(vec![1]);
    assert_eq!(check(1, &kinds), None);
    let mut tags = Filter::default();
    assert!(tags.set_tag('t', vec!["y".into()]));
    assert_eq!(check(0, &tags), None);
  }

  /// A request whose deadline passes during the recheck is unavailable on the OpenSearch path,
  /// not too expensive (422 is the tantivy backend's answer).
  #[test]
  fn a_recheck_out_of_time_is_search_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let fields = Fields::default();
    let live = event("live", 1, 50, &[]);
    let snapshot = published(&fields, root.path(), 1, [(live.clone(), 3)]);
    let mut budget = Budget::new(Instant::now() + Duration::from_secs(5));
    let found = resolve(&fields, &snapshot, &[live.id], &budget).unwrap();
    let mut spent = Budget::new(Instant::now());
    assert_eq!(
      resolve(&fields, &snapshot, &[live.id], &spent)
        .unwrap_err()
        .code,
      SEARCH_UNAVAILABLE.code
    );
    let wire = Filter::default();
    assert_eq!(
      recheck(
        &fields, &snapshot, live.id, found[0], &wire, 100, &mut spent
      )
      .unwrap_err()
      .code,
      SEARCH_UNAVAILABLE.code
    );
    assert!(
      recheck(
        &fields,
        &snapshot,
        live.id,
        found[0],
        &wire,
        100,
        &mut budget
      )
      .unwrap()
      .is_some()
    );
  }

  #[test]
  fn slot_rows_list_the_leaves_of_each_document() {
    let mut percolation = argus_os::Percolation::default();
    let (cat, dog) = (argus_os::leaf_id("猫"), argus_os::leaf_id("犬"));
    percolation.matches.insert(cat.clone(), vec![1, 2]);
    percolation.matches.insert(dog.clone(), vec![2, 9]);
    let rows = slot_rows(percolation, 3);
    assert!(rows[0].is_empty());
    assert_eq!(&*rows[1], std::slice::from_ref(&cat));
    assert_eq!(rows[2].len(), 2);
  }

  #[test]
  fn the_percolate_cache_is_bounded_least_recently_used_first() {
    let id = |n: u32| {
      let mut bytes = [0; 32];
      bytes[..4].copy_from_slice(&n.to_be_bytes());
      EventId::from_bytes(bytes)
    };
    let row: Arc<[LeafId]> = Arc::from(vec![argus_os::leaf_id("猫")]);
    let per_row = PercolateCache::row_bytes(&row);
    let fit = PERCOLATE_CACHE_BYTES / per_row;
    let mut cache = PercolateCache::default();
    for n in 0..fit as u32 {
      cache.insert(id(n), Arc::clone(&row));
    }
    assert_eq!(cache.len(), fit);
    // Touch the oldest; the next insert evicts the second oldest instead.
    assert!(cache.get(&id(0)).is_some());
    cache.insert(id(u32::MAX), Arc::clone(&row));
    assert!(cache.bytes <= PERCOLATE_CACHE_BYTES);
    assert!(cache.get(&id(0)).is_some());
    assert!(cache.get(&id(1)).is_none());
    assert!(cache.get(&id(u32::MAX)).is_some());
    // Replacing a row keeps the count.
    cache.insert(id(2), Arc::from(Vec::new()));
    assert_eq!(cache.len(), fit);
  }

  #[test]
  fn a_large_step_is_split_by_count_and_bytes() {
    assert_eq!(chunks(&[10; 70]), [0..32, 32..64, 64..70]);
    assert!(chunks(&[]).is_empty());
    assert_eq!(chunks(&[10; 32]), vec![0..32]);
    // By bytes too: 60 KiB documents go four to a request; a larger one alone.
    let kib = 1024;
    assert_eq!(chunks(&[60 * kib; 9]), [0..4, 4..8, 8..9]);
    assert_eq!(chunks(&[kib, 300 * kib, kib, kib]), [0..1, 1..2, 2..4]);
  }

  #[test]
  fn room_is_made_from_expired_then_oldest_kept_pits() {
    let now = Instant::now();
    let mut pits = Pits::default();
    let add = |pits: &mut Pits, id: &str, kept_until: Option<Instant>| {
      pits.next += 1;
      pits.open.insert(
        pits.next,
        OpenPit {
          id: id.into(),
          kept_until,
        },
      );
    };
    let later = now + Duration::from_secs(60);
    add(&mut pits, "in-use", None);
    add(&mut pits, "expired", Some(now));
    add(&mut pits, "old", Some(later));
    add(&mut pits, "new", Some(later));
    add(&mut pits, "opening", None);
    assert_eq!(pits.make_room(10, now), ["expired"]);
    assert_eq!(pits.open.len(), 4);
    // In-use PITs are never closed; the oldest kept goes first.
    assert_eq!(pits.make_room(3, now), ["old"]);
    assert_eq!(pits.make_room(1, now), ["new"]);
    assert_eq!(pits.open.len(), 2);
    assert!(pits.make_room(0, now).is_empty());
  }

  /// A backend whose OpenSearch refuses every connection.
  fn unreachable() -> Arc<OsBackend> {
    let client = Client::new(argus_os::Config {
      url: "http://127.0.0.1:1".into(),
      timeout: Duration::from_millis(200),
      connect_timeout: Duration::from_millis(100),
    })
    .unwrap();
    Arc::new(OsBackend::new(
      client,
      Lag {
        seconds: 60,
        seq: 10_000,
      },
      Arc::new(Metrics::new().unwrap()),
    ))
  }

  fn text_leaf(text: &str) -> TextLeaf {
    TextLeaf {
      text: text.into(),
      quote: false,
      span: argus_query::Span {
        start: 0,
        end: text.len(),
      },
    }
  }

  /// A guard that fails to store still releases its references.
  #[tokio::test]
  async fn failed_acquire_releases_its_leaves() {
    let os = unreachable();
    let leaf = text_leaf("猫");
    let error = os.acquire(&[leaf.clone(), leaf]).await.err().unwrap();
    assert_eq!(error.code, SEARCH_UNAVAILABLE.code);
    assert_eq!(os.leaves.referenced(), 0);
  }

  /// Leaves already stored are acquired without the io lock, which percolate and the collector
  /// hold.
  #[tokio::test]
  async fn stored_leaves_are_acquired_without_the_lock() {
    let os = unreachable();
    let leaf = text_leaf("猫");
    {
      let mut state = os.leaves.state.lock().unwrap();
      state.sentinel = Some("sentinel-x".into());
      state.entries.insert(
        leaf.id(),
        Entry {
          text: leaf.text.clone(),
          references: 0,
          stored: true,
          written: true,
        },
      );
    }
    let _write = os.leaves.io.write().await;
    let guard = tokio::time::timeout(
      Duration::from_secs(1),
      os.acquire(std::slice::from_ref(&leaf)),
    )
    .await
    .expect("no lock wait")
    .unwrap();
    assert_eq!(os.leaves.referenced(), 1);
    drop(guard);
    // Without a sentinel (not reset by this process) the same leaf waits for the lock.
    os.leaves.invalidate();
    assert!(
      tokio::time::timeout(Duration::from_millis(200), os.acquire(&[leaf]))
        .await
        .is_err()
    );
  }

  /// Registrations queued behind one flush share its bulk and its answer.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn queued_registrations_share_one_flush() {
    let os = unreachable();
    os.leaves.state.lock().unwrap().sentinel = Some("sentinel-x".into());
    let flush = os.leaves.flush.lock().await;
    let waiters: Vec<_> = (0..16)
      .map(|i| {
        let os = Arc::clone(&os);
        tokio::spawn(async move { os.acquire(&[text_leaf(&format!("w{i}"))]).await.err() })
      })
      .collect();
    while os.leaves.referenced() < 16 {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(flush);
    for waiter in waiters {
      assert_eq!(
        waiter.await.unwrap().map(|failure| failure.code),
        Some(SEARCH_UNAVAILABLE.code)
      );
    }
    assert_eq!(os.leaves.bulks(), 1);
    assert_eq!(os.leaves.referenced(), 0);
  }

  /// The request deadline bounds a registration waiting for the lock; its references go away
  /// with it.
  #[tokio::test]
  async fn a_registration_past_the_deadline_releases_its_leaves() {
    let os = unreachable();
    os.leaves.state.lock().unwrap().sentinel = Some("sentinel-x".into());
    let write = os.leaves.io.write().await;
    let started = Instant::now();
    let end = started + Duration::from_millis(100);
    let error = within(end, os.acquire(&[text_leaf("猫")]))
      .await
      .err()
      .unwrap();
    assert_eq!(error.code, SEARCH_UNAVAILABLE.code);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(os.leaves.referenced(), 0);
    drop(write);
  }
}
