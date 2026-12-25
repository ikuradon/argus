use std::collections::BTreeMap;

use argus_nostr::{Address, Event, EventId, Pubkey, Sensitive, Signature};
use argus_proto::{Annotations, Judged, Rejection, SourceId, SourcedEvent, Verdict, Version, Via};
use argus_rules::*;
use proptest::prelude::*;

fn event(id: u8, kind: u16, author: u8, at: u64, tags: Vec<Vec<String>>) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: EventId::from_bytes([id; 32]),
        pubkey: Pubkey::from_bytes([author; 32]),
        kind,
        created_at: at,
        tags,
        content: Sensitive::new(String::new()),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: SourceId::new("fixture".into()),
      received_at: at,
      acquisition_started_at: None,
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Annotations::new(),
    judge_version: 3,
  }
}

fn tag(key: &str, value: impl Into<String>) -> Vec<String> {
  vec![key.into(), value.into()]
}

fn apply(batch: &mut Batch<'_>, judged: &Judged, now: u64) {
  batch.apply(Input::Judged(judged), now);
}

fn index_ops(ops: impl IntoIterator<Item = Operation>) -> BTreeMap<EventId, IndexedEvent> {
  let mut live = BTreeMap::new();
  for op in ops {
    match op {
      Operation::Index(IndexOp::Put(doc)) => {
        live.insert(doc.event.id, *doc);
      }
      Operation::Index(IndexOp::Remove(id)) => {
        live.remove(&id);
      }
      Operation::Index(IndexOp::Annotate(_) | IndexOp::Steps { .. }) | Operation::Reaction(_) => (),
      Operation::Meta(_) => (),
    }
  }
  live
}

fn has_reason(ops: &[Operation], id: EventId, reason: ExclusionReason) -> bool {
  ops.iter().any(|op| {
    matches!(op, Operation::Meta(MetaOp::Exclusion { id: target, exclusion: Some(e) })
        if *target == id && e.reason == reason && e.judge_version == 3)
  })
}

#[test]
fn early_deletion_and_multiple_signers_are_independent() {
  let committed = State::default();
  let post = event(1, 1, 8, 3, vec![]);
  let target = post.sourced.event.id;
  let stranger = event(2, 5, 9, 20, vec![tag("e", target.to_hex())]);
  let owner = event(3, 5, 8, 12, vec![tag("e", target.to_hex())]);

  let mut batch = Batch::new(&committed);
  apply(&mut batch, &stranger, 30);
  let mut batch = Batch::with_prior(&committed, batch.into_operations());
  apply(&mut batch, &post, 30);
  assert!(index_ops(batch.into_operations()).contains_key(&target));

  let mut batch = Batch::new(&committed);
  for input in [&owner, &stranger, &post] {
    apply(&mut batch, input, 30);
  }
  let ops = batch.into_operations();
  let signers = ops
    .iter()
    .filter(|op| matches!(op, Operation::Meta(MetaOp::IdTombstone { id, .. }) if *id == target))
    .count();
  assert_eq!(signers, 2);
  assert!(has_reason(&ops, target, ExclusionReason::Tombstoned));
  assert!(index_ops(ops).is_empty());
}

#[test]
fn address_cutoff_is_inclusive_and_uses_normalized_trailing_colon() {
  let owner = Pubkey::from_bytes([8; 32]);
  let addr = format!("0:{}:", owner.to_hex());
  assert_eq!(addr.parse::<Address>().unwrap().to_wire(), addr);
  assert_eq!(
    addr
      .trim_end_matches(':')
      .parse::<Address>()
      .unwrap()
      .to_wire(),
    addr
  );
  let deletion = event(2, 5, 8, 30, vec![tag("a", addr)]);
  let old = event(3, 0, 8, 30, vec![]);
  let new = event(4, 0, 8, 31, vec![]);
  for order in [
    [&deletion, &old, &new],
    [&old, &deletion, &new],
    [&new, &deletion, &old],
  ] {
    let committed = State::default();
    let mut batch = Batch::new(&committed);
    for input in order {
      apply(&mut batch, input, 40);
    }
    let ops = batch.into_operations();
    assert!(has_reason(
      &ops,
      old.sourced.event.id,
      ExclusionReason::Replaced
    ));
    assert_eq!(
      index_ops(ops).into_keys().collect::<Vec<_>>(),
      vec![new.sourced.event.id]
    );
  }
}

