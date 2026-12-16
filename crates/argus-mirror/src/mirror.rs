//! Keeps the event index equal to the published generations.
//!
//! - While the last mirrored generation is held, a new one is applied as a difference: index the
//!   documents with `seq` above its `max_seq` (external version `seq`), delete the ids it lost.
//! - Without it (start, restart, an abandoned batch) the generation the state names is opened
//!   again and the difference taken from there. A batch begun after that state can have left
//!   documents above its `max_seq` that no later generation has; those are looked up and deleted.
//! - If that generation is collected, the mirror indexes `seq` above the state's `max_seq` and
//!   then compares the ids of both sides, both ways.
//! - A new index is built and the alias swapped to it when there is nothing to continue from, the
//!   index has another mapping version, the store is another one or `max_seq` went back. It is
//!   filled in `seq` order with the progress recorded, so a fill that stopped is taken up again,
//!   and it follows the generations published meanwhile before the alias moves.
//!
//! Requests OpenSearch could not take now are repeated in place, so a batch of a held generation
//! is finished before a newer one is looked at. The state document is written only after every
//! item of the batch was answered and the index refreshed, and again while there is nothing to
//! mirror: serve takes an old `updated_at` for a mirror that is gone. While a step takes long
//! (catch-up, reconcile, rebuild) the state the searched index already satisfies is written again,
//! only `updated_at` newer, so that serve measures how far behind it is by `seq` alone.
//!
//! A held generation keeps segments Panoptes has merged away on disk. After OpenSearch has taken
//! nothing for a long while it is given up, and both sides are compared once OpenSearch is back.
//!
//! An item OpenSearch answers with a server error of its own is given up after a while and counted
//! as rejected: one document must not stop the mirror. A 429 and the statuses that say the
//! cluster is not there (502, 503, 504) are the cluster's and are repeated for as long as it takes.

use std::{
  cell::Cell,
  collections::HashMap,
  fs,
  path::{Path, PathBuf},
  pin::Pin,
  sync::{Arc, atomic::AtomicUsize},
  time::{Duration, Instant, SystemTime},
};

use anyhow::Context;
use argus_index::Fields;
use argus_nostr::EventId;
use argus_os::{BulkOp, BulkOutcome, Error, MirrorState, mapping};
use argus_panoptes::current;
use tantivy::DocAddress;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::{
  build::{RANGE, Work},
  generation::{Generation, inode},
  metrics::Metrics,
  target::Target,
};

/// How often a long indexing run says how far it is.
const PROGRESS: Duration = Duration::from_secs(10);
/// The refresh interval of the event index mapping, restored after a fill.
const REFRESH: &str = "1s";
/// No refresh while a new index is filled: nothing searches it.
const NO_REFRESH: &str = "-1";
/// Differences a filled index takes, at most, to reach the published generation before the alias
/// moves; what is published after the last one is taken afterwards.
const CATCH_UP_ROUNDS: usize = 5;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
  /// A bulk request is sent when it holds about this much or this many operations.
  pub batch_bytes: usize,
  pub batch_ops: usize,
  /// Bulk requests in flight.
  pub requests: usize,
  /// Threads building documents for them.
  pub builders: usize,
  /// Documents a fill, rebuild or repair writes a second at most; 0 is no limit.
  pub max_docs_per_sec: u64,
  /// Documents of a fill between two records of its progress.
  pub checkpoint_docs: usize,
  /// A document answered with a server error this often, or for this long, is skipped.
  pub item_attempts: u32,
  pub item_patience: Duration,
  /// How long OpenSearch may keep failing before the held generations are given up.
  pub outage_limit: Duration,
  /// Ids read per request of the id scan.
  pub scan_page: usize,
  pub backoff: Duration,
  pub max_backoff: Duration,
  /// How often the published generation is looked up.
  pub poll: Duration,
  /// How often the state is written again while nothing is new or a step is under way, and
  /// OpenSearch checked. Serve expects a state no older than 30 s.
  pub heartbeat: Duration,
}

impl Default for Tuning {
  fn default() -> Self {
    Self {
      batch_bytes: 6 * 1024 * 1024,
      batch_ops: 10_000,
      requests: 8,
      builders: 4,
      max_docs_per_sec: 0,
      checkpoint_docs: 50_000,
      item_attempts: 10,
      item_patience: Duration::from_secs(600),
      outage_limit: Duration::from_secs(30 * 60),
      scan_page: 10_000,
      backoff: Duration::from_millis(200),
      max_backoff: Duration::from_secs(30),
      poll: Duration::from_millis(500),
      heartbeat: Duration::from_secs(5),
    }
  }
}

#[derive(Debug)]
pub(crate) enum Failure {
  /// The index written to is not the one the mirror was writing to any more.
  IndexChanged,
  /// OpenSearch has taken nothing for the outage limit.
  Outage,
  /// OpenSearch refused a request in a way that repeating it cannot mend.
  Search(Error),
  Generation(anyhow::Error),
}

impl std::fmt::Display for Failure {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::IndexChanged => f.write_str("the event index was replaced or removed"),
      Self::Outage => f.write_str("OpenSearch kept failing"),
      Self::Search(error) => f.write_str(&describe(error)),
      Self::Generation(error) => write!(f, "{error:#}"),
    }
  }
}

impl From<Error> for Failure {
  fn from(error: Error) -> Self {
    Self::Search(error)
  }
}

