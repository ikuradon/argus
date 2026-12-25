//! What searches and live share: the work budget, admitted events and the visibility rule.

use std::{
  collections::BTreeMap,
  hash::{Hash, Hasher},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
  },
  time::Instant,
};

use argus_nostr::{Event, EventId, Pubkey};
use argus_query::Nip05;

use crate::{Failure, Result, metrics::Metrics};

pub(crate) type Keys = BTreeMap<Nip05, Pubkey>;

pub(crate) enum QueryPath {
  Registration,
  Live,
}

/// Scope of one blocking job that registers a subscription (counted while it runs).
pub(crate) struct QueryWorkScope<'a> {
  metrics: &'a Metrics,
  path: QueryPath,
}

impl<'a> QueryWorkScope<'a> {
  pub fn enter(metrics: &'a Metrics, path: QueryPath) -> Self {
    if matches!(path, QueryPath::Registration) {
      metrics.registration_in_flight.inc();
    }
    Self { metrics, path }
  }
}

impl Drop for QueryWorkScope<'_> {
  fn drop(&mut self) {
    if matches!(self.path, QueryPath::Registration) {
      self.metrics.registration_in_flight.dec();
    }
  }
}

/// The bound of one piece of blocking work: a deadline, a cancellation flag and the event bytes it
/// may handle.
pub(crate) struct Budget {
  pub deadline: Instant,
  pub raw_bytes: usize,
  max_bytes: usize,
  pub cancelled: Option<Arc<AtomicBool>>,
}

impl Budget {
  pub fn new(deadline: Instant) -> Self {
    Self {
      deadline,
      raw_bytes: 0,
      max_bytes: 256 * 1024 * 1024,
      cancelled: None,
    }
  }

  /// A part of this work: at most `duration` and `max_bytes`, within this budget's deadline and
  /// cancellation.
  pub fn subtask(&self, duration: std::time::Duration, max_bytes: usize) -> Self {
    Self {
      deadline: self.deadline.min(Instant::now() + duration),
      raw_bytes: 0,
      max_bytes,
      cancelled: self.cancelled.clone(),
    }
  }

  pub fn check(&self) -> Result<()> {
    if Instant::now() >= self.deadline
      || self.raw_bytes > self.max_bytes
      || self
        .cancelled
        .as_ref()
        .is_some_and(|flag| flag.load(AtomicOrdering::Acquire))
    {
      return Err(Failure::EXPENSIVE);
    }
    Ok(())
  }

  /// Count `bytes` of event data handled.
  pub fn charge(&mut self, bytes: usize) -> Result<()> {
    self.raw_bytes = self.raw_bytes.saturating_add(bytes);
    self.check()
  }
}

/// An event to deliver, serialized once and shared by every subscription that gets it.
#[derive(Debug)]
pub(crate) struct Delivery {
  pub json: String,
  pub expiration: Option<u64>,
}

/// An event a search or a live step accepted: its id, its `origin_seq` and the event to send.
/// Equal and hashed by (id, origin) only.
#[derive(Clone, Debug)]
pub(crate) struct Admission {
  pub id: EventId,
  pub author: Pubkey,
  pub origin: u64,
  pub event: Arc<Delivery>,
}

impl Admission {
  pub fn new(event: &Event, origin: u64) -> Result<Self> {
    Ok(Self {
      id: event.id,
      author: event.pubkey,
      origin,
      event: Arc::new(Delivery {
        json: serde_json::to_string(event).map_err(|_| Failure::UNAVAILABLE)?,
        expiration: argus_rules::expiration(event),
      }),
    })
  }
}

impl PartialEq for Admission {
  fn eq(&self, other: &Self) -> bool {
    (self.id, self.origin) == (other.id, other.origin)
  }
}

impl Eq for Admission {}

impl Hash for Admission {
  fn hash<H: Hasher>(&self, state: &mut H) {
    (self.id, self.origin).hash(state);
  }
}

/// `per_author:N` (grammar 7): lets the first N posts of each author of one answer through.
#[derive(Default)]
pub(crate) struct PerAuthor {
  most: Option<u8>,
  seen: std::collections::HashMap<Pubkey, u8>,
  /// Posts left out.
  pub thinned: usize,
}

impl PerAuthor {
  pub fn new(most: Option<u8>) -> Self {
    Self {
      most,
      ..Self::default()
    }
  }

  /// Whether one more post of `author` is within the limit; it is then counted.
  pub fn admit(&mut self, author: Pubkey) -> bool {
    let Some(most) = self.most else { return true };
    let seen = self.seen.entry(author).or_default();
    let admitted = *seen < most;
    *seen += u8::from(admitted);
    self.thinned += usize::from(!admitted);
    admitted
  }
}

/// Whether `event` may be shown at `now`: an indexed kind other than a list of
/// people ([`argus_os::HIDDEN_KINDS`]), not expired (NIP-40).
pub(crate) fn visible(event: &Event, now: u64) -> bool {
  public_kind(event.kind) && argus_rules::expiration(event).is_none_or(|at| at > now)
}

fn public_kind(kind: u16) -> bool {
  // Indexed for `following:` and `in:` only; the search excludes it, so this is a second line.
  if argus_os::HIDDEN_KINDS.contains(&kind) {
    return false;
  }
  if argus_rules::is_indexed_kind(kind) {
    return true;
  }
  tracing::warn!(
    reason = "forbidden_kind",
    "Rejected kind found in the public index"
  );
  false
}