#[test]
fn deletion_never_removes_a_kind_five() {
  let post = event(1, 1, 8, 3, vec![]);
  let delete_post = event(2, 5, 8, 10, vec![tag("e", post.sourced.event.id.to_hex())]);
  let delete_delete = event(
    3,
    5,
    8,
    20,
    vec![tag("e", delete_post.sourced.event.id.to_hex())],
  );
  for order in [
    [&post, &delete_post, &delete_delete],
    [&delete_delete, &delete_post, &post],
  ] {
    let committed = State::default();
    let mut batch = Batch::new(&committed);
    for input in order {
      apply(&mut batch, input, 30);
    }
    let ops = batch.into_operations();
    assert_eq!(
      ops
        .iter()
        .filter(|op| matches!(op, Operation::Meta(MetaOp::Kind5 { seen: true, .. })))
        .count(),
      2
    );
    assert!(!has_reason(
      &ops,
      delete_post.sourced.event.id,
      ExclusionReason::Tombstoned
    ));
    assert!(index_ops(ops).is_empty());
  }
}

#[test]
fn ties_choose_smallest_id_and_late_arrival_cannot_roll_back() {
  let committed = State::default();
  let mut batch = Batch::new(&committed);
  let high = event(4, 0, 5, 30, vec![]);
  let low = event(2, 0, 5, 30, vec![]);
  let old = event(1, 0, 5, 29, vec![]);
  for input in [&high, &low, &old, &high] {
    apply(&mut batch, input, 31);
  }
  let ops = batch.into_operations();
  assert!(has_reason(
    &ops,
    high.sourced.event.id,
    ExclusionReason::Replaced
  ));
  assert!(has_reason(
    &ops,
    old.sourced.event.id,
    ExclusionReason::Replaced
  ));
  assert_eq!(
    index_ops(ops).into_keys().collect::<Vec<_>>(),
    vec![low.sourced.event.id]
  );
}

#[test]
fn expiration_and_kind_allowlist_include_protected_posts() {
  let committed = State::default();
  let mut batch = Batch::new(&committed);
  let expiring = event(
    1,
    1,
    5,
    20,
    vec![tag("expiration", "broken"), tag("expiration", "30")],
  );
  assert!(!is_expired(&expiring.sourced.event, 29));
  apply(&mut batch, &expiring, 29);
  batch.apply(Input::Expire(expiring.sourced.event.id), 30);
  let protected = event(2, 1, 5, 20, vec![vec!["-".into()]]);
  apply(&mut batch, &protected, 30);
  for kind in FORBIDDEN_KINDS.into_iter().chain([999, 2, 40, 41]) {
    assert!(!is_ingest_kind(kind));
    let dropped = event(3, kind, 5, 20, vec![]);
    apply(&mut batch, &dropped, 30);
  }
  assert!(INDEXED_KINDS.into_iter().all(is_indexed_kind));
  assert!(is_ingest_kind(5) && !is_indexed_kind(5));
  let ops = batch.into_operations();
  assert!(has_reason(
    &ops,
    expiring.sourced.event.id,
    ExclusionReason::Expired
  ));
  assert_eq!(
    index_ops(ops).into_keys().collect::<Vec<_>>(),
    vec![protected.sourced.event.id]
  );
}

#[test]
fn invalid_and_removed_sources_do_not_exclude_the_id() {
  let committed = State::default();
  let mut batch = Batch::new(&committed);
  let input = event(1, 1, 8, 1, vec![]);
  let id = input.sourced.event.id;
  let mut invalid = input.clone();
  invalid.verdict = Verdict::Reject {
    reason: Rejection::Signature,
    judge: Sensitive::new("fixture".into()),
    version: 1,
  };
  // Only an exact-ID reply records `Invalid`.
  invalid.sourced.exact_id = true;
  apply(&mut batch, &invalid, 100);

  let mut second = input.clone();
  second.sourced.source_id = SourceId::new("second".into());
  apply(&mut batch, &second, 100);
  apply(&mut batch, &input, 100);

  batch.apply(
    Input::RemoveSource {
      id,
      source: &input.sourced.source_id,
      checked_at: 101,
    },
    101,
  );
  let mut delayed = input.clone();
  delayed.sourced.received_at = 102;
  delayed.sourced.acquisition_started_at = Some(100);
  batch.apply(Input::Judged(&delayed), 102);
  let ops = batch.into_operations();

  assert!(ops.iter().any(|op| matches!(op, Operation::Meta(MetaOp::Invalid { id: target, invalid: Some(Invalid { until, .. }), source })
        if *target == id && *until == 100 + INVALID_TTL && *source == input.sourced.source_id)));
  assert!(ops.iter().any(|op| matches!(op, Operation::Meta(MetaOp::Removal { id: target, removal: Some(Removal { until, .. }), .. })
        if *target == id && *until == 101 + REMOVAL_TTL)));
  assert_eq!(index_ops(ops.clone())[&id].sources.len(), 1);
  let mut batch = Batch::with_prior(&committed, ops);
  delayed.sourced.acquisition_started_at = None;
  apply(&mut batch, &delayed, 102);
  assert_eq!(index_ops(batch.into_operations())[&id].sources.len(), 2);
}

