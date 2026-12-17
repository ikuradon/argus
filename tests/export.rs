//! The daily metadata export (D49): a zstd file with a manifest written last, 7 daily and 4 weekly
//! generations, restore that verifies the manifest, and an export that neither stops nor holds
//! ingest. Black box through the `argus` binary; the retention calendar has its own test in
//! `crates/argus-panoptes/tests/export_retention.rs`.

use std::{
  fs::{self, File},
  io::{BufWriter, Read, Write},
  os::unix::fs::PermissionsExt,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argus_meta::MetaDb;
use argus_nostr::{Event, EventId, IdForm, Pubkey, Sensitive, Signature};
use argus_panoptes::CommitPayload;
use argus_proto::{SourcedEvent, Version, Via};
use argus_rules::MetaOp;
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const DAY: u64 = 86_400;

struct Env {
  dir: TempDir,
  data: PathBuf,
  config: PathBuf,
  backup: PathBuf,
}

impl Env {
  fn new() -> Self {
    let dir = tempfile::Builder::new()
      .prefix("argus-export-")
      .tempdir()
      .unwrap();
    let data = dir.path().join("data");
    let backup = dir.path().join("backup");
    let config = dir.path().join("argus.toml");
    fs::create_dir_all(data.join("spool")).unwrap();
    fs::write(
      &config,
      format!(
        "data_dir = {:?}\nbackup_dir = {:?}\n",
        data.to_str().unwrap(),
        backup.to_str().unwrap()
      ),
    )
    .unwrap();
    fs::write(
      data.join("denylist.json"),
      serde_json::to_vec(&json!({"source": "test", "pubkeys": [denied_author()]})).unwrap(),
    )
    .unwrap();
    Self {
      dir,
      data,
      config,
      backup,
    }
  }

  fn command(&self) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_argus"));
    command.arg("--config").arg(&self.config);
    for name in ["ARGUS_DATA_DIR", "ARGUS_DENYLIST", "ARGUS_TEST_PAUSE"] {
      command.env_remove(name);
    }
    command
  }

  /// Run to completion and return whether it succeeded, with its log.
  fn output(&self, args: &[&str]) -> (bool, String) {
    let output = self.command().args(args).output().unwrap();
    (
      output.status.success(),
      String::from_utf8_lossy(&output.stdout).into_owned(),
    )
  }

  fn once(&self) {
    let (success, log) = self.output(&["ingest", "--once"]);
    assert!(success, "{log}");
  }

  fn enter(&self, name: &str, events: &[Event]) -> PathBuf {
    let path = self.data.join("spool").join(name);
    let stage = self.dir.path().join(name);
    let mut out = BufWriter::new(File::create(&stage).unwrap());
    for event in events {
      let sourced = SourcedEvent {
        version: Version,
        event: event.clone(),
        source_id: Sensitive::new("backfill".into()),
        received_at: seconds(),
        acquisition_started_at: None,
        via: Via::Live,
        exact_id: false,
      };
      serde_json::to_writer(&mut out, &sourced).unwrap();
      out.write_all(b"\n").unwrap();
    }
    out.flush().unwrap();
    fs::rename(stage, &path).unwrap();
    path
  }

  fn payload(&self) -> CommitPayload {
    let store = argus_panoptes::Store::open(&self.data.join("events.redb"), |_| true).unwrap();
    let payload = store.payload().unwrap();
    store.close().unwrap();
    payload
  }

  /// The rows a restore must give back, read from the store itself.
  fn recovery_rows(&self) -> Vec<String> {
    let db = MetaDb::open(self.data.join("meta.redb")).unwrap();
    let mut rows = Vec::new();
    db.read()
      .unwrap()
      .export(|op| {
        rows.push(serde_json::to_string(&op).unwrap());
        Ok(())
      })
      .unwrap();
    rows
  }

  fn metrics(&self) -> String {
    fs::read_to_string(self.data.join("ingest.prom")).unwrap()
  }

  /// Replace the metadata with a large one of the same identity and batch, so an export takes a
  /// while (or does not fit a small volume). Removes the exports made so far.
  fn bulk_store(&self, rows: u64) {
    self.once();
    let payload = self.payload();
    let meta = self.data.join("meta.redb");
    fs::remove_file(&meta).unwrap();
    let db = MetaDb::create(&meta).unwrap();
    fs::set_permissions(&meta, fs::Permissions::from_mode(0o600)).unwrap();
    db.initialize(
      payload.store_id.as_deref().unwrap(),
      payload.batch,
      (0..rows).map(|n| {
        let bytes = |salt: u8| -> [u8; 32] {
          Sha256::digest([&n.to_le_bytes()[..], &[salt]].concat()).into()
        };
        Ok(MetaOp::IdTombstone {
          id: EventId::from_bytes(bytes(0)),
          signer: Pubkey::from_bytes(bytes(1)),
          created_at: n,
        })
      }),
    )
    .unwrap();
    db.close().unwrap();
    fs::remove_dir_all(&self.backup).unwrap();
  }

  fn spawn(&self, mut command: Command) -> Running {
    let log = self.dir.path().join("ingest.log");
    let child = command
      .stdout(Stdio::from(File::create(&log).unwrap()))
      .spawn()
      .unwrap();
    Running { child, log }
  }
}

