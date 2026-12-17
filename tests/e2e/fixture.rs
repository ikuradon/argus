use std::{
  collections::{BTreeMap, BTreeSet},
  fs::{self, File},
  io::{BufRead, BufReader, BufWriter, Write},
  os::unix::{net::UnixStream, process::ExitStatusExt},
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argus_meta::MetaDb;
use argus_nostr::{Event, EventId, IdForm, Pubkey, Sensitive, Signature};
use argus_panoptes::{
  CommitPayload,
  observe::{Document, Follower, Observed, observe, observe_at},
};
use argus_proto::{SourcedEvent, Version, Via};
use argus_rules::IndexedEvent;
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
  proxy::Proxy,
  relay::{Relay, RelaySizes},
};

pub const DAY: u64 = 86_400;
pub const B: &str = "relay-b";
pub const A: &str = "relay-a";
pub const HANG: Duration = Duration::from_secs(90);

#[track_caller]
pub fn wait<T>(description: &str, mut poll: impl FnMut() -> Option<T>) -> T {
  let deadline = Instant::now() + HANG;
  loop {
    if let Some(result) = poll() {
      return result;
    }
    assert!(
      Instant::now() < deadline,
      "timed out waiting for {description}"
    );
    thread::sleep(Duration::from_millis(5));
  }
}

pub fn unix_time() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap()
    .as_secs()
}

pub struct Signer(Keypair);

impl Signer {
  pub fn new(key: u8) -> Self {
    Self(Keypair::from_secret_key(
      &Secp256k1::new(),
      &SecretKey::from_byte_array([key; 32]).unwrap(),
    ))
  }

  pub fn event(&self, kind: u16, time: u64, nonce: usize, tags: Vec<Vec<String>>) -> Event {
    let mut event = Event {
      id: EventId::from_bytes([0; 32]),
      pubkey: Pubkey::from_bytes(self.0.x_only_public_key().0.serialize()),
      created_at: time,
      kind,
      tags,
      content: Sensitive::new(format!("S2b synthetic event {nonce}")),
      sig: Signature::from_bytes([0; 64]),
    };
    self.sign(&mut event);
    event
  }

  pub fn sign(&self, event: &mut Event) {
    event.id = event.compute_id_with(IdForm::Tao);
    event.sig = Signature::from_bytes(
      Secp256k1::new()
        .sign_schnorr_no_aux_rand(event.id.as_bytes(), &self.0)
        .to_byte_array(),
    );
  }
}

pub fn ids(events: &[Event]) -> BTreeSet<EventId> {
  events.iter().map(|event| event.id).collect()
}

pub struct Upstream {
  pub proxy: Proxy,
  pub relay: Relay,
}

