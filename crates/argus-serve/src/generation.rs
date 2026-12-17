use std::{
  fs::{self, File},
  future::Future,
  io::Read,
  os::unix::fs::MetadataExt,
  path::{Path, PathBuf},
  sync::{Arc, Mutex, OnceLock, Weak},
  time::{Duration, Instant, SystemTime},
};

use argus_index::{CommitPayload, Fields};
use argus_nostr::Event;
use serde::{Deserialize, Serialize};
use tantivy::{
  DocAddress, DocSet, ReloadPolicy, Searcher, TERMINATED, Term, query::EnableScoring,
  schema::IndexRecordOption,
};
use tokio::{net::UnixDatagram, sync::watch, task::JoinHandle};

use crate::{
  Failure, Result,
  live::LiveState,
  search::{Admission, Budget, Hit, read, term_query, visible},
};

pub(crate) const WORK: Duration = Duration::from_secs(5);
pub(crate) const READER: Duration = Duration::from_secs(120);
pub(crate) const CURSOR: Duration = Duration::from_secs(120);
const SAFETY: Duration = Duration::from_secs(10);
pub(crate) const MIN_RETENTION: Duration = Duration::from_secs(260);

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Generation {
  pub store_id: Option<String>,
  pub batch: u64,
}

pub(crate) struct Snapshot {
  pub generation: Generation,
  pub max_seq: u64,
  pub searcher: Searcher,
  pub opened: Instant,
  pub installed: OnceLock<Instant>,
  expires: Mutex<Instant>,
  inode: (u64, u64),
}

impl Snapshot {
  pub(crate) fn open(fields: &Fields, root: &Path, batch: u64, opened: Instant) -> Result<Self> {
    let path = root.join(batch.to_string());
    let info = read(fs::symlink_metadata(&path))?;
    if !info.is_dir() {
      return Err(Failure::UNAVAILABLE);
    }
    let index = read(fields.open_snapshot(path))?;
    let payload = read(CommitPayload::read(&index))?;
    let reader = read(
      index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into(),
    )?;
    let searcher = tantivy::IndexReader::searcher(&reader);
    if payload.batch != batch
      || payload.store_id.as_ref().is_some_and(|id| {
        id.is_empty()
          || id.len() > 64
          || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
      })
    {
      return Err(Failure::UNAVAILABLE);
    }
    Ok(Self {
      generation: Generation {
        store_id: payload.store_id,
        batch,
      },
      max_seq: payload.max_seq,
      searcher,
      opened,
      installed: OnceLock::new(),
      expires: Mutex::new(opened + READER),
      inode: (info.dev(), info.ino()),
    })
  }

  pub fn valid_until(&self, time: Instant) -> bool {
    time < self.lease_end()
  }

  pub fn lease_end(&self) -> Instant {
    *self.expires.lock().unwrap()
  }

  pub fn with_lease<T>(&self, deadline: Instant, confirm: impl FnOnce() -> T) -> Option<T> {
    let lease = self.expires.lock().unwrap();
    (Instant::now() < deadline.min(*lease)).then(confirm)
  }

  #[cfg(test)]
  pub fn expire_lease_for_test(&self) {
    self.shorten(Instant::now());
  }

  fn shorten(&self, latest: Instant) {
    let mut expires = self.expires.lock().unwrap();
    *expires = (*expires).min(latest);
  }

