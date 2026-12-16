use std::{
  collections::{BTreeSet, HashMap, HashSet, VecDeque},
  future::poll_fn,
  pin::Pin,
  sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
  },
  task::{Context, Poll},
  time::{Duration, Instant},
};

use argus_nostr::{ClientMessage, EventId, Filter, RelayMessage, Sensitive};
use futures_util::{Sink, SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::{
  io::{AsyncRead, AsyncWrite, ReadBuf},
  sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch},
  task::AbortHandle,
  time::{Sleep, timeout},
};
use tokio_tungstenite::{
  WebSocketStream,
  tungstenite::{
    Error, Message,
    protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
  },
};

use crate::{
  Failure, Result, Server,
  generation::{Snapshot, WORK},
  input::preflight,
  live::{FilterQuery, LiveHub, QuerySet},
  resources::{
    CommandRate, Connection, INITIAL_CAPACITY, INITIAL_REQUESTS_PER_WS, INITIAL_WAIT_EXCEEDED,
    INITIAL_WORKER_UNHEALTHY, InitialRequest, Limits, SubscriptionMemory, SubscriptionSlot,
    WS_CODEC_BASE_BYTES, deadline,
  },
  search::{Admission, QueryContext, QueryPath, QueryWorkScope},
};

const ACTIVE: u8 = 0;
const CLOSED: u8 = 1;
const REPLACED: u8 = 2;
const PARK_EXPIRED: u8 = 3;
const FRAME_STARTED: u8 = 0x80;
const MAX_FRAMES: usize = 256;
const MAX_TAG_VALUE_BYTES: usize = 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const INITIAL_WAIT: Duration = Duration::from_secs(10);
const LIVE_OPT_IN_REQUIRED: &str = "live updates require live:true";
const LIVE_PARK_INTERRUPTED: &str = "live delivery interrupted; please reconnect";
const LIFETIME_REACHED: &str = "connection lifetime reached";
const SERVER_SHUTTING_DOWN: &str = "server shutting down";
const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
const MAX_VERSION_QUEUE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONTROL_FRAMES: usize = 8;
const MAX_CONTROL_BYTES: usize = 1024;
// Header, one owed Pong (the reader pauses until it is flushed), and a terminal frame.
const CODEC_FRAME_OVERHEAD: usize = 1024;
pub(crate) const VERSION_OUTPUT_LIMIT: &str = "error: subscription output limit";
const SEARCH_REQUIRED: &str = "unsupported: search required";
const CACHE_BYTES: usize = 8 * 1024 * 1024;
const CACHE_ENTRIES: usize = 1024;

struct Delivery {
  json: String,
  expiration: Option<u64>,
  _storage: OwnedSemaphorePermit,
}

#[derive(Default)]
struct Cache {
  generation: u64,
  entries: HashMap<Admission, Arc<Delivery>>,
}

pub(crate) struct DeliveryCache {
  cache: Mutex<Cache>,
  storage: Arc<Semaphore>,
}

impl Default for DeliveryCache {
  fn default() -> Self {
    Self {
      cache: Mutex::default(),
      storage: Arc::new(Semaphore::new(CACHE_BYTES)),
    }
  }
}

impl DeliveryCache {
  fn get(&self, generation: u64, admission: Admission) -> Option<Arc<Delivery>> {
    let cache = self.cache.lock().unwrap();
    (cache.generation == generation)
      .then(|| cache.entries.get(&admission).cloned())
      .flatten()
  }

  fn retain(
    &self,
    generation: u64,
    admission: Admission,
    json: String,
    expiration: Option<u64>,
  ) -> Result<Arc<Delivery>> {
    let bytes = u32::try_from(json.capacity()).map_err(|_| Failure::LARGE)?;
    let mut cache = self.cache.lock().unwrap();
    if generation < cache.generation {
      return Err(Failure::UNAVAILABLE);
    }
    if generation > cache.generation || cache.entries.len() == CACHE_ENTRIES {
      cache.entries.clear();
      cache.generation = generation;
    }
    if let Some(previous) = cache.entries.get(&admission) {
      return Ok(Arc::clone(previous));
    }
    let storage = || Arc::clone(&self.storage).try_acquire_many_owned(bytes);
    let permit = storage()
      .or_else(|_| {
        cache.entries.clear();
        storage()
      })
      .map_err(|_| Failure::BUSY)?;
    let event = Arc::new(Delivery {
      json,
      expiration,
      _storage: permit,
    });
    cache.entries.insert(admission, Arc::clone(&event));
    Ok(event)
  }
}

async fn encode_event(
  server: &Arc<Server>,
  snapshot: &Arc<Snapshot>,
  admission: Admission,
  end: Instant,
) -> Result<Option<Arc<Delivery>>> {
  let generation = snapshot.generation.batch;
  if let Some(event) = server.delivery.get(generation, admission) {
    return Ok(Some(event));
  }
  let worker = Arc::clone(snapshot);
  let shared = Arc::clone(server);
  server
    .limits
    .delivery
    .run(end, move |budget| {
      if let Some(event) = shared.delivery.get(generation, admission) {
        return Ok(Some(event));
      }
      let Some(event) = worker.event(
        &shared.generations.fields,
        admission,
        shared.generations.now(),
        budget,
      )?
      else {
        return Ok(None);
      };
      let expiration = argus_rules::expiration(&event);
      let json = serde_json::to_string(&event).map_err(|_| Failure::UNAVAILABLE)?;
      shared
        .delivery
        .retain(generation, admission, json, expiration)
        .map(Some)
    })
    .await
}

struct LiveSlot {
  _global: SubscriptionSlot,
  _connection: OwnedSemaphorePermit,
}

struct LiveCredit {
  expires: Instant,
  slot: Mutex<Option<LiveSlot>>,
  output: Weak<Output>,
  expiry_task: OnceLock<AbortHandle>,
}

impl LiveCredit {
  fn new(slot: LiveSlot, output: Weak<Output>, expires: Instant) -> Arc<Self> {
    let credit = Arc::new(Self {
      expires,
      slot: Mutex::new(Some(slot)),
      output,
      expiry_task: OnceLock::new(),
    });
    if let Some(output) = credit.output.upgrade() {
      output.server.metrics.live_credits.inc();
    }
    let weak = Arc::downgrade(&credit);
    let expires = credit.expires;
    let task = tokio::spawn(async move {
      tokio::time::sleep_until(expires.into()).await;
      if let Some(credit) = weak.upgrade() {
        credit.take();
      }
    });
    credit
      .expiry_task
      .set(task.abort_handle())
      .expect("credit timer is set once");
    credit
  }

  fn take(&self) -> Option<LiveSlot> {
    let slot = self.slot.lock().unwrap().take();
    if slot.is_some()
      && let Some(output) = self.output.upgrade()
    {
      output.server.metrics.live_credits.dec();
    }
    slot
  }
}

impl Drop for LiveCredit {
  fn drop(&mut self) {
    if let Some(timer) = self.expiry_task.get() {
      timer.abort();
    }
    self.take();
  }
}

pub(crate) struct Version {
  pub number: u64,
  id: Sensitive<String>,
  status: AtomicU8,
  output: Weak<Output>,
  subscription: Mutex<Option<LiveSlot>>,
  credit: Mutex<Option<Arc<LiveCredit>>>,
  queued_bytes: AtomicUsize,
  task: Mutex<Option<AbortHandle>>,
  sending: Mutex<()>,
}

impl Version {
  pub fn active(&self) -> bool {
    self.status.load(Ordering::Acquire) & !FRAME_STARTED == ACTIVE
  }