pub struct Fixture {
  // Drop the proxy and container before their configuration directory.
  pub a: Upstream,
  pub b: Option<Upstream>,
  root: TempDir,
  pub data: PathBuf,
  pub now: u64,
  settings: String,
  req_contract: Option<usize>,
  bootstrap_rate: Option<u32>,
  history_events: Option<u32>,
  /// The shared OpenSearch this fixture holds alone (see `with_opensearch`).
  opensearch: Option<(String, std::sync::MutexGuard<'static, ()>)>,
}

/// One test at a time uses the run's OpenSearch: the index names are fixed.
static OPENSEARCH: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Fixture {
  pub fn new(servers: usize, count_limit: usize, neg_limit: usize) -> Self {
    Self::with_req_limits(servers, count_limit, neg_limit, 500, Some(500))
  }

  pub fn with_req_limits(
    servers: usize,
    count_limit: usize,
    neg_limit: usize,
    req_limit: usize,
    req_contract: Option<usize>,
  ) -> Self {
    Self::build(
      servers,
      count_limit,
      neg_limit,
      req_limit,
      req_contract,
      None,
    )
  }

  /// One relay that accepts and serves events up to `sizes`.
  pub fn with_relay_sizes(sizes: RelaySizes) -> Self {
    Self::build(1, 10_000, 10_000, 500, Some(500), Some(sizes))
  }

  fn build(
    servers: usize,
    count_limit: usize,
    neg_limit: usize,
    req_limit: usize,
    req_contract: Option<usize>,
    sizes: Option<RelaySizes>,
  ) -> Self {
    let mut builder = tempfile::Builder::new();
    builder.prefix("s2b-");
    let root = match std::env::var_os("ARGUS_E2E_RUN_DIR") {
      Some(dir) => builder.tempdir_in(dir),
      None => builder.tempdir(),
    }
    .unwrap();
    let start = |slot| {
      let relay =
        Relay::with_req_limit(root.path(), slot, count_limit, neg_limit, req_limit, sizes);
      let proxy = Proxy::new(relay.addr);
      Upstream { proxy, relay }
    };
    let a = start(A);
    let b = (servers == 2).then(|| start(B));
    let data = root.path().join("data");
    fs::create_dir_all(data.join("spool")).unwrap();
    let fixture = Self {
      a,
      b,
      root,
      data,
      now: unix_time(),
      settings: "maintenance_seconds = 1\nbatch_millis = 25\n".into(),
      req_contract,
      bootstrap_rate: None,
      history_events: None,
      opensearch: None,
    };
    fixture.deny(&[]);
    fixture
  }

  /// Hold the run's OpenSearch (`ARGUS_E2E_OS_URL`, see run.sh) until the fixture drops, with
  /// every Argus index deleted: ingest then mirrors into it and serve searches it.
  pub fn with_opensearch(mut self) -> Self {
    let url = std::env::var("ARGUS_E2E_OS_URL")
      .expect("set ARGUS_E2E_OS_URL to a disposable OpenSearch (just e2e starts one)");
    let guard = OPENSEARCH
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    let output = Command::new("curl")
      .args([
        "--silent",
        "--show-error",
        "--fail",
        "--noproxy",
        "*",
        "-X",
        "DELETE",
      ])
      .arg(format!(
        "{url}/argus-*?expand_wildcards=all&allow_no_indices=true"
      ))
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "could not clear OpenSearch: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    self.opensearch = Some((url, guard));
    self
  }

  /// The OpenSearch URL this fixture holds.
  pub fn opensearch_url(&self) -> &str {
    &self.opensearch.as_ref().expect("call with_opensearch").0
  }

  pub fn settings(&mut self, settings: &str) {
    self.settings.push_str(settings);
    self.settings.push('\n');
  }

  pub fn replace_setting(&mut self, from: &str, to: &str) {
    assert!(self.settings.contains(from), "setting {from:?} is not set");
    self.settings = self.settings.replace(from, to);
  }

  /// Give every relay source `bootstrap_requests_per_second`.
  pub fn bootstrap_rate(&mut self, rate: u32) {
    self.bootstrap_rate = Some(rate);
  }

  /// Give every relay source `history_events_per_second` (otherwise its `events_per_second`).
  pub fn history_events(&mut self, rate: u32) {
    self.history_events = Some(rate);
  }

  pub fn use_default_batch_time(&mut self) {
    self.settings = self.settings.replace("batch_millis = 25\n", "");
  }

  pub fn root(&self) -> &Path {
    self.root.path()
  }

  pub fn deny(&self, keys: &[Pubkey]) {
    let temp = self.data.join(".deny");
    fs::write(
      &temp,
      json!({"source": "fixture", "pubkeys": keys}).to_string(),
    )
    .unwrap();
    fs::rename(temp, self.data.join("denylist.json")).unwrap();
  }

  pub fn spool(&self, records: &[SourcedEvent]) -> PathBuf {
    self.write_spool(|write| {
      for record in records {
        serde_json::to_writer(&mut *write, record).unwrap();
        write.write_all(b"\n").unwrap();
      }
    })
  }

  pub fn write_spool(&self, write: impl FnOnce(&mut BufWriter<&mut File>)) -> PathBuf {
    let mut temp = tempfile::NamedTempFile::new_in(self.data.join("spool")).unwrap();
    let path = temp.path().with_extension("jsonl");
    // Tempfile names start with '.', which the spool reader ignores.
    let name = path
      .file_name()
      .unwrap()
      .to_str()
      .unwrap()
      .trim_start_matches('.');
    let path = path.with_file_name(name);
    let mut output = BufWriter::new(temp.as_file_mut());
    write(&mut output);
    output.flush().unwrap();
    drop(output);
    temp.persist_noclobber(&path).unwrap();
    path
  }

  pub fn sourced(&self, event: &Event, source: &str, acquired: u64) -> SourcedEvent {
    SourcedEvent {
      version: Version,
      event: event.clone(),
      source_id: Sensitive::new(source.into()),
      received_at: acquired,
      acquisition_started_at: Some(acquired),
      via: Via::Spool,
      exact_id: false,
    }
  }

  pub fn start(&self, sources: &[(&str, &Upstream, u32, u32)], options: Value) -> Ingest {
    let sources = sources
      .iter()
      .map(|(id, upstream, eps, rps)| (*id, *upstream, *eps, *rps, &[0, 1][..]))
      .collect::<Vec<_>>();
    self.launch(&sources, Some(options), &[], None)
  }

  pub fn launch(
    &self,
    sources: &[(&str, &Upstream, u32, u32, &[u16])],
    options: Option<Value>,
    args: &[&str],
    trace: Option<&Path>,
  ) -> Ingest {
    let mut config = format!(
      "data_dir = {:?}\nbackup_dir = {:?}\n{}",
      self.data,
      self.root().join("backup"),
      self.settings
    );
    let mut req_contract = self
      .req_contract
      .map_or_else(String::new, |n| format!("req_limit = {n}"));
    if let Some(rate) = self.bootstrap_rate {
      req_contract.push_str(&format!("\nbootstrap_requests_per_second = {rate}"));
    }
    for (name, upstream, eps, rps, kinds) in sources {
      let history_eps = self.history_events.unwrap_or(*eps);
      let address = if options
        .as_ref()
        .is_some_and(|options| options.get("monthly_dns_gate").is_some())
      {
        format!("localhost:{}", upstream.proxy.addr.port())
      } else {
        upstream.proxy.addr.to_string()
      };
      config.push_str(&format!(
        r#"
[[sources]]
id = "{name}"
kinds = {kinds:?}
negentropy = true
{req_contract}
events_per_second = {eps}
history_events_per_second = {history_eps}
requests_per_second = {rps}
transport = {{type = "relay", url = "ws://{address}"}}
"#
      ));
    }

    if let Some((url, _)) = &self.opensearch {
      config.push_str(&format!(
        "\n[opensearch]\nurl = \"{url}\"\ntimeout_ms = 5000\n"
      ));
    }

    let instance = tempfile::Builder::new()
      .prefix("p-")
      .tempdir_in(self.root())
      .unwrap();
    let config_path = instance.path().join("argus.toml");
    fs::write(&config_path, config).unwrap();
    let log = instance.path().join("log");
    let control = instance.path().join("control.sock");
    let program = env!("CARGO_BIN_EXE_argus");
    let mut command = if let Some(trace) = trace {
      let mut command = Command::new("strace");
      command.args(["--kill-on-exit", "-f", "-y", "-s", "4096", "-o"]);
      command.arg(trace).args([
        "-e",
        "trace=rename,renameat,renameat2,fsync,fdatasync,write",
        program,
      ]);
      command.env("ARGUS_TEST_TRACE_PRUNE", "1");
      command
    } else {
      Command::new(program)
    };
    command
      .arg("--config")
      .arg(config_path)
      .arg("ingest")
      .args(args)
      .env_remove("ARGUS_DATA_DIR")
      .env_remove("ARGUS_DENYLIST")
      .env_remove("ARGUS_ARTEMIS_CAPACITY")
      .env_remove("ARGUS_PANOPTES_CAPACITY")
      .env_remove("ARGUS_MONTHLY_NIGHT_UTC")
      .env_remove("ARGUS_TEST_PAUSE")
      .env_remove("ARGUS_OPENSEARCH_URL")
      .env_remove("ARGUS_MIRROR")
      .env_remove("ARGUS_TEST_RELAY_CONTROL")
      .env_remove("ARGUS_TEST_RELAY_OPTIONS")
      .stdout(Stdio::from(File::create(&log).unwrap()))
      .stderr(Stdio::from(
        File::create(log.with_extension("stderr")).unwrap(),
      ));
    let has_control = !sources.is_empty() && options.is_some();
    if let Some(options) = options.filter(|_| has_control) {
      command.env("ARGUS_TEST_RELAY_CONTROL", &control);
      command.env("ARGUS_TEST_RELAY_OPTIONS", options.to_string());
    }
    let metrics = self.data.join("ingest.prom");
    let previous = fs::metadata(&metrics).and_then(|stat| stat.modified()).ok();
    let mut ingest = Ingest {
      child: command.spawn().unwrap(),
      log,
      control,
      _instance: instance,
      data: self.data.clone(),
    };
    if !sources.is_empty() {
      wait("ingest relay startup", || {
        ingest.assert_running();
        if has_control && ingest.control.exists() {
          return Some(());
        }
        if fs::metadata(&metrics)
          .and_then(|stat| stat.modified())
          .ok()
          .is_some_and(|modified| Some(modified) != previous)
        {
          if !has_control
            && sources.iter().all(|(name, ..)| {
              self
                .metrics()
                .lines()
                .any(|line| line == format!("argus_relay_configured{{source=\"{name}\"}} 1"))
            })
          {
            return Some(());
          }
          panic!("S2b 未実装: relay startup capability missing");
        }
        None
      });
    }
    ingest
  }

  pub fn relay_ingest(&self) -> Ingest {
    self.start(&[(A, &self.a, 250_000, 250)], json!({}))
  }

  /// What ingest has committed: events.redb when it is stopped, else its newest copy and the
  /// journal archive after it.
  pub fn snapshot(&self) -> Option<Published> {
    observe(&self.data, &backup_of(&self.data))
      .ok()
      .flatten()
      .map(Published::from)
  }

  /// The payload events.redb holds, with its store id. The ingest must be stopped.
  pub fn stored_payload(&self) -> CommitPayload {
    observe(&self.data, &backup_of(&self.data))
      .unwrap()
      .expect("nothing committed")
      .payload
  }

  pub fn current_generation(&self) -> Option<u64> {
    self.snapshot().map(|snapshot| snapshot.payload.batch)
  }

  /// Follow the running ingest batch by batch (reads the journal archive once).
  pub fn follower(&self) -> Follower {
    Follower::new(&self.data, &backup_of(&self.data)).unwrap()
  }

  /// The store as it was at batch `generation`, while the journal archive still reaches it.
  pub fn generation(&self, generation: u64) -> Option<Published> {
    observe_at(&self.data, &backup_of(&self.data), generation)
      .ok()
      .flatten()
      .map(Published::from)
  }

  pub fn has(&self, event: &Event, source: &str) {
    wait("document published with source", || {
      let snapshot = self.snapshot()?;
      let doc = snapshot.document(event.id)?;
      doc
        .sources
        .iter()
        .any(|s| s.expose() == source)
        .then_some(())
    });
  }

  pub fn meta(&self) -> MetaDb {
    MetaDb::open(self.data.join("meta.redb")).unwrap()
  }

  /// Read the metadata of a running ingest from a private copy, as the writer
  /// itself validates its journal. A copy taken during a commit is retried.
  pub fn meta_copy(&self) -> MetaDb {
    let mut last = None;
    for _ in 0..200 {
      let attempt = (|| {
        let mut copy = tempfile::tempfile_in(&self.data)?;
        std::io::copy(&mut File::open(self.data.join("meta.redb"))?, &mut copy)?;
        let db = MetaDb::validate_copy(copy)?;
        db.read()?;
        Ok::<_, anyhow::Error>(db)
      })();
      match attempt {
        Ok(db) => return db,
        Err(error) => last = Some(error),
      }
      thread::sleep(Duration::from_millis(10));
    }
    panic!("metadata copy never validated: {:?}", last);
  }

  pub fn matches(&self, source: &str, relay: &Relay, exclusions: &[EventId]) {
    self.matches_kinds(source, relay, &[0, 1], exclusions);
  }

  pub fn matches_kinds(&self, source: &str, relay: &Relay, kinds: &[u16], exclusions: &[EventId]) {
    let mut expected = relay.ids(kinds);
    for id in exclusions {
      assert!(
        expected.remove(id),
        "expected exclusion must exist upstream"
      );
    }
    let snapshot = self.snapshot().unwrap();
    assert_eq!(snapshot.ids(source), expected, "set mismatch for {source}");
  }

  pub fn metrics(&self) -> String {
    fs::read_to_string(self.data.join("ingest.prom")).unwrap_or_default()
  }

  pub fn approval(&self, run: &Value, since: u64, until: u64, absent: &[EventId]) {
    self.approve(run, A, since, until, absent);
  }

  pub fn approve(&self, run: &Value, source: &str, since: u64, until: u64, absent: &[EventId]) {
    let dir = self.data.join("reconcile-approvals");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.json", run.as_u64().unwrap()));
    let staged = dir.join(".stage");
    fs::write(
      &staged,
      json!({"run": run, "source": source, "since": since, "until": until, "ids": absent})
        .to_string(),
    )
    .unwrap();
    fs::rename(&staged, path).unwrap();
  }
}

/// The backup directory beside a data directory (`<root>/backup`, see `Fixture::start`).
fn backup_of(data: &Path) -> PathBuf {
  data.with_file_name("backup")
}

pub struct Published {
  pub payload: CommitPayload,
  documents: BTreeMap<EventId, Document>,
}

impl From<Observed> for Published {
  fn from(mut observed: Observed) -> Self {
    // The journal archive names its store by a tag only: a store observed before its first copy
    // has no id, so no comparison uses it.
    observed.payload.store_id = None;
    Self {
      payload: observed.payload,
      documents: observed.documents,
    }
  }
}

impl Published {
  pub fn document(&self, id: EventId) -> Option<IndexedEvent> {
    self.documents.get(&id).map(|(doc, _, _)| doc.clone())
  }

