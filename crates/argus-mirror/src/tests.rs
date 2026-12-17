//! The mirror against the events.redb the Panoptes writer commits to and an in-memory OpenSearch
//! with external versioning.

use std::{
  cell::RefCell,
  collections::{BTreeMap, BTreeSet, VecDeque},
  num::NonZeroUsize,
  path::PathBuf,
  rc::Rc,
  sync::{Arc, atomic::AtomicBool},
  time::{Duration, Instant},
};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_os::{
  BulkItem, BulkOp, BulkOutcome, Error, IdPage, IdScan, MirrorState, Pit, SourceState, mapping,
};
use argus_panoptes::{Changes, Committed, Options, Recovery, Startup, Writer, store::Reader};
use argus_proto::{Judged, SourcedEvent, Verdict, Version, Via};
use argus_rules::{Denylist, IndexedEvent};
use redb::Database;
use serde_json::Value;
use tokio::sync::watch;

use crate::{
  REBUILD_REQUEST, RECONCILE_REQUEST,
  metrics::Metrics,
  mirror::{Failure, Mirror, Tuning, unix_now},
  target::Target,
  write_sources,
};

const NOW: u64 = 1_700_000_000;

fn id(n: u64) -> EventId {
  // Spread, so that the id order is not the creation order.
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn hex_id(n: u64) -> String {
  id(n).to_hex()
}

fn judged(n: u64, kind: u16, tags: Vec<Vec<String>>, source: &str) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: Pubkey::from_bytes([7; 32]),
        // Equal creation times every few events, so the id breaks the ties.
        created_at: if kind == 5 {
          NOW - 1
        } else {
          NOW - 1000 + n / 3
        },
        kind,
        tags,
        content: Sensitive::new(format!("sample note {n}")),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: Sensitive::new(source.into()),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn note(n: u64) -> Judged {
  judged(n, 1, vec![], "relay-a")
}

fn deletion(n: u64, targets: &[u64]) -> Judged {
  let tags = targets
    .iter()
    .map(|&target| vec!["e".into(), hex_id(target)])
    .collect();
  judged(n, 5, tags, "relay-a")
}

fn expiring(n: u64, at: u64) -> Judged {
  judged(
    n,
    1,
    vec![vec!["expiration".into(), at.to_string()]],
    "relay-a",
  )
}

/// A store with its writer.
struct Store {
  dir: tempfile::TempDir,
  writer: Box<Writer>,
  metrics: argus_obs::Metrics,
}

/// Where the store is.
struct Published {
  batch: u64,
  max_seq: u64,
  store_id: String,
}

impl Store {
  fn new() -> Self {
    let dir = tempfile::tempdir().unwrap();
    let metrics = argus_obs::Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap();
    let Startup::Ready(mut writer) = Writer::open(
      Options {
        root: dir.path().join("data"),
        backup: dir.path().join("backup"),
      },
      Recovery::Normal,
      &metrics,
    )
    .unwrap() else {
      panic!("the writer entered safe mode");
    };
    writer.set_gone_retention(Duration::ZERO);
    Self {
      dir,
      writer,
      metrics,
    }
  }

  /// The data directory, where the request files go.
  fn root(&self) -> PathBuf {
    self.dir.path().join("data")
  }

  fn db(&self) -> Arc<Database> {
    self.writer.database()
  }

  fn commit(&mut self, events: impl IntoIterator<Item = Judged>) {
    let changes = Changes {
      events: events.into_iter().collect(),
      ..Changes::default()
    };
    self.writer.commit(changes, NOW, &self.metrics).unwrap();
  }

  /// Purge what has expired by `now`, and prune the `gone` rows older than it.
  fn purge(&mut self, now: u64) {
    let denylist = Denylist::parse(br#"{"source":"test","pubkeys":[]}"#).unwrap();
    let limit = NonZeroUsize::new(1000).unwrap();
    self
      .writer
      .maintain(&denylist, 1, now, limit, &|| false, &self.metrics)
      .unwrap();
  }

  fn published(&self) -> Published {
    let payload = self.writer.payload();
    Published {
      batch: payload.batch,
      max_seq: payload.max_seq,
      store_id: payload.store_id.clone().unwrap_or_default(),
    }
  }

  /// Id and `seq` of every document of events.redb.
  fn documents(&self) -> BTreeMap<String, u64> {
    let reader = Reader::of(&*self.db()).unwrap();
    reader
      .sorted_ids()
      .unwrap()
      .into_iter()
      .map(|id| {
        let id = EventId::from_bytes(id);
        (id.to_hex(), reader.seq(id).unwrap().unwrap())
      })
      .collect()
  }

  /// Ask for a reconcile or a rebuild, as `argus mirror` does.
  fn request(&self, name: &str) {
    crate::request(&self.root(), name).unwrap();
  }
}

#[derive(Default)]
struct Index {
  uuid: String,
  /// The mapping version recorded at creation.
  mapping: Option<u32>,
  /// Id to external version and document.
  docs: BTreeMap<String, (u64, Value)>,
}

/// What the next bulk request does instead of succeeding.
#[derive(Clone, Copy)]
enum Fault {
  /// The request succeeds: the ones after it are the faulty ones.
  Pass,
  /// The request does not arrive.
  Unreachable,
  /// Every second item asks to be sent again.
  Partial,
  /// Every second item is applied, then the request is refused for good.
  Broken,
  /// The first item is refused for good.
  Reject,
}

#[derive(Default)]
struct Server {
  indexes: BTreeMap<String, Index>,
  alias: Option<String>,
  state: Option<MirrorState>,
  /// The source document.
  source: Option<SourceState>,
  /// `(store_id, source_max_seq, the state's max_seq then)` of every write.
  sources_written: Vec<(String, u64, Option<u64>)>,
  /// Writes of the source document are answered with this status (400: repeating cannot mend
  /// it; 503: the cluster is busy).
  refuse_source: Option<u16>,
  created: u32,
  faults: VecDeque<Fault>,
  /// An id whose items are always answered with this status, to be sent again.
  poison: Option<(String, u16)>,
  fill: Option<MirrorState>,
  /// The fill recorded when the alias last moved.
  swapped_fill: Option<MirrorState>,
  /// Every request fails as one that does not arrive.
  down: bool,
  /// What every bulk request and page of the id scan takes.
  slow: Option<Duration>,
  /// Run when the next bulk request arrives: a commit during a fill.
  on_bulk: Option<Box<dyn FnOnce()>>,
  /// Refresh intervals set, as `(index, interval)`.
  intervals: Vec<(String, String)>,
  /// Operations received, for asserting what a step sends.
  sent: Vec<(String, String)>,
}

#[derive(Default)]
struct Fake(RefCell<Server>);

impl Fake {
  fn alias(&self) -> Option<String> {
    self.0.borrow().alias.clone()
  }

  fn indexes(&self) -> Vec<String> {
    self.0.borrow().indexes.keys().cloned().collect()
  }

  fn state(&self) -> MirrorState {
    self.0.borrow().state.clone().unwrap()
  }

  fn documents(&self) -> BTreeMap<String, u64> {
    let server = self.0.borrow();
    let index = &server.indexes[server.alias.as_ref().unwrap()];
    index
      .docs
      .iter()
      .map(|(id, (version, _))| (id.clone(), *version))
      .collect()
  }

  fn fault(&self, faults: impl IntoIterator<Item = Fault>) {
    self.0.borrow_mut().faults.extend(faults);
  }

  /// The operations since the last call, as `(kind, id)`.
  fn sent(&self) -> Vec<(String, String)> {
    std::mem::take(&mut self.0.borrow_mut().sent)
  }
}

fn missing_index() -> Error {
  Error::Status {
    status: 404,
    kind: Some("index_not_found_exception".into()),
    reason: None,
  }
}

fn apply(index: &mut Index, op: &BulkOp) -> (String, u16, BulkOutcome) {
  match op {
    BulkOp::Index {
      id,
      version,
      document,
    } => {
      let id = id.to_hex();
      match index.docs.get(&id) {
        Some((held, _)) if held >= version => (id, 409, BulkOutcome::VersionConflict),
        _ => {
          index.docs.insert(id.clone(), (*version, document.clone()));
          (id, 201, BulkOutcome::Done)
        }
      }
    }
    BulkOp::Delete { id, version } => {
      let id = id.to_hex();
      match index.docs.get(&id) {
        None => (id, 404, BulkOutcome::NotFound),
        Some((held, _)) if held > version => (id, 409, BulkOutcome::VersionConflict),
        Some(_) => {
          index.docs.remove(&id);
          (id, 200, BulkOutcome::Done)
        }
      }
    }
  }
}

fn name(op: &BulkOp) -> (String, String) {
  match op {
    BulkOp::Index { id, .. } => ("index".into(), id.to_hex()),
    BulkOp::Delete { id, .. } => ("delete".into(), id.to_hex()),
  }
}

impl Fake {
  async fn delay(&self) {
    let slow = self.0.borrow().slow;
    if let Some(slow) = slow {
      tokio::time::sleep(slow).await;
    }
  }

  fn answers(&self) -> Result<(), Error> {
    match self.0.borrow().down {
      true => Err(Error::Unreachable),
      false => Ok(()),
    }
  }
}

impl Target for &Fake {
  async fn state(&self) -> Result<Option<MirrorState>, Error> {
    self.answers()?;
    Ok(self.0.borrow().state.clone())
  }

  async fn put_state(&self, state: &MirrorState) -> Result<(), Error> {
    self.answers()?;
    self.0.borrow_mut().state = Some(state.clone());
    Ok(())
  }

  async fn put_source(&self, source: &SourceState) -> Result<(), Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    if let Some(status) = server.refuse_source {
      return Err(Error::Status {
        status,
        kind: Some("refused_by_the_test".into()),
        reason: None,
      });
    }
    let state = server.state.as_ref().map(|state| state.max_seq);
    server
      .sources_written
      .push((source.store_id.clone(), source.source_max_seq, state));
    server.source = Some(source.clone());
    Ok(())
  }

  async fn alias_target(&self) -> Result<Option<String>, Error> {
    self.answers()?;
    Ok(self.0.borrow().alias.clone())
  }

  async fn index_uuid(&self, index: &str) -> Result<Option<String>, Error> {
    self.answers()?;
    Ok(
      self
        .0
        .borrow()
        .indexes
        .get(index)
        .map(|index| index.uuid.clone()),
    )
  }

  async fn fill(&self) -> Result<Option<MirrorState>, Error> {
    self.answers()?;
    Ok(self.0.borrow().fill.clone())
  }

  async fn put_fill(&self, fill: &MirrorState) -> Result<(), Error> {
    self.answers()?;
    self.0.borrow_mut().fill = Some(fill.clone());
    Ok(())
  }

  async fn delete_fill(&self) -> Result<(), Error> {
    self.answers()?;
    self.0.borrow_mut().fill = None;
    Ok(())
  }

  async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error> {
    self.answers()?;
    let server = self.0.borrow();
    Ok(server.indexes.get(index).ok_or_else(missing_index)?.mapping)
  }

  async fn create_index(&self, index: &str) -> Result<String, Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    server.created += 1;
    let uuid = format!("uuid-{}", server.created);
    let entry = server.indexes.entry(index.into()).or_insert_with(|| Index {
      uuid,
      mapping: Some(mapping::MAPPING_VERSION),
      docs: BTreeMap::new(),
    });
    Ok(entry.uuid.clone())
  }

  async fn delete_index(&self, index: &str) -> Result<(), Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    server.indexes.remove(index);
    if server.alias.as_deref() == Some(index) {
      server.alias = None;
    }
    Ok(())
  }

  async fn swap_alias(&self, index: &str) -> Result<(), Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    if !server.indexes.contains_key(index) {
      return Err(missing_index());
    }
    server.alias = Some(index.into());
    server.swapped_fill = server.fill.clone();
    Ok(())
  }

  async fn refresh(&self, index: &str) -> Result<(), Error> {
    self.answers()?;
    if self.0.borrow().indexes.contains_key(index) {
      Ok(())
    } else {
      Err(missing_index())
    }
  }

  async fn set_refresh_interval(&self, index: &str, interval: &str) -> Result<(), Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    if !server.indexes.contains_key(index) {
      return Err(missing_index());
    }
    server.intervals.push((index.into(), interval.into()));
    Ok(())
  }

  async fn bulk(&self, index: &str, ops: &[BulkOp]) -> Result<Vec<BulkItem>, Error> {
    self.delay().await;
    self.answers()?;
    let mut server = self.0.borrow_mut();
    if let Some(commit) = server.on_bulk.take() {
      commit();
    }
    let fault = server.faults.pop_front();
    if let Some(Fault::Unreachable) = fault {
      return Err(Error::Unreachable);
    }
    server.sent.extend(ops.iter().map(name));
    let poison = server.poison.clone();
    let Some(held) = server.indexes.get_mut(index) else {
      return Ok(
        ops
          .iter()
          .map(|op| BulkItem {
            id: name(op).1,
            status: 404,
            outcome: BulkOutcome::Rejected("index_not_found_exception: no such index".into()),
          })
          .collect(),
      );
    };
    let mut items = Vec::new();
    for (n, op) in ops.iter().enumerate() {
      let (id, status, outcome) = match fault {
        Some(Fault::Partial) if n % 2 == 1 => (name(op).1, 429, BulkOutcome::Retry),
        Some(Fault::Reject) if n == 0 => (
          name(op).1,
          400,
          BulkOutcome::Rejected("mapper_parsing_exception: nope".into()),
        ),
        Some(Fault::Broken) if n % 2 == 1 => continue,
        _ => match &poison {
          Some((id, status)) if *id == name(op).1 => (id.clone(), *status, BulkOutcome::Retry),
          _ => apply(held, op),
        },
      };
      items.push(BulkItem {
        id,
        status,
        outcome,
      });
    }
    if let Some(Fault::Broken) = fault {
      return Err(Error::Status {
        status: 400,
        kind: None,
        reason: None,
      });
    }
    Ok(items)
  }

  async fn ensure_state_index(&self) -> Result<(), Error> {
    self.answers()?;
    Ok(())
  }

  async fn start_id_scan(&self, index: &str, above_seq: Option<u64>) -> Result<IdScan, Error> {
    self.answers()?;
    self
      .0
      .borrow()
      .indexes
      .get(index)
      .ok_or_else(missing_index)?;
    Ok(IdScan {
      pit: Pit {
        id: index.into(),
        keep_alive: Duration::from_secs(1),
      },
      above_seq,
      after: None,
    })
  }

  // In descending id order: nothing may depend on the order. `after` counts what was read.
  async fn next_ids(&self, scan: &IdScan, size: usize) -> Result<IdPage, Error> {
    self.delay().await;
    self.answers()?;
    let server = self.0.borrow();
    let held = server.indexes.get(&scan.pit.id).ok_or_else(missing_index)?;
    let read = scan.after.unwrap_or(0);
    let ids: Vec<EventId> = held
      .docs
      .iter()
      .rev()
      .filter(|(_, (_, document))| {
        scan
          .above_seq
          .is_none_or(|seq| document["seq"].as_u64().unwrap() > seq)
      })
      .skip(read as usize)
      .take(size)
      .map(|(id, _)| id.parse().unwrap())
      .collect();
    let last = Some(read + ids.len() as u64);
    Ok(IdPage { ids, last })
  }

  async fn end_id_scan(&self, _scan: &IdScan) -> Result<(), Error> {
    Ok(())
  }
}