  pub fn live(self: &Arc<Self>, admitted: Vec<Admission>) -> Enqueue {
    if admitted.is_empty() {
      return Enqueue::Queued;
    }
    let Some(output) = self.output.upgrade() else {
      return Enqueue::Stale;
    };
    let frames = admitted.len();
    let batch = Batch {
      version: Arc::clone(self),
      admitted,
      finish: None,
    };
    output.try_queue(Payload::Batch(batch), frames)
  }

  #[cfg(test)]
  pub fn fill_queue_budget_for_test(&self) {
    self
      .queued_bytes
      .store(MAX_VERSION_QUEUE_BYTES, Ordering::Release);
  }

  pub fn slow(&self) {
    if let Some(output) = self.output.upgrade() {
      output.slow();
    }
  }

  pub fn fail(self: &Arc<Self>, reason: &'static str) -> bool {
    let sending = self.sending.lock().unwrap();
    if self
      .status
      .compare_exchange(ACTIVE, CLOSED, Ordering::AcqRel, Ordering::Acquire)
      .is_err()
    {
      return false;
    }
    drop(sending);
    self.release();
    self.credit.lock().unwrap().take();
    if let Some(output) = self.output.upgrade() {
      output.server.live.remove(self.number);
      output.discard(self.number);
      output.queue(Payload::Closed(Arc::clone(self), reason), 1);
    }
    true
  }

  fn release(&self) {
    drop(self.take_subscription());
  }

  fn take_subscription(&self) -> Option<LiveSlot> {
    let slot = self.subscription.lock().unwrap().take();
    if slot.is_some()
      && let Some(output) = self.output.upgrade()
    {
      output.server.metrics.subscriptions.dec();
    }
    slot
  }

  fn cancel(&self, hub: &LiveHub, replacing: bool) -> Option<Arc<LiveCredit>> {
    let credit = {
      let _sending = self.sending.lock().unwrap();
      let former = self.status.swap(REPLACED, Ordering::AcqRel);
      let expires = Instant::now() + INITIAL_WAIT;
      let slot = self.take_subscription();
      let credit = self.credit.lock().unwrap().take();
      if replacing && former == ACTIVE {
        slot
          .map(|slot| LiveCredit::new(slot, self.output.clone(), expires))
          .or(credit)
      } else {
        None
      }
    };
    if let Some(task) = self.task.lock().unwrap().take() {
      task.abort();
    }
    if let Some(output) = self.output.upgrade() {
      output.discard(self.number);
      #[cfg(test)]
      if let Some(gate) = hub.before_version_remove.lock().unwrap().take() {
        let server = Arc::clone(&output.server);
        let number = self.number;
        tokio::spawn(async move {
          gate.stop().await;
          server.live.remove(number);
        });
        return credit;
      }
    }
    hub.remove(self.number);
    credit
  }

  fn classify(
    &self,
    output: &Output,
    connection: Arc<Semaphore>,
    ip: std::net::IpAddr,
    intent: SearchIntent,
  ) -> Result<()> {
    let _sending = self.sending.lock().unwrap();
    let credit = self.credit.lock().unwrap().take();
    if !self.active() {
      return Err(Failure::UNAVAILABLE);
    }
    if intent == SearchIntent::Once {
      return Ok(());
    }
    match output.server.limits.config.live_access {
      argus_proto::LiveAccess::Anyone => {}
    }
    let inherited = credit.and_then(|credit| {
      let slot = credit.take();
      if Instant::now() < credit.expires {
        slot
      } else {
        None
      }
    });
    let slot = match inherited {
      Some(slot) => slot,
      None => {
        let global = output.server.limits.subscription_slot(ip)?;
        let connection = connection.try_acquire_owned().map_err(|_| {
          Failure::new(
            503,
            "subscription_limit_connection",
            "error: connection subscription limit",
          )
        })?;
        LiveSlot {
          _global: global,
          _connection: connection,
        }
      }
    };
    *self.subscription.lock().unwrap() = Some(slot);
    output.server.metrics.subscriptions.inc();
    Ok(())
  }

  // Contend with the writer's single-frame start, including while it holds a reader guard.
  // This path holds live state and cannot take the sending or output mutexes.
  pub fn claim_park_expiry(&self) -> bool {
    self
      .status
      .try_update(Ordering::AcqRel, Ordering::Acquire, |status| {
        (status & !FRAME_STARTED == ACTIVE).then_some(PARK_EXPIRED)
      })
      .is_ok()
  }

  pub fn finish_park_expiry(&self) {
    self.release();
    if let Some(output) = self.output.upgrade() {
      output.discard(self.number);
    }
  }

  pub fn park_close_target(&self) -> Option<Arc<ParkClose>> {
    self
      .output
      .upgrade()
      .map(|output| Arc::clone(&output.park_close))
  }

  fn start_frame(&self, publish: impl FnOnce() -> WsResult) -> WsResult {
    if self
      .status
      .compare_exchange(
        ACTIVE,
        ACTIVE | FRAME_STARTED,
        Ordering::AcqRel,
        Ordering::Acquire,
      )
      .is_ok()
    {
      let result = publish();
      let _ = self.status.compare_exchange(
        ACTIVE | FRAME_STARTED,
        ACTIVE,
        Ordering::AcqRel,
        Ordering::Acquire,
      );
      result?;
    }
    Ok(())
  }

