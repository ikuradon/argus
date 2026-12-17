use std::{
  collections::{BTreeSet, HashMap, HashSet},
  fs::{self, File},
  io::{BufRead, BufReader, BufWriter, Write},
  os::unix::net::UnixDatagram,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argus_artemis::SourceMessage;
use argus_index::{CommitPayload, Fields};
use argus_meta::MetaDb;
use argus_nostr::{DEFAULT_INPUT_BYTES, Event, EventId, IdForm, Pubkey, Sensitive, Signature};
use argus_obs::Config;
use argus_panoptes::{Recovery, current};
use argus_proto::{
  ExclusionReason, SourceAction, SourceControl, SourceId, SourcePosition, SourcedEvent,
  SpoolPosition, Version, Via,
};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::json;
use tantivy::{
  DocAddress, Searcher, Term, collector::DocSetCollector, query::TermQuery,
  schema::IndexRecordOption,
};
use tempfile::TempDir;

struct Env {
  _dir: TempDir,
  data: PathBuf,
  config: PathBuf,
  backup: PathBuf,
  spool: PathBuf,
}

impl Env {
  fn new(settings: &str) -> Self {
    let dir = tempfile::Builder::new()
      .prefix("argus-s2a-")
      .tempdir()
      .unwrap();
    let data = dir.path().join("data");
    let backup = dir.path().join("backup");
    let config = dir.path().join("argus.toml");
    let spool = data.join("spool");
    fs::create_dir_all(&spool).unwrap();
    fs::write(
      &config,
      format!(
        "data_dir = {:?}\nbackup_dir = {:?}\n{settings}\n",
        data.to_str().unwrap(),
        backup.to_str().unwrap()
      ),
    )
    .unwrap();
    let env = Self {
      _dir: dir,
      data,
      config,
      backup,
      spool,
    };
    env.deny(&[]);
    env
  }

  fn deny(&self, keys: &[Pubkey]) {
    let stage = self.data.join(".denylist");
    fs::write(
      &stage,
      serde_json::to_vec(&json!({"source": "test", "pubkeys": keys})).unwrap(),
    )
    .unwrap();
    fs::rename(stage, self.data.join("denylist.json")).unwrap();
  }

  fn command(&self) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_argus"));
    command.arg("--config").arg(&self.config);
    for name in [
      "ARGUS_DATA_DIR",
      "ARGUS_DENYLIST",
      "ARGUS_ARTEMIS_CAPACITY",
      "ARGUS_PANOPTES_CAPACITY",
      "ARGUS_TEST_PAUSE",
    ] {
      command.env_remove(name);
    }
    command
  }

  fn run(&self, args: &[&str]) {
    let output = self.command().args(args).output().unwrap();
    assert!(
      output.status.success(),
      "process exit {:?}: {}{}",
      output.status.code(),
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
  }

  fn expect_safe(&self) {
    let status = self
      .command()
      .args(["ingest", "--once"])
      .stdout(Stdio::null())
      .status()
      .unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(self.metrics().contains("argus_ingest_safe_mode 1\n"));
    assert!(self.data.join("SAFE_MODE").is_file());
  }

  fn write_input(&self, events: &[Event]) -> PathBuf {
    let path = self._dir.path().join("input.jsonl");
    let mut file = BufWriter::new(File::create(&path).unwrap());
    for event in events {
      serde_json::to_writer(&mut file, event).unwrap();
      file.write_all(b"\n").unwrap();
    }
    file.flush().unwrap();
    path
  }

  fn ingest(&self) {
    self.run(&["ingest", "--once"]);
  }

  fn enter(&self, source: &str, file: &str, events: &[Event]) -> PathBuf {
    let path = self.spool.join(file);
    let mut out = BufWriter::new(File::create(&path).unwrap());
    for event in events {
      serde_json::to_writer(&mut out, &sourced(event.clone(), source)).unwrap();
      out.write_all(b"\n").unwrap();
    }
    out.flush().unwrap();
    path
  }

  fn spool_files(&self) -> usize {
    fs::read_dir(&self.spool)
      .unwrap()
      .filter(|entry| entry.as_ref().unwrap().file_name() != "backfill.prom")
      .count()
  }

  fn current(&self) -> u64 {
    current(&self.data.join("snapshots")).unwrap().unwrap()
  }

  fn snapshot(&self) -> (CommitPayload, Searcher) {
    let dir = self.data.join("snapshots").join(self.current().to_string());
    snapshot(&dir)
  }

  /// The compressed file of the one export generation (its manifest is beside it).
  fn export(&self) -> PathBuf {
    let paths: Vec<_> = fs::read_dir(&self.backup)
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    paths
      .into_iter()
      .find(|path| path.to_str().unwrap().ends_with(".jsonl.zst"))
      .unwrap()
  }

  fn meta(&self) -> MetaDb {
    MetaDb::open(self.data.join("meta.redb")).unwrap()
  }

  fn metrics(&self) -> String {
    fs::read_to_string(self.data.join("ingest.prom")).unwrap()
  }
}

fn snapshot(dir: &Path) -> (CommitPayload, Searcher) {
  let index = Fields::default().open_snapshot(dir).unwrap();
  let payload = CommitPayload::read(&index).unwrap();
  let reader = index
    .reader_builder()
    .reload_policy(tantivy::ReloadPolicy::Manual)
    .try_into()
    .map(|reader: tantivy::IndexReader| reader.searcher())
    .unwrap();
  (payload, reader)
}

/// Whether `source` holds the kind 5 event `event` (schema 2 keeps its ID per source, `k5_seen`).
fn holds_kind5(meta: &MetaDb, source: &str, event: &Event) -> bool {
  meta
    .read()
    .unwrap()
    .kind5(&Sensitive::new(source.into()), event.created_at, event.id)
    .unwrap()
    .is_some()
}

fn seconds() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap()
    .as_secs()
}

fn fixture(author: u8, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
  let secp = Secp256k1::new();
  let key = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([author; 32]).unwrap());
  let mut event = Event {
    id: EventId::from_bytes([0; 32]),
    pubkey: Pubkey::from_bytes(key.x_only_public_key().0.serialize()),
    created_at,
    kind,
    tags,
    content: Sensitive::new("synthetic fixture".into()),
    sig: Signature::from_bytes([0; 64]),
  };
  event.id = event.compute_id_with(IdForm::Tao);
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &key)
      .to_byte_array(),
  );
  event
}

fn sourced(event: Event, source: &str) -> SourcedEvent {
  SourcedEvent {
    version: Version,
    event,
    source_id: Sensitive::new(source.into()),
    received_at: seconds(),
    acquisition_started_at: None,
    via: Via::Live,
    exact_id: false,
  }
}

fn locate(searcher: &Searcher, event: &Event) -> Option<DocAddress> {
  let query = TermQuery::new(
    Term::from_field_bytes(Fields::default().id, event.id.as_bytes()),
    IndexRecordOption::Basic,
  );
  let docs = searcher.search(&query, &DocSetCollector).unwrap();
  assert!(docs.len() <= 1);
  docs.into_iter().next()
}

fn seq(searcher: &Searcher, address: DocAddress, field: &str) -> u64 {
  searcher
    .segment_reader(address.segment_ord)
    .fast_fields()
    .u64(field)
    .unwrap()
    .first(address.doc_id)
    .unwrap()
}

fn wait_until(mut ready: impl FnMut() -> bool) {
  let started = Instant::now();
  while !ready() {
    assert!(
      started.elapsed() < Duration::from_secs(20),
      "timed out waiting for ingest"
    );
    thread::sleep(Duration::from_millis(10));
  }
}

struct Process(Child);

impl Drop for Process {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

#[cfg(debug_assertions)]
fn pause_at(env: &Env, phase: &str, args: &[&str]) -> Process {
  let log = env._dir.path().join("checkpoint.log");
  let mut child = Process(
    env
      .command()
      .args(args)
      .env("ARGUS_TEST_PAUSE", phase)
      .stdout(Stdio::from(File::create(&log).unwrap()))
      .spawn()
      .unwrap(),
  );
  wait_until(|| {
    let contents = fs::read_to_string(&log).unwrap();
    assert!(
      child.0.try_wait().unwrap().is_none(),
      "unexpected exit: {contents}"
    );
    contents.lines().any(|line| {
      serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|value| value["fields"]["phase"] == phase)
    })
  });
  child
}

#[cfg(debug_assertions)]
fn kill_paused(mut child: Process) {
  use std::os::unix::process::ExitStatusExt;
  child.0.kill().unwrap();
  assert_eq!(child.0.wait().unwrap().signal(), Some(9));
}

#[cfg(debug_assertions)]
fn kill_at(env: &Env, phase: &str, args: &[&str]) {
  kill_paused(pause_at(env, phase, args));
}

#[test]
#[cfg(debug_assertions)]
fn kill9_journal_commit_and_publication() {
  for phase in [
    "before_redb",
    "after_redb",
    "before_commit",
    "after_commit",
    "before_current",
    "after_current",
  ] {
    let env = Env::new("");
    let deleted = fixture(1, 1, 1, vec![]);
    let old_profile = fixture(1, 0, 1, vec![]);
    env.enter(
      "backfill",
      "initial.jsonl",
      &[deleted.clone(), old_profile.clone()],
    );
    env.ingest();
    let (before, old_snapshot) = env.snapshot();
    let kind5 = fixture(1, 5, 2, vec![vec!["e".into(), deleted.id.to_hex()]]);
    let newest = fixture(1, 0, 2, vec![]);
    let added = fixture(2, 1, 2, vec![]);
    let file = env.enter(
      "backfill",
      "delta.jsonl",
      &[kind5.clone(), newest.clone(), added.clone()],
    );
    kill_at(&env, phase, &["ingest", "--once"]);

    let working = tantivy::Index::open_in_dir(env.data.join("index")).unwrap();
    let committed = CommitPayload::read(&working).unwrap();
    let index_was_committed = matches!(phase, "after_commit" | "before_current" | "after_current");
    assert_eq!(
      committed.batch,
      before.batch + u64::from(index_was_committed)
    );
    assert_eq!(
      env.current(),
      before.batch + u64::from(phase == "after_current")
    );
    let journal = env
      .meta()
      .read()
      .unwrap()
      .pending_after(before.batch)
      .unwrap();
    assert_eq!(journal.len(), usize::from(phase != "before_redb"));
    assert!(file.exists());
    if phase != "before_redb" {
      // Replay the durable record or publish the committed index with
      // no source input available.
      fs::remove_file(&file).unwrap();
    }
    env.ingest();
    assert!(!file.exists());
    let (after, current) = env.snapshot();
    assert_eq!(after.batch, before.batch + 1);
    assert_eq!(after.max_seq, before.max_seq + 4);
    assert_eq!(current.num_docs(), 2);
    assert!(locate(&current, &newest).is_some());
    assert!(locate(&current, &added).is_some());
    assert!(locate(&current, &deleted).is_none());
    assert!(locate(&current, &old_profile).is_none());
    assert_eq!(old_snapshot.num_docs(), 2);
    let meta = env.meta();
    assert!(meta.read().unwrap().pending_after(0).unwrap().is_empty());
    // Schema 2 (P11): the kind 5 ID of its source and its tombstone, with the cutoff.
    assert!(holds_kind5(&meta, "backfill", &kind5));
    assert_eq!(
      meta
        .read()
        .unwrap()
        .id_tombstone(deleted.id, kind5.pubkey)
        .unwrap(),
      Some(kind5.created_at)
    );
    drop(meta);

    env.enter(
      "backfill",
      "late.jsonl",
      &[deleted.clone(), old_profile.clone()],
    );
    env.ingest();
    let (again, searcher) = env.snapshot();
    assert_eq!(again.max_seq, after.max_seq);
    assert_eq!(searcher.num_docs(), 2);
    assert!(locate(&searcher, &deleted).is_none());
    assert!(locate(&searcher, &old_profile).is_none());
    eprintln!("SIGKILL {phase}: recovered batch and sequence");
  }
}

#[test]
#[cfg(debug_assertions)]
fn kill9_spool_resumes_at_committed_byte_offset() {
  let env = Env::new("spool_batch_events = 2");
  env.ingest();
  let events: Vec<_> = (1..=5).map(|n| fixture(1, 1, n, vec![])).collect();
  let file = env.enter("backfill", "partial.jsonl", &events);
  kill_at(&env, "after_current", &["ingest", "--once"]);
  let (before, searcher) = env.snapshot();
  let position = before.spool.values().next().unwrap();
  assert!(!position.complete);
  assert!(position.offset > 0 && position.offset < file.metadata().unwrap().len());
  assert_eq!(searcher.num_docs(), 2);
  assert!(file.exists());
  env.ingest();
  let (after, searcher) = env.snapshot();
  assert_eq!(after.batch, before.batch + 2);
  assert_eq!(after.max_seq, 5);
  assert_eq!(searcher.num_docs(), 5);
  assert!(!env.metrics().contains("result=\"duplicate\""));
  assert!(!file.exists());
}

#[test]
#[cfg(debug_assertions)]
fn kill9_backfill_does_not_publish_partial_file() {
  let env = Env::new("");
  let events: Vec<_> = (1..=131)
    .map(|n| {
      fixture(
        1,
        match n {
          1 | 70 => 4,
          2 | 71 => 5,
          _ => 1,
        },
        n,
        vec![],
      )
    })
    .collect();
  let input = env.write_input(&events);
  let args = ["backfill", input.to_str().unwrap()];
  let active = pause_at(&env, "backfill_writing", &args);
  let staging = spool_paths(&env, "tmp");
  assert_eq!(staging.len(), 1);
  let kinds = spool_kinds(&staging[0]);
  assert_eq!(kinds.len(), 63);
  assert!(kinds.contains(&5));
  assert!(kinds.iter().all(|kind| matches!(kind, 1 | 5)));
  assert!(spool_paths(&env, "jsonl").is_empty());
  assert!(!env.data.join("meta.redb").exists());
  assert!(!env.data.join("index").exists());

  env.ingest();
  assert_eq!(env.snapshot().1.num_docs(), 0);
  assert!(staging[0].exists(), "ingest must leave live backfill alone");
  env.run(&args);
  assert!(staging[0].exists(), "a concurrent backfill is still active");
  let published = spool_paths(&env, "jsonl");
  assert_eq!(published.len(), 1);
  let kinds = spool_kinds(&published[0]);
  assert_eq!(kinds.len(), 129);
  assert_eq!(kinds.iter().filter(|kind| **kind == 5).count(), 2);
  assert!(kinds.iter().all(|kind| matches!(kind, 1 | 5)));
  kill_paused(active);
  env.ingest();
  assert_eq!(env.snapshot().1.num_docs(), 127);
  assert_eq!(env.spool_files(), 0);
  assert!(spool_paths(&env, "tmp").is_empty());
  env.run(&args);
  assert!(spool_paths(&env, "tmp").is_empty());
  env.ingest();
  assert_eq!(env.snapshot().1.num_docs(), 127);
  assert_eq!(env.spool_files(), 0);
}