fn tuning() -> Tuning {
  Tuning {
    batch_bytes: 4 * 1024 * 1024,
    batch_ops: 4,
    requests: 3,
    builders: 3,
    max_docs_per_sec: 0,
    checkpoint_docs: 8,
    outage_limit: Duration::from_secs(60),
    item_attempts: 3,
    item_patience: Duration::from_secs(60),
    scan_page: 3,
    backoff: Duration::from_millis(1),
    max_backoff: Duration::from_millis(2),
    poll: Duration::from_millis(5),
    heartbeat: Duration::from_millis(10),
  }
}

fn mirror<'a>(fake: &'a Fake, store: &Store) -> (Mirror<&'a Fake>, Arc<Metrics>) {
  let metrics = Arc::new(Metrics::new().unwrap());
  let mirror = Mirror::new(
    fake,
    store.db(),
    store.root(),
    Arc::clone(&metrics),
    tuning(),
    false,
  );
  (mirror, metrics)
}

/// The index holds exactly the documents of events.redb, and the state says which batch.
fn assert_mirrored(fake: &Fake, store: &Store) {
  assert_eq!(fake.documents(), store.documents());
  let generation = store.published();
  let state = fake.state();
  assert_eq!(state.generation, generation.batch);
  assert_eq!(state.max_seq, generation.max_seq);
  assert_eq!(state.store_id, generation.store_id);
  assert!(!state.store_id.is_empty());
}