impl From<anyhow::Error> for Failure {
  fn from(error: anyhow::Error) -> Self {
    Self::Generation(error)
  }
}

/// An error without OpenSearch's reason text, which may quote a document.
fn describe(error: &Error) -> String {
  match error {
    Error::Status { status, kind, .. } => {
      format!(
        "OpenSearch status {status} {}",
        kind.as_deref().unwrap_or("")
      )
    }
    other => other.to_string(),
  }
}

/// The generation the index is equal to, and where it was written.
struct Held {
  index: String,
  uuid: String,
  generation: Arc<Generation>,
}

pub(crate) struct Mirror<T> {
  pub target: T,
  pub root: PathBuf,
  fields: Fields,
  metrics: Arc<Metrics>,
  tuning: Tuning,
  held: Option<Held>,
  /// `--backfill`: build a new index before anything else.
  backfill: Cell<bool>,
  /// What the searched index satisfies while a step brings it further: the state the heartbeat
  /// repeats. Held while it is written, so it cannot land after a newer one.
  claim: Mutex<Option<MirrorState>>,
  mirrored: Cell<Option<u64>>,
  /// When the rate limit lets the next request go.
  paced_until: Cell<Option<Instant>>,
  /// Since when OpenSearch has taken nothing.
  stalled_since: Cell<Option<Instant>>,
  /// The held generations were given up: compare both sides next.
  after_outage: Cell<bool>,
  /// When the oldest generation not yet mirrored was published.
  behind_since: Cell<Option<SystemTime>>,
}

impl<T: Target> Mirror<T> {
  pub fn new(
    target: T,
    root: PathBuf,
    metrics: Arc<Metrics>,
    tuning: Tuning,
    backfill: bool,
  ) -> Self {
    Self {
      target,
      root,
      fields: Fields::default(),
      metrics,
      tuning,
      held: None,
      backfill: Cell::new(backfill),
      claim: Mutex::new(None),
      mirrored: Cell::new(None),
      paced_until: Cell::new(None),
      stalled_since: Cell::new(None),
      after_outage: Cell::new(false),
      behind_since: Cell::new(None),
    }
  }

  /// Follow the published generations. Never returns.
  pub async fn follow(&mut self) {
    let mut backoff = self.tuning.backoff;
    let mut checked: Option<Instant> = None;
    loop {
      match self.step().await {
        Ok(worked) => {
          backoff = self.tuning.backoff;
          if !worked {
            if checked.is_none_or(|at| at.elapsed() >= self.tuning.heartbeat) {
              self.check().await;
              checked = Some(Instant::now());
            }
            tokio::time::sleep(self.tuning.poll).await;
          }
        }
        Err(failure) => {
          tracing::warn!(error = %failure, "mirroring failed; starting over from the index state");
          self.pause(&mut backoff).await;
        }
      }
    }
  }

  /// Bring the index to the published generation. False if it is there or there is none.
  pub async fn step(&mut self) -> Result<bool, Failure> {
    self.observe_lag();
    let Some(batch) = current(&self.root)? else {
      return Ok(false);
    };
    if let Some(held) = &self.held
      && held.generation.is_at(batch, inode(&self.root, batch)?)
    {
      return Ok(false);
    }
    // With nothing held, a generation is opened only once OpenSearch answers.
    if self.held.is_none() {
      match self.target.alias_target().await {
        Err(error) if error.is_retryable() => {
          self.note(&error);
          return Ok(false);
        }
        _ => self.stalled_since.set(None),
      }
    }
    let next = Arc::new(Generation::open(&self.fields, &self.root, batch)?);
    // A failure past this point drops the held generation: the next step reconciles.
    let previous = self.held.take();
    *self.claim.lock().await = previous
      .as_ref()
      .map(|held| state_of(&held.uuid, &held.generation))
      .filter(|state| continues(state, &next));
    let taken = self
      .kept_fresh(async {
        match previous {
          None => self.resume(next).await,
          Some(held)
            if next.store_id != held.generation.store_id
              || next.max_seq < held.generation.max_seq
              || next.batch < held.generation.batch =>
          {
            let reason = if next.store_id != held.generation.store_id {
              "store_id"
            } else {
              "max_seq-regression"
            };
            self.rebuild(next, reason).await
          }
          Some(held) => self.advance(held, next, false).await,
        }
      })
      .await;
    if let Err(Failure::Outage) = taken {
      self.gave_up_held();
    }
    let held = taken?;
    self.after_outage.set(false);
    self.mirrored.set(Some(held.generation.batch));
    self.behind_since.set(None);
    self
      .metrics
      .generation
      .set(held.generation.batch.min(i64::MAX as u64) as i64);
    self.held = Some(held);
    self.observe_lag();
    Ok(true)
  }

  /// Run `work`, writing the claimed state again every heartbeat meanwhile.
  async fn kept_fresh<R>(&self, work: impl Future<Output = R>) -> R {
    let (done, mut finished) = oneshot::channel::<()>();
    let work = async {
      let result = work.await;
      drop(done);
      result
    };
    // A write under way is waited for, not dropped: it could arrive after the next one.
    let beats = async {
      while tokio::time::timeout(self.tuning.heartbeat, &mut finished)
        .await
        .is_err()
      {
        self.beat().await;
      }
    };
    tokio::join!(work, beats).0
  }