#[cfg(debug_assertions)]
fn spool_paths(env: &Env, extension: &str) -> Vec<PathBuf> {
  fs::read_dir(&env.spool)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .filter(|path| path.extension().is_some_and(|ext| ext == extension))
    .collect()
}

#[cfg(debug_assertions)]
fn spool_kinds(path: &Path) -> Vec<u16> {
  BufReader::new(File::open(path).unwrap())
    .lines()
    .map(|line| {
      let line = line.unwrap();
      SourcedEvent::from_json(line.as_bytes(), DEFAULT_INPUT_BYTES)
        .unwrap()
        .event
        .kind
    })
    .collect()
}

#[test]
#[cfg(debug_assertions)]
fn explicit_restore_replays_valid_journal_even_after_safety_latch() {
  let target = fixture(1, 1, 1, vec![]);
  let deleted = fixture(1, 5, 2, vec![vec!["e".into(), target.id.to_hex()]]);
  let added = fixture(2, 1, 2, vec![]);
  let mut baseline = None;
  for latched in [false, true] {
    let env = Env::new("");
    env.enter("backfill", "target.jsonl", std::slice::from_ref(&target));
    env.ingest();
    let generation = env.current();
    let export = env.export();
    let input = env.enter("backfill", "delta.jsonl", &[deleted.clone(), added.clone()]);
    kill_at(&env, "after_redb", &["ingest", "--once"]);
    fs::remove_file(input).unwrap();
    if latched {
      let meta = env.data.join("meta.redb");
      let saved = env._dir.path().join("saved.redb");
      fs::rename(&meta, &saved).unwrap();
      env.expect_safe();
      assert_eq!(env.current(), generation);
      fs::rename(&saved, &meta).unwrap();
      let args = [
        "ingest",
        "--once",
        "--restore-meta",
        export.to_str().unwrap(),
      ];
      let paused = pause_at(&env, "before_current", &args);
      assert!(
        env.data.join("SAFE_MODE").exists(),
        "publish has yet to succeed"
      );
      assert_eq!(env.current(), generation);
      kill_paused(paused);
      env.expect_safe();
      env.run(&args);
      assert!(!env.data.join("SAFE_MODE").exists());
    } else {
      env.ingest();
    }
    let (payload, searcher) = env.snapshot();
    assert_eq!(searcher.num_docs(), 1);
    assert!(locate(&searcher, &target).is_none());
    assert!(locate(&searcher, &added).is_some());
    let db = env.meta();
    let snapshot = db.read().unwrap();
    assert!(holds_kind5(&db, "backfill", &deleted));
    assert_eq!(
      snapshot.id_tombstone(target.id, target.pubkey).unwrap(),
      Some(2)
    );
    let progress = (payload.batch, payload.max_seq);
    if let Some(expected) = baseline {
      assert_eq!(progress, expected);
    }
    baseline = Some(progress);
  }
}

#[test]
fn metadata_loss_corruption_and_foreign_store_are_safe_and_restore() {
  let env = Env::new("");
  let target = fixture(1, 1, 1, vec![]);
  let event = fixture(1, 5, 2, vec![vec!["e".into(), target.id.to_hex()]]);
  let foreign = Env::new("");
  foreign.ingest();
  env.enter(
    "backfill",
    "deletion.jsonl",
    &[event.clone(), target.clone()],
  );
  env.ingest();
  let generation = env.current();
  let export = env.export();
  let meta = env.data.join("meta.redb");
  for loss in ["missing", "corrupt", "foreign"] {
    fs::remove_file(&meta).unwrap();
    match loss {
      "corrupt" => fs::write(&meta, b"not a database").unwrap(),
      "foreign" => {
        fs::copy(foreign.data.join("meta.redb"), &meta).unwrap();
      }
      _ => (),
    }
    let input = env.enter("backfill", "restore.jsonl", std::slice::from_ref(&target));
    let current = env.current();
    env.expect_safe();
    assert_eq!(env.current(), current);
    assert!(input.exists());
    let invalid = env._dir.path().join("invalid-backup");
    fs::write(&invalid, b"{\"version\":1}\n").unwrap();
    assert!(
      !env
        .command()
        .args([
          "ingest",
          "--once",
          "--restore-meta",
          invalid.to_str().unwrap()
        ])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success()
    );
    env.expect_safe();
    assert_eq!(env.current(), current);
    env.run(&[
      "ingest",
      "--once",
      "--restore-meta",
      export.to_str().unwrap(),
    ]);
    assert!(env.metrics().contains("argus_ingest_safe_mode 0\n"));
    if loss == "corrupt" {
      use std::os::unix::fs::PermissionsExt;
      let archives: Vec<_> = fs::read_dir(&env.data)
        .unwrap()
        .filter_map(|entry| {
          let entry = entry.unwrap();
          entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("meta-rejected-"))
            .then(|| entry.path())
        })
        .collect();
      assert_eq!(archives.len(), 1);
      assert_eq!(fs::read(&archives[0]).unwrap(), b"not a database");
      assert_eq!(
        archives[0].metadata().unwrap().permissions().mode() & 0o777,
        0o600
      );
    }
    // The export at the end of this run replaced today's, but not the one it restored from.
    assert!(export.exists());
    assert!(env.current() > generation);
    assert!(!input.exists());
    assert_eq!(env.snapshot().1.num_docs(), 0);
    assert!(holds_kind5(&env.meta(), "backfill", &event));
  }
  fs::remove_file(meta).unwrap();
  env.run(&["ingest", "--once", "--accept-meta-loss"]);
  assert!(env.metrics().contains("argus_ingest_safe_mode 0\n"));
}

#[test]
fn foreign_metadata_hash_is_unchanged_on_rejection_and_archival() {
  use sha2::{Digest, Sha256};

  let foreign = Env::new("");
  foreign.enter("backfill", "foreign.jsonl", &[fixture(2, 1, 1, vec![])]);
  foreign.ingest();
  let original = foreign.data.join("meta.redb");
  let hash = |path: &Path| Sha256::digest(fs::read(path).unwrap());
  let original_hash = hash(&original);

  let env = Env::new("");
  env.ingest();
  let export = env.export();
  let target = env.data.join("meta.redb");
  fs::copy(&original, &target).unwrap();
  env.expect_safe();
  assert_eq!(hash(&target), original_hash);

  env.run(&[
    "ingest",
    "--once",
    "--restore-meta",
    export.to_str().unwrap(),
  ]);
  let archived: Vec<_> = fs::read_dir(&env.data)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .filter(|path| {
      path
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"meta-rejected-"))
    })
    .collect();
  assert_eq!(archived.len(), 1);
  assert_eq!(hash(&archived[0]), original_hash);
  assert_eq!(hash(&original), original_hash);
  assert_ne!(hash(&target), original_hash);
}

#[test]
fn running_ingest_reloads_denylist_and_keeps_writer_exclusive() {
  let env = Env::new("maintenance_seconds = 1\nbatch_events = 1");
  let first = fixture(1, 1, 1, vec![]);
  let second = fixture(1, 1, 2, vec![]);
  env.enter(
    "backfill",
    "initial.jsonl",
    &[first.clone(), second.clone()],
  );
  env.ingest();
  let batch = env.current();
  let metrics_file = env.data.join("ingest.prom");
  fs::remove_file(&metrics_file).unwrap();
  let mut child = Process(
    env
      .command()
      .arg("ingest")
      .stdout(Stdio::null())
      .spawn()
      .unwrap(),
  );
  wait_until(|| {
    assert!(child.0.try_wait().unwrap().is_none());
    metrics_file.is_file()
  });
  let output = env.command().args(["ingest", "--once"]).output().unwrap();
  assert!(!output.status.success());
  assert!(
    String::from_utf8_lossy(&output.stdout).contains("another ingest owns the data directory")
  );
  env.deny(&[first.pubkey]);
  wait_until(|| env.current() == batch + 2);
  assert_eq!(env.snapshot().1.num_docs(), 0);
  env.deny(&[]);
  wait_until(|| env.current() == batch + 4);
  drop(child);
  let db = env.meta();
  for event in [first, second] {
    assert!(db.read().unwrap().exclusion(event.id).unwrap().is_none());
  }
}

#[test]
fn absolute_rejection_does_not_authenticate_or_journal() {
  let env = Env::new("");
  let mut event = fixture(1, 1, 1, vec![]);
  event.content = Sensitive::new("a".repeat(DEFAULT_INPUT_BYTES + 1));
  let config = Config::parse(Some(&fs::read_to_string(&env.config).unwrap()), |_| {
    Ok(None)
  })
  .unwrap();
  let (send, receive) = argus_artemis::channel(config.artemis_capacity);
  send
    .try_send(SourceMessage::Event(sourced(event.clone(), "backfill")))
    .unwrap();
  drop(send);
  argus_ingest::run(&config, Recovery::Normal, true, Some(receive)).unwrap();
  assert!(
    env
      .metrics()
      .contains("argus_ingest_pre_rejected_total 1\n")
  );
  assert_eq!(env.snapshot().0.batch, 0);
  let db = env.meta();
  let state = db.read().unwrap();
  assert!(
    state
      .invalid(event.id, &SourceId::new("backfill".into()), seconds())
      .unwrap()
      .is_none()
  );
  assert!(state.exclusion(event.id).unwrap().is_none());
}

#[test]
fn minos_annotations_and_rule_versions_survive_document_rewrites() {
  use argus_minos::{Decision, Judge, Pipeline};
  use argus_panoptes::{Changes, Options, Startup, Writer};
  use argus_proto::Annotation;

  struct LengthJudge;
  impl Judge for LengthJudge {
    fn name(&self) -> &'static str {
      "length"
    }

    fn version(&self) -> u64 {
      1
    }

    fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
      let length = input.event.content.expose().len() as u64;
      Decision::Annotate([("length".into(), Annotation::Number(length.into()))].into())
    }
  }

  let env = Env::new("");
  let pipeline = Pipeline::standard(
    DEFAULT_INPUT_BYTES,
    Default::default(),
    argus_rules::Denylist::default(),
  )
  .with_judge(LengthJudge);
  let metrics = argus_obs::Metrics::new(["a".into(), "b".into()], pipeline.names()).unwrap();
  let Startup::Ready(mut writer) = Writer::open(
    Options {
      root: env.data.clone(),
      backup: env.backup.clone(),
      signal: env.data.join("generation.sock"),
      retention: Duration::from_secs(600),
    },
    Recovery::Normal,
    &metrics,
  )
  .unwrap() else {
    panic!("fresh writer entered safe mode");
  };
  let note = fixture(1, 1, 1, vec![]);
  for source in ["a", "b"] {
    let judged = pipeline
      .evaluate(sourced(note.clone(), source), seconds(), &metrics)
      .unwrap();
    writer
      .commit(
        Changes {
          events: vec![judged],
          ..Changes::default()
        },
        seconds(),
        &metrics,
      )
      .unwrap();
  }
  let (_, searcher) = env.snapshot();
  let doc = locate(&searcher, &note).unwrap();
  let stored = Fields::default()
    .stored_indexed_event(&searcher, doc)
    .unwrap();
  assert_eq!(stored.judge_version, pipeline.version());
  assert_eq!(
    stored.annotations["length"],
    Annotation::Number((note.content.expose().len() as u64).into())
  );
  assert_eq!(seq(&searcher, doc, "origin_seq"), 1);
  assert_eq!(seq(&searcher, doc, "seq"), 2);
}

#[test]
#[cfg(debug_assertions)]
fn rules_maintenance_spool_and_notifications() {
  let env = Env::new("spool_batch_events = 2\nsnapshot_retention_seconds = 0");
  let ingest_at = |now| {
    let output = env
      .command()
      .args(["ingest", "--once"])
      .env("ARGUS_TEST_RELAY_CONTROL", env.data.join("test-clock.sock"))
      .env(
        "ARGUS_TEST_RELAY_OPTIONS",
        json!({"initial_unix_seconds": now}).to_string(),
      )
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "ingest failed: {}",
      String::from_utf8_lossy(&output.stdout)
    );
  };
  let socket = UnixDatagram::bind(env.data.join("generation.sock")).unwrap();
  socket
    .set_read_timeout(Some(Duration::from_secs(2)))
    .unwrap();
  let winner = fixture(1, 0, 2, vec![]);
  let loser = fixture(1, 0, 1, vec![]);
  let now = seconds();
  let expires = now + 3;
  let expiring = fixture(
    2,
    1,
    2,
    vec![vec!["expiration".into(), expires.to_string()]],
  );
  let note = fixture(3, 1, 3, vec![]);
  let target = fixture(4, 1, 3, vec![]);
  let other_signer = fixture(5, 5, 4, vec![vec!["e".into(), target.id.to_hex()]]);
  let early_delete = fixture(
    1,
    5,
    2,
    vec![vec!["a".into(), loser.address().unwrap().to_wire()]],
  );
  env.enter(
    "backfill",
    "good.jsonl",
    &[
      winner.clone(),
      early_delete,
      loser,
      expiring.clone(),
      note.clone(),
      other_signer,
      target.clone(),
    ],
  );
  fs::write(env.spool.join("bad.jsonl"), b"broken\n").unwrap();
  fs::write(env.spool.join(".partial.tmp"), b"broken\n").unwrap();
  ingest_at(now);
  let (payload, searcher) = env.snapshot();
  assert!(locate(&searcher, &winner).is_none());
  assert!(locate(&searcher, &expiring).is_some());
  assert!(locate(&searcher, &target).is_some());
  assert_eq!(env.spool_files(), 1);
  let first_note = locate(&searcher, &note).unwrap();
  let origin = seq(&searcher, first_note, "origin_seq");
  assert!(
    env
      .metrics()
      .contains("argus_ingest_spool_rejected_total 1\n")
  );
  let mut data = [0; 64];
  let mut latest = None;
  socket.set_nonblocking(true).unwrap();
  while let Ok(bytes) = socket.recv(&mut data) {
    latest = Some(
      std::str::from_utf8(&data[..bytes])
        .unwrap()
        .parse::<u64>()
        .unwrap(),
    );
  }
  assert_eq!(latest, Some(payload.batch));

  env.enter("second", "second.jsonl", std::slice::from_ref(&note));
  ingest_at(expires - 1);
  let (updated, searcher) = env.snapshot();
  let patched = locate(&searcher, &note).unwrap();
  assert_eq!(seq(&searcher, patched, "origin_seq"), origin);
  assert_eq!(seq(&searcher, patched, "seq"), updated.max_seq);
  let stored = Fields::default()
    .stored_indexed_event(&searcher, patched)
    .unwrap();
  assert_eq!(stored.sources.len(), 2);
  assert_ne!(stored.judge_version, 0);
  assert!(locate(&searcher, &expiring).is_some());
  let old = env.data.join("snapshots").join(payload.batch.to_string());

  env.deny(&[note.pubkey]);
  ingest_at(expires);
  let (_, searcher) = env.snapshot();
  assert!(locate(&searcher, &note).is_none());
  assert!(locate(&searcher, &expiring).is_none());
  assert!(!old.exists());
  let db = env.meta();
  assert!(
    matches!(db.read().unwrap().exclusion(expiring.id).unwrap(), Some(e) if e.reason == ExclusionReason::Expired)
  );
  assert!(
    matches!(db.read().unwrap().exclusion(note.id).unwrap(), Some(e) if e.reason == ExclusionReason::Denied && e.reversible)
  );
  drop(db);
  env.deny(&[]);
  ingest_at(expires);
  assert!(
    env
      .meta()
      .read()
      .unwrap()
      .exclusion(note.id)
      .unwrap()
      .is_none()
  );
  env.enter("backfill", "retry.jsonl", std::slice::from_ref(&note));
  ingest_at(expires);
  assert!(locate(&env.snapshot().1, &note).is_some());
}

