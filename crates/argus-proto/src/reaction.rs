//! Reactions on their way from a source to the private table they are counted in (design §5.2).

use argus_nostr::{Address, EventId, Pubkey};
use serde::{Deserialize, Serialize};

/// What a reaction event counts as.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[repr(u8)]
pub enum ReactionKind {
  Like = 0,
  Repost = 1,
  Zap = 2,
}

/// What a reaction is to.
#[derive(Clone, Eq, PartialEq)]
pub enum ReactionTarget {
  Event(EventId),
  /// The version stored now.
  Address(Address),
}

/// A reaction, a repost or a zap whose signature was checked. No `Debug`: it names a person.
#[derive(Clone)]
pub struct Reaction {
  pub id: EventId,
  /// Who reacted; of a zap, who asked for it.
  pub by: Pubkey,
  pub created_at: u64,
  pub kind: ReactionKind,
  pub target: ReactionTarget,
}

/// How far the reactions of one source are read, newest first.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReactionProgress {
  /// Everything up to here was read, back to `low`.
  pub high: u64,
  /// The walk through the past goes on at or below this time.
  pub low: u64,
  /// The walk reached the oldest reaction.
  pub done: bool,
}