  fn handoff(&self, status: u8, publish: impl FnOnce() -> WsResult) -> WsResult {
    let _sending = self.sending.lock().unwrap();
    if self.status.load(Ordering::Acquire) == status {
      if status == CLOSED {
        self.status.store(REPLACED, Ordering::Release);
      }
      publish()?;
    }
    Ok(())
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchIntent {
  Once,
  Live,
}

enum InitialFinish {
  Once(SubscriptionMemory),
  KeepLive,
}

struct Batch {
  version: Arc<Version>,
  admitted: Vec<Admission>,
  finish: Option<(InitialFinish, Arc<InitialRequest>)>,
}

enum Payload {
  Wire(RelayMessage),
  Closed(Arc<Version>, &'static str),
  Batch(Batch),
  Flush(oneshot::Sender<()>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Enqueue {
  Queued,
  Stale,
  VersionFull,
  OutputFull,
}

struct VersionQueue {
  version: Arc<Version>,
  bytes: usize,
}

impl Drop for VersionQueue {
  fn drop(&mut self) {
    self
      .version
      .queued_bytes
      .fetch_sub(self.bytes, Ordering::AcqRel);
  }
}

struct Queued {
  payload: Payload,
  _reserve: Reservation,
  _version: Option<VersionQueue>,
}

struct Local {
  controls: AtomicUsize,
  frames: AtomicUsize,
  bytes: AtomicUsize,
}

struct Reservation {
  local: Arc<Local>,
  frames: usize,
  bytes: usize,
  global: Option<OwnedSemaphorePermit>,
}

impl Drop for Reservation {
  fn drop(&mut self) {
    if self.global.is_some() {
      self.local.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
      self.local.frames.fetch_sub(self.frames, Ordering::AcqRel);
    } else {
      self.local.controls.fetch_sub(1, Ordering::AcqRel);
    }
  }
}

pub(crate) struct ParkClose {
  delay: Duration,
  deadline: watch::Sender<Option<Instant>>,
}

impl ParkClose {
  pub fn schedule(&self, first_expiry: Instant) {
    let close = first_expiry + self.delay;
    self.deadline.send_if_modified(|deadline| {
      if deadline.is_none_or(|old| close < old) {
        *deadline = Some(close);
        true
      } else {
        false
      }
    });
  }

  async fn wait(&self) {
    let mut deadline = self.deadline.subscribe();
    loop {
      let at = *deadline.borrow_and_update();
      if let Some(at) = at {
        tokio::select! {
            _ = tokio::time::sleep_until(at.into()) => return,
            _ = deadline.changed() => {},
        }
      } else {
        let _ = deadline.changed().await;
      }
    }
  }
}

struct Output {
  queue: Mutex<VecDeque<Box<Queued>>>,
  expiring: AtomicBool,
  changed: Notify,
  shutdown: watch::Sender<bool>,
  park_close: Arc<ParkClose>,
  local: Arc<Local>,
  server: Arc<Server>,
}

impl Output {
  fn queue(&self, payload: Payload, frames: usize) -> bool {
    match self.try_queue(payload, frames) {
      Enqueue::Queued | Enqueue::Stale => true,
      Enqueue::OutputFull | Enqueue::VersionFull => {
        self.slow();
        false
      }
    }
  }

  fn try_queue(&self, payload: Payload, frames: usize) -> Enqueue {
    if *self.shutdown.borrow() {
      return Enqueue::OutputFull;
    }
    let mut queue = self.queue.lock().unwrap();
    if self.expiring.load(Ordering::Acquire) {
      return Enqueue::Stale;
    }
    let version = match &payload {
      Payload::Batch(batch) if !batch.version.active() => return Enqueue::Stale,
      Payload::Batch(batch) => Some(&batch.version),
      Payload::Closed(version, _) if version.status.load(Ordering::Acquire) != CLOSED => {
        return Enqueue::Stale;
      }
      _ => None,
    };
    let control = matches!(
      payload,
      Payload::Closed(_, _) | Payload::Wire(RelayMessage::Closed(_, _))
    );
    let bytes = match &payload {
      Payload::Batch(batch) => batch.admitted.capacity() * std::mem::size_of::<Admission>(),
      Payload::Wire(message) => message.to_json().len(),
      _ => 256,
    } + std::mem::size_of::<Queued>();
    let version = if let Some(version) = version {
      let version = Arc::clone(version);
      if increment(&version.queued_bytes, bytes, MAX_VERSION_QUEUE_BYTES).is_none() {
        return Enqueue::VersionFull;
      }
      Some(VersionQueue { version, bytes })
    } else {
      None
    };
    let reserve = if control {
      (bytes <= MAX_CONTROL_BYTES)
        .then(|| self.control())
        .flatten()
    } else {
      self.reserve(frames, bytes)
    };
    let Some(reserve) = reserve else {
      return Enqueue::OutputFull;
    };
    queue.push_back(Box::new(Queued {
      payload,
      _reserve: reserve,
      _version: version,
    }));
    self.changed.notify_one();
    Enqueue::Queued
  }

  fn control(&self) -> Option<Reservation> {
    increment(&self.local.controls, 1, MAX_CONTROL_FRAMES)?;
    Some(Reservation {
      local: Arc::clone(&self.local),
      frames: 0,
      bytes: 0,
      global: None,
    })
  }

  fn discard(&self, id: u64) {
    self
      .queue
      .lock()
      .unwrap()
      .retain(|frame| match &frame.payload {
        Payload::Batch(batch) => batch.version.number != id,
        Payload::Closed(version, _) => version.number != id,
        _ => true,
      });
  }

  async fn next(&self) -> Option<Box<Queued>> {
    loop {
      if self.expiring.load(Ordering::Acquire) {
        return None;
      }
      if let Some(frame) = self.queue.lock().unwrap().pop_front() {
        return Some(frame);
      }
      self.changed.notified().await;
    }
  }

  fn expire(&self) {
    let mut queue = self.queue.lock().unwrap();
    self.expiring.store(true, Ordering::Release);
    queue.clear();
    self.changed.notify_one();
  }

  fn reserve(&self, frames: usize, bytes: usize) -> Option<Reservation> {
    let permit = Arc::clone(&self.server.limits.ws_output)
      .try_acquire_many_owned(bytes.try_into().ok()?)
      .ok()?;
    self
      .local
      .frames
      .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        n.checked_add(frames).filter(|sum| *sum <= MAX_FRAMES)
      })
      .ok()?;
    if self
      .local
      .bytes
      .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        n.checked_add(bytes).filter(|sum| *sum <= MAX_PENDING_BYTES)
      })
      .is_err()
    {
      self.local.frames.fetch_sub(frames, Ordering::AcqRel);
      return None;
    }
    Some(Reservation {
      local: Arc::clone(&self.local),
      frames,
      bytes,
      global: Some(permit),
    })
  }

  fn slow(&self) {
    if !self.shutdown.send_replace(true) {
      self.server.metrics.slow_client.inc();
    }
  }

  fn closed(&self, id: Sensitive<String>, message: &'static str) {
    self.queue(
      Payload::Wire(RelayMessage::Closed(id, sensitive(message))),
      1,
    );
  }

  fn malformed(&self) {
    self.queue(
      Payload::Wire(RelayMessage::Notice(sensitive(
        "invalid: malformed request",
      ))),
      1,
    );
  }
}

fn increment(counter: &AtomicUsize, amount: usize, limit: usize) -> Option<usize> {
  counter
    .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
      current.checked_add(amount).filter(|sum| *sum <= limit)
    })
    .ok()
}

pub(crate) struct CodecBacking {
  _base: OwnedSemaphorePermit,
  extra: OwnedSemaphorePermit,
}

impl CodecBacking {
  pub fn admit(limits: &Limits) -> Result<Self> {
    Ok(Self {
      _base: Arc::clone(&limits.ws_codec_base)
        .try_acquire_owned()
        .map_err(|_| Failure::BUSY)?,
      extra: Arc::clone(&limits.ws_backing)
        .try_acquire_many_owned(0)
        .map_err(|_| Failure::BUSY)?,
    })
  }

  fn reserve_growth(&self, frame_bytes: usize) -> Option<OwnedSemaphorePermit> {
    // Tungstenite reserves frame.len() at once. If the Vec grows, its
    // previous capacity was smaller than the required length, so twice
    // that length covers doubling as well as an already pending control.
    let target_extra =
      (2 * (frame_bytes + CODEC_FRAME_OVERHEAD)).saturating_sub(WS_CODEC_BASE_BYTES);
    let additional = target_extra.saturating_sub(self.extra.num_permits());
    Arc::clone(self.extra.semaphore())
      .try_acquire_many_owned(additional as u32)
      .ok()
  }
}

fn sensitive(value: &str) -> Sensitive<String> {
  Sensitive::new(value.into())
}

struct Session {
  output: Arc<Output>,
  versions: HashMap<String, Arc<Version>>,
  initial: Arc<Semaphore>,
  initial_pending: Arc<Semaphore>,
  live_slots: Arc<Semaphore>,
  rate: CommandRate,
  connection: Connection,
}

impl Drop for Session {
  fn drop(&mut self) {
    for version in self.versions.values() {
      version.cancel(&self.output.server.live, false);
    }
    self.output.shutdown.send_replace(true);
  }
}

impl Session {
  fn expire(&mut self) {
    self.output.expire();
    for (_, version) in self.versions.drain() {
      version.cancel(&self.output.server.live, false);
    }
  }

  fn message(&mut self, wire: &str, received: Instant) {
    let cfg = &self.output.server.limits.config;
    let bytes = wire.as_bytes();
    if preflight(bytes).is_err() {
      self.output.malformed();
      return;
    }
    let Ok(message) = ClientMessage::from_wire(bytes, cfg.max_message_length) else {
      self.output.malformed();
      return;
    };
    let id = match &message {
      ClientMessage::Req(id, _)
      | ClientMessage::Close(id)
      | ClientMessage::Count(id, _)
      | ClientMessage::NegOpen(id, _, _)
      | ClientMessage::NegMsg(id, _)
      | ClientMessage::NegClose(id) => Some(id.expose()),
      ClientMessage::Event(_) | ClientMessage::Auth(_) => None,
    };
    if id.is_some_and(|id| {
      id.is_empty() || id.chars().count() > cfg.max_subid_length || id.chars().any(char::is_control)
    }) {
      self.output.malformed();
      return;
    }
    match message {
      ClientMessage::Req(id, filters) => {
        if !filters.iter().all(wire_tags_valid) {
          self.output.malformed();
          return;
        }
        self.request(id, filters, bytes.len(), received);
      }
      ClientMessage::Close(id) => self.remove(id.expose()),
      ClientMessage::Event(event) => {
        self.output.queue(
          Payload::Wire(RelayMessage::Ok(
            event.id,
            false,
            sensitive("blocked: read-only"),
          )),
          1,
        );
      }
      ClientMessage::Count(id, _) => self.output.closed(id, "unsupported: COUNT"),
      ClientMessage::NegOpen(id, _, _) | ClientMessage::NegMsg(id, _) => {
        self.output.queue(
          Payload::Wire(RelayMessage::NegErr(
            id,
            sensitive("unsupported: negentropy"),
          )),
          1,
        );
      }
      ClientMessage::Auth(_) | ClientMessage::NegClose(_) => (),
    }
  }