struct Running {
  child: Child,
  log: PathBuf,
}

impl Running {
  fn log(&self) -> String {
    fs::read_to_string(&self.log).unwrap()
  }

  fn phase(&self, phase: &str) -> Option<Value> {
    self.log().lines().find_map(|line| {
      let value: Value = serde_json::from_str(line).ok()?;
      (value["fields"]["phase"] == phase).then(|| value["fields"].clone())
    })
  }

  /// Wait for a condition while the process stays alive.
  fn wait(&mut self, what: &str, mut ready: impl FnMut(&Self) -> bool) {
    let started = Instant::now();
    while !ready(self) {
      assert!(
        self.child.try_wait().unwrap().is_none(),
        "ingest exited while waiting for {what}: {}",
        self.log()
      );
      assert!(
        started.elapsed() < Duration::from_secs(60),
        "timed out waiting for {what}: {}",
        self.log()
      );
      thread::sleep(Duration::from_millis(5));
    }
  }

  fn terminate(&mut self, pid: u32) -> Option<i32> {
    // SAFETY: `pid` is a child of this test that has not been reaped.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
    let started = Instant::now();
    loop {
      if let Some(status) = self.child.try_wait().unwrap() {
        return status.code();
      }
      assert!(
        started.elapsed() < Duration::from_secs(30),
        "ingest ignored SIGTERM: {}",
        self.log()
      );
      thread::sleep(Duration::from_millis(10));
    }
  }
}

impl Drop for Running {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn seconds() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap()
    .as_secs()
}

fn keypair(author: u8) -> Keypair {
  Keypair::from_secret_key(
    &Secp256k1::new(),
    &SecretKey::from_byte_array([author; 32]).unwrap(),
  )
}

const DENIED: u8 = 9;

fn denied_author() -> Pubkey {
  Pubkey::from_bytes(keypair(DENIED).x_only_public_key().0.serialize())
}

fn event(author: u8, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
  let key = keypair(author);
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
    Secp256k1::new()
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &key)
      .to_byte_array(),
  );
  event
}

fn tag(name: &str, value: impl Into<String>) -> Vec<String> {
  vec![name.into(), value.into()]
}

/// Events that leave every kind of row an export holds, plus a reversible exclusion it must not.
fn recovery_events() -> Vec<Event> {
  let deleted = event(1, 1, 10, vec![]);
  let article = event(1, 30023, 11, vec![tag("d", "a")]);
  let address = format!("30023:{}:a", article.pubkey.to_hex());
  vec![
    deleted.clone(),
    article,
    event(1, 5, 20, vec![tag("e", deleted.id.to_hex())]),
    event(1, 5, 21, vec![tag("a", address)]),
    event(2, 0, 30, vec![]),
    event(2, 0, 31, vec![]),
    event(3, 1, 40, vec![tag("expiration", "50")]),
    event(DENIED, 1, 60, vec![]),
  ]
}

/// The files directly in `dir` (not the contents of its directories), sorted by name. The
/// directory of the events.redb copies (`events/`) is left out: those are not exports.
fn names(dir: &Path) -> Vec<String> {
  let Ok(entries) = fs::read_dir(dir) else {
    return Vec::new();
  };
  let mut names: Vec<String> = entries
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .filter(|name| name != "events")
    .collect();
  names.sort();
  names
}

