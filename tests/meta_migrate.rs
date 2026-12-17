//! `argus meta-migrate` with real binaries (docs/history/schema2.md). The previous release, of metadata
//! schema 1, ingests the first part of a random stream of posts and kind 5 events, the current binary
//! migrates the stopped store and ingests the rest. A second store ingests the whole stream with
//! the current binary only. Both must end with the same documents, tombstones (the blocked set)
//! and kind 5 IDs per source, and a late target must stay blocked.
//!
//! The previous release is not built here: set `ARGUS_SCHEMA1_BIN` to an `argus` binary built
//! from any schema 1 revision and run with `--ignored`.

use std::{
  collections::BTreeSet,
  env, fs,
  fs::File,
  io::{BufWriter, Write},
  path::{Path, PathBuf},
  process::{Command, Output},
};

use argus_index::Fields;
use argus_meta::MetaDb;
use argus_nostr::{Address, Event, EventId, IdForm, Pubkey, Sensitive, Signature};
use argus_proto::{SourcedEvent, Version, Via};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::json;
use tantivy::{Term, collector::DocSetCollector, query::TermQuery, schema::IndexRecordOption};
use tempfile::TempDir;

struct Store {
  _dir: TempDir,
  data: PathBuf,
  config: PathBuf,
  spool: PathBuf,
  files: usize,
}

impl Store {
  fn new(tmp: &Path) -> Self {
    let dir = tempfile::Builder::new()
      .prefix("argus-migrate-")
      .tempdir_in(tmp)
      .unwrap();
    let data = dir.path().join("data");
    let config = dir.path().join("argus.toml");
    let spool = data.join("spool");
    fs::create_dir_all(&spool).unwrap();
    fs::write(
      &config,
      format!(
        "data_dir = {:?}\nbackup_dir = {:?}\n",
        data.to_str().unwrap(),
        dir.path().join("backup").to_str().unwrap()
      ),
    )
    .unwrap();
    fs::write(
      data.join("denylist.json"),
      serde_json::to_vec(&json!({"source": "test", "pubkeys": []})).unwrap(),
    )
    .unwrap();
    Self {
      _dir: dir,
      data,
      config,
      spool,
      files: 0,
    }
  }

  fn run(&self, binary: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(binary);
    command.arg("--config").arg(&self.config).args(args);
    for name in [
      "ARGUS_DATA_DIR",
      "ARGUS_DENYLIST",
      "ARGUS_ARTEMIS_CAPACITY",
      "ARGUS_PANOPTES_CAPACITY",
      "ARGUS_TEST_PAUSE",
    ] {
      command.env_remove(name);
    }
    command.output().unwrap()
  }

  fn succeed(&self, binary: &Path, args: &[&str]) -> String {
    let output = self.run(binary, args);
    assert!(
      output.status.success(),
      "{args:?} exit {:?}: {}{}",
      output.status.code(),
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
  }

  fn ingest(&mut self, binary: &Path, step: &[(Event, &str)]) {
    for source in ["a", "b"] {
      self.files += 1;
      let path = self.spool.join(format!("{:04}-{source}.jsonl", self.files));
      let mut out = BufWriter::new(File::create(&path).unwrap());
      for (event, _) in step.iter().filter(|(_, from)| *from == source) {
        let sourced = SourcedEvent {
          version: Version,
          event: event.clone(),
          source_id: Sensitive::new(source.into()),
          received_at: 1_800_000_000,
          acquisition_started_at: None,
          via: Via::Live,
          exact_id: false,
        };
        serde_json::to_writer(&mut out, &sourced).unwrap();
        out.write_all(b"\n").unwrap();
      }
      out.flush().unwrap();
    }
    self.succeed(binary, &["ingest", "--once"]);
  }

  /// Which of `events` the current snapshot holds.
  fn documents(&self, events: &[Event]) -> Vec<bool> {
    let current = argus_panoptes::current(&self.data.join("snapshots"))
      .unwrap()
      .unwrap();
    let index = Fields::default()
      .open_snapshot(self.data.join("snapshots").join(current.to_string()))
      .unwrap();
    let searcher = index.reader().unwrap().searcher();
    events
      .iter()
      .map(|event| {
        let query = TermQuery::new(
          Term::from_field_bytes(Fields::default().id, event.id.as_bytes()),
          IndexRecordOption::Basic,
        );
        let hits = searcher.search(&query, &DocSetCollector).unwrap().len();
        assert!(hits <= 1);
        hits == 1
      })
      .collect()
  }

  fn meta(&self) -> MetaDb {
    MetaDb::open(self.data.join("meta.redb")).unwrap()
  }
}

/// Tombstones and kind 5 IDs of a stopped store. Tombstones on a kind 5 ID are left out: schema 1
/// skipped them, schema 2 writes them and never reads them (a kind 5 event is never deleted).
type Blocked = (
  BTreeSet<(EventId, Pubkey, u64)>,
  BTreeSet<(Address, u64)>,
  BTreeSet<(String, u64, EventId)>,
);

fn blocked(meta: &MetaDb, kind5_ids: &BTreeSet<EventId>) -> Blocked {
  let snapshot = meta.read().unwrap();
  (
    snapshot
      .id_tombstones()
      .unwrap()
      .map(Result::unwrap)
      .filter(|(id, _, _)| !kind5_ids.contains(id))
      .collect(),
    snapshot
      .address_tombstones()
      .unwrap()
      .map(Result::unwrap)
      .collect(),
    snapshot
      .kind5_rows()
      .unwrap()
      .map(Result::unwrap)
      .map(|(source, created_at, id, _)| (source.expose().clone(), created_at, id))
      .collect(),
  )
}

struct Random(u64);

impl Random {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 << 13;
    self.0 ^= self.0 >> 7;
    self.0 ^= self.0 << 17;
    self.0
  }