fn kinds(sent: &[(String, String)]) -> (usize, usize) {
  let of = |kind| sent.iter().filter(|(k, _)| k == kind).count();
  (of("index"), of("delete"))
}

#[tokio::test]
async fn a_new_index_is_filled_then_followed_by_differences() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);

  assert!(mirror.step().await.unwrap());
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));
  assert_mirrored(&fake, &store);
  assert_eq!(kinds(&fake.sent()), (10, 0));
  assert!(!mirror.step().await.unwrap(), "nothing new");

  store.commit((10..13).map(note));
  assert!(mirror.step().await.unwrap());
  assert_mirrored(&fake, &store);
  assert_eq!(kinds(&fake.sent()), (3, 0), "only the new documents");
  assert_eq!(metrics.indexed.get(), 13);
  assert_eq!(metrics.reconciles.get(), 0);
  metrics.refresh_lag();
  assert_eq!(metrics.lag_generations.get(), 0);
  assert_eq!(metrics.lag_seconds.get(), 0.0);
}

#[tokio::test]
async fn a_rewrite_is_indexed_again_and_not_deleted() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  let before = fake.documents()[&hex_id(1)];
  fake.sent();

  // A second source rewrites the document.
  store.commit([judged(1, 1, vec![], "relay-b")]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(fake.sent(), [("index".into(), hex_id(1))]);
  assert!(fake.documents()[&hex_id(1)] > before);
}

/// The document of a hex id as the fake holds it.
fn held_document(fake: &Fake, id: &str) -> Value {
  let server = fake.0.borrow();
  let index = server.alias.clone().unwrap();
  server.indexes[&index].docs[id].1.clone()
}

#[tokio::test]
async fn documents_carry_the_original_its_sources_and_judgement() {
  let mut store = Store::new();
  store.commit((0..2).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  let document = held_document(&fake, &hex_id(1));
  let original = serde_json::to_value(&note(1).sourced.event).unwrap();
  assert_eq!(document["event"], original);
  assert_eq!(document["sources"], serde_json::json!(["relay-a"]));
  assert_eq!(
    document["judge"],
    serde_json::json!({"version": 1, "annotations": {}})
  );
  assert!(document.get("spam").is_none());

  // A second source rewrites the document, and the new one names both.
  store.commit([judged(1, 1, vec![], "relay-b")]);
  mirror.step().await.unwrap();
  let document = held_document(&fake, &hex_id(1));
  assert_eq!(
    document["sources"],
    serde_json::json!(["relay-a", "relay-b"])
  );
  assert_eq!(document["event"], original);
  assert!(document["seq"].as_u64() > document["origin_seq"].as_u64());
}

fn committed(batch: u64, max_seq: u64) -> Committed {
  Committed {
    store_id: "store".into(),
    batch,
    max_seq,
  }
}

/// The `source_max_seq` of every source write so far.
fn sources_written(fake: &Fake) -> Vec<u64> {
  let server = fake.0.borrow();
  server.sources_written.iter().map(|write| write.1).collect()
}

#[tokio::test]
async fn the_source_is_written_at_most_once_a_second_the_newest_last_and_the_acked_seq_at_stop() {
  use std::sync::atomic::Ordering;
  let fake = Fake::default();
  let metrics = Metrics::new().unwrap();
  let stop = AtomicBool::new(false);
  let (commits, receiver) = watch::channel(committed(1, 10));
  let driver = async {
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sources_written(&fake), [10], "the first commit at once");
    commits.send_replace(committed(2, 20));
    commits.send_replace(committed(3, 30));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sources_written(&fake), [10], "not twice in a second");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(sources_written(&fake), [10, 30], "the newest, later");
    assert_eq!(metrics.progress.committed_seq.load(Ordering::Acquire), 30);
    // The mirror got to 25 when ingest stops.
    metrics.progress.acked(3, 25);
    stop.store(true, Ordering::Release);
  };
  let target = &fake;
  tokio::join!(write_sources(&target, receiver, &metrics, &stop), driver);
  assert_eq!(
    sources_written(&fake),
    [10, 30, 25],
    "the acknowledged seq last"
  );
  assert_eq!(fake.0.borrow().source.as_ref().unwrap().store_id, "store");
}

