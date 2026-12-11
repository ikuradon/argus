use std::{
  collections::{BTreeMap, BTreeSet},
  fs,
};

use argus_index::CommitPayload;
use argus_nostr::{Event, Sensitive};
use argus_rules::{IndexOp, MetaOp, Operation};
use serde_json::json;

use super::*;

const PHASES: [&str; 6] = [
  "before_redb",
  "after_redb",
  "before_commit",
  "after_commit",
  "before_current",
  "after_current",
];

#[derive(Clone, Copy)]
enum Change {
  Remove,
  Append,
}

impl Change {
  fn cause(self) -> &'static str {
    match self {
      Self::Remove => "reconcile",
      Self::Append => "position",
    }
  }
}

fn seed(env: &Fixture, ingest: &mut Ingest) -> (Event, CommitPayload) {
  ready(ingest, A);
  let first = Signer::new(7).event(1, env.now - 10, 0, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &first);
  env.has(&first, A);
  ingest.barrier();
  (first, env.snapshot().unwrap().payload)
}

fn crash(phase: &str, change: Change) {
  let env = Fixture::new(1, 10_000, 10_000);
  let mut ingest = env.relay_ingest();
  let (first, before) = seed(&env, &mut ingest);
  let source = Sensitive::new(A.into());
  let appended = Signer::new(7).event(1, first.created_at, 1, vec![]);
  let fixed_now = ingest.advance(1);
  let mut target = before.clone();
  target.batch += 1;
  target.max_seq += 1;
  if matches!(change, Change::Append) {
    target.positions.get_mut(&source).unwrap().live = Some(fixed_now);
  }
  let mut expected = BTreeSet::from([first.id]);
  match change {
    Change::Remove => expected.clear(),
    Change::Append => {
      expected.insert(appended.id);
    }
  }
  if matches!(change, Change::Remove) {
    env.a.relay.delete(&[first.id]);
  }
  let log = ingest.logs().len();
  ingest
    .send(json!({"op": "arm_checkpoint", "phase": phase, "cause": change.cause(), "source": A}));
  match change {
    Change::Remove => {
      narrow_sync(&env, &ingest, first.created_at);
    }
    Change::Append => Relay::publish(&mut env.a.relay.socket(), &appended),
  }
  ingest.logged(log, phase, |f| f["message"] == "test checkpoint");
  ingest.kill();

  let durable = phase != "before_redb";
  let working = matches!(phase, "after_commit" | "before_current" | "after_current");
  let published = phase == "after_current";
  assert_eq!(
    &env.working_payload(),
    if working { &target } else { &before }
  );
  let snapshot = env.snapshot().unwrap();
  assert_eq!(&snapshot.payload, if published { &target } else { &before });
  assert_eq!(
    snapshot.ids(A),
    if published {
      expected.clone()
    } else {
      BTreeSet::from([first.id])
    }
  );
  {
    let db = env.meta();
    let meta = db.read().unwrap();
    let pending = meta.pending_after(before.batch).unwrap();
    assert_eq!(pending.len(), usize::from(durable));
    if let [record] = pending.as_slice() {
      assert_eq!(record.number, target.batch);
      assert_eq!(record.base_seq, before.max_seq);
      let index: Vec<_> = record
        .operations
        .iter()
        .filter_map(|op| match op {
          Operation::Index(i) => Some(i),
          Operation::Meta(_) => None,
        })
        .collect();
      assert_eq!(index.len(), 1);
      match change {
        Change::Remove => {
          assert!(matches!(index[0], IndexOp::Remove(id) if *id == first.id));
          assert!(record.operations.iter().any(|op| matches!(op,
                        Operation::Meta(MetaOp::Removal { id, source: from, removal: Some(r) })
                        if *id == first.id && *from == source && r.checked_at == fixed_now && r.until == fixed_now + 30 * DAY
                    )));
        }
        Change::Append => {
          assert!(
            matches!(index[0], IndexOp::Put(doc) if doc.event.id == appended.id && doc.sources == BTreeSet::from([source.clone()]))
          );
          assert!(record.operations.iter().any(|op| matches!(op,
              Operation::Meta(MetaOp::Position { source: from, position })
              if *from == source && *position == target.positions[&source]
          )));
        }
      }
    }
    let expected_redb = if durable { &target } else { &before };
    assert_eq!(meta.last_batch().unwrap(), expected_redb.batch);
    assert_eq!(
      meta.position(&source).unwrap(),
      expected_redb.positions.get(&source).copied()
    );
    let removal = meta.removal(first.id, &source, fixed_now).unwrap();
    assert_eq!(
      removal.map(|r| r.checked_at),
      (durable && matches!(change, Change::Remove)).then_some(fixed_now)
    );
  }

  // Put the relay in the opposite state after durable commits, and isolate
  // it until writer recovery is observed. A fresh query cannot fix a lost record.
  if durable {
    match change {
      Change::Remove => {
        env.a.relay.import(std::slice::from_ref(&first), true);
        assert!(env.a.relay.ids(&[1]).contains(&first.id));
      }
      Change::Append => {
        env.a.relay.delete(&[appended.id]);
        assert!(!env.a.relay.ids(&[1]).contains(&appended.id));
      }
    }
  }
  env.a.proxy.cut(true);
  let mark = env.a.proxy.mark();
  let mut restarted = env.start(
    &[(A, &env.a, 250_000, 250)],
    json!({"initial_unix_seconds": fixed_now + 1}),
  );
  restarted.logged(0, "writer_ready", |_| true);
  assert_eq!(
    mark,
    env.a.proxy.mark(),
    "startup replay ran on an isolated relay"
  );
  if durable {
    let replayed = env.snapshot().unwrap();
    assert_eq!(replayed.payload, target);
    assert_eq!(replayed.ids(A), expected);
    restarted.kill();
    let db = env.meta();
    let meta = db.read().unwrap();
    assert!(meta.pending_after(before.batch).unwrap().is_empty());
    assert_eq!(
      meta.position(&source).unwrap(),
      Some(target.positions[&source])
    );
    if matches!(change, Change::Remove) {
      assert_eq!(
        meta
          .removal(first.id, &source, fixed_now + 1)
          .unwrap()
          .unwrap()
          .checked_at,
        fixed_now
      );
    }
  } else {
    assert_eq!(env.snapshot().unwrap().payload, before);
    env.a.proxy.cut(false);
    ready(&mut restarted, A);
    assert_eq!(env.snapshot().unwrap().ids(A), expected);
    assert_eq!(env.snapshot().unwrap().payload.max_seq, target.max_seq);
  }
}