  fn remove(&mut self, id: &str) {
    if let Some(old) = self.versions.remove(id) {
      old.cancel(&self.output.server.live, false);
    }
  }

  fn request(
    &mut self,
    id: Sensitive<String>,
    filters: Vec<Filter>,
    wire_bytes: usize,
    received: Instant,
  ) {
    let credit = self
      .versions
      .remove(id.expose())
      .and_then(|old| old.cancel(&self.output.server.live, true));
    self.versions.retain(|_, version| {
      !matches!(
        version.status.load(Ordering::Acquire),
        REPLACED | PARK_EXPIRED
      )
    });
    let output = Arc::clone(&self.output);
    let server = &output.server;
    let cfg = &server.limits.config;
    let ip = self.connection.ip();
    let admit = || {
      let values = wire_list_size(&filters)
        .filter(|_| filters.len() <= cfg.max_filters)
        .ok_or(Failure::new(400, "filter_limit", "invalid: filter limit"))?;
      if filters.iter().any(|filter| filter.search.is_none()) {
        return Err(Failure::new(422, "search_required", SEARCH_REQUIRED));
      }
      let connection = Arc::clone(&self.initial_pending)
        .try_acquire_owned()
        .map_err(|_| INITIAL_CAPACITY)?;
      let initial = server.limits.initial_request(ip, connection)?;
      // Charge decoded container overhead and the bounded search AST
      // as well as all UTF-8 bytes before the plan can outlive this frame.
      let bytes = 512 + filters.len() * 6144 + values * 48 + wire_bytes * 3;
      let memory = server.limits.reserve_subscription(ip, bytes)?;
      Ok((Arc::new(initial), memory))
    };
    let admission = admit();
    let version = Arc::new(Version {
      number: server.next_version.fetch_add(1, Ordering::Relaxed),
      id: id.clone(),
      status: AtomicU8::new(ACTIVE),
      output: Arc::downgrade(&output),
      subscription: Mutex::default(),
      credit: Mutex::new(credit),
      queued_bytes: AtomicUsize::new(0),
      task: Mutex::default(),
      sending: Mutex::default(),
    });
    let (pending, memory) = match admission {
      Ok(permits) => permits,
      Err(error) => {
        server.metrics.rejected(error.code);
        version.fail(error.message);
        self.versions.insert(id.expose().clone(), version);
        return;
      }
    };
    let request = Arc::clone(&version);
    let initial = Arc::clone(&self.initial);
    let live_slots = Arc::clone(&self.live_slots);
    let task = tokio::spawn(async move {
      let limits = &output.server.limits;
      let result = async {
        let admission_end = received + INITIAL_WAIT;
        let slots = tokio::select! {
            biased;
            _ = limits.background_queries.wait_unhealthy() => return Err(INITIAL_WORKER_UNHEALTHY),
            result = async {
                limits.wait_request(ip, admission_end).await?;
                tokio::time::timeout_at(admission_end.into(), async {
                    let connection = initial.acquire_owned().await.map_err(|_| Failure::BUSY)?;
                    let global = Arc::clone(&limits.ws_initial_queries)
                        .acquire_owned()
                        .await
                        .map_err(|_| Failure::BUSY)?;
                    Ok::<_, Failure>((connection, global))
                })
                .await
                .map_err(|_| INITIAL_WAIT_EXCEEDED)?
            } => result?,
        };
        let outcome = initial_search(InitialSearch {
          output: &output,
          version: &request,
          filters,
          admission_end,
          received,
          slots,
          memory,
          pending: &pending,
          live_slots,
          ip,
        })
        .await?;
        #[cfg(test)]
        {
          let gate = output.server.before_initial_fifo.lock().unwrap().take();
          if let Some(gate) = gate {
            tokio::time::timeout_at(outcome.end.into(), gate.stop())
              .await
              .map_err(|_| Failure::EXPENSIVE)?;
          }
        }
        if Instant::now() >= outcome.end {
          return Err(Failure::EXPENSIVE);
        }
        if request.active() {
          let (finish, queries) = match outcome.plan {
            InitialPlan::Live(queries) => (InitialFinish::KeepLive, Some(queries)),
            InitialPlan::Once(memory) => (InitialFinish::Once(memory), None),
          };
          let frames = if matches!(finish, InitialFinish::Once(_)) {
            2
          } else {
            1
          };
          let batch = Batch {
            version: Arc::clone(&request),
            admitted: outcome.results,
            finish: Some((finish, pending)),
          };
          match output.try_queue(Payload::Batch(batch), frames) {
            Enqueue::Queued => {
              output
                .server
                .metrics
                .initial_processing
                .observe((outcome.end - WORK).elapsed().as_secs_f64());
              if let Some(queries) = queries {
                output
                  .server
                  .live
                  .register(&request, queries, outcome.position);
              }
            }
            Enqueue::Stale => {}
            Enqueue::VersionFull => {
              request.fail(VERSION_OUTPUT_LIMIT);
            }
            Enqueue::OutputFull => output.slow(),
          }
        }
        Ok::<_, Failure>(())
      }
      .await;
      output
        .server
        .metrics
        .query
        .observe(received.elapsed().as_secs_f64());
      output
        .server
        .metrics
        .query_result(result.as_ref().err().map_or("ok", |failure| failure.code));
      if let Err(error) = result {
        if [
          Failure::RATE.code,
          INITIAL_WAIT_EXCEEDED.code,
          Failure::BUSY.code,
        ]
        .contains(&error.code)
        {
          // End the socket so reconnecting clients keep their REQs.
          let _sending = request.sending.lock().unwrap();
          if request.active() && !output.shutdown.send_replace(true) {
            output.server.metrics.rejected(error.code);
          }
        } else if request.fail(error.message)
          && matches!(
            error.code,
            "subscription_limit_global"
              | "subscription_limit_ip"
              | "subscription_limit_connection"
              | "subscription_memory"
              | "initial_worker_unhealthy"
          )
        {
          output.server.metrics.rejected(error.code);
        }
      }
    });
    *version.task.lock().unwrap() = Some(task.abort_handle());
    self.versions.insert(id.expose().clone(), version);
  }
}

fn wire_tags_valid(filter: &Filter) -> bool {
  filter.tags().all(|(name, values)| {
    values.iter().all(|value| {
      value.len() <= MAX_TAG_VALUE_BYTES
        && (!matches!(name, "e" | "p") || value.parse::<EventId>().is_ok())
    })
  })
}

fn wire_list_size(filters: &[Filter]) -> Option<usize> {
  let mut total = 0;
  for filter in filters {
    let sizes = [
      filter.ids.as_ref().map_or(0, Vec::len),
      filter.authors.as_ref().map_or(0, Vec::len),
      filter.kinds.as_ref().map_or(0, Vec::len),
    ];
    for size in sizes
      .into_iter()
      .chain(filter.tags().map(|(_, list)| list.len()))
    {
      total += size;
      if size > 512 || total > 2048 {
        return None;
      }
    }
  }
  Some(total)
}