fn log_live_test_load(phase: &str) {
  let psi = fs::read_to_string("/proc/pressure/cpu").unwrap_or_default();
  let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
  eprintln!(
    "live publication {phase} CPU PSI: {}; loadavg: {}",
    psi.lines().next().unwrap_or("unavailable"),
    load.trim()
  );
}

#[test]
fn live_precedes_spool_while_bounded_channel_waits() {
  let env =
    Env::new("artemis_capacity = 4\nbatch_events = 24\nspool_batch_events = 4\nbatch_millis = 30");
  let spool: Vec<_> = (1..=120).map(|n| fixture(1, 1, n, vec![])).collect();
  let live: Vec<_> = (1..=32).map(|n| fixture(2, 1, n, vec![])).collect();
  let spool_path = env.enter("backfill", "spool.jsonl", &spool);
  let socket = UnixDatagram::bind(env.data.join("generation.sock")).unwrap();
  socket
    .set_read_timeout(Some(Duration::from_millis(200)))
    .unwrap();
  let config = Config::parse(Some(&fs::read_to_string(&env.config).unwrap()), |_| {
    Ok(None)
  })
  .unwrap();
  let (send, receive) = argus_artemis::channel(config.artemis_capacity);
  for event in &live[..4] {
    send
      .try_send(SourceMessage::Event(sourced(event.clone(), "backfill")))
      .unwrap();
  }
  assert!(matches!(
    send.try_send(SourceMessage::Event(sourced(live[4].clone(), "backfill"))),
    Err(tokio::sync::mpsc::error::TrySendError::Full(_))
  ));
  log_live_test_load("start");
  let started = Instant::now();
  let (sent, received) = thread::scope(|scope| {
    let (attempted, attempt) = std::sync::mpsc::sync_channel(0);
    let live = &live;
    let producer = scope.spawn(move || {
      let mut sent = HashMap::new();
      for event in &live[..4] {
        sent.insert(event.id, started);
      }
      attempted.send(()).unwrap();
      for event in &live[4..] {
        sent.insert(event.id, Instant::now());
        send
          .blocking_send(SourceMessage::Event(sourced(event.clone(), "backfill")))
          .unwrap();
      }
      send
        .blocking_send(SourceMessage::Control(SourceControl {
          version: Version,
          source_id: SourceId::new("backfill".into()),
          action: SourceAction::UpdatePosition {
            position: SourcePosition {
              live: Some(32),
              spool: None,
            },
          },
        }))
        .unwrap();
      sent
    });
    attempt.recv_timeout(Duration::from_secs(90)).unwrap();
    let ingest =
      scope.spawn(|| argus_ingest::run(&config, Recovery::Normal, true, Some(receive)).unwrap());
    let snapshots = env.data.join("snapshots");
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut received = HashMap::new();
    let mut observed_generation = None;
    let mut buf = [0; 64];
    while received.len() < live.len() {
      let generation = current(&snapshots).unwrap();
      if let Some(generation) = generation
        && observed_generation != Some(generation)
      {
        let (_, searcher) = snapshot(&snapshots.join(generation.to_string()));
        for event in live {
          if locate(&searcher, event).is_some() {
            received.entry(event.id).or_insert_with(Instant::now);
          }
        }
        observed_generation = Some(generation);
      }
      if received.len() == live.len() {
        break;
      }
      assert!(
        Instant::now() < deadline,
        "timed out waiting for all live events to be published"
      );
      // A notification wakes the observer. CURRENT also covers lost datagrams.
      if let Err(error) = socket.recv(&mut buf) {
        assert!(
          matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
          ),
          "{error}"
        );
      }
    }
    let sent = producer.join().unwrap();
    ingest.join().unwrap();
    (sent, received)
  });
  let (payload, searcher) = env.snapshot();
  assert!(!spool_path.exists());
  assert_eq!(searcher.num_docs(), (spool.len() + live.len()) as u64);
  for event in live.iter().chain(&spool) {
    assert!(locate(&searcher, event).is_some());
  }
  let first_spool = locate(&searcher, &spool[0]).unwrap();
  for event in &live[..4] {
    assert!(
      seq(&searcher, locate(&searcher, event).unwrap(), "seq") < seq(&searcher, first_spool, "seq")
    );
  }
  assert_eq!(
    payload.positions[&SourceId::new("backfill".into())].live,
    Some(32)
  );

  let mut delays: Vec<_> = received.iter().map(|(id, time)| *time - sent[id]).collect();
  delays.sort_unstable();
  let p95 = delays[(95 * delays.len()).div_ceil(100) - 1];
  log_live_test_load("end");
  eprintln!(
    "live publish p95 = {:.1} ms ({} events)",
    p95.as_secs_f64() * 1000.0,
    delays.len()
  );
  assert!(p95 < Duration::from_secs(5));
}

#[test]
fn staged_live_replaces_older_spool_profile_before_publication() {
  let env = Env::new("batch_millis = 25\nsnapshot_retention_seconds = 3600");
  let older = fixture(7, 0, 1, vec![]);
  let newer = fixture(7, 0, 2, vec![]);
  let staged_note = fixture(7, 1, 2, vec![]);
  let spool_note = fixture(8, 1, 3, vec![]);
  let spool = env.enter(
    "backfill",
    "queued.jsonl",
    &[older.clone(), spool_note.clone()],
  );
  let config = Config::parse(Some(&fs::read_to_string(&env.config).unwrap()), |_| {
    Ok(None)
  })
  .unwrap();
  let (send, receive) = argus_artemis::channel(config.artemis_capacity);
  let key = SourceId::new(":handoff:test".into());
  let position = SpoolPosition {
    file: "00000000000000000002.json".into(),
    offset: 42,
    complete: true,
  };
  let (reply, acknowledged) = tokio::sync::oneshot::channel();
  send
    .try_send(SourceMessage::StagedLive {
      events: vec![
        sourced(newer.clone(), "backfill"),
        sourced(staged_note.clone(), "backfill"),
      ],
      key: key.clone(),
      position: position.clone(),
      reply,
    })
    .unwrap();
  drop(send);

  argus_ingest::run(&config, Recovery::Normal, true, Some(receive)).unwrap();

  let snapshots = env.data.join("snapshots");
  for generation in 0..=env.current() {
    let (_, searcher) = snapshot(&snapshots.join(generation.to_string()));
    assert!(
      locate(&searcher, &older).is_none(),
      "older spool profile published in generation {generation}"
    );
  }
  let ack_generation = acknowledged.blocking_recv().unwrap();
  let (payload, searcher) = snapshot(&snapshots.join(ack_generation.to_string()));
  assert_eq!(payload.spool[&key], position);
  assert!(locate(&searcher, &newer).is_some());
  assert!(locate(&searcher, &staged_note).is_some());
  let (_, searcher) = env.snapshot();
  for (index, event) in [&newer, &staged_note, &spool_note].into_iter().enumerate() {
    assert_eq!(
      seq(&searcher, locate(&searcher, event).unwrap(), "seq"),
      index as u64 + 1
    );
  }
  assert!(!spool.exists());
}

#[test]
fn spool_advances_when_live_stays_saturated_at_batch_size_one() {
  let env = Env::new("artemis_capacity = 20\nbatch_events = 1\nspool_batch_events = 1");
  let spool: Vec<_> = (1..=2).map(|n| fixture(1, 1, n, vec![])).collect();
  let file = env.enter("backfill", "queued.jsonl", &spool);
  let mut first_line = Vec::new();
  let file_reader = File::open(&file).unwrap();
  let file_length = file_reader.metadata().unwrap().len();
  let first_offset = BufReader::new(file_reader)
    .read_until(b'\n', &mut first_line)
    .unwrap() as u64;
  let config = Config::parse(Some(&fs::read_to_string(&env.config).unwrap()), |_| {
    Ok(None)
  })
  .unwrap();
  let (send, receive) = argus_artemis::channel(config.artemis_capacity);
  let live: Vec<_> = (1..=20).map(|n| fixture(2, 1, n, vec![])).collect();
  for event in &live {
    send
      .try_send(SourceMessage::Event(sourced(event.clone(), "backfill")))
      .unwrap();
  }
  assert_eq!(send.capacity(), 0);
  drop(send);

  argus_ingest::run(&config, Recovery::Normal, true, Some(receive)).unwrap();
  let snapshots = env.data.join("snapshots");
  let (eighth, searcher) = snapshot(&snapshots.join("8"));
  assert!(eighth.spool.is_empty());
  assert_eq!(searcher.num_docs(), 8);
  for (index, event) in live[..8].iter().enumerate() {
    let doc = locate(&searcher, event).unwrap();
    assert_eq!(seq(&searcher, doc, "seq"), index as u64 + 1);
  }
  let (ninth, searcher) = snapshot(&snapshots.join("9"));
  let position = ninth.spool.values().next().unwrap();
  assert_eq!(position.file, "queued.jsonl");
  assert_eq!(position.offset, first_offset);
  assert!(!position.complete);
  assert_eq!(searcher.num_docs(), 9);
  assert_eq!(
    seq(&searcher, locate(&searcher, &spool[0]).unwrap(), "seq"),
    9
  );
  assert!(locate(&searcher, &live[8]).is_none());

  let (eighteenth, searcher) = snapshot(&snapshots.join("18"));
  let position = eighteenth.spool.values().next().unwrap();
  assert_eq!(position.offset, file_length);
  assert!(position.complete);
  assert_eq!(
    seq(&searcher, locate(&searcher, &spool[1]).unwrap(), "seq"),
    18
  );
  assert!(locate(&searcher, &live[16]).is_none());

  assert!(!file.exists());
  let (_, searcher) = env.snapshot();
  assert_eq!(searcher.num_docs(), 22);
}

fn strace_available() -> bool {
  Command::new("strace")
    .arg("-V")
    .output()
    .is_ok_and(|output| output.status.success())
}

fn trace_process(env: &Env, trace: &Path, options: &[&str], args: &[&str]) -> Command {
  let argus = env.command();
  let mut command = Command::new("strace");
  command
    .args(["-f", "-qq", "-yy", "-o"])
    .arg(trace)
    .args(options)
    .arg("--")
    .arg(argus.get_program())
    .args(argus.get_args())
    .args(args);
  for (name, _) in argus.get_envs() {
    command.env_remove(name);
  }
  command
}

fn trace_command(env: &Env, trace: &Path, options: &[&str], args: &[&str]) -> std::process::Output {
  trace_process(env, trace, options, args).output().unwrap()
}

fn call<'a>(calls: &'a str, needle: &str) -> &'a str {
  let offset = calls
    .find(needle)
    .unwrap_or_else(|| panic!("missing syscall pattern {needle}"));
  &calls[offset + needle.len()..]
}

#[test]
fn backfill_and_ingest_accept_search_only_ancestor_above_data_dir() {
  use std::os::unix::fs::PermissionsExt;

  let env = Env::new("");
  let ancestor = env.data.parent().unwrap();
  let permissions = fs::metadata(ancestor).unwrap().permissions();
  fs::create_dir(&env.backup).unwrap();
  let input = env.write_input(&[fixture(1, 1, 1, vec![])]);
  for directory in [&env.spool, &env.data, ancestor] {
    File::open(directory).unwrap().sync_all().unwrap();
  }

  fs::set_permissions(ancestor, fs::Permissions::from_mode(0o111)).unwrap();
  let backfill = env.command().arg("backfill").arg(input).output();
  let published = fs::read_dir(&env.spool).map(|entries| {
    entries
      .filter_map(Result::ok)
      .filter(|entry| {
        entry
          .path()
          .extension()
          .is_some_and(|extension| extension == "jsonl")
      })
      .count()
  });
  let ingest = env.command().args(["ingest", "--once"]).output();
  fs::set_permissions(ancestor, permissions).unwrap();

  for output in [backfill.unwrap(), ingest.unwrap()] {
    assert!(
      output.status.success(),
      "{}",
      String::from_utf8_lossy(&output.stdout)
    );
  }
  assert_eq!(published.unwrap(), 1);
  assert_eq!(env.snapshot().1.num_docs(), 1);
  assert_eq!(env.spool_files(), 0);
}

#[test]
fn spool_sync_failure_reports_directory_path() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  let env = Env::new("");
  let input = env.write_input(&[fixture(1, 1, 1, vec![])]);
  let trace = env._dir.path().join("sync-error");
  let output = trace_command(
    &env,
    &trace,
    &["-e", "trace=fsync", "-e", "inject=fsync:error=EIO:when=1"],
    &["backfill", input.to_str().unwrap()],
  );
  assert_eq!(output.status.code(), Some(1));
  let stdout = String::from_utf8(output.stdout).unwrap();
  assert!(stdout.contains(&format!("cannot sync directory {}", env.data.display())));
  assert!(stdout.contains("os error 5"));
  assert_eq!(env.spool_files(), 0);
}

