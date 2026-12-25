//! Shared by the schema 2 tests of argus-rules (`schema2.rs`) and argus-meta (`migrate.rs`): random
//! streams of posts and kind 5 events, and running them through the frozen schema 1 rules
//! (`legacy`) and the current rules.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use argus_nostr::{Address, Event, EventId, Pubkey, Sensitive, Signature};
use argus_proto::{Annotations, Judged, SourceId, SourcedEvent, Verdict, Version, Via};
use argus_rules::*;

pub const KIND5_PREFIX: u8 = 0xd5;

pub fn tag(key: &str, value: impl Into<String>) -> Vec<String> {
  vec![key.into(), value.into()]
}

pub fn source(n: u8) -> SourceId {
  SourceId::new(if n.is_multiple_of(2) { "a" } else { "b" }.into())
}

pub fn judged(event: &Event, source: SourceId, now: u64, acquired: Option<u64>) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: event.clone(),
      source_id: source,
      received_at: now,
      acquisition_started_at: acquired,
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Annotations::new(),
    judge_version: 3,
  }
}

pub fn event(id: EventId, kind: u16, author: u8, at: u64, tags: Vec<Vec<String>>) -> Event {
  Event {
    id,
    pubkey: Pubkey::from_bytes([author; 32]),
    kind,
    created_at: at,
    tags,
    content: Sensitive::new(String::new()),
    sig: Signature::from_bytes([0; 64]),
  }
}

pub fn id(prefix: u8, n: usize) -> EventId {
  let mut bytes = [prefix; 32];
  bytes[31] = n as u8;
  EventId::from_bytes(bytes)
}

/// Everything a reader of the store can observe, minus the representation of kind 5 events.
#[derive(Debug, PartialEq)]
pub struct Observed {
  pub documents: BTreeMap<EventId, (Event, BTreeSet<SourceId>)>,
  pub exclusions: BTreeMap<EventId, Exclusion>,
  pub replacements: BTreeMap<Address, Replacement>,
  pub removals: BTreeMap<(EventId, SourceId), Removal>,
  pub kind5: BTreeSet<(SourceId, EventId)>,
  /// `(id, signer) -> cutoff` for every ID that is not a kind 5 event of the stream. Schema 1
  /// skipped a tombstone for a target it knew as a kind 5 event; schema 2 writes it, and it is
  /// inert because tombstones are consulted only for indexed kinds.
  pub id_tombstones: BTreeMap<(EventId, Pubkey), u64>,
  pub address_tombstones: BTreeMap<(Address, Pubkey), u64>,
  /// Which of the stream's posts a later arrival would not index.
  pub blocked: BTreeSet<EventId>,
}

#[derive(Clone, Debug)]
pub enum Step {
  Receive {
    item: usize,
    source: u8,
    early: bool,
  },
  Remove {
    item: usize,
    source: u8,
  },
}

#[derive(Clone, Debug)]
pub struct Case {
  pub items: Vec<Event>,
  pub steps: Vec<Step>,
  pub commits: u64,
  /// Every step at the same time, so that an expiration does not depend on the arrival order.
  pub fixed_now: bool,
}

impl Case {
  pub fn kind5_ids(&self) -> BTreeSet<EventId> {
    self
      .items
      .iter()
      .filter(|e| e.kind == 5)
      .map(|e| e.id)
      .collect()
  }

  pub fn posts(&self) -> impl Iterator<Item = &Event> {
    self.items.iter().filter(|e| e.kind != 5)
  }
}

/// A kind 5 event: (signer, created_at, targets), a target being (tag selector, index, own address).
pub type DeletionSpec = (u8, u8, Vec<(u8, u8, bool)>);