  pub fn event(
    &self,
    fields: &Fields,
    admission: Admission,
    now: u64,
    budget: &mut Budget,
  ) -> Result<Option<Event>> {
    let query = term_query(
      Term::from_field_bytes(fields.id, admission.id.as_bytes()),
      false,
    );
    let weight = read(query.weight(EnableScoring::disabled_from_searcher(&self.searcher)))?;
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      let mut matches = read(weight.scorer(segment, 1.0))?;
      let origin = read(segment.fast_fields().u64("origin_seq"))?;
      while matches.doc() != TERMINATED {
        let doc = matches.doc();
        matches.advance();
        if segment.is_deleted(doc) || origin.first(doc) != Some(admission.origin) {
          continue;
        }
        return self.event_at(
          fields,
          admission,
          DocAddress::new(ord as u32, doc),
          now,
          budget,
        );
      }
    }
    Ok(None)
  }

  pub fn event_at(
    &self,
    fields: &Fields,
    admission: Admission,
    address: DocAddress,
    now: u64,
    budget: &mut Budget,
  ) -> Result<Option<Event>> {
    let event = budget.stored(fields, &self.searcher, address)?;
    if event.id != admission.id {
      return Err(Failure::UNAVAILABLE);
    }
    Ok(visible(&event, now).then_some(event))
  }

  pub fn resolve_page(
    &self,
    fields: &Fields,
    hits: &[Hit],
    budget: &Budget,
  ) -> Result<Vec<Option<DocAddress>>> {
    let terms: Vec<_> = hits
      .iter()
      .map(|hit| Term::from_field_bytes(fields.id, hit.admission.id.as_bytes()))
      .collect();
    let mut addresses = vec![None; hits.len()];
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      budget.check()?;
      let index = read(segment.inverted_index(fields.id))?;
      let origins = read(segment.fast_fields().u64("origin_seq"))?;
      for ((hit, term), address) in hits.iter().zip(&terms).zip(&mut addresses) {
        if address.is_some() {
          continue;
        }
        let Some(mut docs) = read(index.read_postings(term, IndexRecordOption::Basic))? else {
          continue;
        };
        while docs.doc() != TERMINATED {
          let doc = docs.doc();
          if !segment.is_deleted(doc) && origins.first(doc) == Some(hit.admission.origin) {
            *address = Some(DocAddress::new(ord as u32, doc));
            break;
          }
          docs.advance();
        }
      }
    }
    Ok(addresses)
  }
}

#[derive(Default)]
struct State {
  selected: Option<Arc<Snapshot>>,
  observed: Option<u64>,
  newest: Option<u64>,
  sequence: u64,
  last: Option<(Generation, u64, (u64, u64), Instant)>,
  reload_failure: Option<Instant>,
}

pub(crate) trait PublicationHint: Send + 'static {
  fn wait(&self) -> impl Future<Output = ()> + Send;
}

pub(crate) struct HintSocket {
  socket: UnixDatagram,
  path: PathBuf,
}

impl HintSocket {
  pub fn bind(path: PathBuf) -> Option<Self> {
    UnixDatagram::bind(&path)
      .ok()
      .map(|socket| Self { socket, path })
  }
}

impl Drop for HintSocket {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.path);
  }
}

impl PublicationHint for HintSocket {
  async fn wait(&self) {
    let mut data = [0u8; 64];
    if self.socket.recv(&mut data).await.is_err() {
      tokio::time::sleep(Duration::from_secs(1)).await;
    }
  }
}

pub(crate) struct GenerationManager {
  pub fields: Fields,
  root: PathBuf,
  retention: Duration,
  state: Mutex<State>,
  updates: watch::Sender<u64>,
  readers: Mutex<Vec<Weak<Snapshot>>>,
  live: OnceLock<Arc<Mutex<LiveState>>>,
  #[cfg(test)]
  pub fail_snapshot_open: std::sync::atomic::AtomicU64,
  /// A pinned evaluation time (Unix seconds) for [`Self::now`]; 0 is the system clock.
  #[cfg(test)]
  pub clock: std::sync::atomic::AtomicU64,
}

struct Open {
  sequence: u64,
  batch: u64,
  started: Instant,
  result: JoinHandle<Result<Snapshot>>,
}