#[test]
fn invalid_spool_path_does_not_create_outside_directories() {
  use std::os::unix::fs::symlink;

  let env = Env::new("");
  let outside = env._dir.path().join("data-other");
  let link = env.data.join("outside");
  symlink(env._dir.path(), &link).unwrap();
  let target = outside.join("new/spool");
  let input = env.write_input(&[fixture(1, 1, 1, vec![])]);
  for path in [
    target,
    link.join("data-other/new/spool"),
    env.data.join("absent/../outside/data-other/new/spool"),
  ] {
    for spool in [
      format!("spool_dir = {path:?}"),
      format!(
        r#"[[sources]]
id = "explicit-spool"
transport = {{type = "spool", directory = {path:?}}}"#
      ),
    ] {
      for args in [["backfill", input.to_str().unwrap()], ["ingest", "--once"]] {
        fs::write(&env.config, format!("data_dir = {:?}\n{spool}\n", env.data)).unwrap();
        let result = env.command().args(args).output().unwrap();
        assert!(!result.status.success());
        assert!(
          String::from_utf8_lossy(&result.stdout).contains("outside data directory"),
          "{result:?}"
        );
        assert!(!outside.exists(), "validation must precede mkdir");
      }
    }
  }
}

#[test]
fn backfill_syncs_ancestor_created_by_another_process() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  let env = Env::new("");
  let parent = env.data.join("created-parent");
  let spool = parent.join("spool");
  let mut config = fs::OpenOptions::new()
    .append(true)
    .open(&env.config)
    .unwrap();
  writeln!(config, "spool_dir = {:?}", spool).unwrap();
  let input = env.write_input(&[fixture(1, 1, 1, vec![])]);
  let args = ["backfill", input.to_str().unwrap()];
  let first_trace = env._dir.path().join("first-mkdir");
  // create_dir_all first attempts the leaf, then creates its missing parent.
  // Delay the successful parent mkdir on exit, before the tracee can fsync.
  let mut first = Process(
    trace_process(
      &env,
      &first_trace,
      &[
        "--kill-on-exit",
        "-e",
        "trace=mkdir,fsync",
        "-e",
        "inject=mkdir:delay_exit=30s:when=2",
      ],
      &args,
    )
    .stdout(Stdio::null())
    .spawn()
    .unwrap(),
  );
  wait_until(|| {
    assert!(first.0.try_wait().unwrap().is_none());
    parent.is_dir()
  });
  assert!(!spool.exists());
  let second_trace = env._dir.path().join("second-mkdir");
  let output = trace_command(
    &env,
    &second_trace,
    &["-e", "trace=mkdir,openat,fsync,rename,renameat,renameat2"],
    &args,
  );
  assert!(
    output.status.success(),
    "{}",
    String::from_utf8_lossy(&output.stdout)
  );
  assert!(first.0.try_wait().unwrap().is_none());
  let root_sync = format!("<{}>)", env.data.display());
  let calls = fs::read_to_string(&second_trace).unwrap();
  let anchor = env.data.canonicalize().unwrap();
  for ancestor in anchor.ancestors().skip(1) {
    let open_path = format!("\"{}\"", ancestor.display());
    let sync_path = format!("<{}>)", ancestor.display());
    assert!(!calls.lines().any(|line| {
      (line.contains("openat(") && line.contains(&open_path))
        || (line.contains("fsync(") && line.contains(&sync_path))
    }));
  }
  let parent_synced = call(&calls, &format!("<{}>)", parent.display()));
  let root_synced = call(parent_synced, &root_sync);
  let published = fs::read_dir(&spool)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
    .unwrap();
  call(root_synced, &format!("\"{}\")", published.display()));
  assert!(
    !fs::read_to_string(&first_trace)
      .unwrap()
      .contains(&root_sync)
  );
  // strace EXITKILL terminates the first producer while it is still stopped.
  first.0.kill().unwrap();
  first.0.wait().unwrap();
}

#[test]
fn fsync_precedes_publication_pruning_and_spool_acknowledgement() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  let env = Env::new("");
  let incoming = env.data.join("incoming/deep");
  let mut config = fs::OpenOptions::new()
    .append(true)
    .open(&env.config)
    .unwrap();
  writeln!(config, "spool_dir = {:?}", incoming).unwrap();
  let input = env.write_input(&[fixture(1, 1, 1, vec![])]);
  let trace = env._dir.path().join("calls");
  let opts = [
    "-e",
    "trace=rename,renameat,renameat2,fsync,fdatasync,unlink,unlinkat",
  ];
  let backfill = trace_command(&env, &trace, &opts, &["backfill", input.to_str().unwrap()]);
  assert!(backfill.status.success(), "backfill trace process failed");
  let calls = fs::read_to_string(&trace).unwrap();
  let data = env.data.display();
  let incoming_dir = incoming.display();
  let ready = fs::read_dir(&incoming)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
    .unwrap();
  let ready = ready.display();
  let after_inner_parent = call(&calls, &format!("<{data}/incoming>)"));
  let after_data = call(after_inner_parent, &format!("<{data}>)"));
  let after_rename = call(after_data, &format!("\"{ready}\")"));
  call(after_rename, &format!("<{incoming_dir}>)"));

  let ingest = trace_command(&env, &trace, &opts, &["ingest", "--once"]);
  assert!(ingest.status.success(), "ingest trace process failed");
  let calls = fs::read_to_string(&trace).unwrap();
  let synced_spool = call(&calls, &format!("<{ready}>)"));
  let synced_spool_directory = call(synced_spool, &format!("<{incoming_dir}>)"));
  let journal = call(synced_spool_directory, &format!("<{data}/meta.redb>)"));
  let index_rename = call(journal, &format!("\"{data}/index/meta.json\")"));
  let index_sync = call(index_rename, &format!("<{data}/index>)"));
  let published = call(index_sync, &format!("\"{data}/snapshots/CURRENT\")"));
  let published_sync = call(published, &format!("<{data}/snapshots>)"));
  let journal_prune = call(published_sync, &format!("<{data}/meta.redb>)"));
  call(journal_prune, &format!("\"{ready}\")"));
}

#[test]
#[cfg(debug_assertions)]
fn startup_syncs_adopted_working_commit_before_republishing() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  let env = Env::new("");
  env.ingest();
  let event = fixture(1, 1, 1, vec![]);
  let spool = env.enter("backfill", "pending.jsonl", &[event]);
  kill_at(&env, "after_commit", &["ingest", "--once"]);
  fs::remove_file(spool).unwrap();
  assert_eq!(env.current(), 0);

  let trace = env._dir.path().join("adopted-calls");
  let output = trace_command(
    &env,
    &trace,
    &["-e", "trace=rename,renameat,renameat2,fsync,fdatasync"],
    &["ingest", "--once"],
  );
  assert!(output.status.success());
  let calls = fs::read_to_string(&trace).unwrap();
  let root = env.data.display();
  assert!(!calls.contains(&format!("\"{root}/index/meta.json\")")));
  let index_synced = call(&calls, &format!("<{root}/index>)"));
  call(index_synced, &format!("\"{root}/snapshots/CURRENT\")"));
  assert_eq!(env.current(), 1);
}

#[test]
fn snapshot_link_retries_with_fresh_stage_and_keeps_errno_context() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  let env = Env::new("");
  env.ingest();
  let root = env.data.join("snapshots");
  let legacy = root.join(".staging");
  let stale = root.join(".staging-abandoned");
  for dir in [&legacy, &stale] {
    fs::create_dir(dir).unwrap();
    fs::write(dir.join("meta.json"), b"partial").unwrap();
  }
  for (n, errno) in [(1, "EEXIST"), (2, "ENOENT")] {
    env.enter(
      "backfill",
      &format!("queued-{n}.jsonl"),
      &[fixture(1, 1, n, vec![])],
    );
    let trace = env._dir.path().join("link-calls");
    let inject = format!("inject=link,linkat:error={errno}:when=1");
    let output = trace_command(
      &env,
      &trace,
      &["-e", "trace=link,linkat", "-e", &inject],
      &["ingest", "--once"],
    );
    assert!(
      output.status.success(),
      "{}",
      String::from_utf8_lossy(&output.stdout)
    );
    let calls = fs::read_to_string(&trace).unwrap();
    assert!(
      calls.contains(errno) && calls.contains("(INJECTED)"),
      "no injected link error: {calls}"
    );
    assert_eq!(env.snapshot().1.num_docs(), n);
  }
  assert!(!legacy.exists() && !stale.exists());

  env.enter("backfill", "queued-3.jsonl", &[fixture(1, 1, 3, vec![])]);
  let failed = trace_command(
    &env,
    &env._dir.path().join("failed-link"),
    &[
      "-e",
      "trace=link,linkat",
      "-e",
      "inject=link,linkat:error=EDQUOT:when=1",
    ],
    &["ingest", "--once"],
  );
  assert!(!failed.status.success());
  let log = String::from_utf8(failed.stdout).unwrap();
  assert!(log.contains("link working meta.json into snapshot staging directory"));
  assert!(log.contains("os error 122"));
  assert_eq!(env.snapshot().1.num_docs(), 2);
  env.ingest();
  assert_eq!(env.snapshot().1.num_docs(), 3);
}

#[test]
fn kill9_at_working_meta_rename_preserves_deletion_and_replacement() {
  if !strace_available() {
    eprintln!("SKIP: strace is unavailable");
    return;
  }
  use std::os::unix::process::ExitStatusExt;
  let env = Env::new("");
  let note = fixture(1, 1, 1, vec![]);
  let older = fixture(2, 0, 1, vec![]);
  let newer = fixture(2, 0, 2, vec![]);
  let deletion = fixture(1, 5, 2, vec![vec!["e".into(), note.id.to_hex()]]);
  env.enter("backfill", "initial.jsonl", &[note.clone(), older.clone()]);
  env.ingest();
  let initial = env.snapshot().0;
  let file = env.enter(
    "backfill",
    "delta.jsonl",
    &[newer.clone(), deletion.clone()],
  );
  let meta = env.data.join("index/meta.json");
  let trace = env._dir.path().join("kill-calls");
  let killed = trace_command(
    &env,
    &trace,
    &[
      "-e",
      "trace=renameat",
      "-e",
      "inject=renameat:signal=SIGKILL:when=1",
      "-P",
      meta.to_str().unwrap(),
    ],
    &["ingest", "--once"],
  );
  assert!(killed.status.signal() == Some(9) || killed.status.code() == Some(137));
  assert_eq!(env.current(), initial.batch);
  let pending = env
    .meta()
    .read()
    .unwrap()
    .pending_after(initial.batch)
    .unwrap();
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0].base_seq, initial.max_seq);
  fs::remove_file(file).unwrap();
  env.ingest();
  let (payload, searcher) = env.snapshot();
  assert_eq!(payload.max_seq, initial.max_seq + 3);
  assert!(locate(&searcher, &note).is_none());
  assert!(locate(&searcher, &older).is_none());
  assert!(locate(&searcher, &newer).is_some());
  let db = env.meta();
  assert!(holds_kind5(&db, "backfill", &deletion));
  assert_eq!(
    db.read()
      .unwrap()
      .id_tombstone(note.id, deletion.pubkey)
      .unwrap(),
    Some(deletion.created_at)
  );
  drop(db);
  env.enter("backfill", "late.jsonl", &[note, older]);
  env.ingest();
  assert_eq!(env.snapshot().0.max_seq, payload.max_seq);
}

#[test]
fn snapshot_reader_child() {
  let Some(root) = std::env::var_os("ARGUS_READ_ONLY_FIXTURE") else {
    return;
  };
  let directory = PathBuf::from(root);
  let (payload, searcher) = snapshot(&directory);
  assert_eq!(payload.max_seq, 1);
  assert_eq!(searcher.num_docs(), 1);
  let fields = Fields::default();
  assert!(
    fields
      .stored_event(&searcher, DocAddress::new(0, 0))
      .is_ok()
  );
  if std::env::var_os("ARGUS_DOCKER_FIXTURE").is_some() {
    assert!(fs::write(directory.join("write-test"), b"").is_err());
  }
}

#[test]
fn published_snapshot_opens_read_only_in_separate_process() {
  let env = Env::new("");
  env.enter("backfill", "single.jsonl", &[fixture(1, 1, 1, vec![])]);
  env.ingest();
  let snapshot = env.data.join("snapshots").join(env.current().to_string());
  use std::os::unix::fs::PermissionsExt;
  let meta_mode = snapshot
    .join("meta.json")
    .metadata()
    .unwrap()
    .permissions()
    .mode()
    & 0o777;
  assert!(meta_mode & 0o004 != 0);
  for entry in fs::read_dir(&snapshot).unwrap() {
    let entry = entry.unwrap();
    assert_eq!(
      entry.metadata().unwrap().permissions().mode() & 0o777,
      meta_mode
    );
  }
  let binary = std::env::current_exe().unwrap();
  let status = if Command::new("docker")
    .args(["image", "inspect", "debian:bookworm-slim"])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|status| status.success())
  {
    Command::new("docker")
      .args([
        "run",
        "--rm",
        "--network",
        "none",
        "--ipc",
        "private",
        "--read-only",
        "--user",
        "1000:1000",
        "--env",
        "ARGUS_READ_ONLY_FIXTURE=/snapshot",
        "--env",
        "ARGUS_DOCKER_FIXTURE=1",
        "--mount",
        &format!(
          "type=bind,src={},dst=/snapshot,readonly",
          snapshot.display()
        ),
        "--mount",
        &format!("type=bind,src={},dst=/probe,readonly", binary.display()),
        "debian:bookworm-slim",
        "/probe",
        "--exact",
        "snapshot_reader_child",
      ])
      .status()
      .unwrap()
  } else {
    eprintln!("Docker image unavailable; running the reader as a separate process");
    Command::new(binary)
      .env("ARGUS_READ_ONLY_FIXTURE", snapshot)
      .args(["--exact", "snapshot_reader_child"])
      .status()
      .unwrap()
  };
  assert!(status.success());
}