#[tokio::test]
async fn a_source_write_that_failed_is_tried_again_and_a_stop_before_any_ack_writes_nothing() {
  use std::sync::atomic::Ordering;
  // Refused for good (400) or for now (503): tried again a second later all the same.
  for status in [400, 503] {
    let fake = Fake::default();
    fake.0.borrow_mut().refuse_source = Some(status);
    let metrics = Metrics::new().unwrap();
    let stop = AtomicBool::new(false);
    let (_commits, receiver) = watch::channel(committed(1, 10));
    let driver = async {
      tokio::time::sleep(Duration::from_millis(300)).await;
      assert!(sources_written(&fake).is_empty());
      fake.0.borrow_mut().refuse_source = None;
      tokio::time::sleep(Duration::from_millis(1200)).await;
      assert_eq!(sources_written(&fake), [10], "{status}");
      stop.store(true, Ordering::Release);
    };
    let target = &fake;
    tokio::join!(write_sources(&target, receiver, &metrics, &stop), driver);
    assert_eq!(sources_written(&fake), [10], "{status}");
  }
}

#[tokio::test]
async fn kind_5_deletions_and_expiry_purges_are_deleted() {
  let mut store = Store::new();
  store.commit((0..3).map(note).chain([expiring(3, NOW + 100)]));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  assert_eq!(fake.documents().len(), 4);
  fake.sent();

  store.commit([deletion(100, &[1])]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert!(!fake.documents().contains_key(&hex_id(1)));
  assert!(fake.sent().contains(&("delete".into(), hex_id(1))));

  store.purge(NOW + 200);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert!(!fake.documents().contains_key(&hex_id(3)));
  assert_eq!(fake.sent(), [("delete".into(), hex_id(3))]);
  assert_eq!(metrics.deleted.get(), 2);
}

#[tokio::test]
async fn several_batches_are_taken_as_one_difference() {
  let mut store = Store::new();
  store.commit((0..4).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  fake.sent();

  // Deletions, a rewrite, and an event that comes and goes between two looks of the mirror.
  store.commit([note(100), deletion(200, &[2])]);
  store.commit([deletion(201, &[100]), judged(1, 1, vec![], "relay-b")]);
  for n in 4..10 {
    store.commit([note(n)]);
  }
  store.commit([deletion(202, &[0])]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  // The rewrite and the new ones are indexed; the one that came and went is only deleted (at the
  // seq of its removal, which finds nothing).
  let sent = fake.sent();
  assert_eq!(kinds(&sent), (1 + 6, 3), "{sent:?}");
  assert!(!sent.iter().any(|(_, id)| *id == hex_id(3)));
  assert!(sent.contains(&("delete".into(), hex_id(100))));
  assert!(!sent.contains(&("index".into(), hex_id(100))));
}

#[tokio::test]
async fn a_page_ends_at_a_batch_boundary_and_a_large_batch_is_taken_whole() {
  let mut store = Store::new();
  store.commit([note(0)]);
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  // One batch larger than a page, then batches that together are.
  store.commit((1..5000).map(note));
  for n in 0..30 {
    store.commit((5000 + n * 200..5200 + n * 200).map(note));
  }
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.indexed.get(), 11_000);
}

#[tokio::test]
async fn a_batch_without_documents_moves_the_position_and_not_the_index() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  fake.sent();
  let before = store.published();
  // A position only: a batch with no seq.
  let changes = Changes {
    positions: [(
      Sensitive::new("relay-a".into()),
      argus_proto::SourcePosition {
        live: Some(7),
        spool: None,
      },
    )]
    .into(),
    ..Changes::default()
  };
  store.writer.commit(changes, NOW, &store.metrics).unwrap();
  let after = store.published();
  assert_eq!(after.max_seq, before.max_seq);
  assert_eq!(after.batch, before.batch + 1);
  metrics.progress.committed(after.batch, after.max_seq);
  assert!(!mirror.step().await.unwrap(), "nothing to send");
  assert!(fake.sent().is_empty());
  metrics.refresh_lag();
  assert_eq!(metrics.generation.get() as u64, after.batch);
  assert_eq!(metrics.lag_generations.get(), 0);
}

#[tokio::test]
async fn a_delete_older_than_the_held_document_is_not_an_error() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  // OpenSearch holds a newer version than the removal's seq (a put that came after it).
  {
    let mut server = fake.0.borrow_mut();
    let index = server.alias.clone().unwrap();
    let held = server.indexes.get_mut(&index).unwrap();
    held.docs.get_mut(&hex_id(1)).unwrap().0 = 1_000;
  }
  store.commit([deletion(100, &[1])]);
  assert!(mirror.step().await.unwrap());
  assert_eq!(metrics.rejected.get(), 0);
  assert_eq!(fake.documents()[&hex_id(1)], 1_000);
  assert_eq!(fake.state().max_seq, store.published().max_seq);
}

#[tokio::test]
async fn a_restart_catches_up_and_reconciles_both_ways() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();
  drop(first);

  store.commit((10..13).map(note));
  store.commit([deletion(100, &[0, 5, 9])]);
  // An orphan, and a document OpenSearch lost below the state's `max_seq`.
  {
    let mut server = fake.0.borrow_mut();
    let index = server.indexes.get_mut("argus-events-v1").unwrap();
    let mut orphan = index.docs[&hex_id(4)].clone();
    orphan.1["id"] = hex_id(999).into();
    index.docs.insert(hex_id(999), orphan);
    index.docs.remove(&hex_id(3)).unwrap();
  }
  fake.sent();

  // A reconcile is asked for, so both sides are compared whole.
  store.request(RECONCILE_REQUEST);
  let (mut second, metrics) = mirror(&fake, &store);
  second.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.reconciles.get(), 1);
  // The three new ones and the lost one; the orphan and the three deleted.
  assert_eq!(kinds(&fake.sent()), (4, 4));
  assert!(!store.root().join(RECONCILE_REQUEST).exists(), "done");

  // Asked for while the mirror runs.
  {
    let mut server = fake.0.borrow_mut();
    let held = server.indexes.get_mut("argus-events-v1").unwrap();
    held.docs.remove(&hex_id(4)).unwrap();
  }
  store.request(RECONCILE_REQUEST);
  assert!(second.step().await.unwrap());
  assert_eq!(metrics.reconciles.get(), 2);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_restart_behind_the_gone_floor_reconciles() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();
  drop(first);

  store.commit([deletion(100, &[0, 5])]);
  store.commit([note(10)]);
  // The removals are pruned from the log before the mirror saw them.
  store.purge(unix_now() + 10);
  let floor = store.writer.payload().gone_floor;
  assert!(
    fake.state().max_seq + 1 < floor,
    "the log no longer reaches back"
  );
  let (mut second, metrics) = mirror(&fake, &store);
  second.step().await.unwrap();
  assert_eq!(metrics.reconciles.get(), 1);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_restart_takes_the_difference_from_the_feed() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();
  drop(first);

  store.commit((10..13).map(note));
  store.commit([deletion(100, &[0, 5, 9])]);
  fake.sent();
  let (mut second, metrics) = mirror(&fake, &store);
  second.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.reconciles.get(), 0);
  // The three new ones; the three deleted.
  assert_eq!(kinds(&fake.sent()), (3, 3));
}

