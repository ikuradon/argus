use std::{fs, os::unix::fs::PermissionsExt};

use argus_proto::{ReconcileSnapshot, Rejection};

use super::*;

#[test]
// C5(a)/C26(4), §3.6/§3.9: normal CLI with real relay config and no fixture hooks.
fn normal_cli_connects_and_ingests_without_test_control() {
  let env = Fixture::new(1, 10_000, 10_000);
  let _ingest = env.launch(&[(A, &env.a, 1000, 100, &[1])], None, &[], None);
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body)
  });
  env
    .a
    .proxy
    .seen(0, |f| wire::reply_to(f, &live, "EOSE") && f.sent.is_some());
  let event = Signer::new(7).event(1, env.now, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &event);
  env.has(&event, A);
  env.matches_kinds(A, &env.a.relay, &[1], &[]);
}

#[test]
// C16 §3.6: production approval file scope, revalidation, and replay.
// Force a parent preflight split so each child has its own exact cap.
fn approval_is_scoped_rechecks_current_state_and_cannot_be_replayed() {
  let mut env = Fixture::new(2, 10_000, 10_000);
  env.settings("snapshot_retention_seconds = 0");
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.start(&[(A, &env.a, 1000, 100), (B, b, 1000, 100)], json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  let left = env.now - 10;
  let right = left + 1;
  let l = gap_set(&env, left, 20);
  let live = env.a.proxy.seen(0, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body) && f.sent.is_some()
  });
  let mut receipts = Vec::new();
  for event in &l[2..4] {
    Relay::publish(&mut env.a.relay.socket(), event);
    env.has(event, A);
    receipts.push(env.a.proxy.seen(0, |f| {
      wire::reply_to(f, &live, "EVENT") && f.body[2]["id"] == json!(event.id) && f.sent.is_some()
    }));
  }
  let r = gap_set(&env, right, 1001);
  let a_all = ids(&l).union(&ids(&r)).copied().collect::<BTreeSet<_>>();
  env.a.relay.import(&l, true);
  env.a.relay.import(&r, true);
  let seed = ingest.sync(A, left, right);
  assert_complete(&mut ingest, &seed);
  assert_eq!(env.snapshot().unwrap().ids(A), a_all);
  let removed = l[..11].iter().map(|e| e.id).collect::<Vec<_>>();
  // A second source is already holding one pending candidate.
  Relay::publish(&mut b.relay.socket(), &l[4]);
  env.has(&l[4], B);
  env.a.relay.delete(&removed);
  let right_removed = ids(&r[..11]);
  env
    .a
    .relay
    .delete(&right_removed.iter().copied().collect::<Vec<_>>());
  let mark = env.a.proxy.mark();
  let parent = env
    .a
    .proxy
    .hold(Request, move |f| note_window(f, "COUNT", left, right));
  let run = ingest.sync(A, left, right);
  let count = env.a.proxy.seen(mark, |f| {
    f.action == "held" && note_window(&f.body, "COUNT", left, right)
  });
  env.a.proxy.fault_reply(
    &count,
    "COUNT",
    Action::Replace(|f| json!(["COUNT",f[1],{"count":f[2]["count"],"limited":true}])),
  );
  drop(parent);
  assert_eq!(ingest.finished(&run)["outcome"], "approval_required");
  ingest.logged(0, "removal_deferred", |f| {
    f["run"] == run
      && f["since"] == left
      && f["until"] == left
      && f["ceiling"] == 10
      && f["candidates"] == 11
  });
  let before = a_all
    .difference(&right_removed)
    .copied()
    .collect::<BTreeSet<_>>();
  assert_eq!(env.snapshot().unwrap().ids(A), before);

  // Three independent reasons to reject stale candidates in the deferred set.
  let log = ingest.logs().len();
  ingest.advance(1);
  env.a.proxy.replay(&receipts[0]);
  ingest.logged(log, "live_receipt_committed", |f| f["source"] == A);
  env.a.relay.delete(&[l[2].id]);
  env.a.proxy.drop_live(true);
  env.a.relay.import(std::slice::from_ref(&l[0]), true);
  assert!(env.a.relay.ids(&[1]).contains(&l[0].id)); // visible only on recheck
  let seq = env.snapshot().unwrap().seq(l[1].id);
  Relay::publish(&mut b.relay.socket(), &l[1]); // seq changed on B
  env.has(&l[1], B);
  assert!(env.snapshot().unwrap().seq(l[1].id) > seq);

  let baseline = ingest.logged(0, "reconcile_started", |f| f["run"] == run)["basis_generation"]
    .as_u64()
    .unwrap();
  wait("approval baseline directory retired", || {
    env.generation(baseline).is_none().then_some(())
  });

  for (source, since, until, ids) in [
    (B, left, left, removed.clone()),
    (A, right, right, removed.clone()),
    (
      A,
      left,
      left,
      removed.iter().copied().chain([r[11].id]).collect(),
    ),
  ] {
    let log = ingest.logs().len();
    env.approve(&run, source, since, until, &ids);
    ingest.logged(log, "approval_rejected", |f| f["run"] == run);
    assert_eq!(env.snapshot().unwrap().ids(A), before);
  }
  let mark = env.a.proxy.mark();
  env.approve(&run, A, left, left, &removed);
  ingest.logged(0, "approval_applied", |f| f["run"] == run);
  let checked = env.a.proxy.seen(mark, |f| {
    f.direction == Request && id_query_has(&f.body, l[0].id) && f.sent.is_some()
  });
  env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &checked, "EOSE") && f.sent.is_some()
  });
  let approved = before
    .difference(&ids(&l[3..11]))
    .copied()
    .collect::<BTreeSet<_>>();
  assert_eq!(env.snapshot().unwrap().ids(A), approved);
  assert_eq!(
    env.snapshot().unwrap().ids(B),
    ids(&[l[1].clone(), l[4].clone()])
  );

  // Replay an already consumed approval after new evidence arrives.
  env.a.proxy.drop_live(false);
  ingest.advance(1);
  env.a.proxy.replay(&receipts[1]);
  env.has(&l[3], A);
  env.a.relay.delete(&[l[3].id]);
  let log = ingest.logs().len();
  env.approve(&run, A, left, left, &removed);
  ingest.logged(log, "approval_rejected", |f| f["run"] == run);
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    approved
      .union(&BTreeSet::from([l[3].id]))
      .copied()
      .collect()
  );
}

