//! Keeps the event index equal to events.redb, from inside ingest (plan §2.3, R3).
//!
//! - The change feed: pages of whole batches, each read in one read transaction of events.redb:
//!   the live documents put with a seq in the page (indexed with external version = their seq) and
//!   the removals in it (`gone`, deleted with `external_gte` at their own seq, so a removal never
//!   wins over a later put of the same id). The state document is written after each page.
//! - Without a position (start, restart, an outage) the state OpenSearch holds is the position,
//!   when it is of this store and not ahead of it. If the `gone` log no longer reaches back to it
//!   (`gone_floor`), or a reconcile was asked for (`state/mirror-reconcile`), what is newer is
//!   indexed and then the ids of both sides are compared.
//! - A new index is built and the alias swapped to it when there is nothing to continue from, the
//!   index has another mapping version, the store is another one, `max_seq` went back, or a
//!   rebuild was asked for (`state/mirror-rebuild`). It is filled in `seq` order with the progress
//!   recorded, so a fill that stopped is taken up again, and it follows the feed before the alias
//!   moves. Meanwhile the searched index goes on following the feed, if its state can be continued
//!   ([`Mirror::while_following`]): new posts and removals reach searches as ever.
//! - The index the alias left is kept as it was, with its position (the `previous` document), so
//!   the alias can go back to it ([`Mirror::roll_back`]) and the feed bring it up to date. It is deleted on
//!   request (`state/mirror-drop-previous`) or when the next rebuild starts.
//!
//! Requests OpenSearch could not take now are repeated in place. The state document is written
//! after every item of a page was answered and the index refreshed, and again while there is
//! nothing to mirror: serve takes an old `updated_at` for a mirror that is gone. While a step
//! takes long (catch-up, reconcile, rebuild) the state the searched index already satisfies is
//! written again, only `updated_at` newer, so that serve measures how far behind it is by `seq`.
//! The source document (`source_max_seq`) is not written here but by ingest's commit path.
//!
//! An item OpenSearch answers with a server error of its own is given up after a while and counted
//! as rejected: one document must not stop the mirror. A 429 and the statuses that say the
//! cluster is not there (502, 503, 504) are the cluster's and are repeated for as long as it takes.
//!
//! No read transaction of events.redb is held across an `.await`: every read builds owned data.

use std::{
  cell::{Cell, RefCell},
  collections::{BTreeSet, HashMap},
  path::PathBuf,
  pin::Pin,
  sync::{Arc, atomic::AtomicUsize},
  time::{Duration, Instant, SystemTime},
};

use anyhow::Context;
use argus_nostr::EventId;
use argus_os::{BulkOp, BulkOutcome, Error, MirrorState, mapping};
use argus_panoptes::store::{CommitPayload, Reader};
use redb::Database;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::{
  build::{RANGE, Work},
  metrics::Metrics,
  target::Target,
};

/// The request files in the data directory.
pub const REBUILD_REQUEST: &str = "mirror-rebuild";
pub const RECONCILE_REQUEST: &str = "mirror-reconcile";
pub const DROP_PREVIOUS_REQUEST: &str = "mirror-drop-previous";

/// Seqs a feed page covers at most (whole batches; one larger batch is taken whole).
const PAGE_SEQS: u64 = 4096;
/// How long the index kept to go back to may refuse a batch of deletions.
const KEPT_PATIENCE: Duration = Duration::from_secs(5);

/// How often a long indexing run says how far it is.
const PROGRESS: Duration = Duration::from_secs(10);
/// The refresh interval of the event index mapping, restored after a fill.
const REFRESH: &str = "1s";
/// No refresh while a new index is filled: nothing searches it.
const NO_REFRESH: &str = "-1";
/// Rounds of the feed a filled index follows, at most, before the alias moves; what is committed
/// after the last one is taken afterwards.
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
  /// How long OpenSearch may keep failing before the mirror gives its position up.
  pub outage_limit: Duration,
  /// Ids read per request of the id scan.
  pub scan_page: usize,
  pub backoff: Duration,
  pub max_backoff: Duration,
  /// How often the store's header is looked at when no commit was announced.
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
  Store(anyhow::Error),
}

impl std::fmt::Display for Failure {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::IndexChanged => f.write_str("the event index was replaced or removed"),
      Self::Outage => f.write_str("OpenSearch kept failing"),
      Self::Search(error) => f.write_str(&describe(error)),
      Self::Store(error) => write!(f, "{error:#}"),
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
    Self::Store(error)
  }
}

/// An error without OpenSearch's reason text, which may quote a document.
pub(crate) fn describe(error: &Error) -> String {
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

/// How far the store is: a batch and its `max_seq`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Position {
  pub store_id: String,
  pub batch: u64,
  pub max_seq: u64,
}

/// Where the store is now, and from which seq its `gone` log is complete.
struct Head {
  position: Position,
  gone_floor: u64,
}

impl Head {
  fn of(payload: &CommitPayload) -> Self {
    Self {
      position: Position {
        store_id: payload.store_id.clone().unwrap_or_default(),
        batch: payload.batch,
        max_seq: payload.max_seq,
      },
      gone_floor: payload.gone_floor,
    }
  }
}

/// `(seq, id)` of documents.
type Versions = Vec<(u64, EventId)>;

/// What [`Mirror::roll_back`] did.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum RolledBack {
  /// The alias is on the index searched before the last swap, `removed` removals after it.
  To {
    index: String,
    max_seq: u64,
    removed: usize,
  },
  /// The index a rebuild was filling is deleted; the searched one is as it was.
  RebuildGivenUp { index: String },
}