impl GenerationManager {
  pub fn new(root: PathBuf, retention: Duration) -> Self {
    Self {
      fields: Fields::default(),
      root,
      retention,
      state: Mutex::default(),
      updates: watch::channel(0).0,
      readers: Mutex::default(),
      live: OnceLock::new(),
      #[cfg(test)]
      fail_snapshot_open: Default::default(),
      #[cfg(test)]
      clock: Default::default(),
    }
  }

  /// Unix seconds at which expiry and relative dates are evaluated (the system clock; tests can
  /// pin it).
  pub fn now(&self) -> u64 {
    #[cfg(test)]
    {
      let pinned = self.clock.load(std::sync::atomic::Ordering::Relaxed);
      if pinned != 0 {
        return pinned;
      }
    }
    unix_now()
  }

  pub fn observe_live(&self, state: Arc<Mutex<LiveState>>) {
    assert!(self.live.set(state).is_ok());
  }

  pub fn selected(&self, end: Instant) -> Result<Arc<Snapshot>> {
    self
      .state
      .lock()
      .unwrap()
      .selected
      .as_ref()
      .filter(|s| s.valid_until(end))
      .cloned()
      .ok_or(Failure::UNAVAILABLE)
  }

  pub fn is_selected(&self, snapshot: &Arc<Snapshot>) -> bool {
    self.is_selected_at(snapshot, Instant::now())
  }

  fn is_selected_at(&self, snapshot: &Arc<Snapshot>, now: Instant) -> bool {
    self
      .state
      .lock()
      .unwrap()
      .selected
      .as_ref()
      .is_some_and(|s| {
        s.generation == snapshot.generation && s.valid_until(now) && snapshot.valid_until(now)
      })
  }

  /// Transfer a reply synchronously while publication is excluded. The
  /// caller has already waited for the sending side and must not await here.
  pub fn handoff<T>(
    &self,
    snapshot: Option<&Snapshot>,
    confirm: impl FnOnce(Instant, u64) -> T,
  ) -> Option<T> {
    let state = self.state.lock().unwrap();
    let active = state.selected.as_ref()?;
    let now = Instant::now();
    (active.valid_until(now)
      && snapshot.is_none_or(|snap| snap.generation == active.generation && snap.valid_until(now)))
    .then(|| confirm(now, unix_now()))
  }

  pub fn reload_failure_age(&self) -> Option<Duration> {
    self
      .state
      .lock()
      .unwrap()
      .reload_failure
      .map(|started| started.elapsed())
  }

  pub fn updates(&self) -> watch::Receiver<u64> {
    self.updates.subscribe()
  }

  pub fn oldest_reader_age(&self) -> Option<Duration> {
    let mut oldest = None;
    self.readers.lock().unwrap().retain(|weak| {
      let Some(reader) = weak.upgrade() else {
        return false;
      };
      oldest = Some(oldest.map_or(reader.opened, |first: Instant| first.min(reader.opened)));
      true
    });
    oldest.map(|started| started.elapsed())
  }

  fn track(&self, snapshot: Snapshot) -> Arc<Snapshot> {
    let mut readers = self.readers.lock().unwrap();
    readers.retain(|weak| weak.strong_count() != 0);
    let snapshot = Arc::new(snapshot);
    readers.push(Arc::downgrade(&snapshot));
    snapshot
  }

  fn notify(&self) {
    self
      .updates
      .send_modify(|revision| *revision = revision.wrapping_add(1));
  }

  pub fn open_past(&self, generation: &Generation, deadline: Instant) -> Result<Arc<Snapshot>> {
    if let Ok(current) = self.selected(deadline)
      && current.generation == *generation
    {
      return Ok(current);
    }
    let start = Instant::now();
    let until = self.retention_end(generation.batch)?;
    if until <= deadline {
      return Err(Failure::UNAVAILABLE);
    }
    let snapshot = Snapshot::open(&self.fields, &self.root, generation.batch, start)?;
    if snapshot.generation != *generation || Instant::now() >= deadline {
      return Err(Failure::UNAVAILABLE);
    }
    snapshot.shorten(until.min(self.retention_end(generation.batch)?));
    if !snapshot.valid_until(deadline) {
      return Err(Failure::UNAVAILABLE);
    }
    Ok(self.track(snapshot))
  }

