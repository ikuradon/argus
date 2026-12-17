use std::collections::{BTreeMap, BTreeSet};

use argus_nostr::{Address, Event, EventId, Pubkey, Sensitive};
use argus_proto::{Annotations, Judged, Rejection, SourceId, SourcePosition, Verdict};
pub use argus_proto::{Exclusion, ExclusionReason};
use serde::{Deserialize, Serialize};

pub const INDEXED_KINDS: [u16; 6] = [0, 1, 20, 42, 1111, 30023];
pub const FORBIDDEN_KINDS: [u16; 11] =
  [4, 13, 14, 15, 1059, 1060, 10050, 22242, 23194, 23195, 24133];
pub const INVALID_TTL: u64 = 7 * 86_400;
pub const REMOVAL_TTL: u64 = 30 * 86_400;

pub fn is_indexed_kind(kind: u16) -> bool {
  !FORBIDDEN_KINDS.contains(&kind) && INDEXED_KINDS.contains(&kind)
}

pub fn is_ingest_kind(kind: u16) -> bool {
  kind == 5 || is_indexed_kind(kind)
}

pub fn expiration(event: &Event) -> Option<u64> {
  event
    .tag_values("expiration")
    .filter_map(|v| {
      if v.bytes().all(|c| c.is_ascii_digit()) {
        v.parse().ok()
      } else {
        None
      }
    })
    .min()
}

pub fn is_expired(event: &Event, now: u64) -> bool {
  expiration(event).is_some_and(|expiration| expiration <= now)
}