fn failed(failure: Failure) -> anyhow::Error {
  match failure {
    Failure::Store(error) => error,
    other => anyhow::anyhow!("{other}"),
  }
}

/// The position the index is equal to, and where it was written.
#[derive(Clone)]
struct Held {
  index: String,
  uuid: String,
  position: Position,
}

pub(crate) struct Mirror<T> {
  pub target: T,
  db: Arc<Database>,
  /// The data directory, where the request files are.
  root: PathBuf,
  metrics: Arc<Metrics>,
  tuning: Tuning,
  held: Option<Held>,
  /// A rebuild was asked for (`--backfill` of old, or the request file).
  backfill: Cell<bool>,
  /// What the searched index satisfies while a step brings it further: the state the heartbeat
  /// repeats. Held while it is written, so it cannot land after a newer one.
  claim: Mutex<Option<MirrorState>>,
  /// When the rate limit lets the next request go.
  paced_until: Cell<Option<Instant>>,
  /// Since when OpenSearch has taken nothing.
  stalled_since: Cell<Option<Instant>>,
  /// The position was given up: compare both sides next.
  after_outage: Cell<bool>,
  /// The searched index while it is of another mapping than this release's, and the only fields it
  /// takes.
  narrow: RefCell<Option<(String, Arc<BTreeSet<String>>)>>,
  /// The next index is built: the searched one beside it is not to hold the swap up by repeating
  /// what OpenSearch does not take.
  closing: Cell<bool>,
}

impl<T: Target> Mirror<T> {
  pub fn new(
    target: T,
    db: Arc<Database>,
    root: PathBuf,
    metrics: Arc<Metrics>,
    tuning: Tuning,
    backfill: bool,
  ) -> Self {
    Self {
      target,
      db,
      root,
      metrics,
      tuning,
      held: None,
      backfill: Cell::new(backfill),
      claim: Mutex::new(None),
      paced_until: Cell::new(None),
      stalled_since: Cell::new(None),
      after_outage: Cell::new(false),
      narrow: RefCell::new(None),
      closing: Cell::new(false),
    }
  }

  #[cfg(test)]
  pub fn set_outage_limit(&mut self, limit: Duration) {
    self.tuning.outage_limit = limit;
  }

  fn head(&self) -> Result<Head, Failure> {
    Ok(Head::of(&Reader::of(&*self.db)?.payload()?))
  }

  fn requested(&self, name: &str) -> bool {
    self.root.join(name).exists()
  }

  fn clear_request(&self, name: &str) {
    match std::fs::remove_file(self.root.join(name)) {
      Ok(()) => tracing::info!(request = name, "mirror request done"),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => tracing::warn!(request = name, %error, "cannot remove the mirror request"),
    }
  }

  /// Follow the store. Never returns.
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

  /// Bring the index to the store. False if it is there.
  pub async fn step(&mut self) -> Result<bool, Failure> {
    let head = self.head()?;
    if self.requested(REBUILD_REQUEST) && !self.backfill.get() {
      tracing::info!("mirror: rebuild requested");
      self.backfill.set(true);
      self.held = None;
    }
    if self.requested(DROP_PREVIOUS_REQUEST) && !self.backfill.get() && self.held.is_some() {
      self.drop_previous().await?;
      self.clear_request(DROP_PREVIOUS_REQUEST);
    }
    let reconcile = self.requested(RECONCILE_REQUEST);
    if let Some(held) = &mut self.held
      && !reconcile
      && held.position.store_id == head.position.store_id
      && held.position.max_seq == head.position.max_seq
    {
      // Batches without a seq (positions, receipts) change nothing in the index.
      if held.position.batch < head.position.batch {
        held.position.batch = head.position.batch;
        let state = state_of(&held.uuid, &held.position);
        let position = held.position.clone();
        *self.claim.lock().await = Some(state);
        self.ack(&position);
      }
      return Ok(false);
    }
    // With nothing held, the store is looked at only once OpenSearch answers.
    if self.held.is_none() {
      match self.target.alias_target().await {
        Err(error) if error.is_retryable() => {
          self.note(&error);
          return Ok(false);
        }
        _ => self.stalled_since.set(None),
      }
    }
    // A failure past this point drops the held position: the next step resumes from the state.
    let previous = self.held.take();
    *self.claim.lock().await = previous
      .as_ref()
      .map(|held| state_of(&held.uuid, &held.position))
      .filter(|state| continues(state, &head.position));
    let taken = self
      .kept_fresh(async {
        match previous {
          None => self.resume(head).await,
          Some(held)
            if head.position.store_id != held.position.store_id
              || head.position.max_seq < held.position.max_seq =>
          {
            let reason = if head.position.store_id != held.position.store_id {
              "store_id"
            } else {
              "max_seq-regression"
            };
            self.rebuild(head, reason, None).await
          }
          Some(held) if reconcile => {
            let position = self
              .catch_up(&held.index, &held.uuid, held.position.max_seq)
              .await?;
            self.clear_request(RECONCILE_REQUEST);
            Ok(Held { position, ..held })
          }
          Some(mut held) => {
            self.advance(&mut held).await?;
            Ok(held)
          }
        }
      })
      .await;
    if let Err(Failure::Outage) = taken {
      self.gave_up_held();
    }
    let held = taken?;
    self.after_outage.set(false);
    self.held = Some(held);
    Ok(true)
  }