#[test]
#[ignore = "run via just check-data with the evaluation corpus"]
fn corpus_backfill_spool_ingest() {
  let root = PathBuf::from(std::env::var_os("ARGUS_EVAL_DATA").expect("set ARGUS_EVAL_DATA"));
  let file = File::open(root.join("events.jsonl.zst")).unwrap();
  let env = Env::new(
    "spool_batch_events = 1000\nbackfill_threads = 2\nsnapshot_retention_seconds = 0\nmaintenance_seconds = 1",
  );
  let raw = env._dir.path().join("events.jsonl");
  let mut output = BufWriter::new(File::create(&raw).unwrap());
  let mut events = Vec::new();
  let mut winners = HashMap::new();
  let mut seen = HashSet::new();
  let start = seconds();
  for line in BufReader::new(zstd::Decoder::new(file).unwrap()).lines() {
    let line = line.unwrap();
    writeln!(output, "{line}").unwrap();
    let event = Event::from_json(line.as_bytes(), DEFAULT_INPUT_BYTES).unwrap();
    assert!(seen.insert(event.id));
    assert!(matches!(event.kind, 0 | 1 | 20 | 42 | 1111 | 30023));
    assert!(event.created_at <= start + 900);
    let oversized = serde_json::to_vec(&event).unwrap().len() > 256 * 1024
      || event.content.expose().len() > 64 * 1024
      || event.tags.len() > 2000;
    let addr = event.address();
    if !oversized && let Some(addr) = &addr {
      let candidate = (std::cmp::Reverse(event.created_at), event.id);
      winners
        .entry(addr.clone())
        .and_modify(|item| *item = candidate.min(*item))
        .or_insert(candidate);
    }
    let expires = event
      .tags
      .iter()
      .filter(|tag| tag.first().is_some_and(|name| name == "expiration"))
      .filter_map(|tag| tag.get(1)?.parse::<u64>().ok())
      .min();
    events.push((event.id, addr, expires, oversized));
  }
  output.flush().unwrap();
  assert_eq!(events.len(), 200_000);
  let timer = Instant::now();
  env.run(&["backfill", raw.to_str().unwrap()]);
  let backfill = timer.elapsed();
  let timer = Instant::now();
  env.ingest();
  let ingest = timer.elapsed();
  let end = seconds();
  let mut expected_docs = BTreeSet::new();
  let mut expected_exclusions = HashMap::<EventId, ExclusionReason>::new();
  for (id, addr, expires, oversized) in events {
    if oversized {
      expected_exclusions.insert(id, ExclusionReason::Size);
    } else if addr.as_ref().is_some_and(|addr| winners[addr].1 != id) {
      expected_exclusions.insert(id, ExclusionReason::Replaced);
    } else if expires.is_some_and(|at| at <= start) {
      expected_exclusions.insert(id, ExclusionReason::Expired);
    } else {
      assert!(
        expires.is_none_or(|at| at > end),
        "corpus expiry changed during the test"
      );
      expected_docs.insert(id);
    }
  }
  let (payload, searcher) = env.snapshot();
  assert_eq!(searcher.num_docs() as usize, expected_docs.len());
  let fields = Fields::default();
  for (ord, segment) in searcher.segment_readers().iter().enumerate() {
    for doc in segment.doc_ids_alive() {
      let event = fields
        .stored_event(&searcher, DocAddress::new(ord as u32, doc))
        .unwrap();
      assert!(
        expected_docs.remove(&event.id),
        "unexpected or duplicate indexed document"
      );
    }
  }
  assert!(expected_docs.is_empty());
  let db = env.meta();
  let mut replaced = 0;
  let mut expired = 0;
  let mut size = 0;
  for row in db.read().unwrap().exclusions().unwrap() {
    let (id, exclusion) = row.unwrap();
    assert_eq!(expected_exclusions.remove(&id), Some(exclusion.reason));
    assert_eq!(
      exclusion.reversible,
      exclusion.reason == ExclusionReason::Size
    );
    match exclusion.reason {
      ExclusionReason::Replaced => replaced += 1,
      ExclusionReason::Expired => expired += 1,
      ExclusionReason::Size => size += 1,
      _ => unreachable!(),
    }
  }
  assert!(expected_exclusions.is_empty());
  assert!(!env.metrics().contains("result=\"rejected_sig\""));
  assert_eq!(env.spool_files(), 0);
  println!(
    "corpus: input=200000 indexed={} replaced={replaced} expired={expired} size={size} commits={} backfill={:.2}s ingest={:.2}s",
    searcher.num_docs(),
    payload.batch,
    backfill.as_secs_f64(),
    ingest.as_secs_f64()
  );
}

// --- Graceful shutdown and visible database open -------------------------

/// A long-running `argus ingest` whose JSON log is captured in a file.
struct Running {
  child: Process,
  log: PathBuf,
}

impl Running {
  fn logs(&self) -> Vec<serde_json::Value> {
    parse_logs(&fs::read_to_string(&self.log).unwrap_or_default())
  }

  fn phase(&self, name: &str) -> Option<serde_json::Value> {
    phases(&self.logs(), name).into_iter().next()
  }

  fn signal(&self, signal: i32) {
    assert_eq!(unsafe { libc::kill(self.child.0.id() as i32, signal) }, 0);
  }

  fn wait_exit(&mut self, within: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
      if let Some(status) = self.child.0.try_wait().unwrap() {
        return status;
      }
      assert!(
        started.elapsed() < within,
        "ingest did not exit within {within:?}: {}",
        fs::read_to_string(&self.log).unwrap_or_default()
      );
      thread::sleep(Duration::from_millis(10));
    }
  }
}

fn parse_logs(text: &str) -> Vec<serde_json::Value> {
  text
    .lines()
    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
    .collect()
}

fn phases(logs: &[serde_json::Value], name: &str) -> Vec<serde_json::Value> {
  logs
    .iter()
    .filter(|line| line["fields"]["phase"] == name)
    .map(|line| line["fields"].clone())
    .collect()
}

fn position(logs: &[serde_json::Value], name: &str) -> usize {
  logs
    .iter()
    .position(|line| line["fields"]["phase"] == name)
    .unwrap_or_else(|| panic!("phase {name} missing in {logs:?}"))
}

impl Env {
  fn spawn(&self, name: &str, args: &[&str], vars: &[(&str, &str)]) -> Running {
    let log = self._dir.path().join(format!("{name}.log"));
    let mut command = self.command();
    command
      .args(args)
      .stdout(Stdio::from(File::create(&log).unwrap()));
    for (key, value) in vars {
      command.env(key, value);
    }
    Running {
      child: Process(command.spawn().unwrap()),
      log,
    }
  }

  fn current_if_published(&self) -> Option<u64> {
    current(&self.data.join("snapshots")).ok().flatten()
  }

  /// Run `ingest --once` and return its JSON log lines.
  fn once_logs(&self, vars: &[(&str, &str)]) -> Vec<serde_json::Value> {
    let mut command = self.command();
    command.args(["ingest", "--once"]);
    for (key, value) in vars {
      command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
      output.status.success(),
      "ingest --once failed: {}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    parse_logs(&String::from_utf8_lossy(&output.stdout))
  }

  /// Start a live ingest and wait until `events` spool records are committed and idle.
  fn live_ingest_with_committed_events(&self, name: &str, events: usize) -> Running {
    let batch: Vec<_> = (1..=events as u64)
      .map(|n| fixture(1, 1, n, vec![]))
      .collect();
    self.enter("backfill", "initial.jsonl", &batch);
    let ingest = self.spawn(name, &["ingest"], &[]);
    wait_until(|| self.spool_files() == 0 && self.current_if_published().is_some());
    wait_until(|| ingest.phase("writer_ready").is_some());
    ingest
  }
}

fn assert_open_phases(logs: &[serde_json::Value], repaired: bool) -> serde_json::Value {
  let started = position(logs, "meta_open_started");
  let finished = position(logs, "meta_open_finished");
  assert!(started < finished);
  let fields = &phases(logs, "meta_open_finished")[0];
  assert_eq!(fields["repaired"], repaired, "{fields}");
  assert!(fields["duration_ms"].is_u64(), "{fields}");
  if repaired {
    assert!(position(logs, "meta_repair_started") > started);
    assert!(position(logs, "meta_repair_started") < finished);
  } else {
    assert!(phases(logs, "meta_repair_started").is_empty());
  }
  // The phases carry fixed fields only: no key or value from the database.
  let text = serde_json::to_string(fields).unwrap();
  assert!(!text.contains("source_receipt") && !text.contains("tombstone"));
  fields.clone()
}

#[test]
fn sigterm_and_sigint_stop_ingest_cleanly_and_the_next_open_needs_no_repair() {
  for signal in [libc::SIGTERM, libc::SIGINT] {
    let env = Env::new("");
    let mut ingest = env.live_ingest_with_committed_events("live", 5);
    let generation = env.current();
    let signalled = Instant::now();
    ingest.signal(signal);
    let status = ingest.wait_exit(Duration::from_secs(30));
    assert_eq!(status.code(), Some(0), "signal {signal}");
    assert!(signalled.elapsed() < Duration::from_secs(20));
    let logs = ingest.logs();
    assert!(position(&logs, "shutdown_started") < position(&logs, "meta_close_finished"));
    assert!(position(&logs, "meta_close_finished") < position(&logs, "shutdown_finished"));
    assert_eq!(phases(&logs, "shutdown_started")[0]["bound_seconds"], 45);
    assert_eq!(env.current(), generation, "nothing is lost or invented");
    assert_eq!(env.snapshot().1.num_docs(), 5);
    assert!(env.metrics().contains("argus_ingest_safe_mode 0\n"));

    let logs = env.once_logs(&[]);
    assert_open_phases(&logs, false);
    assert!(env.metrics().contains("argus_meta_repairs_total 0\n"));
    assert!(env.metrics().contains("argus_meta_open_seconds "));
  }
}

#[test]
fn sigkill_forces_a_repair_on_the_next_open_and_logs_the_open_phases() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 5);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  let logs = env.once_logs(&[]);
  assert_open_phases(&logs, true);
  assert!(env.metrics().contains("argus_meta_repairs_total 1\n"));
  assert_eq!(env.snapshot().1.num_docs(), 5);
  // Repair leaves the file clean: the following open does not repair again.
  assert_open_phases(&env.once_logs(&[]), false);
}

#[test]
fn sigterm_in_safe_mode_exits_zero() {
  let env = Env::new("");
  env.enter("backfill", "initial.jsonl", &[fixture(1, 1, 1, vec![])]);
  env.ingest();
  fs::remove_file(env.data.join("meta.redb")).unwrap();
  let mut ingest = env.spawn("safe", &["ingest"], &[]);
  wait_until(|| {
    env.data.join("SAFE_MODE").is_file()
      && fs::read_to_string(env.data.join("ingest.prom"))
        .is_ok_and(|text| text.contains("argus_ingest_safe_mode 1\n"))
  });
  ingest.signal(libc::SIGTERM);
  assert_eq!(ingest.wait_exit(Duration::from_secs(10)).code(), Some(0));
  assert!(env.data.join("SAFE_MODE").is_file(), "the latch stays");
}

#[test]
fn sigterm_with_spool_pending_keeps_the_spool_position_fence() {
  let env = Env::new("batch_events = 2\nspool_batch_events = 2");
  let events: Vec<_> = (1..=300).map(|n| fixture(1, 1, n, vec![])).collect();
  let file = env.enter("backfill", "pending.jsonl", &events);
  let length = file.metadata().unwrap().len();
  let mut ingest = env.spawn("live", &["ingest"], &[]);
  wait_until(|| {
    env
      .current_if_published()
      .is_some_and(|generation| generation >= 3)
  });
  ingest.signal(libc::SIGTERM);
  assert_eq!(ingest.wait_exit(Duration::from_secs(30)).code(), Some(0));

  let (payload, searcher) = env.snapshot();
  let committed = searcher.num_docs();
  let position = payload.spool.values().next().unwrap().clone();
  assert!(
    !position.complete && position.offset > 0 && position.offset < length,
    "the test must stop ingest in the middle of the spool file"
  );
  assert!(file.exists(), "a partly consumed spool file is kept");
  let consumed = fs::read(&file).unwrap()[..position.offset as usize]
    .iter()
    .filter(|byte| **byte == b'\n')
    .count() as u64;
  assert_eq!(
    consumed, committed,
    "the position matches committed documents"
  );
  assert!(committed < 300);

  let logs = env.once_logs(&[]);
  assert_open_phases(&logs, false);
  assert_eq!(env.snapshot().1.num_docs(), 300);
  assert!(!file.exists());
  assert!(!env.metrics().contains("result=\"duplicate\""));
}

#[test]
#[cfg(debug_assertions)]
fn a_shutdown_that_exceeds_the_bound_exits_nonzero_with_a_fixed_reason() {
  let env = Env::new("shutdown_seconds = 1");
  let mut ingest = env.live_ingest_with_committed_events("live", 3);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  env.ingest();
  let mut ingest = env.spawn(
    "stuck",
    &["ingest"],
    &[("ARGUS_TEST_PAUSE", "shutdown_close")],
  );
  wait_until(|| ingest.phase("writer_ready").is_some());
  let signalled = Instant::now();
  ingest.signal(libc::SIGTERM);
  let status = ingest.wait_exit(Duration::from_secs(20));
  assert_eq!(status.code(), Some(1));
  assert!(signalled.elapsed() >= Duration::from_secs(1));
  let timeout = ingest
    .phase("shutdown_timeout")
    .expect("fixed reason is logged");
  assert_eq!(timeout["reason"], "bound_exceeded");
  // The control: a stopped-too-late process is a kill and the next open repairs.
  assert_open_phases(&env.once_logs(&[]), true);
}

#[test]
#[cfg(debug_assertions)]
fn sigterm_during_a_repair_exits_without_the_safety_latch_and_loses_nothing() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 5);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();

  let mut open = env.spawn(
    "interrupted",
    &["ingest"],
    &[("ARGUS_TEST_META_OPEN_DELAY_MS", "30000")],
  );
  wait_until(|| open.phase("meta_repair_started").is_some());
  let signalled = Instant::now();
  open.signal(libc::SIGTERM);
  assert_eq!(open.wait_exit(Duration::from_secs(10)).code(), Some(0));
  assert!(signalled.elapsed() < Duration::from_secs(5));
  assert!(open.phase("meta_open_finished").is_none());
  assert!(open.phase("shutdown_during_meta_open").is_some());
  assert!(!env.data.join("SAFE_MODE").exists());

  let logs = env.once_logs(&[]);
  assert_open_phases(&logs, true);
  assert_eq!(env.snapshot().1.num_docs(), 5);
  assert!(!env.data.join("SAFE_MODE").exists());
}