/// `posts`: (kind selector, author, created_at, identifier, expiration selector).
/// `deletions`: (signer, created_at, targets), a target being (tag selector, index, own address).
pub fn build(
  posts: Vec<(u8, u8, u8, bool, u8)>,
  deletions: Vec<DeletionSpec>,
  steps: Vec<(u8, u8, u8)>,
  commits: u64,
) -> Case {
  let mut items = Vec::new();
  for (n, (kind, author, at, d, expires)) in posts.iter().enumerate() {
    let kind = [1, 0, 30023, 1][usize::from(kind % 4)];
    let mut tags = Vec::new();
    if kind == 30023 {
      tags.push(tag("d", if *d { "x" } else { "y" }));
    }
    match expires % 5 {
      0 => tags.push(tag("expiration", "5000")),
      1 => tags.push(tag("expiration", "10010")),
      _ => (),
    }
    items.push(event(
      id(1, n),
      kind,
      1 + author % 3,
      100 + u64::from(*at % 20),
      tags,
    ));
  }
  let post_count = items.len();
  for (n, (signer, at, targets)) in deletions.iter().enumerate() {
    let signer = 1 + signer % 3;
    let mut tags = Vec::new();
    for (selector, index, own) in targets {
      match selector % 4 {
        // A post of the stream, by ID.
        0 | 1 => {
          let post = &items[usize::from(*index) % post_count];
          tags.push(tag("e", post.id.to_hex()));
        }
        // Another kind 5 event of the stream, or one that never arrives.
        2 => tags.push(tag(
          "e",
          id(KIND5_PREFIX, usize::from(*index) % (deletions.len() + 1)).to_hex(),
        )),
        // The address of a post of the stream, as its author or as the signer.
        _ => {
          let post = &items[usize::from(*index) % post_count];
          let author = if *own {
            Pubkey::from_bytes([signer; 32])
          } else {
            post.pubkey
          };
          let d = post.tag_values("d").next().unwrap_or("");
          if let Some(address) = Address::new(post.kind, author, d) {
            tags.push(tag("a", address.to_wire()));
          }
        }
      }
    }
    items.push(event(
      id(KIND5_PREFIX, n),
      5,
      signer,
      100 + u64::from(*at % 20),
      tags,
    ));
  }
  let steps = steps
    .into_iter()
    .map(|(selector, item, source)| {
      let item = usize::from(item) % items.len();
      match selector % 8 {
        0 => Step::Remove { item, source },
        1 => Step::Receive {
          item,
          source,
          early: true,
        },
        _ => Step::Receive {
          item,
          source,
          early: false,
        },
      }
    })
    .collect();
  Case {
    items,
    steps,
    commits,
    fixed_now: false,
  }
}

pub fn now(step: usize) -> u64 {
  10_000 + step as u64
}

/// Feed every step through one implementation, committing at the boundaries `commits` selects.
pub trait Rules {
  type State: Default;
  type Op;
  fn apply(state: &Self::State, prior: Vec<Self::Op>, input: Input<'_>, now: u64) -> Vec<Self::Op>;
  fn commit(state: &mut Self::State, ops: Vec<Self::Op>);
  fn observe(state: &Self::State, case: &Case) -> Observed;
}

pub fn run<R: Rules>(case: &Case) -> Observed {
  run_with::<R>(case, |_, _| ())
}

/// Like `run`, and hands each batch (its operations and the judged events in it) to `commit`
/// before it is committed, as the writer records a batch.
pub fn run_with<R: Rules>(case: &Case, mut commit: impl FnMut(&[R::Op], &[Judged])) -> Observed {
  let mut state = R::State::default();
  let mut pending = Vec::new();
  let mut received = Vec::new();
  for (n, step) in case.steps.iter().enumerate() {
    let now = now(if case.fixed_now { 0 } else { n });
    pending = match step {
      Step::Receive {
        item,
        source: s,
        early,
      } => {
        let judged = judged(
          &case.items[*item],
          source(*s),
          now,
          early.then(|| now.saturating_sub(5)),
        );
        let ops = R::apply(&state, pending, Input::Judged(&judged), now);
        received.push(judged);
        ops
      }
      Step::Remove { item, source: s } => R::apply(
        &state,
        pending,
        Input::RemoveSource {
          id: case.items[*item].id,
          source: &source(*s),
          checked_at: now,
        },
        now,
      ),
    };
    if case.commits & (1 << (n % 64)) != 0 {
      commit(&pending, &received);
      received.clear();
      R::commit(&mut state, std::mem::take(&mut pending));
    }
  }
  commit(&pending, &received);
  R::commit(&mut state, pending);
  R::observe(&state, case)
}

pub fn blocked(
  case: &Case,
  ids: &BTreeMap<(EventId, Pubkey), u64>,
  addresses: &BTreeMap<(Address, Pubkey), u64>,
) -> BTreeSet<EventId> {
  case
    .posts()
    .filter(|post| {
      ids.contains_key(&(post.id, post.pubkey))
        || post.address().is_some_and(|address| {
          addresses
            .get(&(address, post.pubkey))
            .is_some_and(|cutoff| post.created_at <= *cutoff)
        })
    })
    .map(|post| post.id)
    .collect()
}

pub struct Old;

impl Rules for Old {
  type State = super::legacy::State;
  type Op = super::legacy::Operation;