#[test]
// C16/§3.6: unreadable approval leaves an entire window intact until the
// ordinary, non-root ingest account can read a corrected approval.
fn approvals_respect_service_uid_permissions() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let uid = std::process::Command::new("id").arg("-u").output().unwrap();
  assert_ne!(String::from_utf8(uid.stdout).unwrap().trim(), "0");
  let t = env.now - 1;
  let events = gap_set(&env, t, 11);
  let ids = ids(&events);
  let absent = ids.iter().copied().collect::<Vec<_>>();
  env.a.relay.import(&events, true);
  let run = narrow_sync(&env, &ingest, t);
  assert_complete(&mut ingest, &run);
  env.a.relay.delete(&absent);
  let run = narrow_sync(&env, &ingest, t);
  assert_eq!(ingest.finished(&run)["outcome"], "approval_required");

  let gate = ingest.send(json!({"op":"hold_approvals"}));
  assert_eq!(gate["held"], true);
  let dir = env.data.join("reconcile-approvals");
  env.approve(&run, A, t, t, &absent);
  let path = dir.join(format!("{}.json", run.as_u64().unwrap()));
  fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
  fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
  ingest.send(json!({"op":"release_approvals"}));
  ingest.logged(0, "approval_unreadable", |f| f["run"] == run);
  assert_eq!(env.snapshot().unwrap().ids(A), ids);

  fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
  ingest.send(json!({"op":"poll_approvals"}));
  ingest.logged(0, "approval_applied", |f| f["run"] == run);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C16 §3.6: the admission path, including restart, uses the 30-day boundary