/// Whether a copy the judge rejected for its ID or signature shows that its source's stored copy of
/// that ID is bad, so the ID is recorded `Invalid` for that source (`INVALID_TTL`) and later NEGs
/// skip it (docs/history/invalid-rule.md). Only an exact-ID reply that fails the signature check
/// does: its content hashes to the requested ID, so it is the relay's stored event. A copy that
/// fails the ID check is not the event of the ID it claims, and a copy from any other lane may have
/// been changed on the way; either leaves only the ingest's in-memory hint, and the next NEG
/// fetches the ID by exact ID.
pub fn records_invalid(judged: &Judged) -> bool {
  judged.sourced.exact_id
    && matches!(
      judged.verdict,
      Verdict::Reject {
        reason: Rejection::Signature,
        ..
      }
    )
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Denylist {
  pub source: Sensitive<String>,
  pubkeys: BTreeSet<Pubkey>,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid denylist JSON")]
pub struct DenylistError;

impl Denylist {
  pub fn parse(data: &[u8]) -> Result<Self, DenylistError> {
    let list: Self = serde_json::from_slice(data).map_err(|_| DenylistError)?;
    if list.source.expose().trim().is_empty() {
      return Err(DenylistError);
    }
    Ok(list)
  }

  pub fn contains(&self, pubkey: Pubkey) -> bool {
    self.pubkeys.contains(&pubkey)
  }

  pub fn denies(&self, event: &Event) -> bool {
    event.kind != 5 && self.contains(event.pubkey)
  }

  /// Stable input for the Minos configuration version. Provenance is descriptive.
  pub fn keys(&self) -> impl Iterator<Item = Pubkey> + '_ {
    self.pubkeys.iter().copied()
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Replacement {
  pub id: EventId,
  pub created_at: u64,
}

impl Replacement {
  pub fn wins_over(self, other: Self) -> bool {
    self.created_at > other.created_at
      || (self.created_at == other.created_at && self.id < other.id)
  }
}

impl From<&Event> for Replacement {
  fn from(event: &Event) -> Self {
    Self {
      id: event.id,
      created_at: event.created_at,
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Invalid {
  pub reason: Rejection,
  pub judge_version: u64,
  pub until: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Removal {
  pub checked_at: u64,
  pub until: u64,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexedEvent {
  pub event: Event,
  pub sources: BTreeSet<SourceId>,
  pub judge_version: u64,
  pub annotations: Annotations,
}

/// What the rules read of a document that they may remove but never rewrite: a target of a
/// deletion request, or the version an address holds. A deletion request may name thousands of
/// large documents, so this is all a caller has to load of them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DocumentSummary {
  pub author: Pubkey,
  pub judge_version: u64,
  pub expiration: Option<u64>,
}

impl From<&IndexedEvent> for DocumentSummary {
  fn from(doc: &IndexedEvent) -> Self {
    Self {
      author: doc.event.pubkey,
      judge_version: doc.judge_version,
      expiration: expiration(&doc.event),
    }
  }
}

impl DocumentSummary {
  fn is_expired(self, now: u64) -> bool {
    self.expiration.is_some_and(|expiration| expiration <= now)
  }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum IndexOp {
  Put(Box<IndexedEvent>),
  Remove(EventId),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MetaOp {
  IdTombstone {
    id: EventId,
    signer: Pubkey,
    created_at: u64,
  },
  AddressTombstone {
    address: Address,
    signer: Pubkey,
    created_at: u64,
  },
  /// A kind 5 event of `source` was recorded (`seen`) or the source no longer holds it. This is
  /// all that is kept of a kind 5 event besides its tombstones (schema 2): the per-source set the
  /// reconciliation compares, in `(created_at, id)` order.
  Kind5 {
    id: EventId,
    source: SourceId,
    created_at: u64,
    seen: bool,
  },
  Replacement {
    address: Address,
    replacement: Replacement,
  },
  Position {
    source: SourceId,
    position: SourcePosition,
  },
  Exclusion {
    id: EventId,
    exclusion: Option<Exclusion>,
  },
  DeniedAuthor {
    id: EventId,
    author: Pubkey,
  },
  Spool {
    source: SourceId,
    position: argus_proto::SpoolPosition,
  },
  Invalid {
    id: EventId,
    source: SourceId,
    invalid: Option<Invalid>,
  },
  /// The kind 5 history of `source` is complete (the startup fence may open).
  Bootstrap {
    source: SourceId,
  },
  /// Progress of the kind 5 history of `source`: every kind 5 created at or after `low` is
  /// recorded. Written by the history walk after the rows it covers.
  History {
    source: SourceId,
    low: u64,
  },
  Receipt {
    id: EventId,
    source: SourceId,
    kind: u16,
    created_at: u64,
    #[serde(default)]
    acquisition_started_at: Option<u64>,
    #[serde(default)]
    relay_backfill: bool,
  },
  Removal {
    id: EventId,
    source: SourceId,
    removal: Option<Removal>,
  },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum Operation {
  Index(IndexOp),
  Meta(MetaOp),
}

/// Committed data needed by a batch. The caller can materialize just the keys
/// for the batch (including previous replacements and deletion targets).
#[derive(Default)]
pub struct State {
  /// Whole documents: needed for the ID of every judged event and for what maintenance and
  /// source removal rewrite.
  pub documents: BTreeMap<EventId, IndexedEvent>,
  /// Documents of which a summary is enough. One that is in `documents` need not be here.
  pub summaries: BTreeMap<EventId, DocumentSummary>,
  /// Kind 5 events recorded per source: `(source, id) -> created_at`.
  pub kind5: BTreeMap<(SourceId, EventId), u64>,
  pub replacements: BTreeMap<Address, Replacement>,
  pub id_tombstones: BTreeMap<(EventId, Pubkey), u64>,
  pub address_tombstones: BTreeMap<(Address, Pubkey), u64>,
  pub removals: BTreeMap<(EventId, SourceId), Removal>,
  pub invalid: BTreeMap<(EventId, SourceId), Invalid>,
  pub exclusions: BTreeMap<EventId, Exclusion>,
  pub positions: BTreeMap<SourceId, SourcePosition>,
}

/// Reconcile candidates reach the rules only after Panoptes checks completeness,
/// confirmation, the deletion budget and races against the supplied basis.
pub enum Input<'a> {
  Judged(&'a Judged),
  Expire(EventId),
  Allow(EventId),
  Deny {
    id: EventId,
    judge_version: u64,
  },
  RemoveSource {
    id: EventId,
    source: &'a SourceId,
    checked_at: u64,
  },
  Position {
    source: &'a SourceId,
    position: SourcePosition,
  },
}

pub struct Batch<'a> {
  committed: &'a State,
  operations: Vec<Operation>,
  documents: BTreeMap<EventId, Option<IndexedEvent>>,
  exclusions: BTreeMap<EventId, Option<Exclusion>>,
  removals: BTreeMap<(EventId, SourceId), Option<Removal>>,
  kind5: BTreeMap<(SourceId, EventId), Option<u64>>,
  overlay: State,
}

impl<'a> Batch<'a> {
  pub fn new(committed: &'a State) -> Self {
    Self {
      committed,
      operations: Vec::new(),
      documents: BTreeMap::new(),
      exclusions: BTreeMap::new(),
      removals: BTreeMap::new(),
      kind5: BTreeMap::new(),
      overlay: State::default(),
    }
  }

  pub fn with_prior(committed: &'a State, prior: impl IntoIterator<Item = Operation>) -> Self {
    let mut batch = Self::new(committed);
    for op in prior {
      batch.record(op);
    }
    batch
  }

  pub fn operations(&self) -> &[Operation] {
    &self.operations
  }

  pub fn into_operations(self) -> Vec<Operation> {
    self.operations
  }

  pub fn apply(&mut self, input: Input<'_>, now: u64) {
    match input {
      Input::Judged(judged) => self.admit(judged, now),
      Input::Expire(id) => {
        if let Some(doc) = self.document(id)
          && is_expired(&doc.event, now)
        {
          self.remove(id, ExclusionReason::Expired, doc.judge_version);
        }
      }
      Input::Deny { id, judge_version } => {
        if let Some(doc) = self.document(id) {
          let author = doc.event.pubkey;
          self.remove(id, ExclusionReason::Denied, judge_version);
          self.meta(MetaOp::DeniedAuthor { id, author });
        }
      }
      Input::Allow(id) => {
        if self
          .exclusion(id)
          .is_some_and(|e| e.reason == ExclusionReason::Denied)
        {
          self.meta(MetaOp::Exclusion {
            id,
            exclusion: None,
          });
        }
      }
      Input::RemoveSource {
        id,
        source,
        checked_at,
      } => self.remove_source(id, source, checked_at),
      Input::Position { source, position } => self.meta(MetaOp::Position {
        source: source.clone(),
        position,
      }),
    }
  }

  fn document(&self, id: EventId) -> Option<&IndexedEvent> {
    self
      .documents
      .get(&id)
      .map_or_else(|| self.committed.documents.get(&id), |doc| doc.as_ref())
  }

  fn summary(&self, id: EventId) -> Option<DocumentSummary> {
    match self.documents.get(&id) {
      Some(doc) => doc.as_ref().map(DocumentSummary::from),
      None => self
        .committed
        .documents
        .get(&id)
        .map(DocumentSummary::from)
        .or_else(|| self.committed.summaries.get(&id).copied()),
    }
  }

  fn exclusion(&self, id: EventId) -> Option<&Exclusion> {
    self
      .exclusions
      .get(&id)
      .map_or_else(|| self.committed.exclusions.get(&id), Option::as_ref)
  }

  /// When `source` holds the kind 5 event `id`, its `created_at`.
  fn kind5(&self, source: &SourceId, id: EventId) -> Option<u64> {
    let key = (source.clone(), id);
    self
      .kind5
      .get(&key)
      .copied()
      .unwrap_or_else(|| self.committed.kind5.get(&key).copied())
  }

  fn replacement(&self, addr: &Address) -> Option<Replacement> {
    self
      .overlay
      .replacements
      .get(addr)
      .or_else(|| self.committed.replacements.get(addr))
      .copied()
  }

  fn id_tombstone(&self, key: (EventId, Pubkey)) -> Option<u64> {
    self
      .overlay
      .id_tombstones
      .get(&key)
      .or(self.committed.id_tombstones.get(&key))
      .copied()
  }

  fn removal(&self, key: &(EventId, SourceId)) -> Option<Removal> {
    self
      .removals
      .get(key)
      .copied()
      .unwrap_or_else(|| self.committed.removals.get(key).copied())
  }

  fn address_tombstone(&self, key: (Address, Pubkey)) -> Option<u64> {
    self
      .overlay
      .address_tombstones
      .get(&key)
      .or(self.committed.address_tombstones.get(&key))
      .copied()
  }

  fn record(&mut self, op: Operation) {
    match &op {
      Operation::Index(IndexOp::Put(doc)) => {
        self.documents.insert(doc.event.id, Some((**doc).clone()));
      }
      Operation::Index(IndexOp::Remove(id)) => {
        self.documents.insert(*id, None);
      }
      Operation::Meta(op) => match op {
        MetaOp::IdTombstone {
          id,
          signer,
          created_at,
        } => {
          let key = (*id, *signer);
          let cutoff = self.id_tombstone(key).unwrap_or(0).max(*created_at);
          self.overlay.id_tombstones.insert(key, cutoff);
        }
        MetaOp::AddressTombstone {
          address,
          signer,
          created_at,
        } => {
          let key = (address.clone(), *signer);
          let cutoff = self
            .address_tombstone(key.clone())
            .unwrap_or(0)
            .max(*created_at);
          self.overlay.address_tombstones.insert(key, cutoff);
        }
        MetaOp::Kind5 {
          id,
          source,
          created_at,
          seen,
        } => {
          self
            .kind5
            .insert((source.clone(), *id), seen.then_some(*created_at));
        }
        MetaOp::Replacement {
          address,
          replacement,
        } => {
          self
            .overlay
            .replacements
            .insert(address.clone(), *replacement);
        }
        MetaOp::Removal {
          id,
          source,
          removal,
        } => {
          self.removals.insert((*id, source.clone()), *removal);
        }
        MetaOp::Exclusion { id, exclusion } => {
          self.exclusions.insert(*id, exclusion.clone());
        }
        _ => (),
      },
    }
    self.operations.push(op);
  }

  fn meta(&mut self, op: MetaOp) {
    self.record(Operation::Meta(op));
  }

  fn put(&mut self, doc: IndexedEvent) {
    self.record(Operation::Index(IndexOp::Put(Box::new(doc))));
  }

  fn exclude(
    &mut self,
    id: EventId,
    reason: ExclusionReason,
    judge_version: u64,
    until: Option<u64>,
  ) {
    let reversible = matches!(
      reason,
      ExclusionReason::Future
        | ExclusionReason::Denied
        | ExclusionReason::Size
        | ExclusionReason::Kind
        | ExclusionReason::Other
    );
    self.meta(MetaOp::Exclusion {
      id,
      exclusion: Some(Exclusion {
        reason,
        judge_version,
        reversible,
        until,
      }),
    });
  }

  fn remove(&mut self, id: EventId, reason: ExclusionReason, judge_version: u64) {
    self.record(Operation::Index(IndexOp::Remove(id)));
    self.exclude(id, reason, judge_version, None);
  }

  fn admit(&mut self, judged: &Judged, now: u64) {
    let sourced = &judged.sourced;
    let event = &sourced.event;
    let id = event.id;
    let source = &sourced.source_id;
    let source_key = (id, source.clone());
    let version = judged.judge_version;
    if let Verdict::Reject { reason, .. } = judged.verdict {
      if matches!(reason, Rejection::Id | Rejection::Signature) {
        // Never an exclusion of the ID, and a durable row only from an exact-ID reply.
        if records_invalid(judged) {
          self.meta(MetaOp::Invalid {
            id,
            source: source.clone(),
            invalid: Some(Invalid {
              reason,
              judge_version: version,
              until: now.saturating_add(INVALID_TTL),
            }),
          });
        }
      } else if self.document(id).is_none() && self.exclusion(id).is_none_or(|e| e.reversible) {
        let reason = match reason {
          Rejection::Size => ExclusionReason::Size,
          Rejection::Future => ExclusionReason::Future,
          Rejection::Kind => ExclusionReason::Kind,
          Rejection::Denied => ExclusionReason::Denied,
          _ => ExclusionReason::Other,
        };
        let until = (reason == ExclusionReason::Future).then(|| {
          event
            .created_at
            .saturating_sub(argus_proto::FUTURE_TOLERANCE_SECONDS)
        });
        self.exclude(id, reason, version, until);
        if reason == ExclusionReason::Denied {
          self.meta(MetaOp::DeniedAuthor {
            id,
            author: event.pubkey,
          });
        }
      }
      return;
    }
    if self.removal(&source_key).is_some_and(|r| {
      now < r.until
        && sourced
          .acquisition_started_at
          .unwrap_or(sourced.received_at)
          <= r.checked_at
    }) {
      return;
    }
    self.meta(MetaOp::Invalid {
      id,
      source: source.clone(),
      invalid: None,
    });
    if event.kind == 5 {
      self.apply_deletion(event, source, now);
      return;
    }
    if !is_indexed_kind(event.kind) {
      self.exclude(id, ExclusionReason::Kind, version, None);
      return;
    }
    if self.exclusion(id).is_some_and(|exclusion| {
      !exclusion.reversible && exclusion.reason == ExclusionReason::Replaced
    }) {
      return;
    }
    let address = event.address();
    if let Some(addr) = &address
      && !self.record_winner(addr, Replacement::from(event), version)
    {
      return;
    }
    let hidden = if is_expired(event, now) {
      Some(ExclusionReason::Expired)
    } else if self.id_tombstone((id, event.pubkey)).is_some()
      || address
        .as_ref()
        .and_then(|addr| self.address_tombstone((addr.clone(), event.pubkey)))
        .is_some_and(|cutoff| event.created_at <= cutoff)
    {
      Some(ExclusionReason::Tombstoned)
    } else {
      None
    };
    if let Some(reason) = hidden {
      if let Some(doc) = self.document(id) {
        self.remove(id, reason, doc.judge_version);
      } else {
        self.exclude(id, reason, version, None);
      }
      return;
    }
    if let Some(mut doc) = self.document(id).cloned() {
      let new_source = doc.sources.insert(source.clone());
      if new_source || doc.judge_version != version || doc.annotations != judged.annotations {
        doc.judge_version = version;
        doc.annotations = judged.annotations.clone();
        self.put(doc);
      }
      return;
    }
    self.meta(MetaOp::Exclusion {
      id,
      exclusion: None,
    });
    self.put(IndexedEvent {
      event: event.clone(),
      sources: BTreeSet::from([source.clone()]),
      judge_version: version,
      annotations: judged.annotations.clone(),
    });
  }

  /// Track the newest admitted version independently of its visibility.
  fn record_winner(&mut self, address: &Address, candidate: Replacement, version: u64) -> bool {
    if let Some(previous) = self.replacement(address) {
      if previous.id == candidate.id {
        return true;
      }
      if !candidate.wins_over(previous) {
        self.exclude(candidate.id, ExclusionReason::Replaced, version, None);
        return false;
      }
      if let Some(doc) = self.summary(previous.id) {
        self.remove(previous.id, ExclusionReason::Replaced, doc.judge_version);
      } else {
        let version = self
          .exclusion(previous.id)
          .map_or(version, |e| e.judge_version);
        self.exclude(previous.id, ExclusionReason::Replaced, version, None);
      }
    }
    self.meta(MetaOp::Replacement {
      address: address.clone(),
      replacement: candidate,
    });
    true
  }

  /// One function for every lane (live, catch-up, reconciliation, spool, history): record the
  /// kind 5 event for its source, then apply its targets. A kind 5 the source already holds costs
  /// nothing. A kind 5 that another source (or this one, before a source removal) recorded is
  /// applied again: every step is a put-max of a tombstone or the removal of a document that is
  /// already gone, so applying it again changes nothing. A tombstone that names a kind 5 event is
  /// inert: tombstones are consulted only for indexed kinds.
  fn apply_deletion(&mut self, event: &Event, source: &SourceId, now: u64) {
    if self.kind5(source, event.id).is_some() {
      return;
    }
    self.meta(MetaOp::Kind5 {
      id: event.id,
      source: source.clone(),
      created_at: event.created_at,
      seen: true,
    });
    let signer = event.pubkey;
    let created_at = event.created_at;
    for id in event
      .tag_values("e")
      .filter_map(|v| v.parse::<EventId>().ok())
    {
      self.meta(MetaOp::IdTombstone {
        id,
        signer,
        created_at,
      });
      if let Some(doc) = self.summary(id)
        && doc.author == signer
      {
        self.remove_for_deletion(id, doc.judge_version, doc.is_expired(now));
      }
    }
    for address in event
      .tag_values("a")
      .filter_map(|v| v.parse::<Address>().ok())
    {
      if address.pubkey() != signer {
        continue;
      }
      if let Some(replacement) = self.replacement(&address)
        && replacement.created_at <= created_at
        && let Some(doc) = self.summary(replacement.id)
        && doc.author == signer
      {
        self.remove_for_deletion(replacement.id, doc.judge_version, doc.is_expired(now));
      }
      self.meta(MetaOp::AddressTombstone {
        address,
        signer,
        created_at,
      });
    }
  }

  fn remove_for_deletion(&mut self, id: EventId, judge_version: u64, expired: bool) {
    let reason = if expired {
      ExclusionReason::Expired
    } else {
      ExclusionReason::Tombstoned
    };
    self.remove(id, reason, judge_version);
  }

  fn remove_source(&mut self, id: EventId, source: &SourceId, checked_at: u64) {
    let key = (id, source.clone());
    let checked_at = self
      .removal(&key)
      .map_or(checked_at, |previous| previous.checked_at.max(checked_at));
    self.meta(MetaOp::Removal {
      id,
      source: source.clone(),
      removal: Some(Removal {
        checked_at,
        until: checked_at.saturating_add(REMOVAL_TTL),
      }),
    });
    if let Some(mut doc) = self.document(id).cloned()
      && doc.sources.remove(source)
    {
      if doc.sources.is_empty() {
        self.record(Operation::Index(IndexOp::Remove(id)));
      } else {
        self.put(doc);
      }
    }
    // The tombstones stay: they are the effect of the kind 5 event, whoever still holds it.
    if let Some(created_at) = self.kind5(source, id) {
      self.meta(MetaOp::Kind5 {
        id,
        source: source.clone(),
        created_at,
        seen: false,
      });
    }
  }
}
