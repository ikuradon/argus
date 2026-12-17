//! Schema 2 keeps a kind 5 event as facts about its targets (tombstones) plus the set of kind 5 IDs
//! each source holds. These tests prove that this changes nothing a reader can see (docs/history/schema2.md,
//! P1 to P5): the frozen schema 1 rules (`legacy`) and the current rules give the same documents,
//! exclusions, replacements, source removals, per-source kind 5 sets and blocked posts for random
//! streams, and the properties hold in both orders, across commits and for duplicates.

mod legacy;
mod support;

use argus_nostr::{Address, Event, Pubkey};
use argus_proto::Judged;
use argus_rules::*;
use proptest::prelude::*;
use support::*;

fn case() -> impl Strategy<Value = Case> {
  (
    prop::collection::vec(any::<(u8, u8, u8, bool, u8)>(), 1..7),
    prop::collection::vec(
      (
        any::<u8>(),
        any::<u8>(),
        prop::collection::vec(any::<(u8, u8, bool)>(), 0..4),
      ),
      0..6,
    ),
    prop::collection::vec(any::<(u8, u8, u8)>(), 1..40),
    any::<u64>(),
  )
    .prop_map(|(posts, deletions, steps, commits)| build(posts, deletions, steps, commits))
}

proptest! {
  #![proptest_config(ProptestConfig::with_cases(2_000))]

  /// P3: the schema 1 and schema 2 rules give the same store for any stream of posts and kind 5
  /// events (`e` and `a` tags, right and wrong signers, kind 5 targeting kind 5, duplicates, two
  /// sources, source removals, delayed arrivals), with any commit boundaries.
  #[test]
  fn schema_two_rules_match_schema_one(case in case()) {
    prop_assert_eq!(run::<New>(&case), run::<Old>(&case));
  }

  /// P3, both orders: without source removals, a stream and its reverse give the same documents,
  /// tombstones, kind 5 sets and blocked posts, and still the same as schema 1.
  #[test]
  fn arrival_order_does_not_change_the_store(case in case()) {
    let forward = only_receives(&case);
    let backward = reversed(&forward);
    let (a, b) = (run::<New>(&forward), run::<New>(&backward));
    prop_assert_eq!(&a.documents, &b.documents, "{}", describe(&forward));
    prop_assert_eq!(&a.replacements, &b.replacements);
    prop_assert_eq!(&a.kind5, &b.kind5);
    prop_assert_eq!(&a.id_tombstones, &b.id_tombstones);
    prop_assert_eq!(&a.address_tombstones, &b.address_tombstones);
    prop_assert_eq!(&a.blocked, &b.blocked);
    prop_assert_eq!(b, run::<Old>(&backward));
  }
}

fn once(state: &State, inputs: &[&Judged], now: u64) -> Vec<Operation> {
  let mut batch = Batch::new(state);
  for input in inputs {
    batch.apply(Input::Judged(input), now);
  }
  batch.into_operations()
}

fn post(n: usize, kind: u16, author: u8, at: u64, tags: Vec<Vec<String>>) -> Event {
  event(id(1, n), kind, author, at, tags)
}

fn deletion(n: usize, signer: u8, at: u64, tags: Vec<Vec<String>>) -> Event {
  event(id(KIND5_PREFIX, n), 5, signer, at, tags)
}

fn live(event: &Event, s: u8) -> Judged {
  judged(event, source(s), 1_000, None)
}

#[test]
// P1: kind 5 first. The target is never indexed, inside one batch and across a commit.
fn p1_a_tombstone_blocks_a_later_target_in_the_same_batch_and_after_a_commit() {
  let target = post(0, 1, 8, 10, vec![]);
  let delete = deletion(0, 8, 20, vec![tag("e", target.id.to_hex())]);
  let ops = once(
    &State::default(),
    &[&live(&delete, 0), &live(&target, 0)],
    1_000,
  );
  let mut state = State::default();
  commit(&mut state, ops);
  assert!(state.documents.is_empty());
  assert_eq!(state.id_tombstones[&(target.id, target.pubkey)], 20);
  assert_eq!(
    state.exclusions[&target.id].reason,
    ExclusionReason::Tombstoned
  );

  let mut state = State::default();
  commit(
    &mut state,
    once(&State::default(), &[&live(&delete, 0)], 1_000),
  );
  // From the other source too: the tombstone does not depend on who delivered the kind 5.
  let ops = once(&state, &[&live(&target, 1)], 1_000);
  commit(&mut state, ops);
  assert!(state.documents.is_empty());
}

#[test]
// P2: target first. It leaves in the batch that records the kind 5, with the tombstone and the
// per-source kind 5 row.
fn p2_a_kind_five_removes_its_target_in_the_batch_that_records_it() {
  let target = post(0, 1, 8, 10, vec![]);
  let delete = deletion(0, 8, 20, vec![tag("e", target.id.to_hex())]);
  let mut state = State::default();
  let ops = once(&state, &[&live(&target, 0)], 1_000);
  commit(&mut state, ops);
  assert!(state.documents.contains_key(&target.id));
  let ops = once(&state, &[&live(&delete, 0)], 1_000);
  assert!(ops.contains(&Operation::Index(IndexOp::Remove(target.id))));
  assert!(ops.contains(&Operation::Meta(MetaOp::Kind5 {
    id: delete.id,
    source: source(0),
    created_at: 20,
    seen: true,
  })));
  commit(&mut state, ops);
  assert!(state.documents.is_empty());
  assert_eq!(state.kind5[&(source(0), delete.id)], 20);
}