  pub async fn run(&self, hint: Option<impl PublicationHint>) {
    let mut pending: Option<Open> = None;
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    self.observe();
    loop {
      if pending.is_none() {
        pending = self.start_open();
      }
      tokio::select! {
          biased;
          _ = poll.tick() => self.observe(),
          result = async {
              match pending.as_mut() {
                  Some(open) => (&mut open.result).await,
                  None => std::future::pending().await,
              }
          } => {
              let attempt = pending.take().unwrap();
              self.observe();
              if !result.ok().and_then(std::result::Result::ok).is_some_and(|snapshot| self.install(&attempt, snapshot)) {
                  tracing::warn!(reason = "snapshot_open", "snapshot adoption failed");
                  self.state.lock().unwrap().reload_failure.get_or_insert_with(Instant::now);
                  // Avoid repeated opens until a fresh poll or hint.
                  poll.tick().await;
                  self.observe();
              }
          }
          _ = async {
              match &hint {
                  Some(hint) => hint.wait().await,
                  None => std::future::pending().await,
              }
          } => self.observe(),
      }
    }
  }

  fn observe(&self) {
    let read_batch = current(&self.root).ok();
    // The run loop serializes observations and installs. Do the mtime
    // lookup without holding the state lock used by request handoffs.
    let (observed, chosen) = {
      let state = self.state.lock().unwrap();
      let observed = read_batch.filter(|n| state.newest.is_none_or(|last| *n >= last));
      (observed, state.selected.clone())
    };
    let retirement = chosen
      .as_ref()
      .filter(|s| observed != Some(s.generation.batch))
      .map(|s| self.retention_end(s.generation.batch));
    let now = Instant::now();
    let mut state = self.state.lock().unwrap();
    if observed.is_none() {
      state.reload_failure.get_or_insert(now);
    } else if state.selected.as_ref().is_some_and(|snapshot| {
      observed == Some(snapshot.generation.batch) && snapshot.valid_until(now + WORK * 2)
    }) {
      state.reload_failure = None;
    }
    let mut changed = observed != state.observed;
    if changed {
      state.sequence = state.sequence.wrapping_add(1);
      state.observed = observed;
      state.newest = observed.or(state.newest);
    }
    if let Some(snapshot) = &state.selected {
      if observed != Some(snapshot.generation.batch) {
        snapshot.shorten(retirement.and_then(std::result::Result::ok).unwrap_or(now));
      }
      if !snapshot.valid_until(now) {
        state.selected = None;
        changed = true;
      }
    }
    drop(state);
    if changed {
      self.notify();
    }
  }

  fn start_open(&self) -> Option<Open> {
    let state = self.state.lock().unwrap();
    let batch = state.observed?;
    let started = Instant::now();
    if state
      .selected
      .as_ref()
      .is_some_and(|s| s.generation.batch == batch && s.valid_until(started + WORK * 2))
    {
      return None;
    }
    let root = self.root.clone();
    let fields = self.fields.clone();
    #[cfg(test)]
    let exhausted = self
      .fail_snapshot_open
      .load(std::sync::atomic::Ordering::Relaxed)
      == batch;
    let result = tokio::task::spawn_blocking(move || {
      #[cfg(test)]
      if exhausted {
        return read(Err(std::io::Error::from_raw_os_error(libc::EMFILE)));
      }
      Snapshot::open(&fields, &root, batch, started)
    });
    Some(Open {
      sequence: state.sequence,
      batch,
      started,
      result,
    })
  }