#[test]
#[cfg(debug_assertions)]
fn a_long_open_logs_bounded_progress_lines() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 5);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  let started = Instant::now();
  let logs = env.once_logs(&[
    ("ARGUS_TEST_META_OPEN_DELAY_MS", "1500"),
    ("ARGUS_TEST_META_OPEN_TICK_MS", "200"),
  ]);
  let elapsed = started.elapsed();
  let ticks = phases(&logs, "meta_open_progress");
  let repairing: Vec<_> = ticks
    .iter()
    .filter(|tick| tick["stage"] == "open" && tick["repair"] == true)
    .collect();
  assert!(
    repairing.len() >= 3,
    "ticks while the repair runs: {ticks:?}"
  );
  assert!(
    ticks.len() as u128 <= elapsed.as_millis() / 200 + 2,
    "bounded rate"
  );
  for tick in &ticks {
    assert!(tick["elapsed_seconds"].is_u64(), "{tick}");
    assert!(tick["stage"] == "validate" || tick["stage"] == "open");
  }
  assert!(!phases(&logs, "meta_repair_progress").is_empty());
}

/// Measurement helper, not a regression test: writes `ARGUS_FIXTURE_COUNT` signed kind 1 events
/// from author `ARGUS_FIXTURE_SEED` to the JSONL file `ARGUS_FIXTURE_OUT`, for `argus backfill`.
/// Events differ between seeds, so each file makes a live ingest commit new documents.
#[test]
#[ignore = "measurement helper (docs/history/shutdown-report.md)"]
fn write_fixture_events() {
  let out = std::env::var("ARGUS_FIXTURE_OUT").expect("ARGUS_FIXTURE_OUT");
  let count: u64 = std::env::var("ARGUS_FIXTURE_COUNT")
    .expect("ARGUS_FIXTURE_COUNT")
    .parse()
    .unwrap();
  let seed: u8 = std::env::var("ARGUS_FIXTURE_SEED")
    .expect("ARGUS_FIXTURE_SEED")
    .parse()
    .unwrap();
  let mut file = BufWriter::new(File::create(out).unwrap());
  for n in 0..count {
    serde_json::to_writer(&mut file, &fixture(seed, 1, seconds() - n, vec![])).unwrap();
    file.write_all(b"\n").unwrap();
  }
  file.flush().unwrap();
}

#[test]
#[cfg(debug_assertions)]
fn a_one_shot_run_stopped_during_its_open_or_its_drain_exits_nonzero() {
  let env = Env::new("batch_events = 2\nspool_batch_events = 2");
  let mut ingest = env.live_ingest_with_committed_events("live", 3);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();

  // Stopped while the open repairs: the caller must not take it for a finished run.
  let mut open = env.spawn(
    "once-open",
    &["ingest", "--once"],
    &[("ARGUS_TEST_META_OPEN_DELAY_MS", "30000")],
  );
  wait_until(|| open.phase("meta_repair_started").is_some());
  open.signal(libc::SIGTERM);
  assert_eq!(open.wait_exit(Duration::from_secs(10)).code(), Some(1));
  assert!(open.phase("shutdown_during_meta_open").is_some());

  // Stopped in the middle of the drain: closes cleanly, reports failure, the rest is still there.
  let events: Vec<_> = (100..400).map(|n| fixture(2, 1, n, vec![])).collect();
  let file = env.enter("backfill", "drain.jsonl", &events);
  let mut drain = env.spawn("once-drain", &["ingest", "--once"], &[]);
  wait_until(|| drain.phase("writer_ready").is_some());
  drain.signal(libc::SIGTERM);
  assert_eq!(drain.wait_exit(Duration::from_secs(30)).code(), Some(1));
  assert!(drain.phase("shutdown_finished").is_some());
  assert!(file.exists(), "an unfinished drain keeps its spool file");
  let logs = env.once_logs(&[]);
  assert_open_phases(&logs, false);
  assert_eq!(env.snapshot().1.num_docs(), 303);
  assert!(!file.exists());
}

// ---------------------------------------------------------------------------------------------
// D45: a cleanly closed metadata file is opened without the copy and the full integrity check.
// The full check runs from a bounded schedule instead.
// ---------------------------------------------------------------------------------------------

const CLEAN_CLOSE: &str = "clean_close";

impl Env {
  fn state_path(&self) -> PathBuf {
    self.data.join("meta-check.json")
  }

  fn check_state(&self) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(self.state_path()).ok()?).ok()
  }

  fn edit_state(&self, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut state = self.check_state().expect("the check state exists");
    edit(&mut state);
    fs::write(self.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();
  }

  /// Create a store, stop it with SIGTERM and leave a cleanly closed file.
  fn cleanly_closed(&self, settings_events: usize) {
    let mut ingest = self.live_ingest_with_committed_events("seed", settings_events);
    // The first export runs beside the writer; a stop before it finished would leave none.
    wait_until(|| argus_panoptes::newest_export(&self.backup).is_some());
    ingest.signal(libc::SIGTERM);
    assert_eq!(ingest.wait_exit(Duration::from_secs(30)).code(), Some(0));
  }
}

fn assert_fast_path(logs: &[serde_json::Value]) {
  let skipped = phases(logs, "meta_validate_skipped");
  assert_eq!(skipped.len(), 1, "{logs:?}");
  assert_eq!(skipped[0]["reason"], CLEAN_CLOSE);
  for name in [
    "meta_validate_started",
    "meta_validate_finished",
    "meta_repair_started",
  ] {
    assert!(phases(logs, name).is_empty(), "{name} on the fast path");
  }
  assert_open_phases(logs, false);
}

fn assert_copy_path(logs: &[serde_json::Value], repaired: bool) {
  assert!(phases(logs, "meta_validate_skipped").is_empty(), "{logs:?}");
  assert!(position(logs, "meta_validate_started") < position(logs, "meta_validate_finished"));
  assert_open_phases(logs, repaired);
}

#[test]
fn a_clean_stop_lets_the_next_start_skip_the_copy_and_the_full_check() {
  let env = Env::new("");
  env.cleanly_closed(5);
  let started = Instant::now();
  let logs = env.once_logs(&[]);
  assert_fast_path(&logs);
  assert!(started.elapsed() < Duration::from_secs(20));
  assert_eq!(env.snapshot().1.num_docs(), 5);
  assert!(env.metrics().contains("argus_meta_repairs_total 0\n"));
  // Skipping is repeatable: nothing about the fast start dirties the next one.
  assert_fast_path(&env.once_logs(&[]));
}

#[test]
fn a_kill_makes_the_next_start_copy_check_and_repair_then_the_one_after_is_fast() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 5);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  let logs = env.once_logs(&[]);
  assert_copy_path(&logs, true);
  assert_eq!(env.snapshot().1.num_docs(), 5);
  assert_fast_path(&env.once_logs(&[]));
}

#[test]
fn a_corrupted_clean_file_falls_back_and_enters_safe_mode() {
  // "pages": the body of the file is overwritten. redb panics on some of it instead of failing,
  // which used to abort the start with status 101.
  for damage in ["garbage", "truncated", "header", "pages"] {
    let env = Env::new("");
    env.cleanly_closed(3);
    let meta = env.data.join("meta.redb");
    match damage {
      "garbage" => fs::write(&meta, b"not a database").unwrap(),
      "truncated" => {
        let bytes = fs::read(&meta).unwrap();
        fs::write(&meta, &bytes[..bytes.len() / 2]).unwrap();
      }
      "pages" => {
        use std::os::unix::fs::FileExt;
        let file = fs::OpenOptions::new().write(true).open(&meta).unwrap();
        let length = file.metadata().unwrap().len();
        file
          .write_all_at(&vec![0xA5u8; (length - 8 * 1024) as usize], 8 * 1024)
          .unwrap();
      }
      _ => {
        let mut bytes = fs::read(&meta).unwrap();
        for byte in &mut bytes[..512] {
          *byte ^= 0xA5;
        }
        fs::write(&meta, bytes).unwrap();
      }
    }
    let output = env.command().args(["ingest", "--once"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{damage}");
    let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
    assert!(
      phases(&logs, "meta_validate_skipped").is_empty(),
      "{damage}"
    );
    assert!(
      !phases(&logs, "meta_validate_started").is_empty(),
      "{damage}"
    );
    assert!(env.metrics().contains("argus_ingest_safe_mode 1\n"));
    assert!(env.data.join("SAFE_MODE").is_file());
  }
}

#[test]
fn a_clean_close_that_cannot_be_proven_keeps_the_copy_path() {
  // A missing, unreadable, failed or foreign record is not proof, even though redb would open
  // the file without a repair.
  type Spoil = fn(&Env);
  let cases: [(&str, Spoil); 6] = [
    ("state missing", |env| {
      fs::remove_file(env.state_path()).unwrap()
    }),
    ("state garbage", |env| {
      fs::write(env.state_path(), b"{not json").unwrap()
    }),
    ("state empty", |env| {
      fs::write(env.state_path(), b"").unwrap()
    }),
    ("failed marker", |env| {
      env.edit_state(|state| {
        state["failed"] = json!(true);
        state["failure_reason"] = json!("integrity_failed");
      })
    }),
    ("replaced file", |env| {
      let meta = env.data.join("meta.redb");
      let copy = env.data.join("meta.copy");
      fs::copy(&meta, &copy).unwrap();
      fs::rename(&copy, &meta).unwrap();
    }),
    ("symlinked file", |env| {
      let meta = env.data.join("meta.redb");
      let target = env.data.join("meta.target");
      fs::rename(&meta, &target).unwrap();
      std::os::unix::fs::symlink(&target, &meta).unwrap();
    }),
  ];
  for (name, spoil) in cases {
    let env = Env::new("");
    env.cleanly_closed(3);
    assert!(
      env.check_state().is_some(),
      "{name}: the seed start records its check"
    );
    spoil(&env);
    let logs = env.once_logs(&[]);
    assert_copy_path(&logs, false);
    // The full check passed, so it is recorded and the next start is fast again.
    let state = env
      .check_state()
      .unwrap_or_else(|| panic!("{name}: state rewritten"));
    assert_eq!(state["failed"], false, "{name}");
    if name != "symlinked file" {
      assert_fast_path(&env.once_logs(&[]));
    }
  }
}

#[test]
fn restore_and_accept_loss_always_use_the_copy_path() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let export = env.export();
  let logs = {
    let mut command = env.command();
    command.args([
      "ingest",
      "--once",
      "--restore-meta",
      export.to_str().unwrap(),
    ]);
    let output = command.output().unwrap();
    assert!(output.status.success());
    parse_logs(&String::from_utf8_lossy(&output.stdout))
  };
  assert!(
    phases(&logs, "meta_validate_skipped").is_empty(),
    "{logs:?}"
  );
  assert!(!phases(&logs, "meta_validate_started").is_empty());
}

fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap()
    .as_secs()
}

fn meta_check_command(env: &Env) -> Command {
  let mut command = env.command();
  command.arg("meta-check");
  command
}

#[test]
fn the_meta_check_command_checks_a_copy_and_records_success_or_failure() {
  let env = Env::new("");
  env.cleanly_closed(4);
  let meta = env.data.join("meta.redb");
  let before = fs::read(&meta).unwrap();
  let output = meta_check_command(&env).output().unwrap();
  assert!(
    output.status.success(),
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  assert_eq!(phases(&logs, "meta_check_finished")[0]["result"], "success");
  assert_eq!(
    fs::read(&meta).unwrap(),
    before,
    "the original is untouched"
  );
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], false);
  assert!(state["last_success_unix"].as_u64().unwrap() + 60 > unix_now());

  // A damaged file fails the command, records the failure and is never repaired in place.
  fs::write(&meta, b"not a database").unwrap();
  let damaged = fs::read(&meta).unwrap();
  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(output.status.code(), Some(1));
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  let finished = phases(&logs, "meta_check_finished");
  assert_eq!(finished[0]["result"], "failed");
  assert_eq!(finished[0]["reason"], "integrity_failed");
  assert_eq!(fs::read(&meta).unwrap(), damaged);
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], true);
  assert_eq!(state["failure_reason"], "integrity_failed");
}

#[test]
fn the_meta_check_command_refuses_to_run_against_a_live_writer() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 3);
  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(output.status.code(), Some(1));
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  // The writer holds the data directory lock, which is what the check takes first (D46).
  assert_eq!(phases(&logs, "meta_check_finished")[0]["reason"], "locked");
  ingest.signal(libc::SIGTERM);
  assert_eq!(ingest.wait_exit(Duration::from_secs(30)).code(), Some(0));
}

// ---------------------------------------------------------------------------------------------
// D46 rework 1 (docs/history/shutdown-report.md, "Rework 1"): the validated file is the file that is
// opened; the full check holds the data directory lock; a failed or interrupted check never leaves
// an old success trusted; no immediate exit once the writable handle exists.
// ---------------------------------------------------------------------------------------------

use sha2::{Digest, Sha256};

fn digest(path: &Path) -> Vec<u8> {
  Sha256::digest(fs::read(path).unwrap()).to_vec()
}

impl Env {
  fn release(&self, name: &str) -> PathBuf {
    self._dir.path().join(name)
  }

  fn gate_vars(&self, phase: &str) -> (String, PathBuf) {
    let release = self.release(&format!("release-{phase}"));
    (format!("{phase}:{}", release.display()), release)
  }

  /// A clean, valid store that belongs to another deployment.
  fn foreign_store() -> (Env, PathBuf) {
    let foreign = Env::new("");
    foreign.enter("backfill", "foreign.jsonl", &[fixture(2, 1, 1, vec![])]);
    foreign.ingest();
    let meta = foreign.data.join("meta.redb");
    (foreign, meta)
  }
}

