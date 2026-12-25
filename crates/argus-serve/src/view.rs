//! What the search index holds now: the mirror's state and the source document, polled from
//! OpenSearch (serve keeps no local copy of the events).
//!
//! A [`View`] is the state of one poll: the store, the mirrored batch and its `max_seq` (P, every
//! search is bounded to `origin_seq <= P`, live delivers up to P), and whether the index is behind
//! the store. There is none while the state cannot be read, belongs to no store, or the event
//! alias has a mapping older than [`MIN_MAPPING`] (an index from before the events were kept in
//! `_source`): searches then answer `search_unavailable`.

use std::{
  sync::{Arc, Mutex},
  time::{Duration, Instant, SystemTime},
};

use argus_os::{MirrorState, SourceState};
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate, Span};
use serde::Serialize;
use tokio::sync::watch;

use crate::{Failure, Result, index::Index, metrics::Metrics, os::error_kind};

/// The longest a step of blocking work takes (a live match, a page's preparation).
pub(crate) const WORK: Duration = Duration::from_secs(5);
/// How long a cursor lives.
pub(crate) const CURSOR: Duration = Duration::from_secs(120);
/// The oldest event index mapping serve reads: version 4 keeps the event in `_source`.
pub(crate) const MIN_MAPPING: u32 = 4;
/// The first mapping with the fields of grammar 7 (`len:`, `title:`, ...).
pub(crate) const GRAMMAR_7_MAPPING: u32 = 7;
/// An operator the searched index has no fields for (its rebuild has not ended, or it went back):
/// an answer without results would look right.
pub(crate) const UNSUPPORTED_OPERATOR: Failure = Failure::new(
  422,
  "unsupported_operator",
  "unsupported: the search index does not have this operator yet",
);
/// How often the state is read.
const POLL: Duration = Duration::from_millis(250);
/// How often the alias and its mapping are read again while the index stays the same.
const MAPPING_POLL: Duration = Duration::from_secs(10);
/// A view older than this (no successful poll since) is not served.
const STALE: Duration = Duration::from_secs(10);

pub(crate) const SEARCH_UNAVAILABLE: Failure =
  Failure::new(503, "search_unavailable", "error: search unavailable");

/// When the index counts as behind the store: the source document is ahead of the mirror state,
/// and the state is older than `seconds` or trails by more than `seq` sequence numbers. Equal
/// positions are never behind, whatever the state's age: a stopped store leaves search and live
/// answering.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lag {
  pub seconds: u64,
  pub seq: u64,
}

impl Lag {
  pub fn behind(&self, state: &MirrorState, source: Option<&SourceState>, now: u64) -> bool {
    let Some(source) = source.filter(|source| source.store_id == state.store_id) else {
      return false;
    };
    let stale = state.updated_at == 0 || now.saturating_sub(state.updated_at) > self.seconds;
    source.source_max_seq > state.max_seq
      && (stale || source.source_max_seq - state.max_seq > self.seq)
  }
}

/// The index as of one poll.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct View {
  pub store_id: String,
  /// The last mirrored batch (the HTTP footer's `generation.batch`).
  pub batch: u64,
  /// P: what the index holds (`origin_seq <= P`).
  pub max_seq: u64,
  pub behind: bool,
}

/// The HTTP footer's `generation`: the store and the last batch the mirror has copied (from the
/// state document).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Generation {
  pub store_id: Option<String>,
  pub batch: u64,
}

impl View {
  pub fn generation(&self) -> Generation {
    Generation {
      store_id: Some(self.store_id.clone()),
      batch: self.batch,
    }
  }
}

/// The searched index, its mapping version, the index uuid of the mirror state it was read with, and
/// when.
type Mapping = (String, Option<u32>, Option<String>, Instant);

/// The polled view and its watchers.
pub(crate) struct Views {
  index: Index,
  lag: Lag,
  /// Whether reactions are counted.
  counts: bool,
  metrics: Arc<Metrics>,
  current: watch::Sender<Option<Arc<View>>>,
  /// When a poll last read the state.
  polled: Mutex<Option<Instant>>,
  /// The mapping version of the index behind the alias, as last read (0: none or unknown).
  mapping: std::sync::atomic::AtomicU32,
  /// A pinned evaluation time (Unix seconds) for [`Self::now`]; 0 is the system clock.
  #[cfg(test)]
  pub clock: std::sync::atomic::AtomicU64,
}