#[tokio::test]
async fn retried_items_and_an_unreachable_server_finish_the_same_batch() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();

  // Two full batches, in flight together: whichever meets a fault has items to send again.
  store.commit((3..11).map(note));
  fake.fault([
    Fault::Unreachable,
    Fault::Unreachable,
    Fault::Partial,
    Fault::Partial,
  ]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.bulk_errors.get(), 4);
  assert_eq!(metrics.rejected.get(), 0);
  assert_eq!(metrics.opensearch_up.get(), 1);
  assert_eq!(metrics.reconciles.get(), 0);
}

#[tokio::test]
async fn an_item_that_keeps_failing_is_given_up_and_an_unavailable_one_is_not() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  fake.0.borrow_mut().poison = Some((hex_id(1), 500));
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  assert_eq!(metrics.rejected.get(), 1);
  assert_eq!(metrics.indexed.get(), 2);
  assert_eq!(fake.state().max_seq, store.published().max_seq);
  let attempts = fake.sent().iter().filter(|op| op.1 == hex_id(1)).count();
  assert_eq!(attempts, 3);

  // Server errors that say the cluster is not there are repeated for as long as it takes.
  fake.0.borrow_mut().poison = Some((hex_id(3), 503));
  store.commit([note(3)]);
  let waiting = tokio::time::timeout(Duration::from_millis(500), mirror.step()).await;
  assert!(waiting.is_err(), "still being sent again");
  assert_eq!(metrics.rejected.get(), 1);
  assert!(fake.sent().len() > 3);
}

#[tokio::test]
async fn an_abandoned_batch_leaves_no_orphan() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  let state = fake.state();

  store.commit((3..7).map(note));
  fake.fault([Fault::Broken]);
  assert!(matches!(mirror.step().await, Err(Failure::Search(_))));
  assert_eq!(fake.state(), state, "not written for a partial batch");
  assert!(fake.documents().len() > 3, "part of the batch arrived");

  // A newer generation without what had arrived: neither the held nor the next one has it.
  store.commit([deletion(100, &[3, 4, 5, 6]), note(7)]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  // Found among what is above the state's `max_seq`, without comparing everything.
  assert_eq!(metrics.reconciles.get(), 0);
}

#[tokio::test]
async fn a_refused_document_is_counted_and_skipped() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();

  store.commit((3..5).map(note));
  fake.fault([Fault::Reject]);
  mirror.step().await.unwrap();
  assert_eq!(metrics.rejected.get(), 1);
  assert_eq!(fake.documents().len(), 4);
  assert_eq!(fake.state().max_seq, store.published().max_seq);
}

#[tokio::test]
async fn another_store_gets_a_new_index_and_the_old_one_is_deleted() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();

  let mut other = Store::new();
  other.commit((50..52).map(note));
  other.commit([note(52)]);
  drop(mirror);
  let (mut mirror, _) = self::mirror(&fake, &other);
  mirror.step().await.unwrap();
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_eq!(fake.indexes(), ["argus-events-v2"]);
  assert_mirrored(&fake, &other);
}

#[tokio::test]
async fn a_state_ahead_of_the_store_or_a_requested_backfill_rebuilds() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();

  // `max_seq` went back: the store was restored.
  fake.0.borrow_mut().state.as_mut().unwrap().max_seq += 10;
  let (mut second, _) = mirror(&fake, &store);
  second.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v2"]);
  assert_mirrored(&fake, &store);

  let metrics = Arc::new(Metrics::new().unwrap());
  let mut third = Mirror::new(&fake, store.db(), store.root(), metrics, tuning(), true);
  third.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v3"]);
  assert_mirrored(&fake, &store);
  // Once: the next batch is a difference.
  fake.sent();
  store.commit([note(5)]);
  third.step().await.unwrap();
  assert_eq!(fake.sent(), [("index".into(), hex_id(5))]);

  // Asked for with a request file, while it runs.
  store.request(REBUILD_REQUEST);
  third.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v4"]);
  assert!(!store.root().join(REBUILD_REQUEST).exists(), "done");
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_removed_index_is_rebuilt() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  (&fake).delete_index("argus-events-v1").await.unwrap();

  store.commit([note(5)]);
  assert!(matches!(mirror.step().await, Err(Failure::IndexChanged)));
  mirror.step().await.unwrap();
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));
  assert_mirrored(&fake, &store);
}

/// What ingest tells the mirror's metrics on a commit.
fn notify(metrics: &Metrics, store: &Store) {
  let published = store.published();
  metrics
    .progress
    .committed(published.batch, published.max_seq);
}

#[tokio::test]
async fn lag_counts_from_the_first_commit_not_mirrored() {
  let mut store = Store::new();
  store.commit([note(0)]);
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  notify(&metrics, &store);
  mirror.step().await.unwrap();

  store.commit([note(1)]);
  notify(&metrics, &store);
  store.commit([note(2)]);
  notify(&metrics, &store);
  tokio::time::sleep(Duration::from_millis(20)).await;
  // While the bulk request waits, the lag is that of the two commits.
  fake.fault([Fault::Unreachable, Fault::Broken]);
  assert!(mirror.step().await.is_err());
  metrics.refresh_lag();
  assert_eq!(metrics.lag_generations.get(), 2);
  assert!(metrics.lag_seconds.get() > 0.0);
  mirror.step().await.unwrap();
  metrics.refresh_lag();
  assert_eq!(metrics.lag_generations.get(), 0);
  assert_eq!(metrics.lag_seconds.get(), 0.0);
  assert_eq!(metrics.generation.get() as u64, store.published().batch);
}

#[tokio::test]
async fn a_restart_measures_the_lag_from_the_state() {
  let mut store = Store::new();
  store.commit([note(0)]);
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();
  let reached = fake.state().generation;
  drop(first);

  store.commit([note(1)]);
  store.commit([note(2)]);
  let (mut second, metrics) = mirror(&fake, &store);
  notify(&metrics, &store);
  // The catch-up is refused, so the metrics are what they were while it ran.
  fake.fault([Fault::Broken]);
  assert!(second.step().await.is_err());
  metrics.refresh_lag();
  assert_eq!(metrics.generation.get() as u64, reached);
  assert_eq!(metrics.lag_generations.get(), 2);
  second.step().await.unwrap();
  metrics.refresh_lag();
  assert_eq!(metrics.lag_generations.get(), 0);
  assert_eq!(metrics.lag_seconds.get(), 0.0);
}