struct InitialSearch<'a> {
  output: &'a Output,
  version: &'a Version,
  filters: Vec<Filter>,
  admission_end: Instant,
  received: Instant,
  slots: (OwnedSemaphorePermit, OwnedSemaphorePermit),
  memory: SubscriptionMemory,
  pending: &'a Arc<InitialRequest>,
  live_slots: Arc<Semaphore>,
  ip: std::net::IpAddr,
}

enum InitialPlan {
  Live(Arc<QuerySet>),
  Once(SubscriptionMemory),
}

struct InitialOutcome {
  plan: InitialPlan,
  results: Vec<Admission>,
  position: u64,
  end: Instant,
}

async fn initial_search(request: InitialSearch<'_>) -> Result<InitialOutcome> {
  let InitialSearch {
    output,
    version,
    filters,
    admission_end,
    received,
    slots,
    memory,
    pending,
    live_slots,
    ip,
  } = request;
  let server = &output.server;
  let parsing_pending = Arc::clone(pending);
  let searching_pending = Arc::clone(pending);
  let metrics = Arc::clone(&server.metrics);
  let ((parsed, ids, slots, mut memory, intent), end) = server
    .limits
    .background_queries
    .run_initial(admission_end, None, move |budget| {
      let _pending = parsing_pending;
      metrics
        .initial_wait
        .observe(received.elapsed().as_secs_f64());
      let _work = QueryWorkScope::enter(&metrics, QueryPath::Registration);
      let mut parsed = Vec::with_capacity(filters.len());
      let mut ids = BTreeSet::new();
      let mut live = None;
      for filter in filters {
        budget.check()?;
        let query = argus_query::parse(filter.search.as_ref().ok_or(Failure::INVALID)?.expose())?;
        let is_live = query.live.unwrap_or_default();
        if live
          .replace(is_live)
          .is_some_and(|previous| previous != is_live)
        {
          return Err(Failure::new(
            400,
            "inconsistent_live",
            "invalid: inconsistent live setting",
          ));
        }
        ids.extend(query.nip05.iter().cloned());
        parsed.push((query, filter));
      }
      if ids.len() > 4 {
        return Err(Failure::new(400, "too_many_nip05", "invalid: NIP-05 limit"));
      }
      let intent = if live == Some(true) {
        SearchIntent::Live
      } else {
        SearchIntent::Once
      };
      Ok((parsed, ids, slots, memory, intent))
    })
    .await?;
  version.classify(output, live_slots, ip, intent)?;
  let keys = tokio::time::timeout_at(end.into(), server.resolver.keys(ids))
    .await
    .map_err(|_| Failure::EXPENSIVE)??;
  if let Some(os) = &server.os {
    return os_initial_search(OsInitial {
      server,
      os,
      parsed,
      keys,
      intent,
      memory,
      _slots: slots,
      _pending: searching_pending,
      end,
    })
    .await;
  }
  let snapshot = server.generations.selected(end)?;
  let now = server.generations.now();
  let position = snapshot.max_seq;
  let manager = Arc::clone(&server.generations);
  #[cfg(test)]
  let test_server = Arc::clone(server);
  let options = server.limits.config.clone();
  let metrics = Arc::clone(&server.metrics);
  let ((plan, results), end) = server
    .limits
    .background_queries
    .run_initial(admission_end, Some(end), move |budget| {
      let _pending = searching_pending;
      let _slots = slots;
      let _work = QueryWorkScope::enter(&metrics, QueryPath::Registration);
      #[cfg(test)]
      {
        let gate = test_server.initial_worker_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
          gate.stop();
        }
      }
      let context = QueryContext { now, keys: &keys };
      let mut dedup = HashSet::new();
      let mut filters = Vec::new();
      let mut initial = Vec::new();
      for (query, wire) in parsed {
        let limit = wire
          .limit
          .unwrap_or(options.default_limit)
          .min(options.max_limit);
        budget.check()?;
        let filter = FilterQuery::new(&manager.fields, &query, wire, &context)?;
        budget.check()?;
        memory.grow(filter.bytes)?;
        let hits = filter.compiled.search(
          &manager.fields,
          &snapshot.searcher,
          &context,
          limit,
          true,
          budget,
        )?;
        initial.extend(
          hits
            .into_iter()
            .filter_map(|hit| dedup.insert(hit.admission.id).then_some(hit.admission)),
        );
        if intent == SearchIntent::Live {
          filters.push(filter);
        }
      }
      metrics.candidate.observe(budget.candidates as f64);
      metrics.raw_bytes.observe(budget.raw_bytes as f64);
      let plan = match intent {
        SearchIntent::Live => InitialPlan::Live(Arc::new(QuerySet {
          filters,
          _memory: Some(memory),
          _leaves: None,
        })),
        SearchIntent::Once => InitialPlan::Once(memory),
      };
      Ok((plan, initial))
    })
    .await?;
  Ok(InitialOutcome {
    plan,
    results,
    position,
    end,
  })
}

struct OsInitial<'a> {
  server: &'a Arc<crate::Server>,
  os: &'a Arc<crate::os::OsBackend>,
  parsed: Vec<(argus_query::ParsedQuery, Filter)>,
  keys: crate::search::Keys,
  intent: SearchIntent,
  memory: SubscriptionMemory,
  _slots: (OwnedSemaphorePermit, OwnedSemaphorePermit),
  _pending: Arc<InitialRequest>,
  end: Instant,
}