// and source-specific record for an old acquisition and an old spool file.
fn old_fetch_and_spool_fence_expires_after_thirty_days_across_restart() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  let t = env.now - 10;
  let event = Signer::new(7).event(1, t, 0, vec![]);
  let fresh = Signer::new(7).event(1, t, 1, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &fresh);
  env.has(&fresh, A);
  let acquired = ingest.advance(0);
  env.a.relay.import(std::slice::from_ref(&event), true);
  env.a.proxy.drop_live(true);
  // This starts the ordinary ids fetch on the acquisition side of the
  // boundary and pauses its delivery to the writer, not the scheduler.
  let wire = env.a.proxy.mark();
  let fetch = ingest.send(json!({"op":"fetch_held","source":A,"ids":[event.id]}));
  env.a.proxy.seen(wire, |f| {
    f.direction == Request && id_query_has(&f.body, event.id) && f.sent.is_some()
  });
  ingest.logged(0, "acquisition_held", |f| {
    f["ticket"] == fetch["ticket"] && f["acquired_at"] == acquired
  });

  consume(&env, &[env.sourced(&event, A, acquired)]);
  env.has(&event, A);
  let checked = ingest.advance(1);
  env.a.relay.delete(&[event.id, fresh.id]);
  let run = narrow_sync(&env, &ingest, t);
  assert_complete(&mut ingest, &run);
  assert_gone(&env, &event);
  let result = ingest.send(json!({"op":"release_acquisition","ticket":fetch["ticket"]}));
  assert_eq!(result["ok"], true);
  ingest.logged(0, "acquisition_consumed", |f| {
    f["ticket"] == fetch["ticket"]
  });
  assert_gone(&env, &event);
  ingest.kill();
  let source = Sensitive::new(A.into());
  {
    let db = env.meta();
    let meta = db.read().unwrap();
    let removal = meta.removal(event.id, &source, checked).unwrap().unwrap();
    assert_eq!(removal.checked_at, checked);
    assert_eq!(removal.until, checked + 30 * DAY);
  }

  env.a.proxy.cut(true);
  let mut ingest = env.start(
    &[(A, &env.a, 1000, 100), (B, b, 1000, 100)],
    json!({"initial_unix_seconds":checked+30*DAY-1}),
  );
  ingest.logged(0, "writer_ready", |_| true);
  ready(&mut ingest, B);
  Relay::publish(&mut b.relay.socket(), &event);
  env.has(&event, B);
  let mut delayed = env.sourced(&event, A, acquired);
  delayed.received_at = checked + 30 * DAY - 1; // its acquisition is still older than the removal
  consume(&env, std::slice::from_ref(&delayed));
  consume(&env, &[env.sourced(&event, A, acquired)]);
  assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::new());
  assert_eq!(env.snapshot().unwrap().ids(B), BTreeSet::from([event.id]));
  env.a.proxy.drop_live(false);
  let wire = env.a.proxy.mark();
  env.a.proxy.cut(false);
  env.a.proxy.seen(wire, |f| {
    is(f, "REQ", Request) && f.body[2]["limit"] == 0 && includes_notes(&f.body) && f.sent.is_some()
  });
  Relay::publish(&mut env.a.relay.socket(), &fresh);
  env.has(&fresh, A);
  assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::from([fresh.id]));
  assert_eq!(ingest.advance(1), checked + 30 * DAY);
  // Finish the writer's previous clock tick before creating the next spool.
  ingest.barrier();
  consume(&env, &[env.sourced(&event, A, acquired)]);
  env.has(&event, A);
  assert_eq!(env.snapshot().unwrap().ids(B), BTreeSet::from([event.id]));
}

fn consume(env: &Fixture, records: &[argus_proto::SourcedEvent]) {
  let spool = env.spool(records);
  wait("published spool acknowledged", || {
    (!spool.exists()).then_some(())
  });
}

fn read_basis(ingest: &Ingest, source: &str, lo: u64, hi: u64, kind: u16) -> ReconcileSnapshot {
  let reply =
    ingest.send(json!({"op":"snapshot","source":source,"since":lo,"until":hi,"kind":kind}));
  serde_json::from_value(reply["snapshot"].clone()).unwrap()
}