#[test]
// docs/history/invalid-rule.md: `Invalid` is recorded only for an exact-ID reply that fails the
// signature check. A copy that fails the ID check, or any copy from another lane, records nothing:
// no `Invalid` under its claimed ID, no exclusion, no document, no deletion.
fn only_an_exact_id_reply_with_a_bad_signature_is_recorded_invalid() {
  for kind in [1, 5] {
    for reason in [Rejection::Id, Rejection::Signature] {
      for exact_id in [false, true] {
        for via in [Via::Live, Via::Catchup, Via::Reconcile, Via::Spool] {
          let mut copy = event(1, kind, 8, 1, vec![tag("e", "00".repeat(32))]);
          copy.sourced.exact_id = exact_id;
          copy.sourced.via = via;
          copy.verdict = Verdict::Reject {
            reason,
            judge: Sensitive::new("authenticity".into()),
            version: 1,
          };
          assert_eq!(
            records_invalid(&copy),
            exact_id && reason == Rejection::Signature
          );
          let committed = State::default();
          let mut batch = Batch::new(&committed);
          apply(&mut batch, &copy, 100);
          let ops = batch.into_operations();
          if records_invalid(&copy) {
            assert!(matches!(
              ops.as_slice(),
              [Operation::Meta(MetaOp::Invalid { id, source, invalid: Some(Invalid { reason: Rejection::Signature, until, .. }) })]
                if *id == copy.sourced.event.id
                  && *source == copy.sourced.source_id
                  && *until == 100 + INVALID_TTL
            ));
          } else {
            assert!(ops.is_empty(), "{kind} {reason:?} {exact_id} {via:?}");
          }
        }
      }
    }
  }
}

proptest! {
    #[test]
    fn replacement_winner_independent_of_arrival_order(a in 0..1000u64, b in 0..1000u64) {
        let committed = State::default();
        let low = event(1, 30023, 8, a, vec![tag("d", "synthetic")]);
        let high = event(2, 30023, 8, b, vec![tag("d", "synthetic")]);
        let expected = if a >= b { low.sourced.event.id } else { high.sourced.event.id };
        for order in [[&low, &high], [&high, &low]] {
            let mut batch = Batch::new(&committed);
            for input in order { apply(&mut batch, input, 1000); }
            prop_assert_eq!(index_ops(batch.into_operations()).into_keys().collect::<Vec<_>>(), vec![expected]);
        }
    }

    #[test]
    fn deletion_only_matches_its_signer_in_either_order(author in any::<u8>(), signer in any::<u8>(), at in 0..1000u64) {
        let committed = State::default();
        let post = event(1, 1, author, at, vec![]);
        let deletion = event(2, 5, signer, 400, vec![tag("e", post.sourced.event.id.to_hex())]);
        for order in [[&post, &deletion], [&deletion, &post]] {
            let mut batch = Batch::new(&committed);
            for input in order { apply(&mut batch, input, 1000); }
            prop_assert_eq!(index_ops(batch.into_operations()).is_empty(), author == signer);
        }
    }
}