  /// Write the claimed state with a new `updated_at`, if the alias still is on its index. Not while
  /// OpenSearch takes nothing: a mirror that gets nowhere is to look old.
  async fn beat(&self) {
    let claim = self.claim.lock().await;
    let Some(claim) = claim.as_ref() else {
      return;
    };
    if self.stalled_since.get().is_some() {
      return;
    }
    let written = async {
      let Some(index) = self.target.alias_target().await? else {
        return Ok(());
      };
      if self.target.index_uuid(&index).await?.as_deref() != Some(claim.index_uuid.as_str()) {
        return Ok(());
      }
      let fresh = MirrorState {
        updated_at: unix_now(),
        ..claim.clone()
      };
      self.target.put_state(&fresh).await
    };
    // The step under way meets the same trouble and deals with it.
    if let Err(error) = written.await {
      tracing::warn!(error = %describe(&error), "cannot write the mirror state");
    }
  }

  /// While there is nothing to mirror: whether OpenSearch answers (the healthcheck asks, even
  /// before the first publication), whether the index is still the one written, and a fresh
  /// state for it.
  async fn check(&mut self) {
    if self.held.is_some() && self.stalled() {
      self.held = None;
      self.gave_up_held();
    }
    let same = match &self.held {
      Some(held) => self.is_target(&held.index, &held.uuid).await,
      None => self.target.alias_target().await.map(|_| true),
    };
    match same {
      Ok(true) => {
        self.metrics.opensearch_up.set(1);
        let Some(held) = &self.held else {
          self.stalled_since.set(None);
          return;
        };
        // One attempt: a new generation must not wait for this.
        let state = state_of(&held.uuid, &held.generation);
        match self.target.put_state(&state).await {
          Ok(()) => self.stalled_since.set(None),
          Err(error) => {
            self.note(&error);
            tracing::warn!(error = %describe(&error), "cannot write the mirror state");
          }
        }
      }
      Ok(false) => {
        self.metrics.opensearch_up.set(1);
        tracing::warn!("the event index was replaced or removed");
        self.held = None;
      }
      Err(error) => self.note(&error),
    }
  }

  async fn is_target(&self, index: &str, uuid: &str) -> Result<bool, Error> {
    Ok(
      self.target.alias_target().await?.as_deref() == Some(index)
        && self.target.index_uuid(index).await?.as_deref() == Some(uuid),
    )
  }

  /// Continue from the state OpenSearch holds, or build a new index if it cannot be continued.
  async fn resume(&self, next: Arc<Generation>) -> Result<Held, Failure> {
    // Production creates no index on a first write (`action.auto_create_index=false`).
    self
      .call("state index", async || {
        self.target.ensure_state_index().await
      })
      .await?;
    let state = self
      .call("state", async || self.target.state().await)
      .await?;
    let fill = self.call("fill", async || self.target.fill().await).await?;
    let index = self
      .call("alias", async || self.target.alias_target().await)
      .await?;
    let uuid = match &index {
      Some(index) => {
        self
          .call("index", async || self.target.index_uuid(index).await)
          .await?
      }
      None => None,
    };
    // A fill whose alias moved but whose state was not written says what the index holds.
    let holds = |known: &Option<MirrorState>| {
      known
        .as_ref()
        .is_some_and(|known| Some(&known.index_uuid) == uuid.as_ref())
    };
    let state = if !holds(&state) && holds(&fill) {
      fill
    } else {
      state
    };
    if let Some(state) = state
      .as_ref()
      .filter(|state| state.store_id == next.store_id)
    {
      self.seed_lag(state);
    }
    *self.claim.lock().await = state.clone().filter(|state| continues(state, &next));
    // A fill that died can have left the searched index without refresh; none is running now.
    if let (Some(index), Some(_)) = (&index, &uuid) {
      self.set_refresh(index, REFRESH).await?;
    }
    // A fill under way is finished first, whatever else would be done.
    let (_, following) = self.next_index().await?;
    if self.unfinished(&following, &next).await?.is_some() {
      return self.rebuild(next, "resume").await;
    }
    // An index made for another mapping cannot be written or searched as this one expects.
    let mapped = match (&index, &uuid) {
      (Some(index), Some(_)) => {
        self
          .call("mapping version", async || {
            self.target.mapping_version(index).await
          })
          .await?
      }
      _ => None,
    };
    let reason = match (&state, &index, &uuid) {
      _ if self.backfill.get() => "backfill",
      (_, None, _) | (_, _, None) => "no-index",
      _ if mapped != Some(mapping::MAPPING_VERSION) => "mapping-version",
      (None, _, _) => "no-state",
      (Some(state), Some(_), Some(uuid)) if state.index_uuid != *uuid => "index-uuid",
      (Some(state), _, _) if state.store_id != next.store_id => "store_id",
      (Some(state), _, _) if next.max_seq < state.max_seq || next.batch < state.generation => {
        "max_seq-regression"
      }
      (Some(state), Some(index), Some(uuid)) => {
        let (index, uuid) = (index.clone(), uuid.clone());
        let held = match self.reopen(state).filter(|_| !self.after_outage.get()) {
          Some(reached) => {
            tracing::info!(
              index,
              generation = reached.batch,
              "continuing from the generation of the mirror state"
            );
            let held = Held {
              index,
              uuid,
              generation: Arc::new(reached),
            };
            self.advance(held, next, true).await?
          }
          None => self.catch_up(index, uuid, state.max_seq, next).await?,
        };
        self.delete_leftovers(&held.index).await?;
        return Ok(held);
      }
    };
    self.rebuild(next, reason).await
  }