#[test]
// C5(f)/C15/C16, §3.2/§3.6: recover the original durable removal without NEG.
fn sigkill_during_reconcile_removal_recovers_atomically() {
  for phase in PHASES {
    crash(phase, Change::Remove);
  }
}

#[test]
// C5(a)/C15/C18/C26(3), §3.2/§3.9: replay the indexed event and exact cursor together.
fn sigkill_during_live_position_commit_recovers_without_skip_or_duplicate() {
  for phase in PHASES {
    crash(phase, Change::Append);
  }
}

// strace -f splits calls when another thread runs during a syscall. Place
// successful calls in completion order and ignore failed or abandoned calls.
fn successful_calls(trace: &str) -> Vec<(&str, String)> {
  let mut pending = BTreeMap::new();
  let mut calls = Vec::new();
  for line in trace.lines() {
    let Some((pid, body)) = line.split_once(char::is_whitespace) else {
      continue;
    };
    let body = body.trim_start();
    let call = if let Some(start) = body.strip_suffix("<unfinished ...>") {
      pending.insert(pid, start);
      continue;
    } else if let Some((_, end)) = body
      .strip_prefix("<... ")
      .and_then(|s| s.split_once(" resumed>"))
    {
      let Some(start) = pending.remove(pid) else {
        continue;
      };
      format!("{start}{end}")
    } else {
      body.to_owned()
    };
    if call.rsplit_once(" = ").is_some_and(|(_, result)| {
      result.trim() == "0"
        || call.starts_with("write(")
          && call.contains("argus prune")
          && result.trim().parse::<usize>().is_ok_and(|n| n > 0)
    }) {
      calls.push((pid, call));
    }
  }
  calls
}

#[test]
// C15/C16, §3.2. The real process fsyncs the removal journal, working index
// and publication in order and prunes only after CURRENT is durable.
fn reconcile_removal_syncs_index_and_current_before_pruning() {
  let env = Fixture::new(1, 10_000, 10_000);
  let trace = env.root().join("reconcile.strace");
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1])],
    Some(json!({})),
    &[],
    Some(&trace),
  );
  let (event, before) = seed(&env, &mut ingest);
  let start = fs::metadata(&trace).unwrap().len() as usize;
  env.a.relay.delete(&[event.id]);
  let run = narrow_sync(&env, &ingest, event.created_at);
  assert_complete(&mut ingest, &run);
  assert_gone(&env, &event);
  ingest.kill();
  let calls = fs::read_to_string(trace).unwrap();
  let calls = successful_calls(&calls[start..]);
  let data = env.data.to_str().unwrap();
  let generation = env.current_generation().unwrap();
  let snapshots = format!("{data}/snapshots");
  let destination = format!("\"{snapshots}/{generation}\"");
  let with_fd = |path: &str| format!("<{path}>");
  let is_sync = |call: &str| call.starts_with("fsync(") || call.starts_with("fdatasync(");
  let is_rename = |call: &str| call.starts_with("rename");
  let mut tail = calls.iter();
  let mut find = |needle: &str, kind: &dyn Fn(&str) -> bool| {
    tail
      .find(|(_, call)| call.contains(needle) && kind(call))
      .unwrap_or_else(|| panic!("{needle} missing in the expected order: {calls:?}"))
  };
  find(&with_fd(&format!("{data}/meta.redb")), &is_sync);
  find(&format!("\"{data}/index/meta.json\""), &is_rename);
  find(&with_fd(&format!("{data}/index")), &is_sync);
  find(&destination, &is_rename);
  find(&with_fd(&snapshots), &is_sync);
  find(&with_fd(&format!("{snapshots}/.CURRENT.tmp")), &is_sync);
  find(&format!("\"{snapshots}/CURRENT\""), &is_rename);
  find(&with_fd(&snapshots), &is_sync);
  let begin = format!("argus prune begin {generation}\\n");
  let end = format!("argus prune end {generation}\\n");
  let (writer, _) = find(&begin, &|call| call.starts_with("write("));
  let mut did_sync = false;
  let mut did_finish = false;
  for (_, call) in tail.filter(|(pid, _)| pid == writer) {
    if call.starts_with("write(") && call.contains(&end) {
      did_finish = true;
      break;
    }
    did_sync |= is_sync(call) && call.contains(&with_fd(&format!("{data}/meta.redb")));
  }
  assert!(
    did_sync && did_finish,
    "the writer must sync redb within the traced prune transaction"
  );
  wait("traced ingest exits and releases redb", || {
    argus_meta::MetaDb::open(env.data.join("meta.redb"))
      .ok()
      .map(|db| {
        assert!(
          db.read()
            .unwrap()
            .pending_after(before.batch)
            .unwrap()
            .is_empty()
        );
      })
  });
}