impl Views {
  pub fn new(index: Index, lag: Lag, counts: bool, metrics: Arc<Metrics>) -> Self {
    Self {
      index,
      lag,
      counts,
      metrics,
      current: watch::channel(None).0,
      polled: Mutex::new(None),
      mapping: Default::default(),
      #[cfg(test)]
      clock: Default::default(),
    }
  }

  /// Unix seconds at which expiry and relative dates are evaluated (the system clock; tests can
  /// pin it).
  pub fn now(&self) -> u64 {
    #[cfg(test)]
    {
      let pinned = self.clock.load(std::sync::atomic::Ordering::Relaxed);
      if pinned != 0 {
        return pinned;
      }
    }
    unix_now()
  }

  /// The mapping version of the searched index, as last read; 0 when there is none.
  pub fn mapping_version(&self) -> u32 {
    self.mapping.load(std::sync::atomic::Ordering::Relaxed)
  }

  /// [`UNSUPPORTED_OPERATOR`] when `queries` have an operator the searched index has no fields for,
  /// or one of reaction counts while they are not counted: no answer as if nobody had reacted.
  pub fn require_operators<'a>(
    &self,
    queries: impl IntoIterator<Item = &'a ParsedQuery>,
  ) -> Result<()> {
    // without an index the search answers `search_unavailable`
    let old = (1..GRAMMAR_7_MAPPING).contains(&self.mapping_version());
    let unsupported = |predicate: &Predicate| {
      (old && predicate.needs_mapping_7()) || (!self.counts && predicate.needs_reaction_counts())
    };
    match queries
      .into_iter()
      .find_map(|query| missing(&query.ast, &unsupported))
    {
      Some(span) => Err(UNSUPPORTED_OPERATOR.at(span)),
      None => Ok(()),
    }
  }

  /// The same for an order given beside the query.
  pub fn require_order(&self, sort: argus_os::Sort) -> Result<()> {
    if !self.counts && matches!(sort, argus_os::Sort::Top | argus_os::Sort::Hot) {
      return Err(UNSUPPORTED_OPERATOR);
    }
    Ok(())
  }

  /// The view searches use now.
  pub fn selected(&self) -> Result<Arc<View>> {
    let fresh = self
      .polled
      .lock()
      .unwrap()
      .is_some_and(|at| at.elapsed() < STALE);
    self
      .current
      .borrow()
      .clone()
      .filter(|_| fresh)
      .ok_or(SEARCH_UNAVAILABLE)
  }

  pub fn available(&self) -> bool {
    self.selected().is_ok()
  }

  /// Woken whenever the view changes.
  pub fn updates(&self) -> watch::Receiver<Option<Arc<View>>> {
    self.current.subscribe()
  }

  fn publish(&self, view: Option<View>) {
    self
      .metrics
      .mirror_behind
      .set(i64::from(view.as_ref().is_none_or(|view| view.behind)));
    self.metrics.seq.set(
      view
        .as_ref()
        .map_or(0, |view| view.max_seq.min(i64::MAX as u64) as i64),
    );
    self.current.send_if_modified(|current| {
      if current.as_deref() == view.as_ref() {
        return false;
      }
      *current = view.map(Arc::new);
      true
    });
  }

  /// One poll; `mapping` is the last checked mapping, read again when the alias moves.
  async fn poll(&self, mapping: &mut Option<Mapping>) {
    let read = async {
      let state = self.index.state().await?;
      let source = self.index.source().await?;
      // the mirror state names the index it follows: another one means that the alias moved
      let uuid = state.as_ref().map(|state| state.index_uuid.clone());
      let due = mapping
        .as_ref()
        .is_none_or(|(_, _, seen, at)| *seen != uuid || at.elapsed() >= MAPPING_POLL);
      if due {
        let index = self.index.alias_target().await?;
        let version = match &index {
          Some(index) => self.index.mapping_version(index).await?,
          None => None,
        };
        let index = index.unwrap_or_default();
        let changed = mapping
          .as_ref()
          .is_none_or(|(old, old_version, ..)| *old != index || *old_version != version);
        if changed && version.is_none_or(|version| version < MIN_MAPPING) {
          tracing::warn!(
            phase = "search_index_too_old",
            index,
            mapping_version = version,
            required = MIN_MAPPING,
            "the event index does not keep events in _source; search is unavailable until the \
             mirror has rebuilt it"
          );
        }
        self
          .mapping
          .store(version.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
        *mapping = Some((index, version, uuid, Instant::now()));
      }
      Ok::<_, argus_os::Error>((state, source))
    };
    match read.await {
      Ok((state, source)) => {
        *self.polled.lock().unwrap() = Some(Instant::now());
        let usable = mapping
          .as_ref()
          .and_then(|(_, version, ..)| *version)
          .is_some_and(|version| version >= MIN_MAPPING);
        let view = state.filter(|_| usable).map(|state| View {
          behind: self.lag.behind(&state, source.as_ref(), self.now()),
          store_id: state.store_id,
          batch: state.generation,
          max_seq: state.max_seq,
        });
        self.publish(view);
      }
      Err(error) => {
        // Keep the last view until it is stale: a search fails on its own while OpenSearch is down.
        self
          .metrics
          .os_errors
          .with_label_values(&[error_kind(&error)])
          .inc();
        if self.selected().is_err() {
          self.publish(None);
        }
      }
    }
  }

  /// Poll for the life of the server.
  pub async fn run(&self) {
    let mut mapping = None;
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
      tick.tick().await;
      self.poll(&mut mapping).await;
    }
  }

  /// Read the index once now (tests: no wait for the next tick).
  #[cfg(test)]
  pub async fn poll_now(&self) {
    let mut mapping = None;
    self.poll(&mut mapping).await;
  }
}