  fn apply(
    state: &super::legacy::State,
    prior: Vec<super::legacy::Operation>,
    input: Input<'_>,
    now: u64,
  ) -> Vec<super::legacy::Operation> {
    let mut batch = super::legacy::Batch::with_prior(state, prior);
    batch.apply(input, now);
    batch.into_operations()
  }

  fn commit(state: &mut super::legacy::State, ops: Vec<super::legacy::Operation>) {
    use super::legacy::{IndexOp, MetaOp, Operation};
    for op in ops {
      match op {
        Operation::Index(IndexOp::Put(doc)) => {
          state.documents.insert(doc.event.id, *doc);
        }
        Operation::Index(IndexOp::Remove(id)) => {
          state.documents.remove(&id);
        }
        Operation::Meta(MetaOp::Replacement {
          address,
          replacement,
        }) => {
          state.replacements.insert(address, replacement);
        }
        Operation::Meta(MetaOp::IdTombstone {
          id,
          signer,
          created_at,
        }) => {
          let cutoff = state.id_tombstones.entry((id, signer)).or_default();
          *cutoff = (*cutoff).max(created_at);
        }
        Operation::Meta(MetaOp::AddressTombstone {
          address,
          signer,
          created_at,
        }) => {
          let cutoff = state
            .address_tombstones
            .entry((address, signer))
            .or_default();
          *cutoff = (*cutoff).max(created_at);
        }
        Operation::Meta(MetaOp::Deletion { id, deletion }) => {
          state.deletions.insert(id, *deletion);
        }
        Operation::Meta(MetaOp::Exclusion { id, exclusion }) => match exclusion {
          Some(exclusion) => {
            state.exclusions.insert(id, exclusion);
          }
          None => {
            state.exclusions.remove(&id);
          }
        },
        Operation::Meta(MetaOp::Removal {
          id,
          source,
          removal,
        }) => match removal {
          Some(removal) => {
            state.removals.insert((id, source), removal);
          }
          None => {
            state.removals.remove(&(id, source));
          }
        },
        Operation::Meta(_) => (),
      }
    }
  }

  fn observe(state: &super::legacy::State, case: &Case) -> Observed {
    let kind5 = case.kind5_ids();
    Observed {
      documents: state
        .documents
        .iter()
        .map(|(id, doc)| (*id, (doc.event.clone(), doc.sources.clone())))
        .collect(),
      exclusions: state.exclusions.clone(),
      replacements: state.replacements.clone(),
      removals: state.removals.clone(),
      kind5: state
        .deletions
        .iter()
        .flat_map(|(id, deletion)| deletion.sources.iter().map(|s| (s.clone(), *id)))
        .collect(),
      id_tombstones: state
        .id_tombstones
        .iter()
        .filter(|((id, _), _)| !kind5.contains(id))
        .map(|(key, cutoff)| (*key, *cutoff))
        .collect(),
      address_tombstones: state.address_tombstones.clone(),
      blocked: blocked(case, &state.id_tombstones, &state.address_tombstones),
    }
  }
}

pub struct New;

impl Rules for New {
  type State = State;
  type Op = Operation;