  fn install(&self, attempt: &Open, snapshot: Snapshot) -> bool {
    let mut state = self.state.lock().unwrap();
    if state.sequence != attempt.sequence
      || state.observed != Some(attempt.batch)
      || Instant::now() >= attempt.started + WORK
    {
      return false;
    }
    let mut original_adoption = None;
    if let Some((previous, max_seq, inode, adopted)) = &state.last {
      let same = previous == &snapshot.generation;
      if snapshot.max_seq < *max_seq
        || (same && (*inode != snapshot.inode || *max_seq != snapshot.max_seq))
        || (!same
          && (previous.store_id.is_none() || previous.store_id != snapshot.generation.store_id))
      {
        return false;
      }
      if same {
        original_adoption = Some(*adopted);
      }
    }
    let mut live = self.live.get().map(|state| state.lock().unwrap());
    let adopted = original_adoption.unwrap_or_else(Instant::now);
    if let Some(live) = &mut live
      && original_adoption.is_none()
    {
      live.adopt(&snapshot, adopted);
    }
    state.last = Some((
      snapshot.generation.clone(),
      snapshot.max_seq,
      snapshot.inode,
      adopted,
    ));
    let _ = snapshot.installed.set(adopted);
    state.selected = Some(self.track(snapshot));
    state.reload_failure = None;
    drop(live);
    drop(state);
    self.notify();
    true
  }

  fn retention_end(&self, batch: u64) -> Result<Instant> {
    let modified =
      read(fs::metadata(self.root.join(batch.to_string())).and_then(|m| m.modified()))?;
    let age = match SystemTime::now().duration_since(modified) {
      Ok(age) => age,
      Err(error) if error.duration() < SAFETY => Duration::ZERO,
      Err(_) => return Err(Failure::UNAVAILABLE),
    };
    let remaining = self
      .retention
      .checked_sub(SAFETY)
      .and_then(|d| d.checked_sub(age))
      .ok_or(Failure::UNAVAILABLE)?;
    Instant::now()
      .checked_add(remaining)
      .ok_or(Failure::UNAVAILABLE)
  }
}

fn current(root: &Path) -> Result<u64> {
  let mut bytes = Vec::new();
  read(
    read(File::open(root.join("CURRENT")))?
      .take(32)
      .read_to_end(&mut bytes),
  )?;
  if bytes.len() >= 32 {
    return Err(Failure::UNAVAILABLE);
  }
  std::str::from_utf8(&bytes)
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .ok_or(Failure::UNAVAILABLE)
}

pub(crate) fn unix_now() -> u64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}

#[cfg(test)]
mod tests {
  use super::*;
  use futures_util::{SinkExt, StreamExt};
  use serde_json::{Value, json};
  use tokio::{sync::oneshot, time::timeout};
  use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

  use crate::{
    Server, http,
    test_fixture::{Gate, event, http_page, published, test_server},
  };

  type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