  /// The generation `state` says the index is equal to, if it is still there as it was.
  fn reopen(&self, state: &MirrorState) -> Option<Generation> {
    let generation = Generation::open(&self.fields, &self.root, state.generation).ok()?;
    (generation.store_id == state.store_id && generation.max_seq == state.max_seq)
      .then_some(generation)
  }

  /// What a mirror before this one reached, so the lag is measured from there and not from
  /// nothing.
  fn seed_lag(&self, state: &MirrorState) {
    self.mirrored.set(Some(state.generation));
    self
      .metrics
      .generation
      .set(state.generation.min(i64::MAX as u64) as i64);
    // The directory is dated when the generation after it was published. Once it is collected,
    // the last time the state was written is the closest there is (0: not recorded).
    self.behind_since.set(
      modified(&self.root.join(state.generation.to_string())).or_else(|| {
        (state.updated_at > 0)
          .then(|| SystemTime::UNIX_EPOCH + Duration::from_secs(state.updated_at))
      }),
    );
    self.observe_lag();
  }

  async fn set_refresh(&self, index: &str, interval: &str) -> Result<(), Failure> {
    self
      .call("settings", async || {
        self.target.set_refresh_interval(index, interval).await
      })
      .await?;
    Ok(())
  }

  /// The alias target and the name of the index after it.
  async fn next_index(&self) -> Result<(Option<String>, String), Failure> {
    let old = self
      .call("alias", async || self.target.alias_target().await)
      .await?;
    let version = old
      .as_deref()
      .and_then(mapping::events_index_version)
      .map_or(1, |version| version.saturating_add(1));
    Ok((old, mapping::events_index_name(version)))
  }

  /// The progress of a fill of `index` that can be taken up with `next`.
  async fn unfinished(
    &self,
    index: &str,
    next: &Generation,
  ) -> Result<Option<MirrorState>, Failure> {
    let Some(fill) = self.call("fill", async || self.target.fill().await).await? else {
      return Ok(None);
    };
    let uuid = self
      .call("index", async || self.target.index_uuid(index).await)
      .await?;
    if uuid.as_deref() != Some(fill.index_uuid.as_str())
      || fill.store_id != next.store_id
      || next.max_seq < fill.max_seq
      || next.batch < fill.generation
    {
      return Ok(None);
    }
    let mapped = self
      .call("mapping version", async || {
        self.target.mapping_version(index).await
      })
      .await?;
    Ok((mapped == Some(mapping::MAPPING_VERSION)).then_some(fill))
  }

  /// Fill the next version of the event index from `next`, or go on filling it, and swap the
  /// alias to it.
  async fn rebuild(&self, next: Arc<Generation>, reason: &'static str) -> Result<Held, Failure> {
    let (old, index) = self.next_index().await?;
    let started = Instant::now();
    let (uuid, filled) = match self.unfinished(&index, &next).await? {
      Some(fill) => {
        tracing::info!("mirror: resuming fill of {index} from seq {}", fill.max_seq);
        (fill.index_uuid, Some(fill.max_seq))
      }
      None => {
        tracing::info!("mirror: rebuild {reason} into {index}");
        // What an earlier fill left is of no use.
        self
          .call("fill", async || self.target.delete_fill().await)
          .await?;
        self
          .call("delete", async || self.target.delete_index(&index).await)
          .await?;
        let uuid = self
          .call("create", async || self.target.create_index(&index).await)
          .await?;
        self.record_fill(&uuid, &next, 0).await?;
        (uuid, None)
      }
    };
    self.set_refresh(&index, NO_REFRESH).await?;
    let done = self.fill(&index, &uuid, &next, filled.unwrap_or(0)).await;
    // Restored however the fill ended.
    let restored = self.set_refresh(&index, REFRESH).await;
    let documents = done?;
    restored?;
    if self
      .call("index", async || self.target.index_uuid(&index).await)
      .await?
      .as_deref()
      != Some(uuid.as_str())
    {
      return Err(Failure::IndexChanged);
    }
    // Documents an earlier run indexed may have been deleted since.
    if filled.is_some() {
      self.reconcile(&index, &next).await?;
    }
    let reached = self.keep_up(&index, &uuid, next).await?;
    self
      .call("refresh", async || self.target.refresh(&index).await)
      .await?;
    self
      .call("alias", async || self.target.swap_alias(&index).await)
      .await?;
    tracing::info!("mirror: alias swapped to {index}");
    // The index asked for is built; what fails from here on does not build it again.
    self.backfill.set(false);
    self.publish_state(&index, &uuid, &reached).await?;
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    let seconds = started.elapsed().as_secs_f64();
    tracing::info!(
      index,
      documents,
      seconds,
      documents_per_second = documents as f64 / seconds.max(f64::EPSILON),
      "backfill complete"
    );
    if let Some(old) = old.filter(|old| *old != index) {
      self
        .call("delete", async || self.target.delete_index(&old).await)
        .await?;
    }
    Ok(Held {
      index,
      uuid,
      generation: reached,
    })
  }