/// The initial search of a REQ on OpenSearch: each filter is searched with its wire filter pushed
/// down and bounded to P, every hit is rechecked in the selected generation, and a live REQ
/// registers its text leaves in the percolator before EOSE and continues from P.
async fn os_initial_search(request: OsInitial<'_>) -> Result<InitialOutcome> {
  use crate::os::{INDEX_BEHIND, MAX_EXTRA_PAGES, page_size, recheck, resolve, select, within};

  let OsInitial {
    server,
    os,
    parsed,
    keys,
    intent,
    mut memory,
    _slots,
    _pending,
    end,
  } = request;
  let live = intent == SearchIntent::Live;
  let snapshot = server.generations.selected(end)?;
  let now = server.generations.now();
  let bound = os.bound(&snapshot, now);
  if live && bound.behind {
    return Err(INDEX_BEHIND);
  }
  let position = bound.p.unwrap_or(snapshot.max_seq);
  let options = server.limits.config.clone();
  let context = argus_os::Context {
    now,
    evaluated: now,
    keys: &keys,
  };
  let mut searches = Vec::with_capacity(parsed.len());
  let mut leaves = Vec::new();
  for (query, wire) in &parsed {
    let limit = wire
      .limit
      .unwrap_or(options.default_limit)
      .min(options.max_limit);
    let mut pushed = wire.clone();
    pushed.search = None;
    pushed.limit = None;
    let translation = argus_os::translate(query, &pushed, &context, bound.p).map_err(
      |argus_os::TranslateError::Invalid { span }| match span {
        Some(span) => Failure::INVALID.at(span),
        None => Failure::INVALID,
      },
    )?;
    within(end, os.check_leaves(&translation.leaves)).await??;
    leaves.extend(translation.leaves.iter().cloned());
    let sort = if query.sort == Some(argus_query::Sort::Relevance) {
      argus_os::Sort::Relevance
    } else {
      argus_os::Sort::Newest
    };
    searches.push((translation, sort, Arc::new(pushed), limit));
  }
  let mut dedup = HashSet::new();
  let mut results = Vec::new();
  for (translation, sort, wire, limit) in &searches {
    if *limit == 0 {
      continue;
    }
    let mut hits = Vec::new();
    let mut extra = 0;
    let accepted = loop {
      let after = hits.last().map(|hit: &argus_os::SearchHit| hit.key);
      let page = within(end, async {
        os.page(translation, *sort, page_size(*limit), after.as_ref(), None)
          .await
          .map_err(|error| os.os_failure(&error))
      })
      .await??;
      hits.extend(page.hits);
      let exhausted = page.exhausted;
      let fields = server.generations.fields.clone();
      let pinned = Arc::clone(&snapshot);
      let wire = Arc::clone(wire);
      let limit = *limit;
      #[cfg(test)]
      {
        let gate = server.before_os_recheck.lock().unwrap().take();
        if let Some(gate) = gate {
          gate.stop().await;
        }
      }
      let (returned, selection) = server
        .limits
        .background_queries
        .run(end, move |budget| {
          let ids: Vec<_> = hits.iter().map(|hit| hit.id).collect();
          let found = resolve(&fields, &pinned, &ids, budget)?;
          let selection = select(&hits, exhausted, limit, |i, hit| {
            Ok(recheck(&fields, &pinned, hit.id, found[i], &wire, now, budget)?.map(|(a, _)| a))
          })?;
          Ok((hits, selection))
        })
        .await
        .map_err(crate::os::unavailable_when_spent)?;
      hits = returned;
      if !selection.short || exhausted || extra == MAX_EXTRA_PAGES {
        os.dropped(selection.dropped);
        break selection.accepted;
      }
      extra += 1;
      os.overfetched();
    };
    results.extend(
      accepted
        .into_iter()
        .filter(|admission: &Admission| dedup.insert(admission.id)),
    );
  }
  let plan = if live {
    let guard = within(end, os.acquire(&leaves)).await??;
    let fields = server.generations.fields.clone();
    let metrics = Arc::clone(&server.metrics);
    let filters = server
      .limits
      .background_queries
      .run(end, move |budget| {
        let _work = QueryWorkScope::enter(&metrics, QueryPath::Registration);
        let context = QueryContext { now, keys: &keys };
        let mut filters = Vec::with_capacity(parsed.len());
        for (query, wire) in parsed {
          budget.check()?;
          let filter = FilterQuery::percolated(&fields, &query, wire, &context)?;
          memory.grow(filter.bytes)?;
          filters.push(filter);
        }
        Ok((filters, memory))
      })
      .await?;
    InitialPlan::Live(Arc::new(QuerySet {
      filters: filters.0,
      _memory: Some(filters.1),
      _leaves: Some(guard),
    }))
  } else {
    InitialPlan::Once(memory)
  };
  Ok(InitialOutcome {
    plan,
    results,
    position,
    end,
  })
}

enum ReadEnd {
  Disconnected,
  PeerClose,
  Close(CloseCode),
  Lifetime,
  Shutdown,
  LivePark,
  Overload,
}

fn lifetime_for_sample(max_seconds: u32, sample: u64) -> Duration {
  let max_ms = u64::from(max_seconds) * 1000;
  let buckets = u128::from(max_ms / 10 + 1);
  let offset = (u128::from(sample) * buckets) >> 64;
  Duration::from_millis(max_ms - offset as u64)
}

pub(crate) async fn serve(
  upgraded: Upgraded,
  server: Arc<Server>,
  connection: Connection,
  mut backing: CodecBacking,
) {
  let mut entropy = [0; 8];
  let sample = SystemRandom::new()
    .fill(&mut entropy)
    .map(|()| u64::from_ne_bytes(entropy))
    .unwrap_or(0);
  let expires =
    tokio::time::Instant::now() + lifetime_for_sample(server.limits.config.ws_max_lifetime, sample);
  let maximum = server.limits.config.max_message_length;
  let config = WebSocketConfig::default()
    .read_buffer_size(16 * 1024)
    .max_message_size(Some(maximum))
    .max_frame_size(Some(maximum))
    .write_buffer_size(0)
    .max_write_buffer_size(MAX_PENDING_BYTES);
  let socket = WebSocketStream::from_raw_socket(
    ReadDeadline::new(TokioIo::new(upgraded)),
    Role::Server,
    Some(config),
  )
  .await;
  let (mut sink, mut reader) = socket.split();
  let (shutdown, mut stopped) = watch::channel(false);
  let mut draining = server.drain.subscribe();
  let park_delay = SystemRandom::new()
    .fill(&mut entropy)
    .map(|()| {
      Duration::from_millis(((u128::from(u64::from_ne_bytes(entropy)) * 5001) >> 64) as u64)
    })
    .unwrap_or_default();
  #[cfg(test)]
  let park_delay = server.ws_park_delay.lock().unwrap().unwrap_or(park_delay);
  let park_close = Arc::new(ParkClose {
    delay: park_delay,
    deadline: watch::channel(None).0,
  });
  let output = Arc::new(Output {
    park_close,
    queue: Mutex::default(),
    expiring: AtomicBool::new(false),
    changed: Notify::new(),
    shutdown,
    server,
    local: Arc::new(Local {
      controls: AtomicUsize::new(0),
      frames: AtomicUsize::new(0),
      bytes: AtomicUsize::new(0),
    }),
  });
  let mut session = Session {
    output: Arc::clone(&output),
    versions: HashMap::new(),
    initial: Arc::new(Semaphore::new(4)),
    initial_pending: Arc::new(Semaphore::new(INITIAL_REQUESTS_PER_WS)),
    live_slots: Arc::new(Semaphore::new(
      output.server.limits.config.max_subscriptions,
    )),
    rate: CommandRate::new(),
    connection,
  };
  let read = async {
    let code = loop {
      let Ok(message) = timeout(IDLE_TIMEOUT, reader.next()).await else {
        output.server.metrics.rejected("ws_idle");
        break CloseCode::Away;
      };
      let received = Instant::now();
      if let Some(Ok(message)) = &message
        && !matches!(message, Message::Close(_))
      {
        if !session.rate.allow() {
          break CloseCode::Policy;
        }
        if let Err(error) = output
          .server
          .limits
          .ws_message(session.connection.ip(), message.len())
        {
          output.server.metrics.rejected(error.code);
          break CloseCode::Policy;
        }
      }
      match message {
        Some(Ok(Message::Text(text))) => {
          let Ok(_decode) = output
            .server
            .limits
            .ws_decode
            .try_acquire_many(text.len() as u32)
          else {
            output.server.metrics.rejected("ws_decode_bytes");
            break CloseCode::Policy;
          };
          session.message(text.as_str(), received);
        }
        Some(Ok(Message::Binary(_))) => break CloseCode::Unsupported,
        Some(Ok(Message::Ping(_))) => {
          let (flushed, completion) = oneshot::channel();
          if !output.queue(Payload::Flush(flushed), 1) {
            return ReadEnd::Overload;
          }
          if !timeout(WORK, completion)
            .await
            .is_ok_and(|result| result.is_ok())
          {
            break CloseCode::Away;
          }
        }
        Some(Ok(Message::Pong(_))) => {}
        Some(Ok(Message::Close(_))) => return ReadEnd::PeerClose,
        Some(Err(Error::Capacity(_))) => break CloseCode::Size,
        Some(Err(Error::Utf8(_))) => break CloseCode::Invalid,
        Some(Err(Error::Io(ref error))) if error.kind() == std::io::ErrorKind::TimedOut => {
          break CloseCode::Policy;
        }
        Some(Err(_)) | Some(Ok(Message::Frame(_))) | None => return ReadEnd::Disconnected,
      }
    };
    ReadEnd::Close(code)
  };
  let end = {
    let writer = write_frames(&mut sink, Arc::clone(&output), &mut backing);
    tokio::pin!(writer);
    let end = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(expires) => ReadEnd::Lifetime,
        () = crate::drain::stopped(&mut draining) => ReadEnd::Shutdown,
        _ = stopped.changed() => ReadEnd::Overload,
        _ = &mut writer => ReadEnd::Disconnected,
        end = read => end,
        _ = output.park_close.wait() => ReadEnd::LivePark,
    };
    if matches!(end, ReadEnd::Lifetime) {
      output.server.metrics.ws_lifetime_closed.inc();
    }
    if matches!(end, ReadEnd::LivePark) {
      output.server.metrics.ws_live_park_closed.inc();
    }
    if matches!(
      end,
      ReadEnd::Lifetime | ReadEnd::Shutdown | ReadEnd::Overload | ReadEnd::LivePark
    ) {
      session.expire();
      // A writer that has started flushing an EVENT keeps its own
      // write deadline. Unsent admissions and queued frames are gone.
      writer.await;
    }
    end
  };
  match end {
    ReadEnd::Disconnected => {}
    ReadEnd::PeerClose => {
      let _ = timeout(WORK, sink.flush()).await;
    }
    ReadEnd::Close(_)
    | ReadEnd::Lifetime
    | ReadEnd::Shutdown
    | ReadEnd::Overload
    | ReadEnd::LivePark => {
      // A subscription CLOSED would stop clients from replaying their REQ.
      let (code, reason) = match end {
        ReadEnd::Close(code) => (code, ""),
        ReadEnd::Lifetime => (CloseCode::Away, LIFETIME_REACHED),
        ReadEnd::Shutdown => (CloseCode::Away, SERVER_SHUTTING_DOWN),
        ReadEnd::LivePark => (CloseCode::Away, LIVE_PARK_INTERRUPTED),
        _ => (CloseCode::Away, ""),
      };
      let sent = timeout(
        WORK,
        sink.send(Message::Close(Some(CloseFrame {
          code,
          reason: reason.into(),
        }))),
      )
      .await;
      if matches!(end, ReadEnd::Shutdown) {
        // Counted by outcome: a close that could not be flushed is not a close.
        match sent {
          Ok(Ok(())) => output.server.metrics.ws_shutdown_close_sent.inc(),
          _ => output.server.metrics.ws_shutdown_close_failed.inc(),
        }
      }
    }
  }
}