  /// The index holds the store up to `position`.
  fn ack(&self, position: &Position) {
    self
      .metrics
      .progress
      .acked(position.batch, position.max_seq);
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
  /// before the first commit), whether the index is still the one written, and a fresh state for
  /// it.
  pub(crate) async fn check(&mut self) {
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
        // One attempt: a new commit must not wait for this.
        let state = state_of(&held.uuid, &held.position);
        match self.target.put_state(&state).await {
          Ok(()) => {
            self.stalled_since.set(None);
            self.ack(&held.position.clone());
          }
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
  async fn resume(&self, head: Head) -> Result<Held, Failure> {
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
    if let Some(state) = state.as_ref().filter(|state| {
      state.store_id == head.position.store_id && state.max_seq <= head.position.max_seq
    }) {
      // Measure the lag from where an earlier mirror got to (an index ahead of the store is
      // rebuilt below and acknowledges nothing).
      self.ack(&Position {
        store_id: state.store_id.clone(),
        batch: state.generation,
        max_seq: state.max_seq,
      });
    }
    *self.claim.lock().await = state
      .clone()
      .filter(|state| continues(state, &head.position));
    // A fill that died can have left the searched index without refresh; none is running now.
    if let (Some(index), Some(_)) = (&index, &uuid) {
      self.set_refresh(index, REFRESH).await?;
    }
    // The searched index and where it is, if the feed can bring it further.
    let searched = match (&state, &index, &uuid) {
      (Some(state), Some(index), Some(uuid))
        if state.index_uuid == *uuid && continues(state, &head.position) =>
      {
        Some(Held {
          index: index.clone(),
          uuid: uuid.clone(),
          position: Position {
            store_id: state.store_id.clone(),
            batch: state.generation,
            max_seq: state.max_seq,
          },
        })
      }
      _ => None,
    };
    // A fill under way is finished first, whatever else would be done.
    let (_, following) = self.next_index().await?;
    if self.unfinished(&following, &head.position).await?.is_some() {
      return self.rebuild(head, "resume", searched).await;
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
      (Some(state), _, _) if state.store_id != head.position.store_id => "store_id",
      (Some(state), _, _)
        if head.position.max_seq < state.max_seq || head.position.batch < state.generation =>
      {
        "max_seq-regression"
      }
      _ => {
        let Some(mut held) = searched else {
          return Err(Failure::IndexChanged);
        };
        let reconcile = self.requested(RECONCILE_REQUEST);
        tracing::info!(
          index = held.index,
          generation = held.position.batch,
          max_seq = held.position.max_seq,
          "continuing from the mirror state"
        );
        let compare = reconcile || self.after_outage.get();
        self.bring_up(&mut held, head.gone_floor, compare).await?;
        if reconcile {
          self.clear_request(RECONCILE_REQUEST);
        }
        self.delete_leftovers(&held.index).await?;
        return Ok(held);
      }
    };
    self.rebuild(head, reason, searched).await
  }

  /// Bring an index to the store from the position a state gave: by the feed, or with a reconcile
  /// when asked to, after an outage, or when the `gone` log no longer reaches back to it.
  async fn bring_up(
    &self,
    held: &mut Held,
    gone_floor: u64,
    reconcile: bool,
  ) -> Result<(), Failure> {
    let after_seq = held.position.max_seq;
    if reconcile || after_seq.saturating_add(1) < gone_floor {
      tracing::info!(
        index = held.index,
        after_seq,
        gone_floor,
        "catching up with a reconcile"
      );
      held.position = self.catch_up(&held.index, &held.uuid, after_seq).await?;
      return Ok(());
    }
    self.advance(held).await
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

  /// The progress of a fill of `index` that can be taken up at `head`.
  async fn unfinished(&self, index: &str, head: &Position) -> Result<Option<MirrorState>, Failure> {
    let Some(fill) = self.call("fill", async || self.target.fill().await).await? else {
      return Ok(None);
    };
    let uuid = self
      .call("index", async || self.target.index_uuid(index).await)
      .await?;
    if uuid.as_deref() != Some(fill.index_uuid.as_str())
      || fill.store_id != head.store_id
      || head.max_seq < fill.max_seq
      || head.batch < fill.generation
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

  /// Fill the next version of the event index from the store, or go on filling it, and swap the
  /// alias to it. `searched`, the index the alias is on, follows the store meanwhile and is kept
  /// afterwards; without a position to follow from it stays as it is and is deleted.
  async fn rebuild(
    &self,
    head: Head,
    reason: &'static str,
    searched: Option<Held>,
  ) -> Result<Held, Failure> {
    self.metrics.rebuilding.set(1);
    let built = self.build_and_swap(head, reason, searched).await;
    self.metrics.rebuilding.set(0);
    built
  }

  async fn build_and_swap(
    &self,
    head: Head,
    reason: &'static str,
    searched: Option<Held>,
  ) -> Result<Held, Failure> {
    let (old, index) = self.next_index().await?;
    let started = Instant::now();
    let target = head.position;
    *self.narrow.borrow_mut() = None;
    if let Some(searched) = &searched {
      self.learn_fields(&searched.index).await?;
    }
    // Making the index is part of it: while that fails, searches go on getting what is new.
    let build = async {
      let (uuid, filled) = self.begin_fill(&index, reason, &target).await?;
      self.set_refresh(&index, NO_REFRESH).await?;
      let done = self.fill(&index, &uuid, &target, filled.unwrap_or(0)).await;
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
      // What an earlier run indexed may have been removed since, beyond the `gone` log.
      let reached = self
        .keep_up(&index, &uuid, target.clone(), filled.is_some())
        .await?;
      Ok((uuid, documents, reached))
    };
    let ((uuid, documents, reached), searched) = self.while_following(searched, build).await?;
    // The searched index is not written any more. This reads the store after that, so the new
    // index is at least as far and no search goes back at the swap.
    let reached = self.keep_up(&index, &uuid, reached, false).await?;
    self
      .call("refresh", async || self.target.refresh(&index).await)
      .await?;
    if let Some(searched) = &searched {
      let previous = state_of(&searched.uuid, &searched.position);
      self
        .call("previous", async || {
          self.target.put_previous(&previous).await
        })
        .await?;
    }
    self
      .call("alias", async || self.target.swap_alias(&index).await)
      .await?;
    tracing::info!("mirror: alias swapped to {index}");
    // The index asked for is built; what fails from here on does not build it again.
    self.backfill.set(false);
    self.clear_request(REBUILD_REQUEST);
    // Asked for before the swap, it meant another index than the one kept now.
    if self.requested(DROP_PREVIOUS_REQUEST) {
      tracing::warn!("mirror: the index to go back to is new: ask again to delete it");
      self.clear_request(DROP_PREVIOUS_REQUEST);
    }
    self.publish_state(&index, &uuid, &reached).await?;
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    // What was removed after the searched index was followed for the last time.
    if let Some(searched) = &searched {
      let floor = self.head()?.gone_floor;
      self
        .withdraw(&searched.index, &searched.position, floor, true)
        .await?;
    }
    let seconds = started.elapsed().as_secs_f64();
    tracing::info!(
      index,
      documents,
      seconds,
      documents_per_second = documents as f64 / seconds.max(f64::EPSILON),
      "backfill complete"
    );
    match (old.filter(|old| *old != index), searched) {
      (Some(old), Some(_)) => tracing::info!("mirror: {old} is kept to go back to"),
      (Some(old), None) => {
        self
          .call("delete", async || self.target.delete_index(&old).await)
          .await?;
      }
      (None, _) => {}
    }
    Ok(Held {
      index,
      uuid,
      position: reached,
    })
  }

  /// The next index to fill, made for it or left by a fill that stopped: its uuid, and how far that
  /// one was.
  async fn begin_fill(
    &self,
    index: &str,
    reason: &'static str,
    target: &Position,
  ) -> Result<(String, Option<u64>), Failure> {
    if let Some(fill) = self.unfinished(index, target).await? {
      tracing::info!("mirror: resuming fill of {index} from seq {}", fill.max_seq);
      return Ok((fill.index_uuid, Some(fill.max_seq)));
    }
    tracing::info!("mirror: rebuild {reason} into {index}");
    // No third index on the disk.
    self.drop_previous().await?;
    // What an earlier fill left is of no use.
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    self
      .call("delete", async || self.target.delete_index(index).await)
      .await?;
    let uuid = self
      .call("create", async || self.target.create_index(index).await)
      .await?;
    let start = Position {
      max_seq: 0,
      batch: 0,
      ..target.clone()
    };
    self.record_fill(&uuid, &start).await?;
    Ok((uuid, None))
  }

  /// Run `build` (the fill of the next index) while the searched index `held` follows the store,
  /// a state per page. Both write to indexes of their own, each in order, so neither can undo what
  /// the other wrote. Returns where the searched index got. If it cannot be followed that is tried
  /// again until the build ends, and does not keep the new index from taking its place.
  async fn while_following<R>(
    &self,
    held: Option<Held>,
    build: impl Future<Output = Result<R, Failure>>,
  ) -> Result<(R, Option<Held>), Failure> {
    let Some(mut held) = held else {
      return Ok((build.await?, None));
    };
    let (done, mut finished) = oneshot::channel::<()>();
    let build = async {
      let result = build.await;
      self.closing.set(true);
      drop(done);
      result
    };
    let follow = async {
      let mut backoff = self.tuning.backoff;
      let mut compare = self.after_outage.get();
      // At least once: a build that fails at once must not keep searches from what is new.
      loop {
        let followed = async {
          let head = self.head()?;
          if compare || head.position != held.position {
            self.bring_up(&mut held, head.gone_floor, compare).await?;
            compare = false;
          }
          Ok::<_, Failure>(())
        }
        .await;
        let wait = match followed {
          Ok(()) => {
            backoff = self.tuning.backoff;
            self.tuning.poll
          }
          Err(failure) => {
            tracing::warn!(
              index = held.index,
              max_seq = held.position.max_seq,
              error = %failure,
              "cannot follow the searched index during the rebuild"
            );
            let wait = backoff;
            backoff = (backoff * 2).min(self.tuning.max_backoff);
            wait
          }
        };
        let _ = tokio::time::timeout(wait, &mut finished).await;
        if self.closing.get() {
          break held;
        }
      }
    };
    let (built, held) = tokio::join!(build, follow);
    self.closing.set(false);
    let built = built?;
    // It may have been the searched index alone that took nothing.
    self.stalled_since.set(None);
    Ok((built, Some(held)))
  }

  /// Which fields the searched index takes, if it is of another mapping than this release writes.
  async fn learn_fields(&self, index: &str) -> Result<(), Failure> {
    let mapped = self
      .call("mapping version", async || {
        self.target.mapping_version(index).await
      })
      .await?;
    let narrow = if mapped == Some(mapping::MAPPING_VERSION) {
      None
    } else {
      let fields = self
        .call("mapping", async || self.target.mapped_fields(index).await)
        .await?;
      Some((index.to_owned(), Arc::new(fields)))
    };
    *self.narrow.borrow_mut() = narrow;
    Ok(())
  }

  /// Delete the index kept after the last swap, never the one searched.
  async fn drop_previous(&self) -> Result<(), Failure> {
    let Some(previous) = self
      .call("previous", async || self.target.previous().await)
      .await?
    else {
      return Ok(());
    };
    let kept = self
      .call("index", async || {
        self.target.index_of(&previous.index_uuid).await
      })
      .await?;
    let searched = self
      .call("alias", async || self.target.alias_target().await)
      .await?;
    if let Some(kept) = kept.filter(|kept| searched.as_ref() != Some(kept)) {
      self
        .call("delete", async || self.target.delete_index(&kept).await)
        .await?;
      tracing::info!("mirror: {kept} deleted, there is no index to go back to");
    }
    self
      .call("previous", async || self.target.delete_previous().await)
      .await
  }

  /// Index the documents with `seq` in `(filled, target.max_seq]`, ascending, recording how far it
  /// is. Returns how many there were. Each chunk is read in a read transaction of its own; what
  /// changes meanwhile has a seq above the target and comes through the feed afterwards.
  async fn fill(
    &self,
    index: &str,
    uuid: &str,
    target: &Position,
    mut filled: u64,
  ) -> Result<usize, Failure> {
    // Off this thread: every row is read, and the searched index is being followed.
    let total = tokio::task::spawn_blocking({
      let (db, upto) = (Arc::clone(&self.db), target.max_seq);
      move || -> anyhow::Result<usize> {
        Ok(Reader::of(&*db)?.seqs(filled, upto, usize::MAX)?.len())
      }
    })
    .await
    .context("document counter stopped")??;
    let progress = Progress::new(total);
    let mut documents = 0;
    loop {
      let chunk =
        Reader::of(&*self.db)?.seqs(filled, target.max_seq, self.tuning.checkpoint_docs.max(1))?;
      let Some(&(reached, _)) = chunk.last() else {
        break;
      };
      documents += chunk.len();
      self.index_documents(index, chunk, true, &progress).await?;
      filled = reached;
      let batch = Reader::of(&*self.db)?.batch_at(filled)?.unwrap_or(0);
      self
        .record_fill(
          uuid,
          &Position {
            batch,
            max_seq: filled,
            ..target.clone()
          },
        )
        .await?;
    }
    Ok(documents)
  }

  /// Record that the index `uuid` holds every document of the store up to `position`.
  async fn record_fill(&self, uuid: &str, position: &Position) -> Result<(), Failure> {
    let fill = state_of(uuid, position);
    self
      .call("fill", async || self.target.put_fill(&fill).await)
      .await?;
    Ok(())
  }

  /// Follow the feed into a new index from `reached`, before its alias moves; then compare the ids
  /// if asked to, or if removals after where it began were pruned from the `gone` log before they
  /// were read here (the searched index follows, so rows are pruned by age). Returns where it got.
  async fn keep_up(
    &self,
    index: &str,
    uuid: &str,
    mut reached: Position,
    mut reconcile: bool,
  ) -> Result<Position, Failure> {
    loop {
      let began = reached.max_seq;
      // Exactly, so a start can continue from this if it dies before the state is written.
      self.record_fill(uuid, &reached).await?;
      for _ in 0..CATCH_UP_ROUNDS {
        let head = self.head()?;
        if head.position.store_id != reached.store_id || head.position.max_seq < reached.max_seq {
          break;
        }
        if head.position.max_seq == reached.max_seq {
          reached.batch = reached.batch.max(head.position.batch);
          break;
        }
        // To there and no further: a store that never rests must not put the swap off.
        while reached.max_seq < head.position.max_seq
          && let Some((next, _, _)) = self.apply_page(index, &reached, true).await?
        {
          reached = next;
          self.record_fill(uuid, &reached).await?;
        }
      }
      if !reconcile && self.head()?.gone_floor <= began.saturating_add(1) {
        return Ok(reached);
      }
      (reached, _) = self.reconcile(index, reached.max_seq).await?;
      reconcile = false;
    }
  }

  /// Remove the same documents from the index kept to go back to, before the page counts as
  /// written: what its author deleted, or had removed by a request to vanish (NIP-62), must not
  /// stay readable there until it is dropped. Its position stays, so going back to it still
  /// follows the feed from there (a removal applied twice changes nothing). An index that is gone
  /// meanwhile holds nothing to remove.
  async fn delete_from_previous(
    &self,
    searched: &str,
    deletes: &[(u64, EventId)],
  ) -> Result<(), Failure> {
    if deletes.is_empty() {
      return Ok(());
    }
    let Some(previous) = self
      .call("previous", async || self.target.previous().await)
      .await?
    else {
      return Ok(());
    };
    let kept = self
      .call("index", async || {
        self.target.index_of(&previous.index_uuid).await
      })
      .await?;
    let Some(kept) = kept.filter(|kept| kept != searched) else {
      return Ok(());
    };
    self.delete_kept(&kept, deletes).await?;
    Ok(())
  }

  /// Delete from the index kept to go back to. One that takes nothing (damaged, gone) must not hold
  /// up the searched one, so that is only said; false then. While OpenSearch itself is away this
  /// waits like every other request.
  async fn delete_kept(&self, kept: &str, ids: &[(u64, EventId)]) -> Result<bool, Failure> {
    for chunk in ids.chunks(self.tuning.batch_ops.max(1)) {
      loop {
        match tokio::time::timeout(KEPT_PATIENCE, self.delete(kept, chunk)).await {
          Ok(Ok(())) => break,
          Ok(Err(Failure::IndexChanged)) => return Ok(false),
          Ok(Err(error)) => return Err(error),
          Err(_) if self.metrics.opensearch_up.get() == 0 => {}
          Err(_) => {
            self.stalled_since.set(None);
            tracing::warn!(
              phase = "mirror_kept_index_not_cleaned",
              "mirror: {kept} takes no deletions, removed posts stay in it; delete it with --drop-previous"
            );
            return Ok(false);
          }
        }
      }
    }
    Ok(true)
  }

  /// Apply the next feed page after `from` to `index`. The position it reached, whether it sent
  /// anything and what it deleted; none if nothing is newer.
  async fn apply_page(
    &self,
    index: &str,
    from: &Position,
    paced: bool,
  ) -> Result<Option<(Position, bool, Vec<(u64, EventId)>)>, Failure> {
    let Some(page) = Reader::of(&*self.db)?.page(
      from.max_seq,
      PAGE_SEQS,
      self.tuning.batch_bytes.saturating_mul(2),
    )?
    else {
      return Ok(None);
    };
    let changed = !page.puts.is_empty() || !page.deletes.is_empty();
    let progress = Progress::new(page.puts.len());
    self
      .index_documents(index, page.puts, paced, &progress)
      .await?;
    self.delete(index, &page.deletes).await?;
    Ok(Some((
      Position {
        batch: page.batch,
        max_seq: page.end,
        ..from.clone()
      },
      changed,
      page.deletes,
    )))
  }

  /// Without a position the feed can continue from: index what is newer than `after`, then compare
  /// the ids of both sides. Returns the position reached.
  async fn catch_up(&self, index: &str, uuid: &str, after: u64) -> Result<Position, Failure> {
    // To where the store is now; the reconcile takes what comes meanwhile.
    let upto = self.head()?.position.max_seq;
    let mut from = after;
    let progress = Progress::new(0);
    loop {
      let chunk = Reader::of(&*self.db)?.seqs(from, upto, self.tuning.checkpoint_docs.max(1))?;
      let Some(&(reached, _)) = chunk.last() else {
        break;
      };
      self.index_documents(index, chunk, true, &progress).await?;
      from = reached;
    }
    let (position, gone) = self.reconcile(index, from).await?;
    self.delete_from_previous(index, &gone).await?;
    self
      .call("refresh", async || self.target.refresh(index).await)
      .await?;
    self.publish_state(index, uuid, &position).await?;
    Ok(position)
  }

  /// Delete what a rebuild that stopped left beside `index`: the new index before the alias swap,
  /// or the old one after, unless it is kept to go back to.
  async fn delete_leftovers(&self, index: &str) -> Result<(), Failure> {
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    let Some(version) = mapping::events_index_version(index) else {
      return Ok(());
    };
    let previous = self
      .call("previous", async || self.target.previous().await)
      .await?;
    let kept = match previous {
      Some(previous) => {
        self
          .call("index", async || {
            self.target.index_of(&previous.index_uuid).await
          })
          .await?
      }
      None => None,
    };
    let older = version.checked_sub(1).filter(|older| *older > 0);
    for version in [older, version.checked_add(1)].into_iter().flatten() {
      let left = mapping::events_index_name(version);
      if kept.as_ref() == Some(&left) {
        continue;
      }
      self
        .call("delete", async || self.target.delete_index(&left).await)
        .await?;
    }
    Ok(())
  }

  /// Follow the feed from the held position to where the store is now, a state per page. `held` is
  /// what the last state says even if this fails.
  async fn advance(&self, held: &mut Held) -> Result<(), Failure> {
    if !self
      .call("index", async || {
        self.is_target(&held.index, &held.uuid).await
      })
      .await?
    {
      return Err(Failure::IndexChanged);
    }
    let from = held.position.clone();
    let upto = self.head()?.position.max_seq;
    while held.position.max_seq < upto
      && let Some((next, changed, deletes)) =
        self.apply_page(&held.index, &held.position, false).await?
    {
      self.delete_from_previous(&held.index, &deletes).await?;
      if changed {
        self
          .call("refresh", async || self.target.refresh(&held.index).await)
          .await?;
      }
      self.publish_state(&held.index, &held.uuid, &next).await?;
      held.position = next;
    }
    // Batches without a seq after the last page.
    let head = self.head()?;
    if head.position.max_seq == held.position.max_seq && head.position.batch > held.position.batch {
      let position = Position {
        batch: head.position.batch,
        ..held.position.clone()
      };
      self
        .publish_state(&held.index, &held.uuid, &position)
        .await?;
      held.position = position;
    } else if held.position == from {
      self
        .publish_state(&held.index, &held.uuid, &held.position)
        .await?;
    }
    Ok(())
  }

  /// Say that the index is equal to the store at `position`, unless it was replaced meanwhile.
  async fn publish_state(
    &self,
    index: &str,
    uuid: &str,
    position: &Position,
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
    while let Err(error) = self.target.put_state(&state_of(uuid, position)).await {
      self.note(&error);
      self.stall();
      tracing::warn!(error = %describe(&error), "cannot write the mirror state");
      self.wait(&mut backoff).await?;
    }
    self.stalled_since.set(None);
    self.metrics.opensearch_up.set(1);
    *self.claim.lock().await = Some(state_of(uuid, position));
    self.ack(position);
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

  /// Delete the documents the store does not have and index the ones only it has, and those put
  /// after `after`, up to where `index` has every put, as of one read transaction of events.redb.
  /// Returns the position of that transaction and what it deleted.
  async fn reconcile(&self, index: &str, after: u64) -> Result<(Position, Versions), Failure> {
    self.metrics.reconciles.inc();
    let (absent, gone, position) = self.compare(index).await?;
    self.delete(index, &gone).await?;
    let progress = Progress::new(absent.len());
    self.index_documents(index, absent, true, &progress).await?;
    // Written again since then, under an id the index has: comparing the ids does not tell.
    let newer = Reader::of(&*self.db)?.seqs(after, position.max_seq, usize::MAX)?;
    let progress = Progress::new(newer.len());
    self.index_documents(index, newer, true, &progress).await?;
    Ok((position, gone))
  }

  /// Compare the ids of `index` with one read transaction of events.redb: the documents only the
  /// store has, with their seqs, those only the index has, with the version to delete them at, and
  /// the position of that transaction.
  async fn compare(&self, index: &str) -> Result<(Versions, Versions, Position), Failure> {
    if self.after_outage.get() {
      tracing::info!("mirror: reconcile after outage");
    }
    let started = Instant::now();
    // Off this thread: it takes long on a large store, and the heartbeat must go on.
    let (local, head) = tokio::task::spawn_blocking({
      let db = Arc::clone(&self.db);
      move || -> anyhow::Result<_> {
        let reader = Reader::of(&*db)?;
        Ok((reader.sorted_ids()?, Head::of(&reader.payload()?)))
      }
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
      .map(|(_, id)| EventId::from_bytes(*id))
      .collect();
    drop(local);
    // A deletion is confirmed by the store as it is now: an id put since is kept.
    let reader = Reader::of(&*self.db)?;
    let mut gone = Vec::with_capacity(extra.len());
    for id in extra {
      if !reader.contains(id)? {
        gone.push((head.position.max_seq, id));
      }
    }
    let mut absent = Vec::with_capacity(missing.len());
    for id in missing {
      if let Some(seq) = reader.seq(id)? {
        absent.push((seq, id));
      }
    }
    drop(reader);
    tracing::info!(
      missing = absent.len(),
      extra = gone.len(),
      seconds = started.elapsed().as_secs_f64(),
      "ids reconciled"
    );
    Ok((absent, gone, head.position))
  }

  /// Index `documents` (seq, id): built on their own threads, several requests in flight. The
  /// order does not matter: each carries its version. `paced` writes keep to the rate limit.
  async fn index_documents(
    &self,
    index: &str,
    documents: Vec<(u64, EventId)>,
    paced: bool,
    progress: &Progress,
  ) -> Result<(), Failure> {
    let total = documents.len();
    if total == 0 {
      return Ok(());
    }
    let fields = self
      .narrow
      .borrow()
      .as_ref()
      .filter(|(narrow, _)| narrow == index)
      .map(|(_, fields)| Arc::clone(fields));
    let work = Arc::new(Work {
      fields,
      db: Arc::clone(&self.db),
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

  /// Delete each id at its version (`external_gte`): a removal at its own seq, or an id the store
  /// no longer has at the store's `max_seq`.
  async fn delete(&self, index: &str, ids: &[(u64, EventId)]) -> Result<(), Failure> {
    for chunk in ids.chunks(self.tuning.batch_ops.max(1)) {
      let batch = chunk
        .iter()
        .map(|&(version, id)| BulkOp::Delete { id, version })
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
                (BulkOp::Index { .. } | BulkOp::Delete { .. }, BulkOutcome::VersionConflict)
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
    tracing::warn!("OpenSearch kept failing; the mirror gives up its position");
    self.metrics.held_dropped.inc();
    self.after_outage.set(true);
    // What is opened after it is held for as long again.
    self.stalled_since.set(None);
  }

  /// [`Self::pause`] while holding generations: not past the outage limit, nor while only the index
  /// about to be left takes nothing.
  async fn wait(&self, backoff: &mut Duration) -> Result<(), Failure> {
    if self.stalled() || self.closing.get() {
      return Err(Failure::Outage);
    }
    self.pause(backoff).await;
    Ok(())
  }

  /// Go back to the index searched before the last swap, or give up a rebuild that did not get to
  /// its swap. No mirror may be running. The order is that of a swap, so one that died halfway is
  /// taken up by the next start or by running it again.
  pub async fn roll_back(&self) -> anyhow::Result<RolledBack> {
    let head = self.head().map_err(failed)?;
    self
      .roll_back_at(&head)
      .await
      .map_err(failed)?
      .context("no earlier index is kept to go back to, and no rebuild is under way")
  }

  async fn roll_back_at(&self, head: &Head) -> Result<Option<RolledBack>, Failure> {
    let fill = self.call("fill", async || self.target.fill().await).await?;
    let previous = self
      .call("previous", async || self.target.previous().await)
      .await?;
    let searched = self
      .call("alias", async || self.target.alias_target().await)
      .await?;
    let kept = match &previous {
      Some(previous) => {
        self
          .call("index", async || {
            self.target.index_of(&previous.index_uuid).await
          })
          .await?
      }
      None => None,
    };
    let searched_uuid = match &searched {
      Some(searched) => {
        self
          .call("index", async || self.target.index_uuid(searched).await)
          .await?
      }
      None => None,
    };
    let filled = fill.as_ref().map(|fill| &fill.index_uuid);
    let swapped = filled.is_some() && filled == searched_uuid.as_ref();
    let going_back = filled.is_some() && filled == previous.as_ref().map(|kept| &kept.index_uuid);
    if self.requested(REBUILD_REQUEST) && !swapped && !going_back {
      return self.give_up_rebuild(searched, fill.is_some()).await;
    }
    // A rebuild deletes the kept index first and names the searched one just before the swap.
    let Some((previous, index)) = previous
      .zip(kept)
      .filter(|(_, kept)| searched.as_ref() != Some(kept) || going_back)
    else {
      // The searched index was the first: until its state is written `fill` is all there is of it.
      if swapped {
        return Ok(None);
      }
      return self.give_up_rebuild(searched, fill.is_some()).await;
    };
    let position = Position {
      store_id: previous.store_id.clone(),
      batch: previous.generation,
      max_seq: previous.max_seq,
    };
    if !continues(&previous, &head.position) {
      return Err(Failure::Store(anyhow::anyhow!(
        "the index kept to go back to is of another store"
      )));
    }
    // Before it is searched: what was removed since is not to be found again.
    let refused = self.metrics.rejected.get();
    let removed = self
      .withdraw(&index, &position, head.gone_floor, false)
      .await?;
    if self.metrics.rejected.get() != refused {
      return Err(Failure::Store(anyhow::anyhow!(
        "the kept index does not take the removals since the swap; the alias stays"
      )));
    }
    self
      .call("refresh", async || self.target.refresh(&index).await)
      .await?;
    // Until the state is written, this says what the index holds.
    self.record_fill(&previous.index_uuid, &position).await?;
    self
      .call("alias", async || self.target.swap_alias(&index).await)
      .await?;
    let state = state_of(&previous.index_uuid, &position);
    self
      .call("state", async || self.target.put_state(&state).await)
      .await?;
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    self
      .call("previous", async || self.target.delete_previous().await)
      .await?;
    Ok(Some(RolledBack::To {
      index,
      max_seq: position.max_seq,
      removed,
    }))
  }

  /// Delete from `index`, which holds the store at `from`, what the store removed since. What was
  /// put since is left to the feed, which meets these removals again to no effect. `kept`: the index
  /// is not about to be searched, see [`Self::delete_kept`].
  async fn withdraw(
    &self,
    index: &str,
    from: &Position,
    gone_floor: u64,
    kept: bool,
  ) -> Result<usize, Failure> {
    let mut removed = 0;
    if from.max_seq.saturating_add(1) < gone_floor {
      let (_, gone, _) = self.compare(index).await?;
      if kept {
        self.delete_kept(index, &gone).await?;
      } else {
        self.delete(index, &gone).await?;
      }
      return Ok(gone.len());
    }
    let mut after = from.max_seq;
    while let Some(page) = Reader::of(&*self.db)?.page(after, PAGE_SEQS, usize::MAX)? {
      if !kept {
        self.delete(index, &page.deletes).await?;
      } else if !self.delete_kept(index, &page.deletes).await? {
        break;
      }
      removed += page.deletes.len();
      after = page.end;
    }
    Ok(removed)
  }

  /// Delete the index a rebuild was filling, so that no release goes on with it.
  async fn give_up_rebuild(
    &self,
    searched: Option<String>,
    filling: bool,
  ) -> Result<Option<RolledBack>, Failure> {
    let Some(searched) = searched else {
      return Ok(None);
    };
    let (_, next) = self.next_index().await?;
    let begun = self
      .call("index", async || self.target.index_uuid(&next).await)
      .await?;
    if !filling && begun.is_none() && !self.requested(REBUILD_REQUEST) {
      return Ok(None);
    }
    self
      .call("delete", async || self.target.delete_index(&next).await)
      .await?;
    self
      .call("fill", async || self.target.delete_fill().await)
      .await?;
    // The swap was next if it names the searched index; another one stays to go back to.
    let previous = self
      .call("previous", async || self.target.previous().await)
      .await?;
    if let Some(previous) = previous {
      let kept = self
        .call("index", async || {
          self.target.index_of(&previous.index_uuid).await
        })
        .await?;
      if kept.is_none_or(|kept| kept == searched) {
        self
          .call("previous", async || self.target.delete_previous().await)
          .await?;
      }
    }
    Ok(Some(RolledBack::RebuildGivenUp { index: searched }))
  }

  async fn pause(&self, backoff: &mut Duration) {
    tokio::time::sleep(*backoff).await;
    *backoff = (*backoff * 2).min(self.tuning.max_backoff);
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

/// Whether an index at `state` can be brought to `head`: the same store, not gone back.
fn continues(state: &MirrorState, head: &Position) -> bool {
  state.store_id == head.store_id && state.max_seq <= head.max_seq && state.generation <= head.batch
}

/// The state that says, now, that the index `uuid` holds the store up to `position`.
fn state_of(uuid: &str, position: &Position) -> MirrorState {
  MirrorState {
    store_id: position.store_id.clone(),
    index_uuid: uuid.to_owned(),
    generation: position.batch,
    max_seq: position.max_seq,
    updated_at: unix_now(),
  }
}

pub(crate) fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}