  /// Index the documents of `next` with `seq` above `filled`, ascending, recording how far it is.
  /// Returns how many there were.
  async fn fill(
    &self,
    index: &str,
    uuid: &str,
    next: &Arc<Generation>,
    filled: u64,
  ) -> Result<usize, Failure> {
    let documents = next.by_seq(filled)?;
    let progress = Progress::new(documents.len());
    for chunk in documents.chunks(self.tuning.checkpoint_docs.max(1)) {
      let Some(&(reached, _)) = chunk.last() else {
        break;
      };
      // Read from the doc store in its own order.
      let mut addresses: Vec<_> = chunk.iter().map(|&(_, address)| address).collect();
      addresses.sort_unstable();
      self
        .index_documents(index, next, addresses, true, &progress)
        .await?;
      self.record_fill(uuid, next, reached).await?;
    }
    Ok(documents.len())
  }

  /// Record that the index `uuid` holds every document of `generation` up to `seq` `filled`.
  async fn record_fill(
    &self,
    uuid: &str,
    generation: &Generation,
    filled: u64,
  ) -> Result<(), Failure> {
    let fill = MirrorState {
      max_seq: filled,
      ..state_of(uuid, generation)
    };
    self
      .call("fill", async || self.target.put_fill(&fill).await)
      .await?;
    Ok(())
  }

  /// Apply what was published while the index was filled. Returns the generation it reached.
  async fn keep_up(
    &self,
    index: &str,
    uuid: &str,
    mut reached: Arc<Generation>,
  ) -> Result<Arc<Generation>, Failure> {
    // Exactly, so a start can continue from this if it dies before the state is written.
    self.record_fill(uuid, &reached, reached.max_seq).await?;
    for _ in 0..CATCH_UP_ROUNDS {
      let Some(batch) = current(&self.root)? else {
        break;
      };
      if reached.is_at(batch, inode(&self.root, batch)?) {
        break;
      }
      let next = Arc::new(Generation::open(&self.fields, &self.root, batch)?);
      // Another store or an older one: the next step builds again.
      if next.store_id != reached.store_id
        || next.max_seq < reached.max_seq
        || next.batch < reached.batch
      {
        break;
      }
      self.apply(index, &reached, &next, true).await?;
      self.record_fill(uuid, &next, next.max_seq).await?;
      reached = next;
    }
    Ok(reached)
  }

  /// Make an index equal to `from` equal to `next`. True if anything was sent.
  async fn apply(
    &self,
    index: &str,
    from: &Generation,
    next: &Arc<Generation>,
    paced: bool,
  ) -> Result<bool, Failure> {
    let known = from.segment_ids();
    let added = next.added(Some(from.max_seq), Some(&known))?;
    let removed = from.removed(next)?;
    let changed = !added.is_empty() || !removed.is_empty();
    let progress = Progress::new(added.len());
    self
      .index_documents(index, next, added, paced, &progress)
      .await?;
    self.delete(index, &removed, next.max_seq).await?;
    Ok(changed)
  }

  /// Without the last mirrored generation: what is newer than the state, then the ids of both.
  async fn catch_up(
    &self,
    index: String,
    uuid: String,
    after: u64,
    next: Arc<Generation>,
  ) -> Result<Held, Failure> {
    tracing::info!(index, after_seq = after, "catching up");
    let documents = next.added(Some(after), None)?;
    let progress = Progress::new(documents.len());
    self
      .index_documents(&index, &next, documents, true, &progress)
      .await?;
    self.reconcile(&index, &next).await?;
    self
      .call("refresh", async || self.target.refresh(&index).await)
      .await?;
    self.publish_state(&index, &uuid, &next).await?;
    Ok(Held {
      index,
      uuid,
      generation: next,
    })
  }

  /// Delete what a rebuild that stopped left beside `index`: the new index before the alias swap,
  /// or the old one after.
  async fn delete_leftovers(&self, index: &str) -> Result<(), Failure> {
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    let Some(version) = mapping::events_index_version(index) else {
      return Ok(());
    };
    let older = version.checked_sub(1).filter(|older| *older > 0);
    for version in [older, version.checked_add(1)].into_iter().flatten() {
      let left = mapping::events_index_name(version);
      self
        .call("delete", async || self.target.delete_index(&left).await)
        .await?;
    }
    Ok(())
  }

  /// Apply the difference between the held generation and `next`. With `interrupted`, a batch
  /// begun after the held generation may have reached the index in part.
  async fn advance(
    &self,
    held: Held,
    next: Arc<Generation>,
    interrupted: bool,
  ) -> Result<Held, Failure> {
    if !self
      .call("index", async || {
        self.is_target(&held.index, &held.uuid).await
      })
      .await?
    {
      return Err(Failure::IndexChanged);
    }
    let changed = self
      .apply(&held.index, &held.generation, &next, false)
      .await?;
    let orphans = if interrupted {
      self
        .delete_orphans(&held.index, held.generation.max_seq, &next)
        .await?
    } else {
      false
    };
    if changed || orphans {
      self
        .call("refresh", async || self.target.refresh(&held.index).await)
        .await?;
    }
    self.publish_state(&held.index, &held.uuid, &next).await?;
    Ok(Held {
      generation: next,
      ..held
    })
  }

