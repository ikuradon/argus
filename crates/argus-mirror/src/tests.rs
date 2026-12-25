//! The mirror against the events.redb the Panoptes writer commits to and an in-memory OpenSearch
//! with external versioning.

use std::{
  cell::{Cell, RefCell},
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
  DROP_PREVIOUS_REQUEST, REBUILD_REQUEST, RECONCILE_REQUEST,
  metrics::Metrics,
  mirror::{Failure, Mirror, RolledBack, Tuning, unix_now},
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
  /// The only top-level fields it takes (an older mapping); None is all of today's.
  fields: Option<BTreeSet<String>>,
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

type StateCheck = Box<dyn Fn(&MirrorState, &BTreeMap<String, (u64, Value)>)>;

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
  /// Bulk requests to this index are not answered until the flag is set.
  held_back: Option<(String, Rc<Cell<bool>>)>,
  /// Run when the next bulk request arrives: a commit during a fill.
  on_bulk: Option<Box<dyn FnOnce()>>,
  /// Requests answered until the process dies: every one after them fails for good.
  lives: Option<usize>,
  /// Requests received.
  requests: usize,
  /// Run at every request with its number: commits while the mirror works.
  on_request: Option<Box<dyn FnMut(usize)>>,
  /// Looks at every state written, with the documents of the index searched then.
  on_state: Option<StateCheck>,
  previous: Option<MirrorState>,
  /// No index can be created.
  no_new_index: bool,
  /// Bulk requests to this index are answered 503 for every item.
  red: Option<String>,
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
      if let Some(fields) = &index.fields
        && let Some(field) = document
          .as_object()
          .unwrap()
          .keys()
          .find(|field| !fields.contains(*field))
      {
        let reason = format!("strict_dynamic_mapping_exception: {field}");
        return (id, 400, BulkOutcome::Rejected(reason));
      }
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
    let (number, hook) = {
      let mut server = self.0.borrow_mut();
      match &mut server.lives {
        Some(0) => return Err(Error::Decode),
        Some(lives) => *lives -= 1,
        None => {}
      }
      server.requests += 1;
      (server.requests, server.on_request.take())
    };
    if let Some(mut hook) = hook {
      hook(number);
      self.0.borrow_mut().on_request = Some(hook);
    }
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
    let mut server = self.0.borrow_mut();
    if let (Some(check), Some(alias)) = (&server.on_state, &server.alias) {
      check(state, &server.indexes[alias].docs);
    }
    server.state = Some(state.clone());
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

  async fn previous(&self) -> Result<Option<MirrorState>, Error> {
    self.answers()?;
    Ok(self.0.borrow().previous.clone())
  }

  async fn put_previous(&self, previous: &MirrorState) -> Result<(), Error> {
    self.answers()?;
    self.0.borrow_mut().previous = Some(previous.clone());
    Ok(())
  }

  async fn delete_previous(&self) -> Result<(), Error> {
    self.answers()?;
    self.0.borrow_mut().previous = None;
    Ok(())
  }

  async fn index_of(&self, uuid: &str) -> Result<Option<String>, Error> {
    self.answers()?;
    let server = self.0.borrow();
    let held = server.indexes.iter().find(|(_, index)| index.uuid == uuid);
    Ok(held.map(|(name, _)| name.clone()))
  }

  async fn mapped_fields(&self, index: &str) -> Result<BTreeSet<String>, Error> {
    self.answers()?;
    let server = self.0.borrow();
    let held = server.indexes.get(index).ok_or_else(missing_index)?;
    Ok(held.fields.clone().unwrap_or_else(|| {
      mapping::events_index_body()["mappings"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
    }))
  }

  async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error> {
    self.answers()?;
    let server = self.0.borrow();
    Ok(server.indexes.get(index).ok_or_else(missing_index)?.mapping)
  }

  async fn create_index(&self, index: &str) -> Result<String, Error> {
    self.answers()?;
    let mut server = self.0.borrow_mut();
    if server.no_new_index {
      return Err(Error::Status {
        status: 400,
        kind: Some("refused_by_the_test".into()),
        reason: None,
      });
    }
    server.created += 1;
    let uuid = format!("uuid-{}", server.created);
    let entry = server.indexes.entry(index.into()).or_insert_with(|| Index {
      uuid,
      mapping: Some(mapping::MAPPING_VERSION),
      fields: None,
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
    let held_back = self.0.borrow().held_back.clone();
    if let Some((_, answered)) = held_back.filter(|(held, _)| held == index) {
      while !answered.get() {
        tokio::time::sleep(Duration::from_millis(1)).await;
      }
    }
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
    let red = server.red.as_deref() == Some(index);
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
        _ if red => (name(op).1, 503, BulkOutcome::Retry),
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

#[tokio::test]
async fn a_scored_document_is_indexed_again_with_its_scores() {
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  fake.sent();
  store
    .writer
    .annotate(
      vec![argus_proto::ScoreRecord {
        id: id(1),
        ml: Some(argus_proto::MlScore {
          v: "laya-x".into(),
          spam: 91,
          nsfw: 4,
        }),
        emb: None,
      }],
      argus_proto::SpoolPosition {
        file: "00000000000000000001.jsonl".into(),
        offset: 1,
        complete: true,
      },
      &store.metrics,
    )
    .unwrap();
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(fake.sent(), [("index".into(), hex_id(1))]);
  let document = held_document(&fake, &hex_id(1));
  assert_eq!(
    (&document["spam"], &document["nsfw"], &document["ml"]),
    (
      &serde_json::json!(91),
      &serde_json::json!(4),
      &serde_json::json!("laya-x")
    )
  );
  // Same origin: live never delivers it again.
  assert!(document["seq"].as_u64() > document["origin_seq"].as_u64());
  // A second source rewrites it: the scores stay.
  store.commit([judged(1, 1, vec![], "relay-b")]);
  mirror.step().await.unwrap();
  assert_eq!(held_document(&fake, &hex_id(1))["spam"], 91);
  assert!(held_document(&fake, &hex_id(2)).get("spam").is_none());
}

#[tokio::test]
async fn an_embedded_document_carries_its_vector_and_version_also_after_a_put() {
  let dimensions = argus_os::mapping::EMB_DIMENSIONS;
  let mut store = Store::new();
  store.commit((0..3).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  fake.sent();
  let values: Vec<i8> = (0..dimensions)
    .map(|n| ((n % 255) as i16 - 127) as i8)
    .collect();
  let record = |id, q: Option<Vec<i8>>| argus_proto::ScoreRecord {
    id,
    ml: None,
    emb: Some(argus_proto::EmbScore {
      v: "ruri-x".into(),
      s: q.as_ref().map(|_| 0.5),
      q,
    }),
  };
  store
    .writer
    .annotate(
      vec![record(id(1), Some(values.clone())), record(id(2), None)],
      argus_proto::SpoolPosition {
        file: "00000000000000000001.jsonl".into(),
        offset: 2,
        complete: true,
      },
      &store.metrics,
    )
    .unwrap();
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  let document = held_document(&fake, &hex_id(1));
  assert_eq!(document["emb_v"], "ruri-x");
  let vector: Vec<f64> = document["emb"]
    .as_array()
    .unwrap()
    .iter()
    .map(|value| value.as_f64().unwrap())
    .collect();
  assert_eq!(vector.len(), dimensions);
  for (got, q) in vector.iter().zip(&values) {
    assert_eq!(*got, f64::from(*q) * 0.5);
  }
  // Empty after cleaning: the version without a vector.
  let empty = held_document(&fake, &hex_id(2));
  assert_eq!(empty["emb_v"], "ruri-x");
  assert!(empty.get("emb").is_none());
  // A second source rewrites it: the vector stays (events.redb keeps it, design §5.4).
  store.commit([judged(1, 1, vec![], "relay-b")]);
  mirror.step().await.unwrap();
  let document = held_document(&fake, &hex_id(1));
  assert_eq!(document["emb"].as_array().unwrap().len(), dimensions);
  assert!(held_document(&fake, &hex_id(0)).get("emb_v").is_none());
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
  // The index the alias left is kept.
  assert_eq!(fake.indexes(), ["argus-events-v2", "argus-events-v3"]);
  assert_mirrored(&fake, &store);
  // Once: the next batch is a difference.
  fake.sent();
  store.commit([note(5)]);
  third.step().await.unwrap();
  assert_eq!(fake.sent(), [("index".into(), hex_id(5))]);

  // Asked for with a request file, while it runs.
  store.request(REBUILD_REQUEST);
  third.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v3", "argus-events-v4"]);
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

  // An older mapping (an upgrade), a newer one (a rollback), then an index from before versions
  // were recorded.
  for (mapping, kept, next) in [
    (Some(1), "argus-events-v1", "argus-events-v2"),
    (
      Some(mapping::MAPPING_VERSION + 1),
      "argus-events-v2",
      "argus-events-v3",
    ),
    (None, "argus-events-v3", "argus-events-v4"),
  ] {
    let alias = fake.0.borrow().alias.clone().unwrap();
    fake.0.borrow_mut().indexes.get_mut(&alias).unwrap().mapping = mapping;
    let (mut restarted, metrics) = mirror(&fake, &store);
    restarted.step().await.unwrap();
    assert_eq!(fake.0.borrow().alias.as_deref(), Some(next));
    assert_eq!(fake.indexes(), [kept, next]);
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
  for (kept, expected, created) in [
    ("argus-events-v1", "argus-events-v2", 2),
    ("argus-events-v2", "argus-events-v3", 3),
  ] {
    let metrics = Arc::new(Metrics::new().unwrap());
    let mut restarted = Mirror::new(&fake, store.db(), store.root(), metrics, tuning(), true);
    restarted.step().await.unwrap();
    assert_eq!(fake.indexes(), [kept, expected]);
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

/// The changes of [`rebuild_dying_after`], in order: additions, a second source (a rewrite), kind 5
/// deletions of what the fill has, will have and what came meanwhile, and an expiry.
fn change(store: &mut Store, step: usize) {
  match step {
    0 => store.commit([note(60), judged(39, 1, vec![], "relay-b")]),
    1 => store.commit([deletion(100, &[0, 38])]),
    2 => store.commit([note(61), note(62), judged(1, 1, vec![], "relay-b")]),
    3 => store.commit([deletion(101, &[1, 60])]),
    4 => store.purge(unix_now() + 2000),
    5 => store.commit([deletion(102, &[61, 20]), note(63)]),
    // To the end, what was filled first goes: a fill that ran cannot meet it again.
    _ => {
      let n = step as u64;
      store.commit([note(300 + n), deletion(500 + n, &[n - 4])]);
    }
  }
}

const CHANGES: usize = 40;

/// Rebuild an index of 40 documents while the store changes at every seventh request, dying after
/// `lives` requests; start again; go back to the old index, dying after `rollback_lives` requests
/// of that; start again. Whether each of the two deaths came before the work was done.
async fn rebuild_dying_after(lives: usize, rollback_lives: usize) -> (bool, bool) {
  let store = Rc::new(RefCell::new(Store::new()));
  store.borrow_mut().commit(
    (0..39)
      .map(note)
      .chain([note(39), expiring(40, unix_now() + 1000)]),
  );
  let fake = Fake::default();
  let (mut first, metrics) = mirror(&fake, &store.borrow());
  first.step().await.unwrap();
  drop(first);
  // `gone` rows go as soon as the searched index has them, as after the retention.
  let progress = Arc::clone(&metrics.progress);
  store.borrow_mut().writer.set_mirrored(Box::new(move || {
    progress
      .acked_seq
      .load(std::sync::atomic::Ordering::Acquire)
  }));

  let next = Rc::new(RefCell::new(0));
  {
    let mut server = fake.0.borrow_mut();
    let (store, next) = (Rc::clone(&store), Rc::clone(&next));
    let from = server.requests;
    server.on_request = Some(Box::new(move |number| {
      let mut next = next.borrow_mut();
      if (number - from + lives).is_multiple_of(7) && *next < CHANGES {
        change(&mut store.borrow_mut(), *next);
        // What makes the pruning run.
        store.borrow_mut().purge(unix_now() + 10);
        *next += 1;
      }
    }));
  }
  // Whatever is searched holds what its state says, and no state goes back.
  {
    let db = store.borrow().db();
    let last = RefCell::new(0);
    fake.0.borrow_mut().on_state = Some(Box::new(move |state, docs| {
      let reader = Reader::of(&*db).unwrap();
      for (seq, id) in reader.seqs(0, state.max_seq, usize::MAX).unwrap() {
        let held = docs.get(&id.to_hex()).map(|(version, _)| *version);
        assert_eq!(held, Some(seq), "a document is missing");
      }
      if reader.payload().unwrap().max_seq == state.max_seq {
        assert_eq!(
          docs.len(),
          reader.sorted_ids().unwrap().len(),
          "one is back"
        );
      }
      assert!(state.max_seq >= last.replace(state.max_seq), "went back");
    }));
  }

  let start = || {
    Mirror::new(
      &fake,
      store.borrow().db(),
      store.borrow().root(),
      Arc::clone(&metrics),
      // Writing the state is tried again for as long as an outage may last.
      Tuning {
        outage_limit: Duration::from_millis(50),
        ..tuning()
      },
      false,
    )
  };
  let settle = async || {
    let mut mirror = start();
    while mirror.step().await.unwrap() {}
  };
  store.borrow().request(REBUILD_REQUEST);
  fake.0.borrow_mut().lives = Some(lives);
  let died = start().step().await.is_err();
  fake.0.borrow_mut().lives = None;
  settle().await;
  while *next.borrow() < CHANGES {
    settle().await;
  }
  settle().await;
  assert_mirrored(&fake, &store.borrow());
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_eq!(fake.indexes(), ["argus-events-v1", "argus-events-v2"]);
  assert_eq!(fake.0.borrow().fill, None);
  assert_eq!(metrics.rejected.get(), 0);
  let floor = store.borrow().writer.payload().gone_floor;
  assert!(floor > 50, "the log of removals was pruned meanwhile");

  // More comes and goes while the old index rests, then back to it: its position is older.
  store
    .borrow_mut()
    .commit([note(90), deletion(103, &[62, 19])]);
  settle().await;
  fake.0.borrow_mut().on_state = None;
  let refused = || !store.borrow().root().join(REBUILD_REQUEST).exists();
  assert!(refused());
  fake.0.borrow_mut().lives = Some(rollback_lives);
  let rollback_died = start().roll_back().await.is_err();
  fake.0.borrow_mut().lives = None;
  // From the moment the old index is searched it holds nothing that was removed since.
  let nothing_removed_is_found = || {
    let store = store.borrow();
    let held = store.documents();
    for id in fake.documents().keys() {
      assert!(held.contains_key(id), "a removed document is back");
    }
  };
  nothing_removed_is_found();
  if rollback_died {
    // Run again; one that had only to forget the index is done.
    let _ = start().roll_back().await;
  }
  nothing_removed_is_found();
  store.borrow_mut().commit([note(91), deletion(104, &[90])]);
  settle().await;
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));
  assert_eq!(
    fake.indexes(),
    ["argus-events-v1"],
    "the other is left over"
  );
  assert_mirrored(&fake, &store.borrow());
  assert_eq!(fake.0.borrow().previous, None);
  (died, rollback_died)
}

/// The process dies at each request of a rebuild in turn, so in every phase of it: creating the
/// index, the fill, catching up, comparing, and either side of the swap. Likewise a rollback.
#[test]
fn a_rebuild_or_rollback_that_dies_at_any_request_loses_and_revives_nothing() {
  const LANES: usize = 16;
  let deaths = std::thread::scope(|scope| {
    let lanes: Vec<_> = (0..LANES)
      .map(|lane| {
        scope.spawn(move || {
          let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
          let (mut deaths, mut rollback_deaths) = (0, 0);
          for lives in (lane..).step_by(LANES) {
            let (died, rollback_died) = runtime.block_on(rebuild_dying_after(lives, lives));
            deaths += usize::from(died);
            rollback_deaths += usize::from(rollback_died);
            if !died {
              break;
            }
          }
          (deaths, rollback_deaths)
        })
      })
      .collect();
    lanes
      .into_iter()
      .map(|lane| lane.join().unwrap())
      .fold((0, 0), |sum, lane| (sum.0 + lane.0, sum.1 + lane.1))
  });
  assert!(deaths.0 > 60, "{deaths:?}");
  assert!(deaths.1 >= 7, "{deaths:?}");
}

#[tokio::test]
async fn the_searched_index_follows_the_store_during_a_rebuild() {
  let store = Rc::new(RefCell::new(Store::new()));
  store.borrow_mut().commit((0..200).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store.borrow());
  first.step().await.unwrap();
  drop(first);
  let old = fake.state().index_uuid;
  fake.0.borrow_mut().slow = Some(Duration::from_millis(20));
  store.borrow().request(REBUILD_REQUEST);
  let (mut rebuilding, metrics) = mirror(&fake, &store.borrow());

  let mut seen = 0;
  let writes = async {
    for n in 300.. {
      tokio::time::sleep(Duration::from_millis(30)).await;
      store
        .borrow_mut()
        .commit([note(n), deletion(n + 1000, &[n - 300])]);
      let wanted = store.borrow().published().max_seq;
      while fake.state().max_seq < wanted {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
      if fake.state().index_uuid == old {
        assert_eq!(fake.alias().as_deref(), Some("argus-events-v1"));
        assert!(fake.documents().contains_key(&hex_id(n)));
        assert!(!fake.documents().contains_key(&hex_id(n - 300)));
        assert_eq!(metrics.rebuilding.get(), 1);
        seen += 1;
      }
    }
  };
  tokio::select! {
    worked = rebuilding.step() => assert!(worked.unwrap()),
    () = writes => unreachable!("the writes never end"),
  }
  assert!(seen >= 3, "{seen} changes were searched before the swap");
  assert_eq!(metrics.rebuilding.get(), 0);
  while rebuilding.step().await.unwrap() {}
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_mirrored(&fake, &store.borrow());
}

/// The searched index can end ahead of the filled one: it was being written while the fill was done.
#[tokio::test]
async fn a_search_does_not_go_back_when_the_searched_index_was_ahead_at_the_swap() {
  let store = Rc::new(RefCell::new(Store::new()));
  store.borrow_mut().commit((0..10).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store.borrow());
  first.step().await.unwrap();
  drop(first);
  let answered = Rc::new(Cell::new(false));
  {
    let last = RefCell::new(0);
    let mut server = fake.0.borrow_mut();
    server.held_back = Some(("argus-events-v1".into(), Rc::clone(&answered)));
    server.on_state = Some(Box::new(move |state, _| {
      assert!(state.max_seq >= last.replace(state.max_seq), "went back");
    }));
  }
  store.borrow_mut().commit([note(10)]);
  store.borrow().request(REBUILD_REQUEST);
  let (mut rebuilding, metrics) = mirror(&fake, &store.borrow());
  let late = async {
    // The new index is filled and has caught up; the old one still waits for its first request.
    let filled = |fake: &Fake| {
      let server = fake.0.borrow();
      let fill = server.fill.as_ref().map(|fill| fill.max_seq);
      fill == Some(store.borrow().published().max_seq)
    };
    while !filled(&fake) {
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(metrics.rebuilding.get(), 1);
    store.borrow_mut().commit([note(11), deletion(100, &[3])]);
    answered.set(true);
  };
  let (worked, ()) = tokio::join!(rebuilding.step(), late);
  assert!(worked.unwrap());
  let swapped = fake.0.borrow().swapped_fill.clone().unwrap();
  assert_eq!(swapped.max_seq, store.borrow().published().max_seq);
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_mirrored(&fake, &store.borrow());
}

#[tokio::test]
async fn an_older_index_takes_only_its_own_fields_during_a_rebuild() {
  let store = Rc::new(RefCell::new(Store::new()));
  store.borrow_mut().commit((0..20).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store.borrow());
  first.step().await.unwrap();
  drop(first);
  {
    let mut server = fake.0.borrow_mut();
    let index = server.indexes.get_mut("argus-events-v1").unwrap();
    index.mapping = Some(mapping::MAPPING_VERSION - 1);
    let fields = ["id", "seq", "origin_seq", "kind", "event"];
    index.fields = Some(fields.map(str::to_owned).into());
  }
  let during = Rc::clone(&store);
  fake.0.borrow_mut().on_bulk = Some(Box::new(move || during.borrow_mut().commit([note(20)])));
  let (mut upgraded, metrics) = mirror(&fake, &store.borrow());
  while upgraded.step().await.unwrap() {}
  assert_eq!(metrics.rejected.get(), 0);
  assert_mirrored(&fake, &store.borrow());
  let server = fake.0.borrow();
  let fields = |index: &str| {
    let document = &server.indexes[index].docs[&hex_id(20)].1;
    document.as_object().unwrap().len()
  };
  assert_eq!(fields("argus-events-v1"), 5);
  assert!(fields("argus-events-v2") > 5);
}

/// A store with ten notes, their index, and a rebuild asked for.
async fn about_to_rebuild() -> (Rc<RefCell<Store>>, Fake) {
  let mut store = Store::new();
  store.commit((0..10).map(note));
  let fake = Fake::default();
  let (mut first, _) = mirror(&fake, &store);
  first.step().await.unwrap();
  store.request(REBUILD_REQUEST);
  (Rc::new(RefCell::new(store)), fake)
}

/// Whatever phase a rebuild died in, going back leaves nothing of it for any release to take up.
#[tokio::test]
async fn a_rollback_before_the_swap_gives_the_rebuild_up() {
  let mut given_up = 0;
  for lives in 0.. {
    let (store, fake) = about_to_rebuild().await;
    let old = fake.state();
    fake.0.borrow_mut().lives = Some(lives);
    let (mut rebuilding, _) = mirror(&fake, &store.borrow());
    // Writing the state is tried again for as long as an outage may last.
    rebuilding.set_outage_limit(Duration::from_millis(50));
    let died = rebuilding.step().await.is_err();
    fake.0.borrow_mut().lives = None;
    if fake.alias().as_deref() == Some("argus-events-v2") {
      break;
    }
    if !died {
      continue;
    }
    given_up += 1;
    let (back, _) = mirror(&fake, &store.borrow());
    let index = "argus-events-v1".to_owned();
    assert_eq!(
      back.roll_back().await.unwrap(),
      RolledBack::RebuildGivenUp { index }
    );
    assert_eq!(fake.indexes(), ["argus-events-v1"]);
    assert_eq!(fake.state().index_uuid, old.index_uuid);
    let server = fake.0.borrow();
    assert_eq!((&server.fill, &server.previous), (&None, &None));
  }
  assert!(given_up > 20, "{given_up}");
}

/// A rebuild asked for but not begun has not deleted the index kept before: only it is given up.
#[tokio::test]
async fn a_rollback_gives_up_a_rebuild_that_has_not_begun_and_keeps_the_kept_index() {
  let (store, fake) = about_to_rebuild().await;
  let (mut rebuilding, _) = mirror(&fake, &store.borrow());
  while rebuilding.step().await.unwrap() {}
  store.borrow().request(REBUILD_REQUEST);
  let (back, metrics) = mirror(&fake, &store.borrow());
  let index = "argus-events-v2".to_owned();
  assert_eq!(
    back.roll_back().await.unwrap(),
    RolledBack::RebuildGivenUp { index }
  );
  assert_eq!(fake.indexes(), ["argus-events-v1", "argus-events-v2"]);
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  std::fs::remove_file(store.borrow().root().join(REBUILD_REQUEST)).unwrap();

  // It does not go back to an index that refuses the removals.
  store.borrow_mut().commit([deletion(100, &[3])]);
  fake.fault([Fault::Reject]);
  let error = back.roll_back().await.unwrap_err().to_string();
  assert!(error.contains("does not take the removals"), "{error}");
  assert_eq!(metrics.rejected.get(), 1);
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));

  let RolledBack::To { index, removed, .. } = back.roll_back().await.unwrap() else {
    panic!("there is no rebuild any more");
  };
  assert_eq!((index.as_str(), removed), ("argus-events-v1", 1));
}

/// Until its state is written, the fill is all that says what the first index holds.
#[tokio::test]
async fn a_rollback_leaves_a_first_index_whose_state_is_not_written() {
  let (store, fake) = about_to_rebuild().await;
  std::fs::remove_file(store.borrow().root().join(REBUILD_REQUEST)).unwrap();
  let fill = fake.0.borrow_mut().state.take().unwrap();
  fake.0.borrow_mut().fill = Some(fill.clone());
  let (back, _) = mirror(&fake, &store.borrow());
  assert!(back.roll_back().await.is_err());
  assert_eq!(fake.0.borrow().fill, Some(fill));
  assert_eq!(fake.indexes(), ["argus-events-v1"]);
}

/// A resumed fill compares ids, which does not show a document written again meanwhile.
#[tokio::test]
async fn a_resumed_fill_takes_rewrites_that_never_stop() {
  const NOTES: u64 = 2000;
  let mut first = Store::new();
  first.commit((0..NOTES).map(note));
  let fake = Fake::default();
  let (mut filled, _) = mirror(&fake, &first);
  filled.step().await.unwrap();
  first.request(REBUILD_REQUEST);
  let store = Rc::new(RefCell::new(first));
  fake.0.borrow_mut().lives = Some(40);
  let start = |metrics: &Arc<Metrics>| {
    // Few requests, so that the rewrites last beyond the comparison.
    let tuning = Tuning {
      batch_ops: 200,
      checkpoint_docs: 200,
      scan_page: 500,
      // Its requests would count as well.
      heartbeat: Duration::from_secs(60),
      outage_limit: Duration::from_millis(50),
      ..tuning()
    };
    let store = store.borrow();
    Mirror::new(
      &fake,
      store.db(),
      store.root(),
      Arc::clone(metrics),
      tuning,
      false,
    )
  };
  let metrics = Arc::new(Metrics::new().unwrap());
  let mut dying = start(&metrics);
  assert!(dying.step().await.is_err());
  assert!(fake.0.borrow().fill.as_ref().unwrap().max_seq > 0);
  fake.0.borrow_mut().lives = None;
  let next = Rc::new(Cell::new(0));
  {
    let (store, next) = (Rc::clone(&store), Rc::clone(&next));
    fake.0.borrow_mut().on_request = Some(Box::new(move |_| {
      // Each document once: a later rewrite would hide that this one was missed.
      let n = next.replace(next.get() + 1);
      if n >= NOTES {
        return;
      }
      let store = &mut *store.borrow_mut();
      let score = argus_proto::ScoreRecord {
        id: id(n),
        ml: Some(argus_proto::MlScore {
          v: "laya-x".into(),
          spam: 1,
          nsfw: 1,
        }),
        emb: None,
      };
      let position = argus_proto::SpoolPosition {
        file: "00000000000000000001.jsonl".into(),
        offset: n + 1,
        complete: false,
      };
      store
        .writer
        .annotate(vec![score], position, &store.metrics)
        .unwrap();
    }));
  }
  let mut resumed = start(&metrics);
  resumed.step().await.unwrap();
  assert!(next.get() < NOTES, "the rewrites ended too early");
  fake.0.borrow_mut().on_request = None;
  while resumed.step().await.unwrap() {}
  assert_eq!(metrics.reconciles.get(), 1);
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_mirrored(&fake, &store.borrow());
}

#[tokio::test]
async fn a_reconcile_ends_while_the_store_never_rests() {
  let (store, fake) = about_to_rebuild().await;
  std::fs::remove_file(store.borrow().root().join(REBUILD_REQUEST)).unwrap();
  store.borrow().request(RECONCILE_REQUEST);
  {
    let (store, mut n) = (Rc::clone(&store), 1000);
    fake.0.borrow_mut().on_request = Some(Box::new(move |_| {
      n += 1;
      store.borrow_mut().commit([note(n)]);
    }));
  }
  let (mut comparing, _) = mirror(&fake, &store.borrow());
  tokio::time::timeout(Duration::from_secs(20), comparing.step())
    .await
    .expect("the reconcile goes on")
    .unwrap();
  fake.0.borrow_mut().on_request = None;
  while comparing.step().await.unwrap() {}
  assert_mirrored(&fake, &store.borrow());
}

#[tokio::test]
async fn searches_go_on_getting_what_is_new_while_the_next_index_cannot_be_made() {
  let (store, fake) = about_to_rebuild().await;
  fake.0.borrow_mut().no_new_index = true;
  let (mut rebuilding, _) = mirror(&fake, &store.borrow());
  for n in 20..23 {
    store
      .borrow_mut()
      .commit([note(n), deletion(n + 100, &[n - 20])]);
    assert!(rebuilding.step().await.is_err());
    assert_mirrored(&fake, &store.borrow());
  }
  assert_eq!(fake.indexes(), ["argus-events-v1"]);
  fake.0.borrow_mut().no_new_index = false;
  while rebuilding.step().await.unwrap() {}
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_mirrored(&fake, &store.borrow());
}

/// A rebuild is also the way out of a damaged index.
#[tokio::test]
async fn a_searched_index_that_takes_nothing_does_not_hold_the_swap_up() {
  let (store, fake) = about_to_rebuild().await;
  let position = fake.state().max_seq;
  store.borrow_mut().commit([note(20), deletion(100, &[3])]);
  fake.0.borrow_mut().red = Some("argus-events-v1".into());
  let (mut rebuilding, _) = mirror(&fake, &store.borrow());
  // Far below the outage limit of a minute.
  tokio::time::timeout(Duration::from_secs(10), rebuilding.step())
    .await
    .expect("the swap waits")
    .unwrap();
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  assert_mirrored(&fake, &store.borrow());
  let previous = fake.0.borrow().previous.clone().unwrap();
  assert_eq!(previous.max_seq, position, "kept as far as it got");
}

#[tokio::test]
async fn a_store_that_never_rests_does_not_put_the_swap_off() {
  let (store, fake) = about_to_rebuild().await;
  {
    let store = Rc::clone(&store);
    let mut n = 1000;
    fake.0.borrow_mut().on_request = Some(Box::new(move |_| {
      n += 1;
      store.borrow_mut().commit([note(n)]);
    }));
  }
  let (mut rebuilding, _) = mirror(&fake, &store.borrow());
  tokio::time::timeout(Duration::from_secs(20), rebuilding.step())
    .await
    .expect("the swap waits")
    .unwrap();
  assert_eq!(fake.alias().as_deref(), Some("argus-events-v2"));
  fake.0.borrow_mut().on_request = None;
  while rebuilding.step().await.unwrap() {}
  assert_mirrored(&fake, &store.borrow());
}

#[tokio::test]
async fn the_kept_index_is_deleted_on_request_and_by_the_next_rebuild() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut mirror, _) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  let error = mirror.roll_back().await.unwrap_err().to_string();
  assert!(error.contains("no earlier index"), "{error}");
  for (kept, next) in [
    ("argus-events-v1", "argus-events-v2"),
    ("argus-events-v2", "argus-events-v3"),
  ] {
    store.request(REBUILD_REQUEST);
    // Asked for before the swap: it does not reach the index the swap leaves.
    store.request(DROP_PREVIOUS_REQUEST);
    mirror.step().await.unwrap();
    assert!(!store.root().join(DROP_PREVIOUS_REQUEST).exists());
    mirror.step().await.unwrap();
    assert_eq!(fake.indexes(), [kept, next]);
  }
  store.request(DROP_PREVIOUS_REQUEST);
  mirror.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v3"]);
  assert_eq!(fake.0.borrow().previous, None);
  assert!(!store.root().join(DROP_PREVIOUS_REQUEST).exists());
  assert_mirrored(&fake, &store);
}

/// What is removed from the store must not stay readable in the index kept to go back to.
#[tokio::test]
async fn a_removal_reaches_the_kept_index_too() {
  let mut store = Store::new();
  store.commit((0..5).map(note));
  let fake = Fake::default();
  let (mut mirror, metrics) = mirror(&fake, &store);
  mirror.step().await.unwrap();
  store.request(REBUILD_REQUEST);
  mirror.step().await.unwrap();
  mirror.step().await.unwrap();
  assert_eq!(fake.indexes(), ["argus-events-v1", "argus-events-v2"]);
  let previous = fake.0.borrow().previous.clone();

  store.commit([deletion(100, &[1, 3])]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  let kept = |fake: &Fake| {
    fake.0.borrow().indexes["argus-events-v1"]
      .docs
      .keys()
      .cloned()
      .collect::<BTreeSet<_>>()
  };
  let left: BTreeSet<_> = [0, 2, 4].map(hex_id).into();
  assert_eq!(kept(&fake), left);
  assert_eq!(fake.0.borrow().previous, previous, "its position stays");

  // Found by comparing the ids instead of in the feed.
  store.commit([deletion(102, &[4])]);
  store.request(RECONCILE_REQUEST);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(kept(&fake), [0, 2].map(hex_id).into());

  // A kept index that takes nothing holds the feed up for seconds only, one that is gone not at all.
  fake.0.borrow_mut().red = Some("argus-events-v1".into());
  store.commit([deletion(103, &[0]), note(6)]);
  tokio::time::timeout(Duration::from_secs(10), mirror.step())
    .await
    .expect("the feed waits")
    .unwrap();
  assert_mirrored(&fake, &store);
  fake.0.borrow_mut().red = None;
  fake.0.borrow_mut().indexes.remove("argus-events-v1");
  store.commit([deletion(101, &[2])]);
  mirror.step().await.unwrap();
  assert_mirrored(&fake, &store);
  assert_eq!(metrics.rejected.get(), 0);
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
      credentials: None,
    })
    .unwrap();
    client.delete_index(mapping::STATE_INDEX).await.unwrap();
    // The versions this test counts on start from 1.
    if let Some(index) = client.alias_target().await.unwrap() {
      client.delete_index(&index).await.unwrap();
    }
    for version in 1..=4 {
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
    assert!(
      client
        .index_uuid("argus-events-v1")
        .await
        .unwrap()
        .is_some(),
      "kept to go back to"
    );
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
    assert!(
      client
        .index_uuid("argus-events-v2")
        .await
        .unwrap()
        .is_some()
    );
    drop(fourth);

    // Back to v2, whose position is older than what came and went since.
    store.commit([note(12), deletion(102, &[4])]);
    let (mut fifth, _) = client_mirror(&client, &store, false);
    step(&mut fifth).await;
    drop(fifth);
    let (back, _) = client_mirror(&client, &store, false);
    let RolledBack::To { index, removed, .. } = back.roll_back().await.unwrap() else {
      panic!("there was no rebuild to give up");
    };
    assert_eq!((index.as_str(), removed), ("argus-events-v2", 1));
    let searched = ids(&client).await;
    assert!(!searched.contains(&hex_id(4)), "removed since the swap");
    assert!(!searched.contains(&hex_id(12)), "the feed brings it");
    assert_eq!(client.get_previous().await.unwrap(), None);
    store.commit([note(13), deletion(103, &[12])]);
    let (mut sixth, metrics) = client_mirror(&client, &store, false);
    step(&mut sixth).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.reconciles.get(), 0);
    assert_eq!(client.index_uuid("argus-events-v3").await.unwrap(), None);
    drop(sixth);

    // An index of an older mapping (no `lang`, no vectors) is written while the next is filled.
    let mut older = mapping::events_index_body();
    older["mappings"]["_meta"][mapping::MAPPING_VERSION_KEY] = 5.into();
    let fields = older["mappings"]["properties"].as_object_mut().unwrap();
    for field in ["lang", mapping::EMB_FIELD, "emb_v"] {
      fields.remove(field);
    }
    older["mappings"]["_source"] = serde_json::json!({"includes": ["event", "seq", "origin_seq"]});
    client.create_index("argus-events-v3", older).await.unwrap();
    client.swap_alias("argus-events-v3").await.unwrap();
    client.delete_index("argus-events-v2").await.unwrap();
    let uuid = client.index_uuid("argus-events-v3").await.unwrap().unwrap();
    let published = store.published();
    let state = MirrorState {
      store_id: published.store_id,
      index_uuid: uuid.clone(),
      generation: 0,
      max_seq: 0,
      updated_at: 0,
    };
    client.put_state(&state).await.unwrap();
    let mapped = client.mapped_fields("argus-events-v3").await.unwrap();
    assert!(mapped.contains("content") && !mapped.contains("lang"));
    let (mut upgraded, metrics) = client_mirror(&client, &store, false);
    step(&mut upgraded).await;
    assert_mirrored(&client, &store).await;
    assert_eq!(metrics.rejected.get(), 0);
    assert_eq!(
      client.alias_target().await.unwrap().as_deref(),
      Some("argus-events-v4")
    );
    let expected = store.documents().len() as u64;
    client.refresh("argus-events-v3").await.unwrap();
    let all = serde_json::json!({"match_all": {}});
    assert_eq!(
      client.count("argus-events-v3", &all).await.unwrap(),
      expected
    );
    store.request(DROP_PREVIOUS_REQUEST);
    upgraded.step().await.unwrap();
    assert_eq!(client.index_uuid("argus-events-v3").await.unwrap(), None);
  }
}