  pub fn seq(&self, id: EventId) -> u64 {
    self.documents[&id].1
  }

  pub fn documents(&self) -> BTreeMap<EventId, IndexedEvent> {
    self
      .documents
      .iter()
      .map(|(id, (doc, _, _))| (*id, doc.clone()))
      .collect()
  }

  pub fn ids(&self, source: &str) -> BTreeSet<EventId> {
    self
      .documents
      .iter()
      .filter_map(|(id, (doc, _, _))| {
        doc
          .sources
          .iter()
          .any(|s| s.expose() == source)
          .then_some(*id)
      })
      .collect()
  }
}

pub struct Ingest {
  child: Child,
  log: PathBuf,
  _instance: TempDir,
  data: PathBuf,
  control: PathBuf,
}

impl Ingest {
  pub(super) fn assert_running(&mut self) {
    if let Some(status) = self.child.try_wait().unwrap() {
      panic!(
        "ingest exited {status}: {}",
        fs::read_to_string(&self.log).unwrap()
      );
    }
  }

  pub fn kill(mut self) {
    self.terminate();
  }

  fn terminate(&mut self) {
    self.child.kill().unwrap();
    assert_eq!(self.child.wait().unwrap().signal(), Some(9));
  }

  /// Send SIGTERM and wait for the process. Returns its status and how long it took.
  pub fn stop(&mut self) -> (std::process::ExitStatus, Duration) {
    assert_eq!(
      unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) },
      0
    );
    let began = Instant::now();
    let status = wait("ingest exits after SIGTERM", || {
      self.child.try_wait().unwrap()
    });
    (status, began.elapsed())
  }

  /// Whether the process has exited; panics if it exited with a failure.
  pub fn exited_successfully(&mut self) -> bool {
    let Some(status) = self.child.try_wait().unwrap() else {
      return false;
    };
    assert!(status.success(), "ingest exited with {status}");
    true
  }

  pub fn wait_success(mut self) {
    wait("ingest --once exited successfully", || {
      let status = self.child.try_wait().unwrap()?;
      assert!(status.success(), "ingest --once exited with {status}");
      Some(())
    });
  }

  pub fn logs(&self) -> Vec<Value> {
    fs::read_to_string(&self.log)
      .unwrap()
      .lines()
      .filter_map(|line| {
        serde_json::from_str::<Value>(line).ok().map(|entry| {
          let mut fields = entry["fields"].clone();
          if let Some(position) = fields["position"].as_str() {
            fields["position"] = serde_json::from_str(position).unwrap();
          }
          fields
        })
      })
      .collect()
  }

  /// A cheap check of the raw log for long runs whose log is large.
  pub fn log_contains(&self, text: &str) -> bool {
    fs::read_to_string(&self.log).unwrap().contains(text)
  }

  pub fn logged(&mut self, after: usize, phase: &str, pred: impl Fn(&Value) -> bool) -> Value {
    wait(phase, || {
      self.assert_running();
      self
        .logs()
        .into_iter()
        .skip(after)
        .find(|fields| fields["phase"] == phase && pred(fields))
    })
  }

  pub fn send(&self, request: Value) -> Value {
    let mut socket = UnixStream::connect(&self.control).unwrap();
    socket.set_read_timeout(Some(HANG)).unwrap();
    writeln!(socket, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
      reply["ok"], true,
      "control request failed: {request} -> {reply}"
    );
    reply
  }

  pub fn backfill(&self, source: &str, since: u64, until: u64) -> std::process::Output {
    self
      .backfill_command()
      .args([
        "--source",
        source,
        "--since",
        &since.to_string(),
        "--until",
        &until.to_string(),
      ])
      .output()
      .unwrap()
  }

  pub fn kill_then_backfill_file(mut self, input: &Path) -> std::process::Output {
    self.terminate();
    self.backfill_command().arg(input).output().unwrap()
  }

  fn backfill_command(&self) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_argus"));
    command
      .arg("--config")
      .arg(self._instance.path().join("argus.toml"))
      .arg("backfill")
      .env_remove("ARGUS_DATA_DIR");
    command
  }

  pub fn sync(&self, source: &str, since: u64, until: u64) -> Value {
    self.send(json!({"op": "reconcile", "source": source, "since": since, "until": until}))["run"]
      .clone()
  }

  pub fn finished(&mut self, run: &Value) -> Value {
    assert!(run.is_u64());
    let result = self.logged(0, "reconcile_finished", |fields| fields["run"] == *run);
    let started = self.logged(0, "reconcile_started", |fields| fields["run"] == *run);
    assert!(result["source"].is_string());
    assert_eq!(result["source"], started["source"]);
    let generation = result["generation"].as_u64().unwrap();
    assert!(generation >= started["basis_generation"].as_u64().unwrap());
    let committed = observe(&self.data, &backup_of(&self.data))
      .unwrap()
      .unwrap()
      .payload
      .batch;
    assert!(committed >= generation);
    result
  }

  pub fn barrier(&self) {
    self.send(json!({"op": "barrier"}));
  }

  pub fn advance(&self, seconds: u64) -> u64 {
    self.send(json!({"op": "advance", "seconds": seconds}))["now"]
      .as_u64()
      .unwrap()
  }
}