  /// Say that the index is equal to `generation`, unless it was replaced meanwhile.
  async fn publish_state(
    &self,
    index: &str,
    uuid: &str,
    generation: &Generation,
  ) -> Result<(), Failure> {
    if !self
      .call("index", async || self.is_target(index, uuid).await)
      .await?
    {
      return Err(Failure::IndexChanged);
    }
    // The claim is out of date from here on; a heartbeat under way is let finish first.
    *self.claim.lock().await = None;
    // Repeated whatever the error: the index is ready, and giving up would fill it again.
    let mut backoff = self.tuning.backoff;
    while let Err(error) = self.target.put_state(&state_of(uuid, generation)).await {
      self.note(&error);
      self.stall();
      tracing::warn!(error = %describe(&error), "cannot write the mirror state");
      self.wait(&mut backoff).await?;
    }
    self.stalled_since.set(None);
    self.metrics.opensearch_up.set(1);
    *self.claim.lock().await = Some(state_of(uuid, generation));
    Ok(())
  }

  /// Read every id `index` holds, or those with `seq` above `above_seq`, in no order.
  async fn scan(
    &self,
    index: &str,
    above_seq: Option<u64>,
    mut each: impl FnMut(EventId),
  ) -> Result<(), Failure> {
    // The scan must see what was written.
    self
      .call("refresh", async || self.target.refresh(index).await)
      .await?;
    let mut scan = self
      .call("scan", async || {
        self.target.start_id_scan(index, above_seq).await
      })
      .await?;
    let size = self.tuning.scan_page;
    let read = loop {
      match self
        .call("scan", async || self.target.next_ids(&scan, size).await)
        .await
      {
        Ok(page) if page.ids.is_empty() => break Ok(()),
        Ok(page) => {
          page.ids.into_iter().for_each(&mut each);
          scan.after = page.last;
          self.observe_lag();
        }
        Err(error) => break Err(error),
      }
    };
    // It expires by itself if it cannot be closed now.
    if let Err(error) = self.target.end_id_scan(&scan).await {
      tracing::warn!(error = %describe(&error), "cannot close the id scan");
    }
    read
  }

  /// Delete the documents with `seq` above `after` that `generation` does not have: ones a batch
  /// begun after `after` indexed, of events deleted before `generation`. True if there were any.
  async fn delete_orphans(
    &self,
    index: &str,
    after: u64,
    generation: &Generation,
  ) -> Result<bool, Failure> {
    let mut added = Vec::new();
    self.scan(index, Some(after), |id| added.push(id)).await?;
    let mut gone = Vec::new();
    for id in added {
      if generation.locate(*id.as_bytes())?.is_none() {
        gone.push(id);
      }
    }
    self.delete(index, &gone, generation.max_seq).await?;
    Ok(!gone.is_empty())
  }

  /// Delete the documents `generation` does not have and index the ones only it has.
  async fn reconcile(&self, index: &str, generation: &Arc<Generation>) -> Result<(), Failure> {
    self.metrics.reconciles.inc();
    if self.after_outage.get() {
      tracing::info!("mirror: reconcile after outage");
    }
    let started = Instant::now();
    // Off this thread: it takes long on a large index, and the heartbeat must go on.
    let local = tokio::task::spawn_blocking({
      let generation = Arc::clone(generation);
      move || generation.sorted_ids()
    })
    .await
    .context("id reader stopped")??;
    // One bit per local id: whether the index has it.
    let mut seen = vec![0u64; local.len().div_ceil(64)];
    let mut extra = Vec::new();
    self
      .scan(index, None, |id| match local.binary_search(id.as_bytes()) {
        Ok(at) => seen[at / 64] |= 1 << (at % 64),
        Err(_) => extra.push(id),
      })
      .await?;
    let missing: Vec<_> = local
      .iter()
      .enumerate()
      .filter(|(at, _)| seen[at / 64] & (1 << (at % 64)) == 0)
      .map(|(_, id)| *id)
      .collect();
    drop(local);
    // A deletion is confirmed by the generation itself.
    let mut gone = Vec::with_capacity(extra.len());
    for id in extra {
      if generation.locate(*id.as_bytes())?.is_none() {
        gone.push(id);
      }
    }
    let mut absent = Vec::with_capacity(missing.len());
    for id in missing {
      absent.extend(generation.locate(id)?);
    }
    tracing::info!(
      missing = absent.len(),
      extra = gone.len(),
      seconds = started.elapsed().as_secs_f64(),
      "ids reconciled"
    );
    self.delete(index, &gone, generation.max_seq).await?;
    let progress = Progress::new(absent.len());
    self
      .index_documents(index, generation, absent, true, &progress)
      .await
  }