#[test]
#[cfg(debug_assertions)]
fn a_file_swapped_in_after_the_snapshot_is_neither_written_nor_adopted() {
  for swap in ["foreign file", "symlink to a foreign file"] {
    let (foreign, foreign_meta) = Env::foreign_store();
    let foreign_hash = digest(&foreign_meta);
    let env = Env::new("");
    env.cleanly_closed(3);
    let (gate, release) = env.gate_vars("meta_after_snapshot");
    let mut run = env.spawn("swap", &["ingest", "--once"], &[("ARGUS_TEST_GATE", &gate)]);
    wait_until(|| run.phase("meta_after_snapshot").is_some());
    let meta = env.data.join("meta.redb");
    let staged = env.data.join("staged");
    match swap {
      "foreign file" => fs::copy(&foreign_meta, &staged).map(drop).unwrap(),
      _ => std::os::unix::fs::symlink(&foreign_meta, &staged).unwrap(),
    }
    fs::rename(&staged, &meta).unwrap();
    File::create(&release).unwrap();
    let status = run.wait_exit(Duration::from_secs(60));
    let logs = run.logs();
    assert_eq!(status.code(), Some(1), "{swap}: rejected, not adopted");
    assert!(env.data.join("SAFE_MODE").is_file(), "{swap}");
    assert_eq!(digest(&meta), foreign_hash, "{swap}: not written");
    assert_eq!(digest(&foreign_meta), foreign_hash, "{swap}");
    let fallback = phases(&logs, "meta_validate_fallback");
    assert_eq!(fallback.len(), 1, "{swap}: {logs:?}");
    assert_eq!(fallback[0]["reason"], "file_replaced", "{swap}");
    drop(foreign);
  }
}

#[test]
#[cfg(debug_assertions)]
fn a_hard_link_added_after_the_snapshot_sends_the_start_to_the_copy_path() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let (gate, release) = env.gate_vars("meta_after_snapshot");
  let mut run = env.spawn("link", &["ingest", "--once"], &[("ARGUS_TEST_GATE", &gate)]);
  wait_until(|| run.phase("meta_after_snapshot").is_some());
  fs::hard_link(env.data.join("meta.redb"), env.data.join("meta.link")).unwrap();
  File::create(&release).unwrap();
  assert_eq!(run.wait_exit(Duration::from_secs(60)).code(), Some(0));
  let logs = run.logs();
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback.len(), 1, "{logs:?}");
  assert_eq!(fallback[0]["reason"], "unusual_file");
  assert_copy_path(&logs, false);
  assert_eq!(env.snapshot().1.num_docs(), 3);
}

#[test]
#[cfg(debug_assertions)]
fn a_full_check_is_recorded_for_the_file_it_copied_not_for_its_replacement() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let (gate, release) = env.gate_vars("meta_check_copied");
  let mut check = meta_check_command(&env);
  let log = env.release("check.log");
  check
    .env("ARGUS_TEST_GATE", &gate)
    .stdout(Stdio::from(File::create(&log).unwrap()));
  let mut check = Process(check.spawn().unwrap());
  wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("meta_check_copied")));
  // A different file takes the place of the one that was copied.
  let meta = env.data.join("meta.redb");
  let replacement = env.data.join("replacement");
  fs::copy(&meta, &replacement).unwrap();
  fs::rename(&replacement, &meta).unwrap();
  File::create(&release).unwrap();
  assert!(check.0.wait().unwrap().success());
  let logs = env.once_logs(&[]);
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback.len(), 1, "{logs:?}");
  assert_eq!(fallback[0]["reason"], "file_replaced");
}

#[test]
fn the_meta_check_refuses_while_the_data_directory_lock_is_held() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let lock = File::options()
    .read(true)
    .write(true)
    .open(env.data.join(".ingest.lock"))
    .unwrap();
  lock.try_lock().unwrap();
  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(output.status.code(), Some(1));
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  let finished = phases(&logs, "meta_check_finished");
  assert_eq!(finished[0]["result"], "failed");
  assert_eq!(finished[0]["reason"], "locked");
  assert!(phases(&logs, "meta_check_copied").is_empty());
  drop(lock);
  assert!(meta_check_command(&env).output().unwrap().status.success());
}

#[test]
#[cfg(debug_assertions)]
fn the_meta_check_keeps_the_lock_from_the_copy_to_the_published_record() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let (gate, release) = env.gate_vars("meta_check_copied");
  let log = env.release("check.log");
  let mut check = meta_check_command(&env);
  check
    .env("ARGUS_TEST_GATE", &gate)
    .stdout(Stdio::from(File::create(&log).unwrap()));
  let mut check = Process(check.spawn().unwrap());
  wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("meta_check_copied")));
  // A writer that starts now must not get the file while it is being checked.
  let output = env.command().args(["ingest", "--once"]).output().unwrap();
  assert!(
    !output.status.success(),
    "ingest started under a running check: {}",
    String::from_utf8_lossy(&output.stdout)
  );
  File::create(&release).unwrap();
  assert!(check.0.wait().unwrap().success());
  assert_fast_path(&env.once_logs(&[]));
}

#[test]
#[cfg(debug_assertions)]
fn a_check_that_cannot_record_its_start_does_not_run() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let output = meta_check_command(&env)
    .env("ARGUS_TEST_META_STATE_FAIL_AFTER", "0")
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(1));
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  assert_eq!(
    phases(&logs, "meta_check_finished")[0]["reason"],
    "state_unwritable"
  );
  assert!(phases(&logs, "meta_check_copied").is_empty());
}

#[test]
#[cfg(debug_assertions)]
fn a_check_whose_final_state_write_fails_leaves_the_proof_invalidated() {
  // The first write invalidates the old proof, the second would record the result.
  let env = Env::new("");
  env.cleanly_closed(3);
  assert!(
    env.check_state().unwrap()["last_success_unix"]
      .as_u64()
      .unwrap()
      > 0
  );
  let output = meta_check_command(&env)
    .env("ARGUS_TEST_META_STATE_FAIL_AFTER", "1")
    .output()
    .unwrap();
  // The check passed but could not be recorded: that is not a success the next start may trust.
  assert!(!output.status.success());
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], true);
  assert_eq!(state["failure_reason"], "check_incomplete");
  let logs = env.once_logs(&[]);
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback.len(), 1, "{logs:?}");
  assert_eq!(fallback[0]["reason"], "check_failed");
  assert_copy_path(&logs, false);

  // A failed check whose result cannot be recorded stays visible as a failure.
  let meta = env.data.join("meta.redb");
  {
    use std::os::unix::fs::FileExt;
    let file = fs::OpenOptions::new().write(true).open(&meta).unwrap();
    let length = file.metadata().unwrap().len();
    assert!(length > 16 * 1024, "the test needs data pages: {length}");
    file
      .write_all_at(&vec![0xA5u8; (length - 8 * 1024) as usize], 8 * 1024)
      .unwrap();
  }
  let output = meta_check_command(&env)
    .env("ARGUS_TEST_META_STATE_FAIL_AFTER", "1")
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(1));
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], true);
  env.expect_safe();
  assert!(env.metrics().contains("argus_meta_check_failed 1\n"));
}

#[test]
#[cfg(debug_assertions)]
fn a_check_stopped_by_sigterm_leaves_no_old_success_trusted() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let before = env.check_state().unwrap();
  assert_eq!(before["failed"], false);
  let (gate, _never) = env.gate_vars("meta_check_copied");
  let log = env.release("check.log");
  let mut check = meta_check_command(&env);
  check
    .env("ARGUS_TEST_GATE", &gate)
    .stdout(Stdio::from(File::create(&log).unwrap()));
  let mut check = Process(check.spawn().unwrap());
  wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("meta_check_copied")));
  assert_eq!(unsafe { libc::kill(check.0.id() as i32, libc::SIGTERM) }, 0);
  assert!(!check.0.wait().unwrap().success());
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], true);
  assert_eq!(state["failure_reason"], "check_incomplete");
  assert_eq!(state["last_success_unix"], before["last_success_unix"]);
  // The stop was clean for the original: it still opens without repair, but only on the copy path.
  let logs = env.once_logs(&[]);
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback[0]["reason"], "check_failed");
  assert_copy_path(&logs, false);
  assert_fast_path(&env.once_logs(&[]));
}

#[test]
fn a_failed_check_sends_the_next_clean_start_to_the_copy_path_with_a_fixed_reason() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let meta = env.data.join("meta.redb");
  {
    use std::os::unix::fs::FileExt;
    let file = fs::OpenOptions::new().write(true).open(&meta).unwrap();
    let length = file.metadata().unwrap().len();
    file
      .write_all_at(&vec![0xA5u8; (length - 8 * 1024) as usize], 8 * 1024)
      .unwrap();
  }
  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(
    output.status.code(),
    Some(1),
    "{}",
    String::from_utf8_lossy(&output.stderr)
  );
  let output = env.command().args(["ingest", "--once"]).output().unwrap();
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback.len(), 1, "{logs:?}");
  assert_eq!(fallback[0]["reason"], "check_failed");
}

#[test]
#[cfg(debug_assertions)]
fn a_signal_during_the_writable_open_of_a_clean_file_closes_it_cleanly() {
  for case in ["a clean stop", "after a kill"] {
    let env = Env::new("");
    if case == "a clean stop" {
      env.cleanly_closed(3);
    } else {
      let mut ingest = env.live_ingest_with_committed_events("live", 3);
      ingest.child.0.kill().unwrap();
      ingest.child.0.wait().unwrap();
    }
    let (gate, release) = env.gate_vars("meta_after_writable_open");
    let mut run = env.spawn("signalled", &["ingest"], &[("ARGUS_TEST_GATE", &gate)]);
    wait_until(|| run.phase("meta_after_writable_open").is_some());
    run.signal(libc::SIGTERM);
    thread::sleep(Duration::from_millis(400));
    assert!(
      run.child.0.try_wait().unwrap().is_none(),
      "{case}: no immediate exit with the writable handle open"
    );
    File::create(&release).unwrap();
    assert_eq!(
      run.wait_exit(Duration::from_secs(60)).code(),
      Some(0),
      "{case}"
    );
    let logs = run.logs();
    assert!(
      phases(&logs, "shutdown_during_meta_open").is_empty(),
      "{case}"
    );
    assert!(position(&logs, "meta_close_finished") < position(&logs, "shutdown_finished"));
    // The stop left a clean file: the next start needs neither a repair nor the copy.
    assert_fast_path(&env.once_logs(&[]));
  }
}

#[test]
fn ingest_has_no_in_process_integrity_check() {
  // D46: the full check runs only against a stopped store, so the schedule settings are gone.
  let env = Env::new("meta_check_hours = 1\n");
  let output = env.command().args(["ingest", "--once"]).output().unwrap();
  assert!(!output.status.success(), "the retired setting is rejected");

  // And a running ingest never starts one, even with a stale record.
  let env = Env::new("");
  env.cleanly_closed(3);
  env.edit_state(|state| state["last_success_unix"] = json!(1));
  let mut ingest = env.spawn("live", &["ingest"], &[]);
  wait_until(|| ingest.phase("writer_ready").is_some());
  thread::sleep(Duration::from_secs(2));
  let logs = ingest.logs();
  assert!(phases(&logs, "meta_check_started").is_empty());
  assert!(phases(&logs, "meta_check_copied").is_empty());
  ingest.signal(libc::SIGTERM);
  assert_eq!(ingest.wait_exit(Duration::from_secs(30)).code(), Some(0));
}

#[test]
fn the_redb_probe_still_guards_against_a_process_outside_the_lock_protocol() {
  let env = Env::new("");
  env.cleanly_closed(3);
  // Something that opens the file without taking `.ingest.lock`.
  let held = env.meta();
  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(output.status.code(), Some(1));
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  assert_eq!(phases(&logs, "meta_check_finished")[0]["reason"], "in_use");
  drop(held);
  assert!(meta_check_command(&env).output().unwrap().status.success());
}

// ---------------------------------------------------------------------------------------------
// Round 3 (docs/history/shutdown-report.md, "Round 3"): a linked file never keeps a proof; a rejected fast
// open drops the database before an immediate exit is allowed; the repair window is narrow.
// ---------------------------------------------------------------------------------------------

#[test]
#[cfg(debug_assertions)]
fn a_check_interrupted_with_a_hard_link_present_leaves_no_old_success_trusted() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let before = env.check_state().unwrap();
  assert_eq!(before["failed"], false);
  let link = env.data.join("meta.link");
  fs::hard_link(env.data.join("meta.redb"), &link).unwrap();
  let (gate, _never) = env.gate_vars("meta_check_copied");
  let log = env.release("check.log");
  let mut check = meta_check_command(&env);
  check
    .env("ARGUS_TEST_GATE", &gate)
    .stdout(Stdio::from(File::create(&log).unwrap()));
  let mut check = Process(check.spawn().unwrap());
  wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("meta_check_copied")));
  assert_eq!(unsafe { libc::kill(check.0.id() as i32, libc::SIGTERM) }, 0);
  assert!(!check.0.wait().unwrap().success());
  fs::remove_file(&link).unwrap();
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], true, "the old proof must not survive");
  let logs = env.once_logs(&[]);
  let fallback = phases(&logs, "meta_validate_fallback");
  assert_eq!(fallback.len(), 1, "{logs:?}");
  assert_eq!(fallback[0]["reason"], "check_failed");
}

#[test]
fn a_check_of_a_hard_linked_file_refuses_and_never_keeps_or_regains_the_proof() {
  for damaged in [false, true] {
    let env = Env::new("");
    env.cleanly_closed(3);
    let meta = env.data.join("meta.redb");
    if damaged {
      use std::os::unix::fs::FileExt;
      let file = fs::OpenOptions::new().write(true).open(&meta).unwrap();
      let length = file.metadata().unwrap().len();
      file
        .write_all_at(&vec![0xA5u8; (length - 8 * 1024) as usize], 8 * 1024)
        .unwrap();
    }
    let link = env.data.join("meta.link");
    fs::hard_link(&meta, &link).unwrap();
    let output = meta_check_command(&env).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "damaged: {damaged}");
    let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
    let finished = phases(&logs, "meta_check_finished");
    assert_eq!(finished[0]["result"], "failed");
    assert_eq!(
      finished[0]["reason"],
      if damaged {
        "integrity_failed"
      } else {
        "unusual_file"
      }
    );
    // The link goes away again: the file is plain and still carries no proof.
    fs::remove_file(&link).unwrap();
    let state = env.check_state().unwrap();
    assert_eq!(state["failed"], true, "damaged: {damaged}");
    let output = env.command().args(["ingest", "--once"]).output().unwrap();
    let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
    let fallback = phases(&logs, "meta_validate_fallback");
    assert_eq!(fallback.len(), 1, "damaged {damaged}: {logs:?}");
    assert_eq!(fallback[0]["reason"], "check_failed");
  }
}