#[test]
// C5(b)/C16/C26(4), §3.6/§3.9: the actual writer Snapshot reply is read back
// against the named commit, including kind-specific membership and exclusions.
fn panoptes_basis_contains_source_position_windows_exclusions_and_kind5_originals() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1]), (B, b, 1000, 100, &[0])],
    Some(json!({})),
    &[],
    None,
  );
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  let lo = env.now - 20;
  let hi = lo + 2;
  let allowed = Signer::new(7);
  let rejected = Signer::new(8);
  let window_notes = [
    allowed.event(1, lo, 1, vec![]),
    allowed.event(1, hi, 2, vec![]),
  ];
  let outside = allowed.event(1, hi + 1, 3, vec![]);
  let other_kind = allowed.event(0, lo, 4, vec![]);
  let b_only = allowed.event(0, hi, 5, vec![]);
  let denied = rejected.event(1, hi, 6, vec![]);
  let deletion = allowed.event(
    5,
    hi,
    7,
    vec![vec![
      "e".into(),
      allowed.event(1, lo, 8, vec![]).id.to_hex(),
    ]],
  );
  env.deny(&[denied.pubkey]);
  ingest.advance(1);
  ingest.logged(0, "denylist_reloaded", |_| true);
  env.a.relay.import(
    &[
      window_notes[0].clone(),
      window_notes[1].clone(),
      outside.clone(),
      other_kind,
      denied.clone(),
      deletion.clone(),
    ],
    true,
  );
  b.relay
    .import(&[window_notes[0].clone(), b_only.clone()], true);
  let a_run = ingest.sync(A, lo, hi + 1);
  let b_run = ingest.sync(B, lo, hi + 1);
  assert_complete(&mut ingest, &a_run);
  assert_complete(&mut ingest, &b_run);
  let anchor = allowed.event(1, lo - 1, 9, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &anchor);
  env.has(&anchor, A);
  let latest = Signer::new(9).event(0, hi + 1, 10, vec![]);
  Relay::publish(&mut b.relay.socket(), &latest);
  env.has(&latest, B);
  ingest.barrier();
  env.matches_kinds(A, &env.a.relay, &[1], &[denied.id]);
  env.matches_kinds(B, &b.relay, &[0], &[]);
  for (source, kind, expected) in [
    (
      A,
      1,
      window_notes
        .iter()
        .map(|e| (e.created_at, e.id))
        .collect::<BTreeSet<_>>(),
    ),
    (B, 0, BTreeSet::from([(hi, b_only.id)])),
    (A, 5, BTreeSet::from([(hi, deletion.id)])),
    (B, 5, BTreeSet::new()),
  ] {
    let reply = read_basis(&ingest, source, lo, hi, kind);
    let published = env.generation(reply.basis.generation).unwrap();
    let source_id = Sensitive::new(source.into());
    assert_eq!(
      reply.basis.position,
      published.payload.positions[&source_id]
    );
    assert!(reply.basis.position.live.is_some());
    assert_eq!(
      reply.items.iter().copied().collect::<BTreeSet<_>>(),
      expected
    );
    assert_eq!(reply.items.len(), expected.len());
    if source == A && kind == 1 {
      assert_eq!(reply.exclusions.len(), 1);
      assert_eq!(reply.exclusions[0].0, denied.id);
      assert_eq!(reply.exclusions[0].1.reason, ExclusionReason::Denied);
      assert!(reply.exclusions[0].1.reversible && reply.exclusions[0].1.judge_version > 0);
    } else {
      assert!(reply.exclusions.is_empty());
    }
  }
  assert_gone(&env, &deletion);
}