  /// Index `documents` of `generation`: built on their own threads, several requests in flight.
  /// The order does not matter: the ids are distinct and each carries its version. `paced` writes
  /// keep to the rate limit.
  async fn index_documents(
    &self,
    index: &str,
    generation: &Arc<Generation>,
    documents: Vec<DocAddress>,
    paced: bool,
    progress: &Progress,
  ) -> Result<(), Failure> {
    let total = documents.len();
    if total == 0 {
      return Ok(());
    }
    let work = Arc::new(Work {
      generation: Arc::clone(generation),
      fields: self.fields.clone(),
      metrics: Arc::clone(&self.metrics),
      documents,
      next: AtomicUsize::new(0),
      batch_bytes: self.tuning.batch_bytes,
      // A request holds at most a second's worth, so a limited rate stays even.
      batch_ops: match self.tuning.max_docs_per_sec {
        limit if paced && limit > 0 => self
          .tuning
          .batch_ops
          .min(usize::try_from(limit).unwrap_or(usize::MAX)),
        _ => self.tuning.batch_ops,
      },
    });
    let (sender, receiver) = mpsc::channel(4);
    let builders: Vec<_> = (0..self.tuning.builders.min(total.div_ceil(RANGE)).max(1))
      .map(|_| {
        let work = Arc::clone(&work);
        let sender = sender.clone();
        tokio::task::spawn_blocking(move || work.build(&sender))
      })
      .collect();
    drop(sender);
    let receiver = Mutex::new(receiver);
    // A failure stops the other lanes after the request they are sending: a request given up
    // halfway could still arrive after the next look at the index.
    let failed = Cell::new(false);
    let lane = async || -> Result<(), Failure> {
      while !failed.get() {
        let Some(batch) = receiver.lock().await.recv().await else {
          break;
        };
        if failed.get() {
          break;
        }
        let size = batch.len();
        if paced {
          self.pace(size).await;
        }
        if let Err(failure) = self.send(index, batch).await {
          failed.set(true);
          return Err(failure);
        }
        progress.sent(size);
      }
      Ok(())
    };
    let sent = in_parallel(self.tuning.requests, &lane).await;
    // Builders waiting for room see that nobody receives.
    drop(receiver);
    for builder in builders {
      builder.await.context("document builder stopped")??;
    }
    sent
  }

  /// Wait until the rate limit allows `documents` more.
  async fn pace(&self, documents: usize) {
    let limit = self.tuning.max_docs_per_sec;
    if limit == 0 {
      return;
    }
    let now = Instant::now();
    let at = self.paced_until.get().map_or(now, |until| until.max(now));
    let cost = Duration::from_secs_f64(documents as f64 / limit as f64);
    self.paced_until.set(Some(at + cost));
    tokio::time::sleep_until(at.into()).await;
  }

  /// Delete `ids` at `version`, the `max_seq` of the generation that lost them.
  async fn delete(&self, index: &str, ids: &[EventId], version: u64) -> Result<(), Failure> {
    for chunk in ids.chunks(self.tuning.batch_ops.max(1)) {
      let batch = chunk
        .iter()
        .map(|&id| BulkOp::Delete { id, version })
        .collect();
      self.send(index, batch).await?;
    }
    Ok(())
  }

  /// Send one batch until every item is done or refused for good.
  async fn send(&self, index: &str, mut batch: Vec<BulkOp>) -> Result<(), Failure> {
    let mut backoff = self.tuning.backoff;
    // Server errors of single items, by document: how many and since when.
    let mut failing: HashMap<String, (u32, Instant)> = HashMap::new();
    while !batch.is_empty() {
      let sent = batch.len();
      match self.target.bulk(index, &batch).await {
        Ok(items) => {
          self.metrics.opensearch_up.set(1);
          if items.len() != batch.len() {
            return Err(Error::Decode.into());
          }
          // Not a fault of the documents: nothing is skipped, the index is looked at again.
          if items.iter().any(|item| {
            matches!(&item.outcome, BulkOutcome::Rejected(reason)
              if reason.starts_with("index_not_found_exception"))
          }) {
            return Err(Failure::IndexChanged);
          }
          batch = batch
            .into_iter()
            .zip(items)
            .filter_map(|(op, item)| {
              if item.outcome == BulkOutcome::Retry {
                // Sent again unless given up, which counts and logs it.
                return (!self.give_up(&mut failing, &item.id, item.status)).then_some(op);
              }
              match (&op, item.outcome) {
                (BulkOp::Index { .. }, BulkOutcome::Done) => self.metrics.indexed.inc(),
                (BulkOp::Delete { .. }, BulkOutcome::Done) => self.metrics.deleted.inc(),
                // A newer version is there already, or the document is gone already.
                (BulkOp::Index { .. }, BulkOutcome::VersionConflict)
                | (BulkOp::Delete { .. }, BulkOutcome::NotFound) => {}
                (_, BulkOutcome::Rejected(reason)) => self.metrics.reject(&item.id, &reason),
                (_, outcome) => self.metrics.reject(&item.id, &format!("{outcome:?}")),
              }
              None
            })
            .collect();
          if batch.len() == sent {
            self.stall();
          } else {
            self.stalled_since.set(None);
          }
          if !batch.is_empty() {
            self.metrics.bulk_errors.inc();
            tracing::warn!(items = batch.len(), "bulk items to retry");
          }
        }
        Err(error) => {
          // An outage is not the documents' doing: their counts start over.
          failing.clear();
          self.metrics.bulk_errors.inc();
          self.note(&error);
          if !error.is_retryable() {
            return Err(error.into());
          }
          tracing::warn!(error = %describe(&error), "bulk request failed");
        }
      }
      // Also the lag of a long fill.
      self.observe_lag();
      if !batch.is_empty() {
        self.wait(&mut backoff).await?;
      }
    }
    Ok(())
  }