async fn write_frames(
  mut sink: impl Sink<Message, Error = Error> + Unpin,
  output: Arc<Output>,
  backing: &mut CodecBacking,
) {
  while let Some(frame) = output.next().await {
    let result = match frame.payload {
      Payload::Batch(batch) => write_batch(&mut sink, &output, batch, backing).await,
      Payload::Closed(version, reason) => {
        send_text(
          &mut sink,
          RelayMessage::Closed(version.id.clone(), sensitive(reason)).to_json(),
          |publish| version.handoff(CLOSED, publish),
        )
        .await
      }
      Payload::Wire(message) => send_text(&mut sink, message.to_json(), |publish| publish()).await,
      Payload::Flush(flushed) => {
        let result = timeout(WORK, sink.flush())
          .await
          .is_ok_and(|result| result.is_ok());
        if result {
          let _ = flushed.send(());
        }
        result
      }
    };
    if !result {
      output.slow();
      break;
    }
  }
}

async fn write_batch(
  sink: &mut (impl Sink<Message, Error = Error> + Unpin),
  output: &Output,
  batch: Batch,
  backing: &mut CodecBacking,
) -> bool {
  let version = batch.version;
  let manager = &output.server.generations;
  for admission in batch.admitted {
    if !version.active() {
      return true;
    }
    let mut handled = false;
    for _ in 0..2 {
      let end = deadline();
      let Ok(snapshot) = manager.selected(end) else {
        version.fail(Failure::UNAVAILABLE.message);
        return true;
      };
      let result = encode_event(&output.server, &snapshot, admission, end).await;
      if !version.active() {
        return true;
      }
      if !manager.is_selected(&snapshot) {
        continue;
      }
      let event = match result {
        Ok(Some(event)) => event,
        Ok(None) => {
          handled = true;
          break;
        }
        Err(error) => {
          version.fail(error.message);
          return true;
        }
      };
      let id = serde_json::to_string(&version.id).expect("subid is serializable");
      let bytes = 11 + id.len() + event.json.len();
      if bytes > MAX_PENDING_BYTES {
        version.fail(Failure::LARGE.message);
        return true;
      }
      #[cfg(test)]
      {
        let gate = output.server.before_ws_event_handoff.lock().unwrap().take();
        if let Some(gate) = gate {
          gate.stop().await;
        }
      }
      let Some(growth) = backing.reserve_growth(bytes) else {
        version.fail(VERSION_OUTPUT_LIMIT);
        return true;
      };
      let Some(_reserve) = output.reserve(0, bytes) else {
        return false;
      };
      use std::fmt::Write;
      let mut message = String::with_capacity(bytes);
      write!(&mut message, "[\"EVENT\",{id},{}]", event.json)
        .expect("format EVENT into reserved storage");
      let mut accepted = false;
      if !send_text(sink, message, |publish| {
        version.handoff(ACTIVE, || {
          manager
            .handoff(Some(&snapshot), |_, now| {
              accepted = true;
              if event.expiration.is_none_or(|end| end > now) {
                version.start_frame(|| {
                  // Hold the increase only if the frame reaches the codec.
                  backing.extra.merge(growth);
                  publish()
                })?;
              }
              Ok(())
            })
            .unwrap_or(Ok(()))
        })
      })
      .await
      {
        return false;
      }
      if accepted || !version.active() {
        handled = true;
        break;
      }
    }
    if !handled {
      version.fail(Failure::UNAVAILABLE.message);
      return true;
    }
  }
  if let Some((finish, _pending)) = batch.finish
    && version.active()
  {
    let mut available = false;
    let sent = send_wire(
      sink,
      output,
      RelayMessage::Eose(version.id.clone()),
      |publish| {
        version.handoff(ACTIVE, || {
          manager
            .handoff(None, |_, _| {
              available = true;
              version.start_frame(publish)
            })
            .unwrap_or(Ok(()))
        })
      },
    )
    .await;
    if !available {
      version.fail(Failure::UNAVAILABLE.message);
    }
    if sent
      && available
      && let InitialFinish::Once(_memory) = finish
    {
      #[cfg(test)]
      {
        let gate = output.server.before_once_completion.lock().unwrap().take();
        if let Some(gate) = gate {
          gate.stop().await;
        }
      }
      return send_wire(
        sink,
        output,
        RelayMessage::Closed(version.id.clone(), sensitive(LIVE_OPT_IN_REQUIRED)),
        |publish| {
          version.handoff(ACTIVE, || {
            let sent = version.start_frame(publish);
            // A replacement cannot enter this fence until the handoff finishes.
            let _ = version.status.compare_exchange(
              ACTIVE,
              REPLACED,
              Ordering::AcqRel,
              Ordering::Acquire,
            );
            sent
          })
        },
      )
      .await;
    }
    return sent;
  }
  true
}

type WsResult = std::result::Result<(), Error>;

async fn send_wire(
  sink: &mut (impl Sink<Message, Error = Error> + Unpin),
  output: &Output,
  message: RelayMessage,
  handoff: impl FnOnce(&mut dyn FnMut() -> WsResult) -> WsResult,
) -> bool {
  let wire = message.to_json();
  let Some(_reserve) = output.reserve(0, wire.len()) else {
    return false;
  };
  send_text(sink, wire, handoff).await
}

async fn send_text(
  sink: &mut (impl Sink<Message, Error = Error> + Unpin),
  message: String,
  handoff: impl FnOnce(&mut dyn FnMut() -> WsResult) -> WsResult,
) -> bool {
  timeout(WORK, async {
    poll_fn(|cx| Pin::new(&mut *sink).poll_ready(cx)).await?;
    let mut message = Some(Message::Text(message.into()));
    handoff(&mut || Pin::new(&mut *sink).start_send(message.take().expect("one handoff")))?;
    if message.is_none() {
      sink.flush().await?;
    }
    Ok::<(), Error>(())
  })
  .await
  .is_ok_and(|result| result.is_ok())
}