  async fn frame(ws: &mut Client) -> Value {
    let reply = timeout(WORK, ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(reply.to_text().unwrap()).unwrap()
  }

  async fn subscribe(
    app: &Arc<Server>,
  ) -> (
    std::net::SocketAddr,
    Client,
    JoinHandle<anyhow::Result<()>>,
    JoinHandle<()>,
  ) {
    let listener = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
    let addr = listener.local_addr().unwrap();
    let ws = http::bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
    let ws_addr = ws.local_addr().unwrap();
    let server = Arc::clone(app);
    let accept = tokio::spawn(async move {
      use crate::resources::Endpoint;
      tokio::select! {
          result = http::listen(listener, Arc::clone(&server), Endpoint::Http) => result,
          result = http::listen(ws, Arc::clone(&server), Endpoint::Ws) => result,
      }
    });
    let app = Arc::clone(app);
    let live = tokio::spawn(async move { app.live.run().await });
    let (mut ws, _) = connect_async(format!("ws://{ws_addr}")).await.unwrap();
    ws.send(Message::text(
      r#"["REQ","live",{"search":"sample live:true","limit":0}]"#,
    ))
    .await
    .unwrap();
    assert_eq!(frame(&mut ws).await, json!(["EOSE", "live"]));
    (addr, ws, accept, live)
  }

  async fn adopt(manager: &GenerationManager) {
    let mut attempt = manager.start_open().unwrap();
    let opened = (&mut attempt.result).await.unwrap().unwrap();
    assert!(manager.install(&attempt, opened));
  }

  fn point(root: &Path, generation: u64) {
    let next = root.join("NEXT");
    fs::write(&next, format!("{generation}\n")).unwrap();
    fs::rename(next, root.join("CURRENT")).unwrap();
  }

  #[tokio::test]
  async fn stale_open_cannot_recover_when_current_advances_twice_and_latest_is_broken() {
    let root = tempfile::tempdir().unwrap();
    let app = test_server(root.path());
    let manager = &app.generations;
    let one = event("sample first", 1, unix_now(), &[]);
    let two = event("sample second", 1, unix_now(), &[]);
    published(&manager.fields, root.path(), 1, [(one.clone(), 1)]);
    point(root.path(), 1);
    manager.observe();
    adopt(manager).await;
    let old = manager.selected(Instant::now()).unwrap();
    let (addr, mut ws, accept, live) = subscribe(&app).await;

    File::open(root.path().join("1"))
      .unwrap()
      .set_modified(SystemTime::now() - Duration::from_secs(560))
      .unwrap();
    let original_lease = old.lease_end();
    point(root.path(), 2);
    manager.observe();
    let broken = manager.start_open().unwrap();
    assert!(broken.result.await.unwrap().is_err());
    let retired_lease = old.lease_end();
    assert!(retired_lease < original_lease);
    point(root.path(), 1);
    manager.observe();
    assert!(
      manager.start_open().is_none(),
      "CURRENT rollback must not reopen G1"
    );
    assert!(Arc::ptr_eq(
      &old,
      &manager.selected(Instant::now()).unwrap()
    ));
    let (status, page) = timeout(WORK, http_page(addr, json!({"q": "sample"})))
      .await
      .unwrap();
    assert_eq!(status, 200);
    assert_eq!(page["generation"]["batch"], 1);
    assert_eq!(page["hits"][0]["event"]["id"], json!(one.id));
    ws.send(Message::text(r#"["COUNT","probe",{}]"#))
      .await
      .unwrap();
    assert_eq!(
      frame(&mut ws).await,
      json!(["CLOSED", "probe", "unsupported: COUNT needs search"])
    );

    published(
      &manager.fields,
      root.path(),
      2,
      [(one, 1), (two.clone(), 2)],
    );
    point(root.path(), 2);
    manager.observe();
    let mut stale = manager.start_open().unwrap();
    let opened = (&mut stale.result).await.unwrap().unwrap();
    point(root.path(), 3);
    manager.observe();
    point(root.path(), 4);
    manager.observe();
    assert!(!manager.install(&stale, opened));
    let broken = manager.start_open().unwrap();
    assert!(broken.result.await.unwrap().is_err());
    assert_eq!(manager.selected(Instant::now()).unwrap().max_seq, 1);
    assert_eq!(manager.selected(Instant::now()).unwrap().opened, old.opened);
    point(root.path(), 2);
    manager.observe();
    assert!(manager.start_open().is_none());
    published(&manager.fields, root.path(), 4, [(two.clone(), 2)]);
    point(root.path(), 4);
    manager.observe();
    adopt(manager).await;
    assert_eq!(manager.selected(Instant::now()).unwrap().max_seq, 2);
    assert_eq!(frame(&mut ws).await, json!(["EVENT", "live", two]));
    accept.abort();
    live.abort();
  }

  #[tokio::test]
  async fn catch_up_retries_on_a_healthy_reopen_of_the_same_batch() {
    assert_healthy_reopen(false).await;
  }

  #[tokio::test]
  async fn s3r_c10_reopen_preserves_the_adoption_and_sample() {
    assert_healthy_reopen(true).await;
  }

  async fn assert_healthy_reopen(measure_publication: bool) {
    let root = tempfile::tempdir().unwrap();
    let app = test_server(root.path());
    let manager = &app.generations;
    published(&manager.fields, root.path(), 1, []);
    point(root.path(), 1);
    manager.observe();
    adopt(manager).await;
    let (_, mut ws, accept, live) = subscribe(&app).await;

    let (reached, stopped) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    *app.live.before_catch_up.lock().unwrap() = Some(Gate {
      reached,
      release: resume,
    });
    let next = event("sample on the reopened reader", 1, unix_now(), &[]);
    published(&manager.fields, root.path(), 2, [(next.clone(), 9)]);
    point(root.path(), 2);
    manager.observe();
    adopt(manager).await;
    let old = manager.selected(Instant::now()).unwrap();
    timeout(WORK, stopped).await.unwrap().unwrap();

    old.shorten(Instant::now() + WORK);
    adopt(manager).await;
    let replacement = manager.selected(Instant::now()).unwrap();
    assert_eq!(old.generation.batch, replacement.generation.batch);
    assert!(!Arc::ptr_eq(&old, &replacement));
    old.expire_lease_for_test();
    release.send(()).unwrap();
    assert_eq!(frame(&mut ws).await, json!(["EVENT", "live", next]));
    ws.send(Message::text(r#"["COUNT","probe",{}]"#))
      .await
      .unwrap();
    assert_eq!(
      frame(&mut ws).await,
      json!(["CLOSED", "probe", "unsupported: COUNT needs search"])
    );
    if measure_publication {
      use crate::test_fixture::metric;
      assert_eq!(replacement.installed.get(), old.installed.get());
      let sample = String::from_utf8(app.metrics.encode()).unwrap();
      assert_eq!(
        metric(&sample, "argus_serve_live_publication_samples"),
        Some(1.)
      );
      assert_eq!(
        metric(&sample, "argus_serve_live_publication_batch"),
        Some(2.)
      );
      assert_eq!(
        metric(&sample, "argus_serve_live_publication_seq"),
        Some(9.)
      );
    }
    accept.abort();
    live.abort();
  }

  #[tokio::test]
  async fn retiring_current_uses_directory_mtime_and_live_admission_includes_origin() {
    let root = tempfile::tempdir().unwrap();
    let manager = GenerationManager::new(root.path().into(), MIN_RETENTION);
    let old = event("same id", 1, 10, &[]);
    let now = Instant::now();
    let g1 = published(&manager.fields, root.path(), 1, [(old.clone(), 1)]);
    let g2 = published(&manager.fields, root.path(), 2, []);
    let g3 = published(&manager.fields, root.path(), 3, [(old.clone(), 3)]);
    let previous = File::open(root.path().join("1")).unwrap();
    previous
      .set_modified(SystemTime::now() - Duration::from_secs(500))
      .unwrap();
    assert!(manager.retention_end(1).is_err());
    previous.set_modified(SystemTime::now()).unwrap();
    assert!(manager.retention_end(1).unwrap() > now + CURSOR);
    let mut budget = Budget::new(now + WORK);
    let stale = Admission {
      id: old.id,
      origin: 1,
    };
    assert!(
      g1.event(&manager.fields, stale, 10, &mut budget)
        .unwrap()
        .is_some()
    );
    assert!(
      g2.event(&manager.fields, stale, 10, &mut budget)
        .unwrap()
        .is_none()
    );
    assert!(
      g3.event(&manager.fields, stale, 10, &mut budget)
        .unwrap()
        .is_none()
    );
    assert!(
      g3.event(
        &manager.fields,
        Admission {
          id: old.id,
          origin: 3
        },
        10,
        &mut budget
      )
      .unwrap()
      .is_some()
    );
  }
}