  fn below(&mut self, n: u64) -> u64 {
    self.next() % n
  }
}

fn signed(author: u8, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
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

/// Posts (kind 1 and addressable 30023) of three authors, kind 5 events with `e` and `a` tags of
/// the right or a wrong signer, duplicates, two sources; split into steps in random order, so some
/// targets arrive after their deletion.
type Step = Vec<(Event, &'static str)>;

fn stream(seed: u64) -> (Vec<Event>, Vec<Step>) {
  let mut random = Random(seed);
  let mut posts = Vec::new();
  for _ in 0..24 {
    let author = 1 + random.below(3) as u8;
    let created_at = 1 + random.below(20);
    let post = if random.below(2) == 0 {
      signed(author, 1, created_at, vec![])
    } else {
      let d = format!("d{}", random.below(3));
      signed(author, 30023, created_at, vec![vec!["d".into(), d]])
    };
    posts.push(post);
  }
  let mut deletions = Vec::new();
  for _ in 0..10 {
    let target = &posts[random.below(posts.len() as u64) as usize];
    let author = if random.below(4) == 0 {
      1 + (target.pubkey.as_bytes()[0] as u64 % 3) as u8
    } else {
      // The right signer: the author byte that produced the target's key.
      (1..=3)
        .find(|n| signed(*n, 1, 0, vec![]).pubkey == target.pubkey)
        .unwrap()
    };
    let tag = if target.kind == 30023 && random.below(2) == 0 {
      let d = &target.tags[0][1];
      vec!["a".into(), format!("30023:{}:{d}", target.pubkey.to_hex())]
    } else {
      vec!["e".into(), target.id.to_hex()]
    };
    deletions.push(signed(author, 5, 1 + random.below(20), vec![tag]));
  }
  let events: Vec<Event> = posts.iter().chain(&deletions).cloned().collect();
  let mut steps: Vec<Step> = vec![Vec::new(); 6];
  for event in &events {
    let copies = 1 + random.below(2);
    for _ in 0..copies {
      let source = if random.below(2) == 0 { "a" } else { "b" };
      steps[random.below(6) as usize].push((event.clone(), source));
    }
  }
  // Every post comes once more at the end: a target that was deleted must stay blocked.
  steps.push(posts.iter().map(|post| (post.clone(), "b")).collect());
  (events, steps)
}

#[test]
#[ignore = "needs ARGUS_SCHEMA1_BIN, an argus binary of the previous release"]
fn a_store_migrated_between_releases_matches_a_new_store() {
  let old = PathBuf::from(env::var("ARGUS_SCHEMA1_BIN").expect("ARGUS_SCHEMA1_BIN"));
  let new = PathBuf::from(env!("CARGO_BIN_EXE_argus"));
  let tmp = env::temp_dir();
  let mut migrated_documents = 0;
  for seed in 1..=6u64 {
    let (events, steps) = stream(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let kind5_ids: BTreeSet<EventId> = events
      .iter()
      .filter(|event| event.kind == 5)
      .map(|event| event.id)
      .collect();
    let cut = 1 + (seed as usize % 5);

    let mut migrated = Store::new(&tmp);
    for step in &steps[..cut] {
      migrated.ingest(&old, step);
    }
    // The current release refuses a schema 1 store and leaves it untouched: no safe mode.
    let refused = migrated.run(&new, &["ingest", "--once"]);
    assert!(!refused.status.success());
    let said = format!(
      "{}{}",
      String::from_utf8_lossy(&refused.stdout),
      String::from_utf8_lossy(&refused.stderr)
    );
    assert!(said.contains("argus meta-migrate"), "{said}");
    assert!(!migrated.data.join("SAFE_MODE").exists());

    migrated.succeed(&new, &["meta-migrate"]);
    let kept: Vec<_> = fs::read_dir(&migrated.data)
      .unwrap()
      .map(|entry| entry.unwrap().file_name().into_string().unwrap())
      .filter(|name| name.starts_with("meta-schema1-"))
      .collect();
    assert_eq!(kept.len(), 1, "the schema 1 file is kept");
    assert_eq!(
      MetaDb::schema_version(migrated.data.join(&kept[0])).unwrap(),
      Some(argus_meta::legacy::SCHEMA_VERSION)
    );
    // A second run changes nothing.
    migrated.succeed(&new, &["meta-migrate"]);
    migrated.succeed(&new, &["meta-check"]);
    for step in &steps[cut..] {
      migrated.ingest(&new, step);
    }

    let mut fresh = Store::new(&tmp);
    for step in &steps {
      fresh.ingest(&new, step);
    }

    let documents = migrated.documents(&events);
    assert_eq!(documents, fresh.documents(&events), "seed {seed}");
    let (left, right) = (migrated.meta(), fresh.meta());
    let blocked_left = blocked(&left, &kind5_ids);
    assert_eq!(blocked_left, blocked(&right, &kind5_ids), "seed {seed}");
    // A post blocked by an ID tombstone of its own author is not a document, though it came
    // again in the last step.
    for (event, held) in events.iter().zip(&documents) {
      if event.kind != 5
        && left
          .read()
          .unwrap()
          .id_tombstone(event.id, event.pubkey)
          .unwrap()
          .is_some()
      {
        assert!(!held, "seed {seed}: a deleted post came back");
      }
    }
    migrated_documents += documents.iter().filter(|held| **held).count();
    eprintln!(
      "seed {seed}: cut after step {cut}, {} documents, {} id tombstones, {} address tombstones, {} kind 5 rows",
      documents.iter().filter(|held| **held).count(),
      blocked_left.0.len(),
      blocked_left.1.len(),
      blocked_left.2.len()
    );
  }
  assert!(migrated_documents > 0);
}
