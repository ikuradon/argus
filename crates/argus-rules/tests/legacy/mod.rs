//! The deletion rules of the last schema 1 revision, frozen as the reference for the differential
//! test of schema 2 (P3 in docs/history/schema2.md). Only the types the schema changed are copied; the
//! unchanged ones come from `argus_rules`. Do not edit except to keep it compiling.
#![allow(dead_code, clippy::all)]

use std::collections::{BTreeMap, BTreeSet};

use argus_nostr::{Address, Event, EventId, Pubkey};
use argus_proto::{Judged, Rejection, SourceId, SourcePosition, Verdict};
use argus_rules::{
  Exclusion, ExclusionReason, INVALID_TTL, IndexedEvent, Input, Invalid, REMOVAL_TTL, Removal,
  Replacement, is_expired, is_indexed_kind,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Deletion {
  pub event: Event,
  pub sources: BTreeSet<SourceId>,
}

#[derive(Clone, Eq, PartialEq)]
pub enum IndexOp {
  Put(Box<IndexedEvent>),
  Remove(EventId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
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
  Deletion {
    id: EventId,
    deletion: Box<Deletion>,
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
  Bootstrap {
    source: SourceId,
  },
  Receipt {
    id: EventId,
    source: SourceId,
    kind: u16,
    created_at: u64,
    acquisition_started_at: Option<u64>,
    relay_backfill: bool,
  },
  Removal {
    id: EventId,
    source: SourceId,
    removal: Option<Removal>,
  },
}

#[derive(Clone, Eq, PartialEq)]
pub enum Operation {
  Index(IndexOp),
  Meta(MetaOp),
}

/// Committed data needed by a batch. The caller can materialize just the keys
/// for the batch (including previous replacements and deletion targets).
#[derive(Default)]
pub struct State {
  pub documents: BTreeMap<EventId, IndexedEvent>,
  pub deletions: BTreeMap<EventId, Deletion>,
  pub replacements: BTreeMap<Address, Replacement>,
  pub id_tombstones: BTreeMap<(EventId, Pubkey), u64>,
  pub address_tombstones: BTreeMap<(Address, Pubkey), u64>,
  pub removals: BTreeMap<(EventId, SourceId), Removal>,
  pub invalid: BTreeMap<(EventId, SourceId), Invalid>,
  pub exclusions: BTreeMap<EventId, Exclusion>,
  pub positions: BTreeMap<SourceId, SourcePosition>,
}

/// Reconcile candidates reach the rules only after Panoptes checks completeness,

pub struct Batch<'a> {
  committed: &'a State,
  operations: Vec<Operation>,
  documents: BTreeMap<EventId, Option<IndexedEvent>>,
  exclusions: BTreeMap<EventId, Option<Exclusion>>,
  removals: BTreeMap<(EventId, SourceId), Option<Removal>>,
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
      Input::Vanished(_) => unreachable!("the rules before NIP-62 know no request to vanish"),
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

  fn exclusion(&self, id: EventId) -> Option<&Exclusion> {
    self
      .exclusions
      .get(&id)
      .map_or_else(|| self.committed.exclusions.get(&id), Option::as_ref)
  }

  fn deletion(&self, id: EventId) -> Option<&Deletion> {
    self
      .overlay
      .deletions
      .get(&id)
      .or_else(|| self.committed.deletions.get(&id))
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
        MetaOp::Deletion { id, deletion } => {
          self.overlay.deletions.insert(*id, (**deletion).clone());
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
        self.meta(MetaOp::Invalid {
          id,
          source: source.clone(),
          invalid: Some(Invalid {
            reason,
            judge_version: version,
            until: now.saturating_add(INVALID_TTL),
          }),
        });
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
      if let Some(doc) = self.document(previous.id) {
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

  fn apply_deletion(&mut self, event: &Event, source: &SourceId, now: u64) {
    if let Some(mut deletion) = self.deletion(event.id).cloned() {
      if deletion.sources.insert(source.clone()) {
        self.meta(MetaOp::Deletion {
          id: event.id,
          deletion: Box::new(deletion),
        });
      }
      return;
    }
    self.meta(MetaOp::Deletion {
      id: event.id,
      deletion: Box::new(Deletion {
        event: event.clone(),
        sources: BTreeSet::from([source.clone()]),
      }),
    });
    let signer = event.pubkey;
    let created_at = event.created_at;
    for id in event
      .tag_values("e")
      .filter_map(|v| v.parse::<EventId>().ok())
    {
      if self.deletion(id).is_some() {
        continue;
      }
      self.meta(MetaOp::IdTombstone {
        id,
        signer,
        created_at,
      });
      if let Some(doc) = self.document(id)
        && doc.event.pubkey == signer
      {
        self.remove_for_deletion(doc.event.id, doc.judge_version, is_expired(&doc.event, now));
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
        && let Some(doc) = self.document(replacement.id)
        && doc.event.pubkey == signer
      {
        self.remove_for_deletion(
          replacement.id,
          doc.judge_version,
          is_expired(&doc.event, now),
        );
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
    if let Some(mut deletion) = self.deletion(id).cloned()
      && deletion.sources.remove(source)
    {
      self.meta(MetaOp::Deletion {
        id,
        deletion: Box::new(deletion),
      });
    }
  }
}