/// The first operator of `expr` that needs [`GRAMMAR_7_MAPPING`].
/// The first predicate of `expr` that `unsupported` names.
pub(crate) fn missing(expr: &Expr, unsupported: &dyn Fn(&Predicate) -> bool) -> Option<Span> {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => children
      .iter()
      .find_map(|child| missing(child, unsupported)),
    ExprKind::Not { child } => missing(child, unsupported),
    ExprKind::Predicate { predicate } => unsupported(predicate).then_some(expr.span),
  }
}

pub(crate) fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn state(store_id: &str, max_seq: u64, updated_at: u64) -> MirrorState {
    MirrorState {
      store_id: store_id.into(),
      index_uuid: "uuid".into(),
      generation: 1,
      max_seq,
      updated_at,
    }
  }

  fn source(store_id: &str, max_seq: u64) -> SourceState {
    SourceState {
      store_id: store_id.into(),
      source_max_seq: max_seq,
      updated_at: 0,
    }
  }

  #[test]
  fn behind_needs_the_source_ahead_and_an_old_state_or_a_large_gap() {
    let lag = Lag {
      seconds: 60,
      seq: 3,
    };
    let now = 1_000_000;
    // No source, another store's, or the same position: never behind, however old the state.
    assert!(!lag.behind(&state("a", 5, 0), None, now));
    assert!(!lag.behind(&state("a", 5, 0), Some(&source("b", 99)), now));
    assert!(!lag.behind(&state("a", 9, now - 3600), Some(&source("a", 9)), now));
    // Ahead, and the state written longer ago than the limit (or never dated).
    assert!(lag.behind(&state("a", 8, now - 61), Some(&source("a", 9)), now));
    assert!(!lag.behind(&state("a", 8, now - 60), Some(&source("a", 9)), now));
    assert!(lag.behind(&state("a", 8, 0), Some(&source("a", 9)), now));
    // A fresh state that trails by more than the seq limit.
    assert!(
      lag.behind(&state("a", 5, now), Some(&source("a", 9)), now),
      "9 - 5 > 3"
    );
    assert!(
      !lag.behind(&state("a", 6, now), Some(&source("a", 9)), now),
      "9 - 6 = 3"
    );
  }
}