#[tokio::test]
async fn an_index_of_another_mapping_version_is_rebuilt() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  mirror(&fake, &store).0.step().await.unwrap();

  // An older mapping, then an index from before versions were recorded.
  for (mapping, next) in [(Some(1), "argus-events-v2"), (None, "argus-events-v3")] {
    let alias = fake.0.borrow().alias.clone().unwrap();
    fake.0.borrow_mut().indexes.get_mut(&alias).unwrap().mapping = mapping;
    let (mut restarted, metrics) = mirror(&fake, &store);
    restarted.step().await.unwrap();
    assert_eq!(fake.0.borrow().alias.as_deref(), Some(next));
    assert_eq!(fake.indexes(), [next]);
    assert_eq!(metrics.indexed.get(), 5);
    assert_mirrored(&fake, &store);
  }
}

/// A fill of 40 documents that fails after some of its progress was recorded.
async fn interrupted_fill(fake: &Fake, store: &Store, backfill: bool) -> u64 {
  fake.fault([Fault::Pass; 6].into_iter().chain([Fault::Broken]));
  let metrics = Arc::new(Metrics::new().unwrap());
  let mut first = Mirror::new(fake, store.db(), store.root(), metrics, tuning(), backfill);
  assert!(first.step().await.is_err());
  let filled = fake.0.borrow().fill.as_ref().unwrap().max_seq;
  assert!(filled > 0, "some of the fill is recorded");
  fake.sent();
  filled
}

fn indexed_ids(sent: &[(String, String)]) -> BTreeSet<String> {
  sent
    .iter()
    .filter(|(kind, _)| kind == "index")
    .map(|(_, id)| id.clone())
    .collect()
}

#[tokio::test]
async fn an_interrupted_first_fill_is_taken_up_where_it_stopped() {
  let mut store = Store::new();
  store.commit((0..40).map(note));
  let fake = Fake::default();
  interrupted_fill(&fake, &store, false).await;
  assert_eq!(fake.alias(), None, "not searched while it is filled");

  // What was indexed is deleted meanwhile, and new documents arrive.
  store.commit([deletion(100, &[0, 1]), note(40)]);
  let (mut second, _) = mirror(&fake, &store);
  second.step().await.unwrap();
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));
  assert_eq!(fake.0.borrow().created, 1, "the same index");
  assert!(indexed_ids(&fake.sent()).len() < 39, "not from the start");
  assert_mirrored(&fake, &store);
  assert_eq!(fake.0.borrow().fill, None);
}

#[tokio::test]
async fn a_requested_backfill_resumes_the_fill_under_way() {
  let mut store = Store::new();
  store.commit((0..40).map(note));
  let fake = Fake::default();
  mirror(&fake, &store).0.step().await.unwrap();
  interrupted_fill(&fake, &store, true).await;
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));

  // Left on the command line: the same fill goes on, then a completed one is built again.
  for (expected, created) in [("argus-events-v2", 2), ("argus-events-v3", 3)] {
    let metrics = Arc::new(Metrics::new().unwrap());
    let mut restarted = Mirror::new(&fake, store.db(), store.root(), metrics, tuning(), true);
    restarted.step().await.unwrap();
    assert_eq!(fake.indexes(), [expected]);
    assert_eq!(fake.0.borrow().created, created);
    assert_mirrored(&fake, &store);
  }
}

#[tokio::test]
async fn a_fill_of_another_store_or_mapping_is_started_over() {
  let mut store = Store::new();
  store.commit((0..40).map(note));
  let fake = Fake::default();
  interrupted_fill(&fake, &store, false).await;

  let mut other = Store::new();
  other.commit((50..60).map(note));
  let (mut second, _) = mirror(&fake, &other);
  second.step().await.unwrap();
  assert_eq!(fake.0.borrow().created, 2);
  assert_mirrored(&fake, &other);

  let fake = Fake::default();
  interrupted_fill(&fake, &store, false).await;
  fake
    .0
    .borrow_mut()
    .indexes
    .get_mut("argus-events-v1")
    .unwrap()
    .mapping = Some(1);
  let (mut third, metrics) = mirror(&fake, &store);
  third.step().await.unwrap();
  assert_eq!(fake.0.borrow().created, 2);
  assert_eq!(metrics.indexed.get(), 40);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_filled_index_follows_what_was_committed_meanwhile_before_the_alias_moves() {
  let store = Rc::new(RefCell::new(Store::new()));
  store.borrow_mut().commit((0..20).map(note));
  let fake = Fake::default();
  // Committed while the fill sends its first request.
  let during = Rc::clone(&store);
  fake.0.borrow_mut().on_bulk = Some(Box::new(move || {
    during.borrow_mut().commit([deletion(100, &[3]), note(20)]);
  }));
  let (mut mirror, metrics) = mirror(&fake, &store.borrow());
  mirror.step().await.unwrap();
  let store = store.borrow();
  assert_mirrored(&fake, &store);
  assert!(!fake.documents().contains_key(&hex_id(3)));
  assert_eq!(fake.state().generation, store.published().batch);
  metrics.refresh_lag();
  assert_eq!(metrics.generation.get() as u64, store.published().batch);
}

#[tokio::test]
async fn the_fill_recorded_at_the_swap_is_the_state_that_follows_it() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  // A deletion takes a `seq` no document has.
  store.commit([deletion(100, &[9])]);
  let fake = Fake::default();
  mirror(&fake, &store).0.step().await.unwrap();
  let fill = fake.0.borrow().swapped_fill.clone().unwrap();
  let state = fake.state();
  assert_eq!(
    (fill.index_uuid, fill.generation, fill.max_seq),
    (state.index_uuid, state.generation, state.max_seq)
  );
}

#[tokio::test]
async fn an_alias_moved_without_its_state_is_not_filled_again() {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  mirror(&fake, &store).0.step().await.unwrap();
  // As if it had died between the swap and the state.
  {
    let mut server = fake.0.borrow_mut();
    server.fill = server.state.take();
  }
  store.commit([note(10)]);
  let (mut restarted, metrics) = mirror(&fake, &store);
  restarted.step().await.unwrap();
  assert_eq!(metrics.reconciles.get(), 0);
  assert_eq!(fake.0.borrow().created, 1);
  assert_mirrored(&fake, &store);
  assert_eq!(fake.0.borrow().fill, None);
}

#[tokio::test]
async fn a_rate_limit_slows_a_fill() {
  let mut store = Store::new();
  store.commit((0..30).map(note));
  let fake = Fake::default();
  let metrics = Arc::new(Metrics::new().unwrap());
  let limited = Tuning {
    max_docs_per_sec: 100,
    ..tuning()
  };
  let mut mirror = Mirror::new(&fake, store.db(), store.root(), metrics, limited, false);
  let started = std::time::Instant::now();
  mirror.step().await.unwrap();
  // All but the last request of 30 documents wait their turn.
  assert!(started.elapsed() >= Duration::from_millis(200));
  assert_mirrored(&fake, &store);
}