struct ReadDeadline<T> {
  inner: T,
  timer: Option<Pin<Box<Sleep>>>,
  framing: Framing,
}

impl<T> ReadDeadline<T> {
  fn new(inner: T) -> Self {
    Self {
      inner,
      timer: None,
      framing: Framing::default(),
    }
  }
}

/// Tracks transport progress for the deadline only. Tungstenite verifies the
/// protocol and decodes the same bytes.
#[derive(Default)]
struct Framing {
  header: [u8; 14],
  header_len: usize,
  remaining: Option<u64>,
  fragmented: bool,
}

impl Framing {
  fn receive(&mut self, mut input: &[u8], timer: &mut Option<Pin<Box<Sleep>>>) {
    while !input.is_empty() {
      timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(WORK)));
      if self.remaining.is_none() {
        self.header[self.header_len] = input[0];
        self.header_len += 1;
        input = &input[1..];
        if self.header_len < 2 {
          continue;
        }
        let code = self.header[1] & 0x7f;
        let extra = match code {
          126 => 2,
          127 => 8,
          _ => 0,
        };
        let mask = if self.header[1] & 0x80 == 0 { 0 } else { 4 };
        if self.header_len < 2 + extra + mask {
          continue;
        }
        let length = match code {
          126 => u64::from(u16::from_be_bytes(self.header[2..4].try_into().unwrap())),
          127 => u64::from_be_bytes(self.header[2..10].try_into().unwrap()),
          n => u64::from(n),
        };
        self.remaining = Some(length);
      }
      let remaining = self.remaining.as_mut().unwrap();
      let read = (*remaining).min(input.len() as u64) as usize;
      *remaining -= read as u64;
      input = &input[read..];
      if *remaining == 0 {
        if self.header[0] & 0x08 == 0 {
          self.fragmented = self.header[0] & 0x80 == 0;
        }
        if !self.fragmented {
          *timer = None;
        }
        self.header_len = 0;
        self.remaining = None;
      }
    }
  }
}

impl<T: AsyncRead + Unpin> AsyncRead for ReadDeadline<T> {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<std::io::Result<()>> {
    let before = buf.filled().len();
    if self
      .timer
      .as_mut()
      .is_some_and(|timer| timer.as_mut().poll(cx).is_ready())
    {
      return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
    }
    let result = Pin::new(&mut self.inner).poll_read(cx, buf);
    if buf.filled().len() > before {
      let ReadDeadline { framing, timer, .. } = &mut *self;
      framing.receive(&buf.filled()[before..], timer);
    }
    result
  }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ReadDeadline<T> {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<std::io::Result<usize>> {
    Pin::new(&mut self.inner).poll_write(cx, buf)
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.inner).poll_flush(cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.inner).poll_shutdown(cx)
  }
}

#[cfg(test)]
mod limits_tests {
  use super::*;

  fn test_version() -> Version {
    Version {
      number: 1,
      id: sensitive("test"),
      status: AtomicU8::new(ACTIVE),
      output: Weak::new(),
      subscription: Mutex::default(),
      credit: Mutex::default(),
      queued_bytes: AtomicUsize::new(0),
      task: Mutex::default(),
      sending: Mutex::default(),
    }
  }

  #[test]
  fn s3r_live_park_expiry_and_frame_start_share_one_fence() {
    let expiry_wins = test_version();
    assert!(expiry_wins.claim_park_expiry());
    expiry_wins
      .start_frame(|| panic!("retired version began a frame"))
      .unwrap();

    let writer_wins = test_version();
    let mut handed_off = 0;
    writer_wins
      .start_frame(|| {
        assert!(writer_wins.claim_park_expiry());
        handed_off += 1;
        Ok(())
      })
      .unwrap();
    assert_eq!(handed_off, 1);
    assert!(!writer_wins.active());
    assert!(!writer_wins.claim_park_expiry());
    writer_wins
      .start_frame(|| panic!("second frame after retiring"))
      .unwrap();
  }

  #[tokio::test]
  async fn s3r_live_park_close_jitter_is_anchored_to_earliest_expiry() {
    let first = Instant::now() - Duration::from_secs(6);
    let close = ParkClose {
      delay: Duration::from_secs(5),
      deadline: watch::channel(None).0,
    };
    close.schedule(first + Duration::from_secs(2));
    close.schedule(first);
    close.schedule(first + Duration::from_secs(3));
    assert_eq!(
      *close.deadline.borrow(),
      Some(first + Duration::from_secs(5))
    );
    timeout(Duration::from_millis(100), close.wait())
      .await
      .unwrap();
  }

  #[tokio::test]
  async fn s3r_live_replacement_credit_deadline_is_not_renewed() {
    let directory = tempfile::tempdir().unwrap();
    let server = crate::test_fixture::test_server(directory.path());
    let connection = Arc::new(Semaphore::new(1));
    let slot = LiveSlot {
      _global: server
        .limits
        .subscription_slot("192.0.2.1".parse().unwrap())
        .unwrap(),
      _connection: Arc::clone(&connection).try_acquire_owned().unwrap(),
    };
    let expires = Instant::now() + Duration::from_millis(50);
    let credit = LiveCredit::new(slot, Weak::new(), expires);
    let mut next = test_version();
    *next.credit.get_mut().unwrap() = Some(credit);
    let continued = next.cancel(&server.live, true).unwrap();
    assert_eq!(continued.expires, expires);
    assert_eq!(connection.available_permits(), 0);
    tokio::time::sleep_until((expires + Duration::from_millis(25)).into()).await;
    assert!(continued.take().is_none());
    assert_eq!(connection.available_permits(), 1);

    let retired = test_version();
    *retired.subscription.lock().unwrap() = Some(LiveSlot {
      _global: server
        .limits
        .subscription_slot("192.0.2.1".parse().unwrap())
        .unwrap(),
      _connection: Arc::clone(&connection).try_acquire_owned().unwrap(),
    });
    assert!(retired.claim_park_expiry());
    assert!(retired.cancel(&server.live, true).is_none());
    retired.finish_park_expiry();
    assert_eq!(connection.available_permits(), 1);
  }

  #[test]
  fn lifetime_spread_stays_within_the_configured_cap() {
    assert_eq!(lifetime_for_sample(3600, 0), Duration::from_secs(3600));
    assert_eq!(
      lifetime_for_sample(3600, 1 << 63),
      Duration::from_secs(3420)
    );
    assert_eq!(
      lifetime_for_sample(3600, u64::MAX),
      Duration::from_secs(3240)
    );
    assert_eq!(lifetime_for_sample(1, u64::MAX), Duration::from_millis(900));
  }

  #[test]
  fn limits_control_queue_is_bounded() {
    let root = tempfile::tempdir().unwrap();
    let server = crate::test_fixture::test_server(root.path());
    let (shutdown, stopped) = watch::channel(false);
    let output = Output {
      park_close: Arc::new(ParkClose {
        delay: Duration::ZERO,
        deadline: watch::channel(None).0,
      }),
      server,
      queue: Mutex::default(),
      expiring: AtomicBool::new(false),
      changed: Notify::new(),
      shutdown,
      local: Arc::new(Local {
        controls: AtomicUsize::new(0),
        frames: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
      }),
    };
    for id in 0..MAX_CONTROL_FRAMES {
      output.closed(sensitive(&id.to_string()), "error: subscription limit");
    }
    assert!(!*stopped.borrow());
    output.closed(sensitive("over"), "error: subscription limit");
    assert!(*stopped.borrow());
    assert_eq!(output.queue.lock().unwrap().len(), MAX_CONTROL_FRAMES);
    output.expire();
    assert_eq!(output.local.controls.load(Ordering::Acquire), 0);
  }
}