  fn apply(state: &State, prior: Vec<Operation>, input: Input<'_>, now: u64) -> Vec<Operation> {
    let mut batch = Batch::with_prior(state, prior);
    batch.apply(input, now);
    batch.into_operations()
  }

  fn commit(state: &mut State, ops: Vec<Operation>) {
    commit(state, ops);
  }

  fn observe(state: &State, case: &Case) -> Observed {
    let kind5 = case.kind5_ids();
    Observed {
      documents: state
        .documents
        .iter()
        .map(|(id, doc)| (*id, (doc.event.clone(), doc.sources.clone())))
        .collect(),
      exclusions: state.exclusions.clone(),
      replacements: state.replacements.clone(),
      removals: state.removals.clone(),
      kind5: state.kind5.keys().cloned().collect(),
      id_tombstones: state
        .id_tombstones
        .iter()
        .filter(|((id, _), _)| !kind5.contains(id))
        .map(|(key, cutoff)| (*key, *cutoff))
        .collect(),
      address_tombstones: state.address_tombstones.clone(),
      blocked: blocked(case, &state.id_tombstones, &state.address_tombstones),
    }
  }
}

/// The committed view after a batch, as the writer's store would hold it.
pub fn commit(state: &mut State, ops: Vec<Operation>) {
  for op in ops {
    match op {
      Operation::Index(IndexOp::Put(doc)) => {
        state.documents.insert(doc.event.id, *doc);
      }
      Operation::Index(IndexOp::Remove(id)) => {
        state.documents.remove(&id);
      }
      Operation::Index(IndexOp::Annotate(_) | IndexOp::Steps { .. }) | Operation::Reaction(_) => (),
      Operation::Meta(MetaOp::Replacement {
        address,
        replacement,
      }) => {
        state.replacements.insert(address, replacement);
      }
      Operation::Meta(MetaOp::IdTombstone {
        id,
        signer,
        created_at,
      }) => {
        let cutoff = state.id_tombstones.entry((id, signer)).or_default();
        *cutoff = (*cutoff).max(created_at);
      }
      Operation::Meta(MetaOp::AddressTombstone {
        address,
        signer,
        created_at,
      }) => {
        let cutoff = state
          .address_tombstones
          .entry((address, signer))
          .or_default();
        *cutoff = (*cutoff).max(created_at);
      }
      Operation::Meta(MetaOp::Kind5 {
        id,
        source,
        created_at,
        seen,
      }) => {
        if seen {
          state.kind5.insert((source, id), created_at);
        } else {
          state.kind5.remove(&(source, id));
        }
      }
      Operation::Meta(MetaOp::Exclusion { id, exclusion }) => match exclusion {
        Some(exclusion) => {
          state.exclusions.insert(id, exclusion);
        }
        None => {
          state.exclusions.remove(&id);
        }
      },
      Operation::Meta(MetaOp::Removal {
        id,
        source,
        removal,
      }) => match removal {
        Some(removal) => {
          state.removals.insert((id, source), removal);
        }
        None => {
          state.removals.remove(&(id, source));
        }
      },
      Operation::Meta(_) => (),
    }
  }
}

pub fn describe(case: &Case) -> String {
  let mut out = String::new();
  for (n, e) in case.items.iter().enumerate() {
    out += &format!(
      "item {n}: id {} kind {} author {} at {} tags {:?}\n",
      &e.id.to_hex()[62..],
      e.kind,
      e.pubkey.as_bytes()[0],
      e.created_at,
      e.tags
    );
  }
  out += &format!("{:?} commits {:b}", case.steps, case.commits);
  out
}

pub fn only_receives(case: &Case) -> Case {
  let mut case = case.clone();
  case
    .steps
    .retain(|step| matches!(step, Step::Receive { .. }));
  case.fixed_now = true;
  case
}

pub fn reversed(case: &Case) -> Case {
  let mut case = case.clone();
  case.steps.reverse();
  case
}