#[test]
fn applying_and_reversing_denylist_exclusions_uses_current_version() {
  let committed = State::default();
  let post = event(1, 1, 8, 3, vec![]);
  let id = post.sourced.event.id;
  let mut batch = Batch::new(&committed);
  apply(&mut batch, &post, 30);
  batch.apply(
    Input::Deny {
      id,
      judge_version: 6,
    },
    30,
  );
  let ops = batch.into_operations();
  assert!(ops.iter().any(|op| matches!(op, Operation::Meta(MetaOp::Exclusion { id: target, exclusion: Some(e) })
        if *target == id && e.reversible && e.reason == ExclusionReason::Denied && e.judge_version == 6)));
  assert!(index_ops(ops.clone()).is_empty());

  let mut batch = Batch::with_prior(&committed, ops);
  apply(&mut batch, &post, 31);
  assert!(index_ops(batch.into_operations()).contains_key(&id));
}

// Feed the journal operations into the committed view at every selected boundary.
fn commit(state: &mut State, ops: Vec<Operation>) {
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
        let ts = state.id_tombstones.entry((id, signer)).or_default();
        *ts = (*ts).max(created_at);
      }
      Operation::Meta(MetaOp::AddressTombstone {
        address,
        signer,
        created_at,
      }) => {
        let ts = state
          .address_tombstones
          .entry((address, signer))
          .or_default();
        *ts = (*ts).max(created_at);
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
      Operation::Meta(MetaOp::Exclusion {
        id,
        exclusion: Some(exclusion),
      }) => {
        state.exclusions.insert(id, exclusion);
      }
      Operation::Meta(MetaOp::Exclusion {
        id,
        exclusion: None,
      }) => {
        state.exclusions.remove(&id);
      }
      _ => (),
    }
  }
}

#[test]
fn unavailable_newest_wins_in_every_arrival_and_commit_order() {
  let a = event(1, 0, 8, 10, vec![]);
  let b = event(2, 0, 8, 20, vec![]);
  let id_a = a.sourced.event.id;
  let id_b = b.sourced.event.id;
  let address = b.sourced.event.address().unwrap();

  for (deletes, expires, reason) in [
    (tag("e", id_b.to_hex()), false, ExclusionReason::Tombstoned),
    (
      tag("a", address.to_wire()),
      false,
      ExclusionReason::Tombstoned,
    ),
    (
      tag("e", EventId::from_bytes([9; 32]).to_hex()),
      true,
      ExclusionReason::Expired,
    ),
    (tag("e", id_b.to_hex()), true, ExclusionReason::Expired),
  ] {
    let mut b = b.clone();
    if expires {
      b.sourced.event.tags.push(tag("expiration", "40"));
    }
    let deletion = event(3, 5, 8, 30, vec![deletes]);
    for order in [
      [&a, &b, &deletion],
      [&a, &deletion, &b],
      [&b, &a, &deletion],
      [&b, &deletion, &a],
      [&deletion, &a, &b],
      [&deletion, &b, &a],
    ] {
      for boundaries in 0..4 {
        let mut state = State::default();
        let mut batch = Batch::new(&state);
        for (i, input) in order.into_iter().enumerate() {
          apply(&mut batch, input, 40);
          if boundaries & (1 << i) != 0 {
            let ops = batch.into_operations();
            commit(&mut state, ops);
            batch = Batch::new(&state);
          }
        }
        let ops = batch.into_operations();
        commit(&mut state, ops);
        assert!(state.documents.is_empty());
        assert_eq!(
          state.replacements[&address],
          Replacement::from(&b.sourced.event)
        );
        assert_eq!(state.exclusions[&id_a].reason, ExclusionReason::Replaced);
        assert_eq!(state.exclusions[&id_b].reason, reason);
      }
    }
  }
}

#[test]
fn expiry_after_commit_does_not_reopen_an_older_version() {
  let a = event(1, 0, 8, 10, vec![]);
  let b = event(2, 0, 8, 20, vec![tag("expiration", "40")]);
  let mut state = State::default();
  for input in [&b, &a] {
    let mut batch = Batch::new(&state);
    apply(&mut batch, input, 30);
    let ops = batch.into_operations();
    commit(&mut state, ops);
  }
  assert!(state.documents.contains_key(&b.sourced.event.id));
  let mut batch = Batch::new(&state);
  batch.apply(Input::Expire(b.sourced.event.id), 40);
  apply(&mut batch, &a, 40);
  let ops = batch.into_operations();
  commit(&mut state, ops);
  assert!(state.documents.is_empty());
  assert_eq!(
    state.exclusions[&a.sourced.event.id].reason,
    ExclusionReason::Replaced
  );
  assert_eq!(
    state.exclusions[&b.sourced.event.id].reason,
    ExclusionReason::Expired
  );
}