fn manifest_of(export: &Path) -> PathBuf {
  let name = export.to_str().unwrap();
  PathBuf::from(format!(
    "{}.manifest.json",
    name.strip_suffix(".jsonl.zst").unwrap()
  ))
}

/// The one compressed generation in `dir`.
fn only_export(dir: &Path) -> PathBuf {
  let exports: Vec<_> = names(dir)
    .into_iter()
    .filter(|name| name.ends_with(".jsonl.zst"))
    .collect();
  assert_eq!(exports.len(), 1, "{:?}", names(dir));
  dir.join(&exports[0])
}

fn read_json(path: &Path) -> Value {
  serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn decompress(export: &Path) -> String {
  let mut text = String::new();
  zstd::stream::read::Decoder::new(File::open(export).unwrap())
    .unwrap()
    .read_to_string(&mut text)
    .unwrap();
  text
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn metric(metrics: &str, series: &str) -> u64 {
  metrics
    .lines()
    .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
    .unwrap_or_else(|| panic!("no series {series} in {metrics}"))
    .parse()
    .unwrap()
}

#[test]
fn the_export_is_compressed_and_its_manifest_describes_it() {
  let env = Env::new();
  env.enter("initial.jsonl", &recovery_events());
  let before = seconds();
  env.once();
  let export = only_export(&env.backup);
  let manifest = read_json(&manifest_of(&export));
  assert_eq!(names(&env.backup).len(), 2, "{:?}", names(&env.backup));

  let bytes = fs::read(&export).unwrap();
  let text = decompress(&export);
  let lines: Vec<Value> = text
    .lines()
    .map(|line| serde_json::from_str(line).unwrap())
    .collect();
  let payload = env.payload();
  assert_eq!(lines[0]["version"], 3);
  assert_eq!(lines[0]["store_id"], json!(payload.store_id));
  assert_eq!(lines[0]["batch"], payload.batch);
  let rows = &lines[1..lines.len() - 1];
  assert_eq!(lines.last().unwrap(), &json!({"rows": rows.len()}));
  let count = |variant: &str| rows.iter().filter(|row| row.get(variant).is_some()).count();

  assert_eq!(manifest["format_version"], 3);
  assert_eq!(manifest["schema_version"], argus_meta::SCHEMA_VERSION);
  assert_eq!(
    manifest["file"],
    export.file_name().unwrap().to_str().unwrap()
  );
  assert_eq!(manifest["sha256"], hex(&Sha256::digest(&bytes)));
  assert_eq!(manifest["size"], bytes.len());
  assert_eq!(manifest["store_id"], json!(payload.store_id));
  assert_eq!(manifest["batch"], payload.batch);
  assert_eq!(manifest["generation_kind"], "weekly");
  let created = manifest["created_at"].as_u64().unwrap();
  assert!((before..=seconds()).contains(&created));
  assert_eq!(
    manifest["rows"],
    json!({
      "id_tombstone": count("IdTombstone"),
      "address_tombstone": count("AddressTombstone"),
      "kind5": count("Kind5"),
      "replacement": count("Replacement"),
      "exclusion": count("Exclusion"),
    })
  );
  for variant in [
    "IdTombstone",
    "AddressTombstone",
    "Kind5",
    "Replacement",
    "Exclusion",
  ] {
    assert!(count(variant) > 0, "no {variant} row in the fixture export");
  }
  assert_eq!(
    export.metadata().unwrap().permissions().mode() & 0o777,
    0o600
  );

  let metrics = env.metrics();
  assert_eq!(
    metric(&metrics, "argus_backup_last_success_timestamp_seconds"),
    created
  );
  for reason in ["no_space", "io", "metadata", "retention"] {
    assert_eq!(
      metric(
        &metrics,
        &format!("argus_backup_failed_total{{reason=\"{reason}\"}}")
      ),
      0
    );
  }
}

/// Version 1 held whole kind 5 events (`Deletion` rows) where later versions hold `Kind5` rows.
fn plain_export(version: u64, payload: &CommitPayload, rows: &[String]) -> String {
  let mut text = format!(
    "{}\n",
    json!({"version": version, "store_id": payload.store_id, "batch": payload.batch})
  );
  let mut count = 0;
  for row in rows {
    let value: Value = serde_json::from_str(row).unwrap();
    match value.get("Kind5") {
      Some(kind5) if version == 1 => text.push_str(&format!(
        "{}\n",
        json!({"Deletion": {"id": kind5["id"], "deletion": {
          "event": {"created_at": kind5["created_at"]},
          "sources": [kind5["source"]],
        }}})
      )),
      _ => text.push_str(&format!("{row}\n")),
    }
    count += 1;
  }
  text.push_str(&format!("{{\"rows\":{count}}}\n"));
  text
}

#[test]
fn restore_of_every_version_gives_back_the_same_recovery_rows() {
  let env = Env::new();
  env.enter("initial.jsonl", &recovery_events());
  env.once();
  let expected = env.recovery_rows();
  let payload = env.payload();
  let saved = env.dir.path().join("saved");
  fs::create_dir(&saved).unwrap();
  let export = only_export(&env.backup);
  let compressed = saved.join(export.file_name().unwrap());
  fs::copy(&export, &compressed).unwrap();
  fs::copy(manifest_of(&export), manifest_of(&compressed)).unwrap();
  let mut exports = vec![compressed];
  for version in [1, 2] {
    let path = saved.join(format!("meta-v{version}.jsonl"));
    fs::write(&path, plain_export(version, &payload, &expected)).unwrap();
    exports.push(path);
  }
  for export in exports {
    fs::remove_file(env.data.join("meta.redb")).unwrap();
    let (success, log) = env.output(&[
      "ingest",
      "--once",
      "--restore-meta",
      export.to_str().unwrap(),
    ]);
    assert!(success, "{}: {log}", export.display());
    assert_eq!(env.recovery_rows(), expected, "{}", export.display());
  }
}

type Spoil = (&'static str, &'static str, fn(&Path));

fn edit_manifest(export: &Path, edit: impl FnOnce(&mut Value)) {
  let path = manifest_of(export);
  let mut manifest = read_json(&path);
  edit(&mut manifest);
  fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

#[test]
fn a_compressed_export_that_does_not_match_its_manifest_is_refused() {
  let env = Env::new();
  env.enter("initial.jsonl", &recovery_events());
  env.once();
  let good = only_export(&env.backup);
  fs::remove_file(env.data.join("meta.redb")).unwrap();
  let cases: [Spoil; 10] = [
    ("cut to 2 bytes", "manifest: size", |export| {
      let bytes = fs::read(export).unwrap();
      fs::write(export, &bytes[..2]).unwrap();
    }),
    ("damaged magic", "manifest: sha256", |export| {
      let mut bytes = fs::read(export).unwrap();
      bytes[0] ^= 1;
      fs::write(export, bytes).unwrap();
    }),
    ("tampered", "manifest: sha256", |export| {
      let mut bytes = fs::read(export).unwrap();
      let middle = bytes.len() / 2;
      bytes[middle] ^= 1;
      fs::write(export, bytes).unwrap();
    }),
    ("truncated", "manifest: size", |export| {
      let bytes = fs::read(export).unwrap();
      fs::write(export, &bytes[..bytes.len() - 7]).unwrap();
    }),
    ("no manifest", "has no manifest", |export| {
      fs::remove_file(manifest_of(export)).unwrap();
    }),
    ("broken manifest", "manifest is not readable", |export| {
      fs::write(manifest_of(export), b"{").unwrap();
    }),
    ("row counts", "manifest: row counts", |export| {
      edit_manifest(export, |manifest| {
        let kind5 = manifest["rows"]["kind5"].as_u64().unwrap();
        manifest["rows"]["kind5"] = json!(kind5 + 1);
      });
    }),
    ("schema", "metadata schema version", |export| {
      edit_manifest(export, |manifest| manifest["schema_version"] = json!(1));
    }),
    ("format", "format version", |export| {
      edit_manifest(export, |manifest| manifest["format_version"] = json!(4));
    }),
    ("batch", "header does not match its manifest", |export| {
      edit_manifest(export, |manifest| {
        let batch = manifest["batch"].as_u64().unwrap();
        manifest["batch"] = json!(batch + 1);
      });
    }),
  ];
  let refused = |export: &Path, name: &str, reason: &str| {
    let (success, log) = env.output(&[
      "ingest",
      "--once",
      "--restore-meta",
      export.to_str().unwrap(),
    ]);
    assert!(!success, "{name} was restored: {log}");
    assert!(log.contains(reason), "{name}: expected {reason:?} in {log}");
    assert!(!env.data.join("meta.redb").exists(), "{name}");
    assert!(env.data.join("SAFE_MODE").is_file(), "{name}");
  };
  for (name, reason, spoil) in cases {
    let dir = env.dir.path().join(name);
    fs::create_dir(&dir).unwrap();
    let export = dir.join(good.file_name().unwrap());
    fs::copy(&good, &export).unwrap();
    fs::copy(manifest_of(&good), manifest_of(&export)).unwrap();
    spoil(&export);
    refused(&export, name, reason);
  }
  // A version 3 export that someone decompressed has nothing to verify it against.
  let plain = env.dir.path().join("plain.jsonl");
  fs::write(&plain, decompress(&good)).unwrap();
  refused(&plain, "decompressed", "compressed file");

  // The spoiled copies did not spoil the original.
  let (success, log) = env.output(&["ingest", "--once", "--restore-meta", good.to_str().unwrap()]);
  assert!(success, "{log}");
}

/// A generation as an earlier day would have left it. Its data is never read by the export.
fn fake_generation(env: &Env, store_id: &str, day: u64, kind: &str) -> [String; 2] {
  let stem = format!("meta-{day:010}-000000000000");
  let data = format!("{stem}.jsonl.zst");
  let manifest = format!("{stem}.manifest.json");
  fs::write(env.backup.join(&data), b"x").unwrap();
  fs::write(
    env.backup.join(&manifest),
    serde_json::to_vec(&json!({
      "format_version": 3,
      "schema_version": argus_meta::SCHEMA_VERSION,
      "file": data,
      "sha256": hex(&Sha256::digest(b"x")),
      "size": 1,
      "rows": {"id_tombstone": 0, "address_tombstone": 0, "kind5": 0, "replacement": 0, "exclusion": 0},
      "created_at": day * DAY,
      "generation_kind": kind,
      "store_id": store_id,
      "batch": 0,
    }))
    .unwrap(),
  )
  .unwrap();
  [data, manifest]
}

fn is_monday(day: u64) -> bool {
  // UNIX day 0 was a Thursday.
  (day + 3).is_multiple_of(7)
}

#[test]
fn seven_daily_and_four_weekly_generations_are_kept() {
  let env = Env::new();
  env.once();
  let store = env.payload().store_id.unwrap();
  fs::remove_dir_all(&env.backup).unwrap();
  fs::create_dir(&env.backup).unwrap();
  let today = seconds() / DAY;
  let generations: Vec<(u64, [String; 2])> = (today - 60..today)
    .map(|day| {
      let kind = if is_monday(day) { "weekly" } else { "daily" };
      (day, fake_generation(&env, &store, day, kind))
    })
    .collect();
  // An export of the old format, older than everything, and things that are not generations.
  let legacy = format!("meta-{:010}.jsonl", today - 90);
  fs::write(env.backup.join(&legacy), b"").unwrap();
  fs::write(
    env.backup.join(".argus-backup-volume"),
    b"argus-backup-v1\n",
  )
  .unwrap();
  fs::write(env.backup.join("unrelated.jsonl"), b"").unwrap();
  let aside = env.backup.join("v4.5-aside");
  fs::create_dir(&aside).unwrap();
  fs::write(aside.join("meta-0000000001.jsonl"), b"").unwrap();

  env.once();

  let daily = |day: u64| day >= today - 6;
  let weekly: Vec<u64> = (0..today - 6)
    .rev()
    .filter(|&day| is_monday(day))
    .take(4)
    .collect();
  let left = names(&env.backup);
  for (day, files) in &generations {
    for file in files {
      assert_eq!(
        left.contains(file),
        daily(*day) || weekly.contains(day),
        "day {} before today: {left:?}",
        today - day
      );
    }
  }
  assert!(!left.contains(&legacy), "{left:?}");
  for kept in [".argus-backup-volume", "unrelated.jsonl", "v4.5-aside"] {
    assert!(left.contains(&kept.to_string()), "{kept}: {left:?}");
  }
  assert!(aside.join("meta-0000000001.jsonl").is_file());
  // 7 daily (today and six fakes) and 4 weekly pairs, the marker, a file and a directory.
  assert_eq!(left.len(), (7 + 4) * 2 + 3, "{left:?}");
}

fn bwrap_available() -> bool {
  Command::new("bwrap")
    .args([
      "--dev-bind",
      "/",
      "/",
      "--size",
      "4096",
      "--tmpfs",
      "/mnt",
      "true",
    ])
    .output()
    .is_ok_and(|output| output.status.success())
}

/// `sh -c script` in a mount namespace where the backup directory is a tmpfs of `bytes`, seeded
/// with the files of `seed`. The script gets the argus binary and the config as `$3` and `$4`.
fn on_small_volume(env: &Env, bytes: u32, seed: &Path, script: &str) -> Command {
  fs::create_dir_all(&env.backup).unwrap();
  let mut command = Command::new("bwrap");
  command
    .args(["--die-with-parent", "--dev-bind", "/", "/", "--size"])
    .arg(bytes.to_string())
    .arg("--tmpfs")
    .arg(&env.backup)
    .args(["sh", "-ec"])
    .arg(format!("cp -a \"$1\"/. \"$2\"/\n{script}"))
    .arg("sh")
    .arg(seed)
    .arg(&env.backup)
    .arg(env!("CARGO_BIN_EXE_argus"))
    .arg(&env.config);
  command
}

#[test]
fn a_full_backup_volume_does_not_stop_ingest() {
  if !bwrap_available() {
    eprintln!("SKIP: bwrap cannot mount a tmpfs here");
    return;
  }
  let env = Env::new();
  env.bulk_store(5_000);
  fs::create_dir(&env.backup).unwrap();
  let store = env.payload().store_id.unwrap();
  let previous = fake_generation(&env, &store, seconds() / DAY - 1, "weekly");
  let seed = env.dir.path().join("seed");
  fs::rename(&env.backup, &seed).unwrap();
  let seeded = names(&seed);
  assert_eq!(seeded.len(), previous.len());
  // 5,000 rows are about 800 KiB of JSON and far more than 128 KiB compressed.
  const VOLUME: u32 = 128 << 10;

  // A one-shot run: the export fails, the run does not.
  let output = on_small_volume(
    &env,
    VOLUME,
    &seed,
    "\"$3\" --config \"$4\" ingest --once\nls -A \"$2\"",
  )
  .output()
  .unwrap();
  let log = String::from_utf8_lossy(&output.stdout);
  assert!(output.status.success(), "{log}");
  let left: Vec<&str> = log.lines().filter(|line| !line.starts_with('{')).collect();
  assert_eq!(left, seeded, "{log}");
  assert!(log.contains("\"phase\":\"backup_failed\""), "{log}");
  assert!(log.contains("\"reason\":\"no_space\""), "{log}");

  // A running ingest keeps going.
  let pidfile = env.dir.path().join("pid");
  let mut command = on_small_volume(
    &env,
    VOLUME,
    &seed,
    "echo $$ > \"$5\"\nexec \"$3\" --config \"$4\" ingest",
  );
  command.arg(&pidfile);
  let mut ingest = env.spawn(command);
  ingest.wait("the export to fail", |ingest| {
    ingest.phase("backup_failed").is_some()
  });
  let spool = env.enter("after.jsonl", &[event(1, 1, 1, vec![])]);
  ingest.wait("the spool to be committed", |_| !spool.exists());
  ingest.wait("the failure to be counted", |_| {
    env
      .metrics()
      .contains("argus_backup_failed_total{reason=\"no_space\"} 1\n")
  });
  let pid: u32 = fs::read_to_string(&pidfile)
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  // The mount namespace of the running process, seen from outside.
  let inside = PathBuf::from(format!("/proc/{pid}/root{}", env.backup.display()));
  assert_eq!(names(&inside), seeded);
  assert_eq!(ingest.terminate(pid), Some(0), "{}", ingest.log());
}

#[test]
fn a_failed_export_is_retried_the_same_day_and_stays_visible_until_one_succeeds() {
  if !bwrap_available() {
    eprintln!("SKIP: bwrap cannot mount a tmpfs here");
    return;
  }
  let env = Env::new();
  env.bulk_store(5_000);
  fs::create_dir(&env.backup).unwrap();
  let store = env.payload().store_id.unwrap();
  fake_generation(&env, &store, seconds() / DAY - 1, "weekly");
  let seed = env.dir.path().join("seed");
  fs::rename(&env.backup, &seed).unwrap();
  // 2 MiB, all but 128 KiB of it taken until the test frees it.
  let pidfile = env.dir.path().join("pid");
  let mut command = on_small_volume(
    &env,
    2 << 20,
    &seed,
    "head -c 1966080 /dev/zero > \"$2\"/filler\necho $$ > \"$5\"\nexec \"$3\" --config \"$4\" ingest",
  );
  command
    .arg(&pidfile)
    .env("ARGUS_TEST_BACKUP_RETRY_SECONDS", "2");
  let mut ingest = env.spawn(command);
  let failed = "argus_backup_failed_total{reason=\"no_space\"}";
  ingest.wait("the export to be tried again", |_| {
    metric(&env.metrics(), failed) >= 2
  });
  let metrics = env.metrics();
  let failure = metric(&metrics, "argus_backup_last_failure_timestamp_seconds");
  assert!(
    failure > metric(&metrics, "argus_backup_last_success_timestamp_seconds"),
    "{metrics}"
  );
  let pid: u32 = fs::read_to_string(&pidfile)
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  let inside = PathBuf::from(format!("/proc/{pid}/root{}", env.backup.display()));
  fs::remove_file(inside.join("filler")).unwrap();
  ingest.wait("a retry to succeed", |_| {
    metric(
      &env.metrics(),
      "argus_backup_last_success_timestamp_seconds",
    ) > failure
  });
  let metrics = env.metrics();
  assert!(
    metric(&metrics, "argus_backup_last_failure_timestamp_seconds")
      < metric(&metrics, "argus_backup_last_success_timestamp_seconds"),
    "{metrics}"
  );
  assert!(metric(&metrics, failed) <= 4, "{metrics}");
  assert_eq!(ingest.terminate(pid), Some(0), "{}", ingest.log());
}

#[test]
fn a_generation_dated_in_the_future_does_not_count_as_the_newest() {
  let env = Env::new();
  env.once();
  let today = read_json(&manifest_of(&only_export(&env.backup)));
  let store = today["store_id"].as_str().unwrap();
  // Made while the clock was a month ahead.
  fake_generation(&env, store, seconds() / DAY + 30, "weekly");

  // Today's export exists, so a running ingest takes the gauge from what it finds.
  let mut command = env.command();
  command.arg("ingest");
  fs::remove_file(env.data.join("ingest.prom")).unwrap();
  let mut ingest = env.spawn(command);
  ingest.wait("the metrics", |_| env.data.join("ingest.prom").is_file());
  assert_eq!(
    metric(
      &env.metrics(),
      "argus_backup_last_success_timestamp_seconds"
    ),
    today["created_at"].as_u64().unwrap()
  );
  let warning = ingest.phase("backup_future_dated").expect("a warning");
  assert_eq!(warning["generations"], 1);
  let pid = ingest.child.id();
  assert_eq!(ingest.terminate(pid), Some(0), "{}", ingest.log());
  assert_eq!(names(&env.backup).len(), 4, "{:?}", names(&env.backup));
}

#[test]
fn sigterm_during_a_large_export_stops_it_and_leaves_nothing_behind() {
  let env = Env::new();
  env.bulk_store(600_000);
  let mut command = env.command();
  command.arg("ingest");
  let mut ingest = env.spawn(command);
  ingest.wait("the export to start writing", |_| {
    !names(&env.backup).is_empty()
  });
  // The writer is not held while the export compresses: input is committed beside it.
  let spool = env.enter("during.jsonl", &[event(1, 1, 1, vec![])]);
  ingest.wait("the spool to be committed", |_| !spool.exists());
  assert!(
    names(&env.backup)
      .iter()
      .all(|name| !name.starts_with("meta-")),
    "the export finished before the input was committed: {:?}",
    names(&env.backup)
  );
  let pid = ingest.child.id();
  assert_eq!(ingest.terminate(pid), Some(0), "{}", ingest.log());
  assert!(ingest.phase("backup_stopped").is_some(), "{}", ingest.log());
  assert!(
    ingest.phase("meta_close_finished").is_some(),
    "{}",
    ingest.log()
  );
  assert_eq!(names(&env.backup), Vec::<String>::new());

  // The next run exports the whole store.
  env.once();
  let export = only_export(&env.backup);
  assert_eq!(
    read_json(&manifest_of(&export))["rows"]["id_tombstone"],
    600_000
  );
}