fn short_outages<'a>(fake: &'a Fake, store: &Store) -> (Mirror<&'a Fake>, Arc<Metrics>) {
  let metrics = Arc::new(Metrics::new().unwrap());
  let tuning = Tuning {
    outage_limit: Duration::from_millis(30),
    ..tuning()
  };
  let mirror = Mirror::new(
    fake,
    store.db(),
    store.root(),
    Arc::clone(&metrics),
    tuning,
    false,
  );
  (mirror, metrics)
}

#[tokio::test]
async fn a_long_outage_gives_the_held_generations_up_and_compares_afterwards() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = short_outages(&fake, &store);
  mirror.step().await.unwrap();

  // While a batch is being sent.
  store.commit([note(5), deletion(100, &[1])]);
  fake.0.borrow_mut().down = true;
  assert!(matches!(mirror.step().await, Err(Failure::Outage)));
  assert_eq!(metrics.held_dropped.get(), 1);
  // Nothing is opened while it lasts.
  assert!(!mirror.step().await.unwrap());
  fake.0.borrow_mut().down = false;
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.reconciles.get(), 1);

  // While there is nothing to send.
  fake.0.borrow_mut().down = true;
  let idle = tokio::time::timeout(Duration::from_millis(300), mirror.follow()).await;
  assert!(idle.is_err());
  assert_eq!(metrics.held_dropped.get(), 2);
  fake.0.borrow_mut().down = false;
  mirror.step().await.unwrap();
  assert_eq!(metrics.reconciles.get(), 2);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn items_that_are_never_taken_count_as_an_outage() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = short_outages(&fake, &store);
  mirror.step().await.unwrap();
  // A full disk: every item left asks to be sent again.
  fake.0.borrow_mut().poison = Some((hex_id(3), 429));
  store.commit([note(3)]);
  assert!(matches!(mirror.step().await, Err(Failure::Outage)));
  assert_eq!(metrics.held_dropped.get(), 1);
  assert_eq!(metrics.rejected.get(), 0);
}

#[tokio::test]
async fn opensearch_is_reported_up_and_an_empty_store_gets_its_index() {
  let store = Store::new();
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  let idle = tokio::time::timeout(Duration::from_millis(100), mirror.follow()).await;
  assert!(idle.is_err(), "follow never returns");
  assert_eq!(metrics.opensearch_up.get(), 1);
  // events.redb exists from the first start: serve finds an index for it at once.
  assert_eq!(fake.indexes(), ["argus-events-v1"]);
  assert_eq!(fake.state().max_seq, 0);
}

#[tokio::test]
async fn the_state_stays_fresh_while_nothing_is_new() {
  let mut store = Store::new();
  store.commit([note(0)]);
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  let started = unix_now();
  mirror.step().await.unwrap();
  let written = fake.state();
  assert!(written.updated_at >= started && written.updated_at <= unix_now());

  fake.0.borrow_mut().state.as_mut().unwrap().updated_at = 0;
  let idle = tokio::time::timeout(Duration::from_millis(100), mirror.follow()).await;
  assert!(idle.is_err(), "follow never returns");
  let fresh = fake.state();
  assert!(fresh.updated_at >= started);
  assert_eq!(
    MirrorState {
      updated_at: 0,
      ..fresh
    },
    MirrorState {
      updated_at: 0,
      ..written
    }
  );
}