#[test]
// One lookup for a duplicate: the same kind 5 from the same source writes nothing.
fn a_duplicate_kind_five_from_the_same_source_writes_nothing() {
  let target = post(0, 1, 8, 10, vec![]);
  let delete = deletion(0, 8, 20, vec![tag("e", target.id.to_hex())]);
  let mut state = State::default();
  let ops = once(&state, &[&live(&delete, 0)], 1_000);
  commit(&mut state, ops);
  let ops = once(&state, &[&live(&delete, 0)], 1_000);
  assert!(
    ops
      .iter()
      .all(|op| matches!(op, Operation::Meta(MetaOp::Invalid { invalid: None, .. }))),
    "only the usual clearing of an invalid record"
  );
  // From the second source: its row, and the targets again (put-max, nothing to remove).
  let ops = once(&state, &[&live(&delete, 1)], 1_000);
  assert!(ops.contains(&Operation::Meta(MetaOp::Kind5 {
    id: delete.id,
    source: source(1),
    created_at: 20,
    seen: true,
  })));
  assert!(!ops.iter().any(|op| matches!(op, Operation::Index(_))));
}

#[test]
// P4: another signer's kind 5 neither removes nor blocks, in either order; the signer's own does.
fn p4_another_signers_kind_five_neither_removes_nor_blocks() {
  let target = post(0, 1, 8, 10, vec![]);
  let stranger = deletion(0, 9, 20, vec![tag("e", target.id.to_hex())]);
  for order in [[&target, &stranger], [&stranger, &target]] {
    let mut state = State::default();
    for input in order {
      let ops = once(&state, &[&live(input, 0)], 1_000);
      commit(&mut state, ops);
    }
    assert!(state.documents.contains_key(&target.id));
    assert!(
      state
        .id_tombstones
        .contains_key(&(target.id, stranger.pubkey))
    );
  }
  let addr = format!("0:{}:", Pubkey::from_bytes([8; 32]).to_hex());
  let profile = post(1, 0, 8, 10, vec![]);
  let stranger = deletion(1, 9, 20, vec![tag("a", addr)]);
  for order in [[&profile, &stranger], [&stranger, &profile]] {
    let mut state = State::default();
    for input in order {
      let ops = once(&state, &[&live(input, 0)], 1_000);
      commit(&mut state, ops);
    }
    assert!(state.documents.contains_key(&profile.id));
    assert!(
      state.address_tombstones.is_empty(),
      "an address of another pubkey is ignored"
    );
  }
}

#[test]
// P5: an `a` tag removes and blocks versions at or before its cutoff and keeps newer ones, for an
// ordinary replaceable address (`0:<pubkey>:`) and for an addressable one.
fn p5_address_tombstones_cut_at_the_deletion_time() {
  let owner = Pubkey::from_bytes([8; 32]);
  for (kind, d, address) in [
    (0, None, format!("0:{}:", owner.to_hex())),
    (30023, Some("x"), format!("30023:{}:x", owner.to_hex())),
  ] {
    let tags = |at| {
      let mut tags = vec![tag("published_at", format!("{at}"))];
      tags.extend(d.map(|d| tag("d", d)));
      tags
    };
    let old = post(0, kind, 8, 30, tags(30));
    let new = post(1, kind, 8, 31, tags(31));
    let delete = deletion(0, 8, 30, vec![tag("a", address.clone())]);
    for order in [
      [&old, &delete, &new],
      [&delete, &old, &new],
      [&new, &delete, &old],
      [&old, &new, &delete],
    ] {
      let mut state = State::default();
      for input in order {
        let ops = once(&state, &[&live(input, 0)], 1_000);
        commit(&mut state, ops);
      }
      assert_eq!(
        state.documents.keys().copied().collect::<Vec<_>>(),
        vec![new.id],
        "{address}"
      );
      let key = (address.parse::<Address>().unwrap(), owner);
      assert_eq!(state.address_tombstones[&key], 30);
    }
  }
}

#[test]
// A source removal drops that source's row and keeps the tombstones (the relay lost the kind 5;
// its effect stays, C5(b)/C21).
fn removing_a_source_keeps_the_tombstones() {
  let target = post(0, 1, 8, 10, vec![]);
  let delete = deletion(0, 8, 20, vec![tag("e", target.id.to_hex())]);
  let mut state = State::default();
  let ops = once(&state, &[&live(&delete, 0), &live(&delete, 1)], 1_000);
  commit(&mut state, ops);
  let mut batch = Batch::new(&state);
  batch.apply(
    Input::RemoveSource {
      id: delete.id,
      source: &source(0),
      checked_at: 1_001,
    },
    1_001,
  );
  let ops = batch.into_operations();
  commit(&mut state, ops);
  assert_eq!(
    state.kind5.keys().cloned().collect::<Vec<_>>(),
    vec![(source(1), delete.id)]
  );
  assert_eq!(state.id_tombstones[&(target.id, target.pubkey)], 20);
  let ops = once(&state, &[&live(&target, 0)], 1_002);
  commit(&mut state, ops);
  assert!(state.documents.is_empty());
}