impl Drop for Ingest {
  fn drop(&mut self) {
    if std::thread::panicking() {
      let directory = std::env::var_os("ARGUS_E2E_FAILURE_LOG_DIR")
        .map_or_else(|| PathBuf::from("/var/tmp"), PathBuf::from);
      if let Ok(diagnostic) = tempfile::Builder::new()
        .prefix("argus-e2e-failure-")
        .tempdir_in(directory)
      {
        let saved = diagnostic.keep();
        let _ = fs::copy(&self.log, saved.join("ingest.log"));
        let _ = fs::copy(
          self.log.with_extension("stderr"),
          saved.join("ingest.stderr"),
        );
        if let Ok(Some(observed)) = observe(&self.data, &backup_of(&self.data))
          && let payload = observed.payload
        {
          let _ = fs::write(
            saved.join("commit.json"),
            serde_json::to_vec_pretty(&payload).unwrap(),
          );
        }
        eprintln!("ingest diagnostics saved at {}", saved.display());
      }
    }
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

/// The sources that hold the kind 5 event `id`. Schema 2 keeps a kind 5 event as its tombstones and
/// its ID per source (`k5_seen`), not as a stored original.
pub fn kind5_sources(
  meta: &argus_meta::Snapshot,
  id: EventId,
) -> std::collections::BTreeSet<String> {
  meta
    .kind5_rows()
    .unwrap()
    .map(Result::unwrap)
    .filter(|row| row.2 == id)
    .map(|row| row.0.expose().clone())
    .collect()
}

/// Whether `source` holds the kind 5 event `event` (one `k5_seen` lookup).
pub fn holds_kind5(meta: &argus_meta::Snapshot, source: &str, event: &Event) -> bool {
  meta
    .kind5(
      &Sensitive::new(source.to_owned()),
      event.created_at,
      event.id,
    )
    .unwrap()
    .is_some()
}

/// A page request of the kind 5 history walk: `REQ {kinds:[5], until, limit}` with a positive
/// limit. Not the live `kind5-startup` subscription (limit 0), not an exact-ID fetch.
pub fn history_page(frame: &Value) -> bool {
  frame[0] == "REQ"
    && frame[2]["kinds"] == json!([5])
    && frame[2]["ids"].is_null()
    && frame[2]["limit"].as_u64().is_some_and(|limit| limit > 0)
}

/// Every kind 5 event ID `source` holds (`k5_seen`), read from a copy of the running store.
pub fn recorded_kind5(meta: &argus_meta::Snapshot, source: &str) -> BTreeSet<EventId> {
  let source = Sensitive::new(source.to_owned());
  meta
    .kind5_rows()
    .unwrap()
    .map(Result::unwrap)
    .filter(|row| row.0 == source)
    .map(|row| row.2)
    .collect()
}