#[test]
// C5(c)/C21/C16 §3.6/§3.9: an allowed author and the real CLI rebuild
// cannot transiently publish the victim before taking the full kind 5 history.
fn allowed_kind5_bootstrap_fences_first_publication_and_cli_meta_loss_rebuild() {
  for rebuild in [false, true] {
    let mut env = Fixture::new(2, 10_000, 10_000);
    env.settings("snapshot_retention_seconds = 3600");
    let b = env.b.as_ref().unwrap();
    let signer = Signer::new(7);
    let target = signer.event(1, env.now - 5, 0, vec![]);
    let survivor = signer.event(1, env.now - 5, 1, vec![]);
    let control = signer.event(
      5,
      env.now - 60 * DAY,
      2,
      vec![vec!["e".into(), target.id.to_hex()]],
    );
    if rebuild {
      // Build a genuine existing store using the ordinary spool path, then lose redb.
      let initial = env.start(&[], json!({}));
      consume(&env, &[env.sourced(&survivor, A, env.now)]);
      initial.kill();
      fs::remove_file(env.data.join("meta.redb")).unwrap();
    }
    env
      .a
      .relay
      .import(&[target.clone(), survivor.clone()], true);
    b.relay.import(std::slice::from_ref(&control), true);
    let gate = b.proxy.hold(Response, move |f| {
      f[0] == "EVENT" && f[2]["id"] == json!(control.id)
    });
    let start_gen = env.snapshot().map_or(0, |s| s.payload.batch);
    let sources = [
      (A, &env.a, 1000, 100, &[1][..]),
      (B, b, 1000, 100, &[1][..]),
    ];
    let mut ingest = if rebuild {
      env.launch(&sources, None, &["--accept-meta-loss"], None)
    } else {
      env.launch(&sources, Some(json!({})), &[], None)
    };
    b.proxy
      .seen(0, |f| f.action == "held" && is(f, "EVENT", Response));
    assert!(
      !env
        .a
        .proxy
        .frames()
        .iter()
        .any(|f| f.direction == Request && id_query_has(&f.body, target.id))
    );
    if let Some(s) = env.snapshot() {
      assert!(s.document(target.id).is_none());
    }
    drop(gate);
    if !rebuild {
      ready(&mut ingest, A);
      ready(&mut ingest, B);
    }
    // Require a real post/bootstrap round on A and a new publication.
    env.a.proxy.seen(0, |f| {
      is(f, "NEG-OPEN", Request) && includes_notes(&f.body) && f.sent.is_some()
    });
    let published = wait("rebuild published actual posts", || {
      let s = env.snapshot()?;
      (s.payload.batch > start_gen && s.document(survivor.id).is_some()).then_some(s)
    });
    for version in (start_gen + 1)..=published.payload.batch {
      let s = env
        .generation(version)
        .expect("published generation retained");
      assert!(s.document(target.id).is_none());
    }
    env.matches_kinds(A, &env.a.relay, &[1], &[target.id]);
    ingest.kill();
    let db = env.meta();
    assert!(!kind5_sources(&db.read().unwrap(), control.id).is_empty());
  }
}