#[tokio::test]
async fn the_state_stays_fresh_while_a_catch_up_outlasts_the_lag_limit() {
  const LIMIT: u64 = 1;
  let mut store = Store::new();
  let fake = Fake::default();
  store.commit((0..10).map(note));
  let (mut first, _) = mirror(&fake, &store);
  assert!(first.step().await.unwrap());
  drop(first);
  let before = fake.state();
  store.commit([note(10), deletion(100, &[1])]);
  // A reconcile is asked for: catch up, then compare the ids.
  store.request(RECONCILE_REQUEST);
  fake.0.borrow_mut().slow = Some(Duration::from_millis(600));

  let (mut second, metrics) = mirror(&fake, &store);
  let started = Instant::now();
  let watch = async {
    loop {
      tokio::time::sleep(Duration::from_millis(50)).await;
      let state = fake.state();
      if state.generation == before.generation {
        let age = unix_now() - state.updated_at;
        assert!(age <= LIMIT, "the state is {age} s old");
        // Nothing but the time moves before the index holds more.
        let updated_at = before.updated_at;
        assert_eq!(
          MirrorState {
            updated_at,
            ..state
          },
          before
        );
      }
    }
  };
  tokio::select! {
    worked = second.step() => assert!(worked.unwrap()),
    () = watch => unreachable!("the watch never ends"),
  }
  assert!(started.elapsed() > Duration::from_secs(LIMIT + 1));
  assert_eq!(metrics.reconciles.get(), 1);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_rebuild_keeps_the_searched_indexs_state_fresh_until_the_alias_moves() {
  let mut store = Store::new();
  let fake = Fake::default();
  store.commit((0..10).map(note));
  let (mut first, _) = mirror(&fake, &store);
  assert!(first.step().await.unwrap());
  drop(first);
  store.commit([note(10)]);
  let old = MirrorState {
    updated_at: 0,
    ..fake.state()
  };
  fake.0.borrow_mut().state = Some(old.clone());
  fake.0.borrow_mut().slow = Some(Duration::from_millis(100));

  let metrics = Arc::new(Metrics::new().unwrap());
  let mut second = Mirror::new(&fake, store.db(), store.root(), metrics, tuning(), true);
  let mut refreshed = false;
  let watch = async {
    loop {
      tokio::time::sleep(Duration::from_millis(5)).await;
      let state = fake.state();
      if state.index_uuid == old.index_uuid && state.updated_at != 0 {
        refreshed = true;
        assert_eq!(
          MirrorState {
            updated_at: 0,
            ..state
          },
          old
        );
      }
    }
  };
  tokio::select! {
    worked = second.step() => assert!(worked.unwrap()),
    () = watch => unreachable!("the watch never ends"),
  }
  assert!(refreshed);
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_ne!(fake.state().index_uuid, old.index_uuid);
  assert_mirrored(&fake, &store);
}

#[tokio::test]
async fn a_large_fill_is_built_and_sent_in_parallel_without_refresh() {
  let mut store = Store::new();
  store.commit((0..900).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.indexed.get(), 900);
  assert_eq!(kinds(&fake.sent()), (900, 0));
  let interval = |value: &str| ("argus-events-v1".to_owned(), value.to_owned());
  assert_eq!(fake.0.borrow().intervals, [interval("-1"), interval("1s")]);

  // A start restores the interval of the searched index, whatever left it.
  // It also removes what a rebuild that died left.
  (&fake).create_index("argus-events-v2").await.unwrap();
  fake.0.borrow_mut().intervals.clear();
  let (mut restarted, _) = self::mirror(&fake, &store);
  restarted.step().await.unwrap();
  assert_eq!(fake.0.borrow().intervals, [interval("1s")]);
  assert!(!fake.0.borrow().indexes.contains_key("argus-events-v2"));

  // A fill that is refused restores it too.
  let refused = Fake::default();
  refused.fault([Fault::Broken]);
  let (mut fill, _) = self::mirror(&refused, &store);
  assert!(fill.step().await.is_err());
  assert_eq!(
    refused.0.borrow().intervals,
    [interval("-1"), interval("1s")]
  );
  fill.step().await.unwrap();
  assert_mirrored(&refused, &store);

  // A refusal stops an advance; the next one starts over.
  store.commit((900..1800).map(note));
  fake.fault([Fault::Broken]);
  assert!(mirror.step().await.is_err());
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
}

/// Against a real OpenSearch (the `argus-opensearch` image, `action.auto_create_index=false` as in
/// production), when `ARGUS_OS_URL` is set. The test owns the cluster's `argus-*` indexes.
mod container {
  use argus_os::{Client, Config, MirrorState, document, mapping};

  use super::*;

  const LIMIT: Duration = Duration::from_secs(60);

  fn client_mirror(
    client: &Client,
    store: &Store,
    backfill: bool,
  ) -> (Mirror<Client>, Arc<Metrics>) {
    let metrics = Arc::new(Metrics::new().unwrap());
    let tuning = Tuning {
      scan_page: 3,
      ..Tuning::default()
    };
    let mirror = Mirror::new(
      client.clone(),
      store.db(),
      store.root(),
      Arc::clone(&metrics),
      tuning,
      backfill,
    );
    (mirror, metrics)
  }

  async fn step(mirror: &mut Mirror<Client>) {
    let worked = tokio::time::timeout(LIMIT, mirror.step()).await;
    assert!(worked.expect("mirroring timed out").unwrap());
  }

  /// The ids the alias holds.
  async fn ids(client: &Client) -> BTreeSet<String> {
    let held = client
      .scan_ids(mapping::EVENTS_ALIAS, None, 1000)
      .await
      .unwrap();
    held.iter().map(EventId::to_hex).collect()
  }

  async fn assert_mirrored(client: &Client, store: &Store) {
    let published: BTreeSet<_> = store.documents().into_keys().collect();
    assert_eq!(ids(client).await, published);
    let generation = store.published();
    let state = client.get_state().await.unwrap().unwrap();
    assert_eq!(state.generation, generation.batch);
    assert_eq!(state.max_seq, generation.max_seq);
    assert_eq!(state.store_id, generation.store_id);
  }

  fn with_content(mut judged: Judged, content: String) -> Judged {
    judged.sourced.event.content = Sensitive::new(content);
    judged
  }

  #[tokio::test]
  async fn bulk_reconcile_and_rebuild() {
    let Ok(url) = std::env::var("ARGUS_OS_URL") else {
      return;
    };
    let client = Client::new(Config {
      url,
      timeout: LIMIT,
      connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    client.delete_index(mapping::STATE_INDEX).await.unwrap();
    // The versions this test counts on start from 1.
    if let Some(index) = client.alias_target().await.unwrap() {
      client.delete_index(&index).await.unwrap();
    }
    for version in 1..=3 {
      client
        .delete_index(&mapping::events_index_name(version))
        .await
        .unwrap();
    }

    // The largest content the size policy lets in, and a reference no keyword term could hold.
    let large = "長い本文と long words 🙂 ".repeat(65_536 / 36);
    let reference = vec![vec!["I".into(), "u".repeat(40_000)]];
    let mut store = Store::new();
    store.commit((0..8).map(note).chain([
      with_content(note(8), large),
      judged(9, 1111, reference, "relay-a"),
    ]));
    // The state index of a release before the source document: the mirror adds the field.
    let mut legacy = mapping::state_index_body();
    legacy["mappings"]["properties"]
      .as_object_mut()
      .unwrap()
      .remove("source_max_seq");
    client
      .create_index(mapping::STATE_INDEX, legacy)
      .await
      .unwrap();
    let (mut first, metrics) = client_mirror(&client, &store, false);
    step(&mut first).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.indexed.get(), 10);
    // The original as `_source`, with its source and judgement.
    let kept = client
      .get_document(mapping::EVENTS_ALIAS, id(9))
      .await
      .unwrap()
      .unwrap();
    let original = judged(
      9,
      1111,
      vec![vec!["I".into(), "u".repeat(40_000)]],
      "relay-a",
    );
    assert_eq!(
      kept["event"],
      serde_json::to_value(&original.sourced.event).unwrap()
    );
    assert_eq!(kept["sources"], serde_json::json!(["relay-a"]));
    assert_eq!(kept["judge"]["version"], 1);

    store.commit([note(10), deletion(100, &[1])]);
    step(&mut first).await;
    assert_mirrored(&client, &store).await;
    store.commit([judged(2, 1, vec![], "relay-b")]);
    step(&mut first).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.deleted.get(), 1);
    assert_eq!(metrics.rejected.get(), 0);
    drop(first);

    // A restart that finds an orphan, a deletion it did not see, and a document the state says is
    // there but is not.
    store.commit([note(11), deletion(101, &[3])]);
    let orphan = IndexedEvent {
      event: note(999).sourced.event,
      sources: BTreeSet::new(),
      judge_version: 1,
      annotations: Default::default(),
    };
    let orphan = document(&orphan, 1, 1).unwrap();
    client
      .bulk(
        mapping::EVENTS_ALIAS,
        &[BulkOp::Index {
          id: id(999),
          version: 1,
          document: orphan,
        }],
      )
      .await
      .unwrap();
    client.refresh(mapping::EVENTS_ALIAS).await.unwrap();
    let mut state = client.get_state().await.unwrap().unwrap();
    state.max_seq = store.published().max_seq;
    client.put_state(&state).await.unwrap();
    store.request(RECONCILE_REQUEST);
    let (mut second, metrics) = client_mirror(&client, &store, false);
    step(&mut second).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.reconciles.get(), 1);
    assert_eq!(metrics.indexed.get(), 1);
    assert_eq!(metrics.deleted.get(), 2);
    drop(second);

    let (mut third, metrics) = client_mirror(&client, &store, true);
    step(&mut third).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(
      client.alias_target().await.unwrap().as_deref(),
      Some("argus-events-v2")
    );
    assert_eq!(client.index_uuid("argus-events-v1").await.unwrap(), None);
    assert_eq!(metrics.rejected.get(), 0);
    assert_eq!(client.get_fill().await.unwrap(), None);
    drop(third);

    // A fill that stopped: the next start takes the same index up, compares it whole, and swaps.
    let uuid = client.ensure_events_index("argus-events-v3").await.unwrap();
    let published = store.published();
    client
      .put_fill(&MirrorState {
        store_id: published.store_id.clone(),
        index_uuid: uuid.clone(),
        generation: published.batch,
        max_seq: published.max_seq,
        updated_at: 0,
      })
      .await
      .unwrap();
    let (mut fourth, metrics) = client_mirror(&client, &store, false);
    step(&mut fourth).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.reconciles.get(), 1);
    assert_eq!(
      client.index_uuid("argus-events-v3").await.unwrap(),
      Some(uuid)
    );
    assert_eq!(client.get_fill().await.unwrap(), None);
    assert_eq!(client.index_uuid("argus-events-v2").await.unwrap(), None);
  }
}