  /// Whether to stop repeating an item that was not taken; if so it is counted as rejected.
  fn give_up(&self, failing: &mut HashMap<String, (u32, Instant)>, id: &str, status: u16) -> bool {
    if status < 500 || matches!(status, 502..=504) {
      return false;
    }
    let (attempts, since) = failing
      .entry(id.to_owned())
      .or_insert_with(|| (0, Instant::now()));
    *attempts += 1;
    if *attempts < self.tuning.item_attempts && since.elapsed() < self.tuning.item_patience {
      return false;
    }
    let reason = format!("server error {status} after {attempts} attempts");
    self.metrics.reject(id, &reason);
    true
  }

  /// Repeat a request while OpenSearch cannot take it now.
  async fn call<R>(
    &self,
    what: &'static str,
    request: impl AsyncFn() -> Result<R, Error>,
  ) -> Result<R, Failure> {
    let mut backoff = self.tuning.backoff;
    loop {
      match request().await {
        Ok(value) => {
          self.stalled_since.set(None);
          self.metrics.opensearch_up.set(1);
          return Ok(value);
        }
        Err(error) => {
          self.note(&error);
          if !error.is_retryable() {
            return Err(error.into());
          }
          tracing::warn!(request = what, error = %describe(&error), "OpenSearch request failed");
          self.wait(&mut backoff).await?;
        }
      }
    }
  }

  fn note(&self, error: &Error) {
    let answered = !matches!(error, Error::Unreachable | Error::Timeout);
    self.metrics.opensearch_up.set(i64::from(answered));
    if error.is_retryable() {
      self.stall();
    }
  }

  fn stall(&self) {
    if self.stalled_since.get().is_none() {
      self.stalled_since.set(Some(Instant::now()));
    }
  }

  fn stalled(&self) -> bool {
    self
      .stalled_since
      .get()
      .is_some_and(|since| since.elapsed() >= self.tuning.outage_limit)
  }

  fn gave_up_held(&self) {
    tracing::warn!("OpenSearch kept failing; the held generations are given up");
    self.metrics.held_dropped.inc();
    self.after_outage.set(true);
    // What is opened after it is held for as long again.
    self.stalled_since.set(None);
  }

  /// [`Self::pause`] while holding generations: not past the outage limit.
  async fn wait(&self, backoff: &mut Duration) -> Result<(), Failure> {
    if self.stalled() {
      return Err(Failure::Outage);
    }
    self.pause(backoff).await;
    Ok(())
  }

  async fn pause(&self, backoff: &mut Duration) {
    self.observe_lag();
    tokio::time::sleep(*backoff).await;
    *backoff = (*backoff * 2).min(self.tuning.max_backoff);
  }

  fn observe_lag(&self) {
    let Ok(Some(batch)) = current(&self.root) else {
      return;
    };
    let mirrored = self.mirrored.get();
    if mirrored == Some(batch) {
      self.behind_since.set(None);
      self.metrics.lag_seconds.set(0.0);
      self.metrics.lag_generations.set(0);
      return;
    }
    let since = self.behind_since.get().or_else(|| {
      // Panoptes dates a generation's directory when it retires it, that is when the next one was
      // published.
      mirrored
        .and_then(|batch| modified(&self.root.join(batch.to_string())))
        .or_else(|| modified(&self.root.join("CURRENT")))
    });
    self.behind_since.set(since);
    let seconds = since
      .and_then(|since| since.elapsed().ok())
      .unwrap_or_default()
      .as_secs_f64();
    self.metrics.lag_seconds.set(seconds);
    self
      .metrics
      .lag_generations
      .set(batch.abs_diff(mirrored.unwrap_or(0)).min(i64::MAX as u64) as i64);
  }
}

/// Run `count` of `lane` at once (at least one); the first failure in their order.
fn in_parallel<'a>(
  count: usize,
  lane: &'a impl AsyncFn() -> Result<(), Failure>,
) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + 'a>> {
  Box::pin(async move {
    if count <= 1 {
      return lane().await;
    }
    let half = count / 2;
    let (first, second) = tokio::join!(in_parallel(half, lane), in_parallel(count - half, lane));
    first.and(second)
  })
}

/// How far a long indexing run is, said now and then.
struct Progress {
  total: usize,
  sent: Cell<usize>,
  reported: Cell<Instant>,
}

impl Progress {
  fn new(total: usize) -> Self {
    Self {
      total,
      sent: Cell::new(0),
      reported: Cell::new(Instant::now()),
    }
  }

  fn sent(&self, documents: usize) {
    self.sent.set(self.sent.get() + documents);
    if self.reported.get().elapsed() >= PROGRESS {
      tracing::info!(done = self.sent.get(), total = self.total, "indexing");
      self.reported.set(Instant::now());
    }
  }
}

/// Whether an index at `state` can be brought to `next`: the same store, not gone back.
fn continues(state: &MirrorState, next: &Generation) -> bool {
  state.store_id == next.store_id && state.max_seq <= next.max_seq && state.generation <= next.batch
}

/// The state that says, now, that the index `uuid` is equal to `generation`.
fn state_of(uuid: &str, generation: &Generation) -> MirrorState {
  MirrorState {
    store_id: generation.store_id.clone(),
    index_uuid: uuid.to_owned(),
    generation: generation.batch,
    max_seq: generation.max_seq,
    updated_at: unix_now(),
  }
}

pub(crate) fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}

fn modified(path: &Path) -> Option<SystemTime> {
  fs::metadata(path).and_then(|info| info.modified()).ok()
}