#[test]
// C5(b)/C16 §3.6. Same ID from a different source must bypass either invalid
// reason; after seven days the bad source must really be queried again.
// Only the exact-ID reply with a bad signature records the 7-day row. A
// stored copy that fails the ID check records nothing under the ID it claims,
// so every pass asks for it again (and still completes). Once B's valid copy is
// indexed, A, which lists the ID, is one of its sources like any source that
// lists an indexed ID (docs/history/invalid-rule.md, "A relay copy that never hashes to
// its ID"); with a bad signature A stays out until its row expires.
fn invalid_id_and_signature_have_source_specific_seven_day_wire_retry() {
  for rejection in [Rejection::Id, Rejection::Signature] {
    let env = Fixture::new(2, 10_000, 10_000);
    let b = env.b.as_ref().unwrap();
    let event = Signer::new(7).event(1, env.now - 5, 0, vec![]);
    let mut invalid = event.clone();
    if rejection == Rejection::Id {
      invalid.content = Sensitive::new("changed after signing".into());
    } else {
      invalid.sig = Signature::from_bytes([0; 64]);
    }
    env.a.relay.import(&[invalid], false);
    let base = env.now;
    let mut ingest = env.start(
      &[(A, &env.a, 1000, 100)],
      json!({"initial_unix_seconds":base}),
    );
    ready(&mut ingest, A);
    let wire = env.a.proxy.mark();
    let run = narrow_sync(&env, &ingest, event.created_at);
    assert_complete(&mut ingest, &run);
    assert_eq!(
      env.a.proxy.frames()[wire..]
        .iter()
        .any(|f| f.direction == Request && id_query_has(&f.body, event.id)),
      rejection == Rejection::Id
    );
    assert_gone(&env, &event);
    ingest.kill();
    {
      let db = env.meta();
      let meta = db.read().unwrap();
      let entry = meta
        .invalid(event.id, &Sensitive::new(A.into()), base)
        .unwrap();
      assert!(meta.exclusion(event.id).unwrap().is_none());
      if rejection == Rejection::Id {
        assert_eq!(entry, None);
      } else {
        let entry = entry.unwrap();
        assert_eq!(entry.reason, rejection);
        assert!(entry.judge_version > 0);
        assert_eq!(entry.until, base + 7 * DAY);
      }
    }
    if rejection == Rejection::Id {
      b.relay.import(std::slice::from_ref(&event), true);
      let mut ingest = env.start(
        &[(A, &env.a, 1000, 100), (B, b, 1000, 100)],
        json!({"initial_unix_seconds":base}),
      );
      ready(&mut ingest, A);
      ready(&mut ingest, B);
      env.has(&event, B);
      assert_eq!(env.snapshot().unwrap().ids(B), BTreeSet::from([event.id]));
      let doc = env.snapshot().unwrap().document(event.id).unwrap();
      assert_eq!(
        doc.event.content, event.content,
        "B's valid copy is indexed"
      );
      // A pass of A over the window: A lists the ID and has no row, so the indexed
      // original counts for A as well.
      let wire = env.a.proxy.mark();
      let run = narrow_sync(&env, &ingest, event.created_at);
      assert_complete(&mut ingest, &run);
      assert!(
        !env.a.proxy.frames()[wire..]
          .iter()
          .any(|f| f.direction == Request && id_query_has(&f.body, event.id)),
        "A's ID-bad copy is not fetched once the ID is indexed"
      );
      assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::from([event.id]));
      continue;
    }
    let mut ingest = env.start(
      &[(A, &env.a, 1000, 100)],
      json!({"initial_unix_seconds":base+7*DAY-1}),
    );
    ready(&mut ingest, A);
    let wire = env.a.proxy.mark();
    let run = narrow_sync(&env, &ingest, event.created_at);
    assert_complete(&mut ingest, &run);
    assert!(
      !env.a.proxy.frames()[wire..]
        .iter()
        .any(|f| f.direction == Request && id_query_has(&f.body, event.id))
    );
    ingest.advance(1);
    let run = narrow_sync(&env, &ingest, event.created_at);
    assert_complete(&mut ingest, &run);
    env.a.proxy.seen(wire, |f| {
      f.direction == Request && id_query_has(&f.body, event.id) && f.sent.is_some()
    });
    assert_gone(&env, &event);
    ingest.kill();
    b.relay.import(std::slice::from_ref(&event), true);
    let wire = b.proxy.mark();
    let mut ingest = env.start(
      &[(A, &env.a, 1000, 100), (B, b, 1000, 100)],
      json!({"initial_unix_seconds":base+7*DAY}),
    );
    ready(&mut ingest, B);
    b.proxy.seen(wire, |f| {
      f.direction == Request && id_query_has(&f.body, event.id) && f.sent.is_some()
    });
    env.has(&event, B);
    assert_eq!(env.snapshot().unwrap().ids(A), BTreeSet::new());
    assert_eq!(env.snapshot().unwrap().ids(B), BTreeSet::from([event.id]));
  }
}

#[test]
fn relay_backfill_uses_neg_and_spool_with_inclusive_bounds() {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  env.a.proxy.drop_live(true);
  let signer = Signer::new(7);
  let since = env.now - 45 * DAY;
  let until = since + 1;
  let first = signer.event(1, since, 0, vec![]);
  let last = signer.event(1, until, 1, vec![]);
  let below = signer.event(1, since - 1, 2, vec![]);
  let above = signer.event(1, until + 1, 3, vec![]);
  env.a.relay.import(
    &[first.clone(), last.clone(), below.clone(), above.clone()],
    true,
  );
  let mark = env.a.proxy.mark();
  let backfill = ingest.backfill(A, since, until);
  assert!(
    backfill.status.success(),
    "{}",
    String::from_utf8_lossy(&backfill.stdout)
  );
  env.a.proxy.seen(mark, |f| {
    note_window(&f.body, "NEG-OPEN", since, until) && f.sent.is_some()
  });
  for event in [&first, &last] {
    env.a.proxy.seen(mark, |f| {
      f.direction == Request && id_query_has(&f.body, event.id) && f.sent.is_some()
    });
    env.has(event, A);
  }
  assert_gone(&env, &below);
  assert_gone(&env, &above);
  assert_eq!(env.snapshot().unwrap().ids(A), ids(&[first, last]));
}