#[test]
#[cfg(debug_assertions)]
fn a_stop_while_a_rejected_fast_open_is_leaving_does_not_dirty_the_file() {
  let env = Env::new("");
  env.cleanly_closed(3);
  let (snapshot_gate, snapshot_release) = env.gate_vars("meta_after_snapshot");
  let (rejected_gate, rejected_release) = env.gate_vars("meta_rejected");
  let mut run = env.spawn(
    "rejected",
    &["ingest", "--once"],
    &[(
      "ARGUS_TEST_GATE",
      &format!("{snapshot_gate},{rejected_gate}"),
    )],
  );
  wait_until(|| run.phase("meta_after_snapshot").is_some());
  let link = env.data.join("meta.link");
  fs::hard_link(env.data.join("meta.redb"), &link).unwrap();
  File::create(&snapshot_release).unwrap();
  wait_until(|| run.phase("meta_rejected").is_some());
  // The branch is leaving with the file that was opened for writing. A stop now must not end the
  // process before that database is closed.
  run.signal(libc::SIGTERM);
  thread::sleep(Duration::from_millis(300));
  File::create(&rejected_release).unwrap();
  let _ = run.wait_exit(Duration::from_secs(60));
  fs::remove_file(&link).unwrap();
  assert_fast_path(&env.once_logs(&[]));
}

#[test]
#[cfg(debug_assertions)]
fn a_signal_in_the_last_repair_stage_does_not_exit_immediately() {
  let env = Env::new("");
  let mut ingest = env.live_ingest_with_committed_events("live", 5);
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  let mut open = env.spawn(
    "last-stage",
    &["ingest"],
    &[("ARGUS_TEST_META_OPEN_DELAY_MS", "2500")],
  );
  // redb reports the repair in stages; the last one is followed by the writable initialization.
  wait_until(|| {
    phases(&open.logs(), "meta_repair_progress")
      .iter()
      .any(|stage| stage["progress"].as_f64().is_some_and(|value| value >= 0.9))
  });
  open.signal(libc::SIGTERM);
  thread::sleep(Duration::from_millis(700));
  assert!(
    open.child.0.try_wait().unwrap().is_none(),
    "no immediate exit once the repair is past its last stage"
  );
  assert_eq!(open.wait_exit(Duration::from_secs(60)).code(), Some(0));
  assert!(open.phase("shutdown_during_meta_open").is_none());
  assert_fast_path(&env.once_logs(&[]));
}

// ---------------------------------------------------------------------------------------------
// Metadata schema 1 (docs/history/schema2.md): a store of the previous release is
// not damaged. The check reports it as such and leaves its record alone; a start refuses it
// before copying the file, so neither can mark it failed or latch safe mode.
// ---------------------------------------------------------------------------------------------

/// Mark the stopped store's metadata as schema 1, as the previous release wrote its header.
fn mark_schema_one(env: &Env) {
  let db = redb::Database::open(env.data.join("meta.redb")).unwrap();
  let tx = db.begin_write().unwrap();
  tx.open_table(redb::TableDefinition::<&str, u64>::new("header"))
    .unwrap()
    .insert("schema_version", argus_meta::legacy::SCHEMA_VERSION)
    .unwrap();
  tx.commit().unwrap();
}

#[test]
fn a_schema_one_store_is_reported_as_such_and_never_copied_or_marked_failed() {
  let env = Env::new("");
  env.cleanly_closed(3);
  assert!(meta_check_command(&env).output().unwrap().status.success());
  mark_schema_one(&env);
  let meta = env.data.join("meta.redb");
  let before = fs::read(&meta).unwrap();
  let state = env.check_state().unwrap();
  assert_eq!(state["failed"], false);

  let output = meta_check_command(&env).output().unwrap();
  assert_eq!(
    output.status.code(),
    Some(1),
    "the store cannot be used as it is"
  );
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  let finished = phases(&logs, "meta_check_finished");
  assert_eq!(finished[0]["result"], "skipped", "{logs:?}");
  assert_eq!(finished[0]["reason"], "schema_one");
  assert!(phases(&logs, "meta_check_copied").is_empty());
  assert_eq!(
    env.check_state().unwrap(),
    state,
    "the record is left alone"
  );

  let output = env.command().args(["ingest", "--once"]).output().unwrap();
  assert!(!output.status.success());
  let said = format!(
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(said.contains("argus meta-migrate"), "{said}");
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  assert!(
    phases(&logs, "meta_validate_started").is_empty(),
    "refused before the copy: {logs:?}"
  );
  assert_eq!(phases(&logs, "meta_open_failed")[0]["reason"], "schema_one");
  assert!(!env.data.join("SAFE_MODE").exists());
  assert_eq!(env.check_state().unwrap(), state);
  assert_eq!(fs::read(&meta).unwrap(), before, "the file is untouched");
}

#[test]
fn meta_migrate_refuses_while_the_data_directory_lock_is_held() {
  let env = Env::new("");
  env.cleanly_closed(3);
  mark_schema_one(&env);
  let meta = env.data.join("meta.redb");
  let before = fs::read(&meta).unwrap();
  let lock = File::options()
    .read(true)
    .write(true)
    .open(env.data.join(".ingest.lock"))
    .unwrap();
  lock.try_lock().unwrap();
  let output = env.command().arg("meta-migrate").output().unwrap();
  assert_eq!(output.status.code(), Some(1));
  let said = format!(
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(said.contains("ingest is running"), "{said}");
  let logs = parse_logs(&String::from_utf8_lossy(&output.stdout));
  assert!(phases(&logs, "meta_migrate_started").is_empty(), "{said}");
  assert_eq!(fs::read(&meta).unwrap(), before, "the file is untouched");
  let names: Vec<_> = fs::read_dir(&env.data)
    .unwrap()
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .filter(|name| name.starts_with("meta-schema1-") || name.starts_with(".meta-migrate-"))
    .collect();
  assert_eq!(names, Vec::<String>::new(), "nothing is staged or kept");
  drop(lock);
}

#[test]
#[cfg(debug_assertions)]
// `meta-migrate` holds the data directory lock from the swap through the full check of
// the new file and its final report. A start attempted after the swap, or during the check, is
// refused, and the check is never the one that finds the lock taken.
fn meta_migrate_keeps_the_lock_through_its_check() {
  for phase in ["meta_migrate_swapped", "meta_check_copied"] {
    let env = Env::new("");
    env.cleanly_closed(3);
    mark_schema_one(&env);
    let (gate, release) = env.gate_vars(phase);
    let log = env.release("migrate.log");
    let mut migrate = env.command();
    migrate
      .arg("meta-migrate")
      .env("ARGUS_TEST_GATE", &gate)
      .stdout(Stdio::from(File::create(&log).unwrap()));
    let mut migrate = Process(migrate.spawn().unwrap());
    wait_until(|| {
      fs::read_to_string(&log).is_ok_and(|text| text.contains(&format!("\"phase\":\"{phase}\"")))
    });
    let output = env.command().args(["ingest", "--once"]).output().unwrap();
    assert!(
      !output.status.success(),
      "ingest started at {phase} of meta-migrate: {}",
      String::from_utf8_lossy(&output.stdout)
    );
    File::create(&release).unwrap();
    let status = migrate.0.wait().unwrap();
    let logs = parse_logs(&fs::read_to_string(&log).unwrap());
    assert!(status.success(), "{phase}: {logs:?}");
    let finished = phases(&logs, "meta_check_finished");
    assert_eq!(finished[0]["result"], "success", "{phase}: {logs:?}");
    assert_eq!(
      MetaDb::schema_version(env.data.join("meta.redb")).unwrap(),
      Some(argus_meta::SCHEMA_VERSION)
    );
  }
}

// ---------------------------------------------------------------------------------------------
// The weekly stopped-store check run by ingest itself (D46): a graceful
// stop, a fresh process image, the check before the open, then the normal start.
// ---------------------------------------------------------------------------------------------

impl Env {
  /// Schedule the weekly check in a window that is open now, after the store was created without
  /// one. Waits for the next hour when this one has less than a minute left.
  fn schedule_weekly_check_now(&self) {
    let unix = || {
      SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
    };
    if 3600 - unix() % 3600 < 60 {
      thread::sleep(Duration::from_secs(3600 - unix() % 3600 + 1));
    }
    let now = unix();
    let day = now / 86_400;
    let hour = now % 86_400 / 3600;
    let weekday = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"][((day + 4) % 7) as usize];
    let mut config = fs::OpenOptions::new()
      .append(true)
      .open(&self.config)
      .unwrap();
    write!(
      config,
      "monthly_night_utc = [{hour}, {}]\n[weekly_meta_check]\nweekday_utc = \"{weekday}\"\n\
       start_delay_seconds = 0\nmargin_seconds = 0\n",
      hour + 1
    )
    .unwrap();
  }

  fn weekly_state(&self) -> serde_json::Value {
    serde_json::from_slice(&fs::read(self.data.join("weekly-check.json")).unwrap()).unwrap()
  }
}

fn metrics_address(logs: &[serde_json::Value]) -> std::net::SocketAddr {
  logs
    .iter()
    .rev()
    .find(|line| line["fields"]["message"] == "ingest metrics listening")
    .and_then(|line| line["fields"]["bound"].as_str())
    .expect("the metrics listener logged its address")
    .parse()
    .unwrap()
}

fn scrape(address: std::net::SocketAddr) -> String {
  use std::io::Read;
  let mut stream = std::net::TcpStream::connect(address).unwrap();
  write!(stream, "GET /metrics HTTP/1.0\r\n\r\n").unwrap();
  let mut response = String::new();
  stream.read_to_string(&mut response).unwrap();
  response
}

#[test]
fn the_weekly_check_stops_ingest_checks_the_stopped_store_and_starts_it_again() {
  let env = Env::new("");
  env.cleanly_closed(3);
  env.schedule_weekly_check_now();
  let mut ingest = env.spawn(
    "weekly",
    &["ingest", "--metrics-listen", "127.0.0.1:0"],
    &[],
  );
  wait_until(|| phases(&ingest.logs(), "writer_ready").len() == 2);
  let logs = ingest.logs();
  // The running ingest stopped the normal way, then the new process checked before it opened.
  let order = [
    "weekly_check_requested",
    "shutdown_started",
    "meta_close_finished",
    "shutdown_finished",
    "weekly_check_restart",
    "weekly_check_started",
    "meta_check_started",
    "meta_check_finished",
    "weekly_check_finished",
    "meta_validate_skipped",
  ];
  // Each phase after the previous one (the first start also logged some of them).
  let mut from = position(&logs, "writer_ready");
  for name in order {
    from += 1
      + logs[from + 1..]
        .iter()
        .position(|line| line["fields"]["phase"] == name)
        .unwrap_or_else(|| panic!("{name} after index {from} in {logs:?}"));
  }
  assert_eq!(phases(&logs, "meta_check_finished")[0]["result"], "success");
  assert_eq!(
    phases(&logs, "weekly_check_finished")[0]["result"],
    "success"
  );
  // The check passed on the file the stop closed: the start after it is the fast one.
  let skipped = phases(&logs, "meta_validate_skipped");
  assert_eq!(skipped.len(), 2, "{logs:?}");
  assert_eq!(skipped[1]["reason"], CLEAN_CLOSE);
  // `writer_ready` is logged just before the step is marked over.
  wait_until(|| env.weekly_state()["in_progress"] == false);
  let state = env.weekly_state();
  assert_eq!(state["runs"], 1);
  assert_eq!(state["failures"], 0);
  assert_eq!(state["last_result"], true);
  assert_eq!(state["in_progress"], false);
  assert_eq!(state["requested"], false);

  // Once per window: still inside it, it does not stop again.
  thread::sleep(Duration::from_secs(2));
  assert_eq!(phases(&ingest.logs(), "weekly_check_requested").len(), 1);
  let response = scrape(metrics_address(&ingest.logs()));
  assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
  for line in [
    "argus_maintenance_meta_check_runs_total 1",
    "argus_maintenance_meta_check_last_result 1",
    "argus_maintenance_meta_check_in_progress 0",
    "argus_ingest_safe_mode 0",
  ] {
    assert!(
      response.contains(&format!("\n{line}\n")),
      "{line}: {response}"
    );
  }
  assert!(response.contains("\nargus_ingest_metrics_file_mtime_seconds "));

  // A stop signal ends the process: no restart.
  ingest.signal(libc::SIGTERM);
  assert_eq!(ingest.wait_exit(Duration::from_secs(30)).code(), Some(0));
  assert_eq!(phases(&ingest.logs(), "weekly_check_restart").len(), 1);
}

#[test]
#[cfg(debug_assertions)]
fn a_weekly_check_cut_short_is_a_failure_and_the_next_start_takes_the_full_path() {
  let env = Env::new("");
  env.cleanly_closed(3);
  env.schedule_weekly_check_now();
  let (gate, _never) = env.gate_vars("meta_check_copied");
  let mut ingest = env.spawn("cut", &["ingest"], &[("ARGUS_TEST_GATE", &gate)]);
  wait_until(|| ingest.phase("meta_check_copied").is_some());
  // The check of the stopped store is running in the new process; a kill ends it.
  ingest.child.0.kill().unwrap();
  ingest.child.0.wait().unwrap();
  let state = env.weekly_state();
  assert_eq!(state["checking"], true);
  assert_eq!(state["in_progress"], true);

  let mut again = env.spawn("again", &["ingest"], &[]);
  wait_until(|| again.phase("writer_ready").is_some());
  let logs = again.logs();
  let finished = phases(&logs, "weekly_check_finished");
  assert_eq!(finished.len(), 1, "{logs:?}");
  assert_eq!(finished[0]["result"], "failed");
  assert_eq!(finished[0]["reason"], "interrupted");
  // Not repeated: no new check, and the failed marker of the cut check sends the open to the copy.
  assert!(phases(&logs, "meta_check_started").is_empty());
  assert_eq!(
    phases(&logs, "meta_validate_fallback")[0]["reason"],
    "check_failed"
  );
  wait_until(|| env.weekly_state()["in_progress"] == false);
  let state = env.weekly_state();
  assert_eq!(state["runs"], 1);
  assert_eq!(state["failures"], 1);
  assert_eq!(state["last_result"], false);
  assert_eq!(state["in_progress"], false);
  thread::sleep(Duration::from_secs(2));
  assert!(phases(&again.logs(), "weekly_check_requested").is_empty());
  again.signal(libc::SIGTERM);
  assert_eq!(again.wait_exit(Duration::from_secs(30)).code(), Some(0));
}
