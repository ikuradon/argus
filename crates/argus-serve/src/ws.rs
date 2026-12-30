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

use crate::relay::Claim;
use crate::{
  Failure, Result, Server,
  input::preflight,
  live::{FilterQuery, LiveHub, QuerySet},
  resources::{
    CommandRate, Connection, INITIAL_CAPACITY, INITIAL_REQUESTS_PER_WS, INITIAL_WAIT_EXCEEDED,
    INITIAL_WORKER_UNHEALTHY, InitialRequest, Limits, SubscriptionMemory, SubscriptionSlot,
    WS_CODEC_BASE_BYTES,
  },
  search::{Admission, PerAuthor, QueryPath, QueryWorkScope},
  view::WORK,
};

const ACTIVE: u8 = 0;
const CLOSED: u8 = 1;
const REPLACED: u8 = 2;
const PARK_EXPIRED: u8 = 3;
const FRAME_STARTED: u8 = 0x80;
const MAX_FRAMES: usize = 256;
const MAX_TAG_VALUE_BYTES: usize = 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// A connection that holds a live subscription only receives: after this long without a frame
/// from the client it gets a Ping, which every browser answers, so it is not closed as idle.
/// Connections without a live subscription still close after `IDLE_TIMEOUT`.
const LIVE_PING_AFTER: Duration = Duration::from_secs(120);
const INITIAL_WAIT: Duration = Duration::from_secs(10);
/// The completion of a search that does not stay open after EOSE: relevance order or an
/// `offset:` page. Not an error: the search answered in full.
const ONCE_ORDER: &str = "live updates only in newest order without offset:";
/// The completion of a search by reaction counts.
const ONCE_REACTIONS: &str = "live updates only without reaction counts";
/// The completion of a `mode:semantic|hybrid` search: semantic results are not delivered live.
const ONCE_SEMANTIC: &str = "live updates only in keyword mode";
/// `similar:` (grammar 6) is a ranking, answered once.
const ONCE_SIMILAR: &str = "live updates only without similar:";
/// The completion of a REQ that no post can start to match any more: every filter has an `until` in
/// the past, in its text or beside it (an older page), or a range that is always empty. Also the
/// end of a live one when that moment has passed.
pub(crate) const ONCE_ENDED: &str = "live updates only without an until in the past";
/// A newest-order search answered in full that could not stay open (no live slot, or the index
/// behind). Not an error either: the client may search again later for new posts.
const LIVE_UNAVAILABLE_GLOBAL: &str = "live updates unavailable: subscription limit";
const LIVE_UNAVAILABLE_IP: &str = "live updates unavailable: client subscription limit";
const LIVE_UNAVAILABLE_CONNECTION: &str = "live updates unavailable: connection subscription limit";
/// A newest-order search with a word prefix while the live prefixes are at their cap (grammar 6).
const LIVE_UNAVAILABLE_PREFIX: &str = "live updates unavailable: prefix limit";
/// A newest-order search with a relative `until:` (or `-since:`) while the server has its fill of
/// different ones.
const LIVE_UNAVAILABLE_SLIDING: &str = "live updates unavailable: sliding range limit";
const LIVE_UNAVAILABLE_BEHIND: &str = "live updates unavailable: search index behind";
const LIVE_PARK_INTERRUPTED: &str = "live delivery interrupted; please reconnect";
const LIFETIME_REACHED: &str = "connection lifetime reached";
const SERVER_SHUTTING_DOWN: &str = "server shutting down";
pub(crate) const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
const MAX_VERSION_QUEUE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONTROL_FRAMES: usize = 8;
const MAX_CONTROL_BYTES: usize = 1024;
// Header, one owed Pong (the reader pauses until it is flushed), and a terminal frame.
const CODEC_FRAME_OVERHEAD: usize = 1024;
pub(crate) const VERSION_OUTPUT_LIMIT: &str = "error: subscription output limit";
const SEARCH_REQUIRED: &str = "unsupported: search required";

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

  /// End a live subscription that is over: `CLOSED` with `reason` after everything queued for it.
  /// The hub has removed it.
  pub fn complete(self: &Arc<Self>, reason: &'static str) {
    self.release();
    if let Some(output) = self.output.upgrade() {
      output.queue(Payload::Complete(Arc::clone(self), reason), 1);
    }
  }

  /// Hands on the `CLOSED` of a subscription that ended as it should.
  fn handoff_completion(&self, publish: impl FnOnce() -> WsResult) -> WsResult {
    self.handoff(ACTIVE, || {
      let sent = self.start_frame(publish);
      // A replacement cannot enter this fence until the handoff finishes.
      let _ = self
        .status
        .compare_exchange(ACTIVE, REPLACED, Ordering::AcqRel, Ordering::Acquire);
      sent
    })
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
  ) -> Result<SearchIntent> {
    let _sending = self.sending.lock().unwrap();
    let credit = self.credit.lock().unwrap().take();
    if !self.active() {
      return Err(Failure::UNAVAILABLE);
    }
    if intent != SearchIntent::Live {
      return Ok(intent);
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
        // Live slots full: the search is still answered, once, and ends with a CLOSED saying why
        // no new posts follow. The refusal is still counted (the capacity alert reads it).
        let degrade = |code: &'static str, reason: &'static str| {
          output.server.metrics.rejected(code);
          Ok(SearchIntent::Once(reason))
        };
        let global = match output.server.limits.subscription_slot(ip) {
          Ok(global) => global,
          Err(error) if error.code == "subscription_limit_global" => {
            return degrade(error.code, LIVE_UNAVAILABLE_GLOBAL);
          }
          Err(error) if error.code == "subscription_limit_ip" => {
            return degrade(error.code, LIVE_UNAVAILABLE_IP);
          }
          Err(error) => return Err(error),
        };
        let Ok(connection) = connection.try_acquire_owned() else {
          return degrade("subscription_limit_connection", LIVE_UNAVAILABLE_CONNECTION);
        };
        LiveSlot {
          _global: global,
          _connection: connection,
        }
      }
    };
    *self.subscription.lock().unwrap() = Some(slot);
    output.server.metrics.subscriptions.inc();
    Ok(SearchIntent::Live)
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
  /// Answered once, then `CLOSED` with this reason.
  Once(&'static str),
  Live,
}

enum InitialFinish {
  Once(SubscriptionMemory, &'static str),
  KeepLive,
}

struct Batch {
  version: Arc<Version>,
  admitted: Vec<Admission>,
  finish: Option<(InitialFinish, Arc<InitialRequest>)>,
}

enum Payload {
  Wire(RelayMessage),
  /// A frame from the upstream relay (or Argus's answer about it), sent as it is unless its
  /// upstream subscription was closed or replaced meanwhile.
  Raw(String, Option<Arc<crate::relay::Ticket>>),
  Closed(Arc<Version>, &'static str),
  /// The `CLOSED` of a live subscription that is over ([`Version::complete`]).
  Complete(Arc<Version>, &'static str),
  Batch(Batch),
  Flush(oneshot::Sender<()>),
  Ping,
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
  /// Bytes of frames from the upstream relay (part of `bytes`), up to the relay allowance.
  relayed: AtomicUsize,
}

struct Reservation {
  local: Arc<Local>,
  control: bool,
  frames: usize,
  bytes: usize,
  relayed: usize,
  _global: Option<OwnedSemaphorePermit>,
}

impl Drop for Reservation {
  fn drop(&mut self) {
    if self.control {
      self.local.controls.fetch_sub(1, Ordering::AcqRel);
    } else {
      self.local.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
      self.local.frames.fetch_sub(self.frames, Ordering::AcqRel);
      self.local.relayed.fetch_sub(self.relayed, Ordering::AcqRel);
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

pub(crate) struct Output {
  queue: Mutex<VecDeque<Box<Queued>>>,
  expiring: AtomicBool,
  changed: Notify,
  /// Woken after each frame the writer has handed on (room in the output budget).
  pub(crate) drained: Notify,
  /// The established upstream relay connection of this client ended: the client connection is
  /// closed so that the client reconnects and subscribes (and authenticates) again, as with a
  /// relay of its own.
  pub(crate) relay_lost: Notify,
  pub(crate) shutdown: watch::Sender<bool>,
  park_close: Arc<ParkClose>,
  local: Arc<Local>,
  pub(crate) server: Arc<Server>,
}

impl Output {
  /// Queues a frame from the upstream relay: `Ok(true)` queued, `Ok(false)` the connection is
  /// closing (dropped), `Err` with the frame back while the output is full. Relayed frames take
  /// only this connection's own allowance (one largest upstream message), never the budget
  /// searches of other connections share: a client that reads them slowly only slows its own
  /// relay link.
  pub(crate) fn try_relayed(
    &self,
    text: String,
    ticket: Option<Arc<crate::relay::Ticket>>,
  ) -> std::result::Result<bool, String> {
    if *self.shutdown.borrow() {
      return Ok(false);
    }
    let mut queue = self.queue.lock().unwrap();
    if self.expiring.load(Ordering::Acquire) {
      return Ok(false);
    }
    let bytes = text.len() + std::mem::size_of::<Queued>();
    if bytes > self.relayed_pending() {
      // cannot happen (one upstream message and an id); never leave a dead upstream link behind
      self.slow();
      return Ok(false);
    }
    let Some(reserve) = self.reserve_relayed(bytes) else {
      return Err(text);
    };
    queue.push_back(Box::new(Queued {
      payload: Payload::Raw(text, ticket),
      _reserve: reserve,
      _version: None,
    }));
    self.changed.notify_one();
    Ok(true)
  }

  /// Queues Argus's own answer to a relayed message (a refusal) like its other answers; a full
  /// output drops the client as slow.
  pub(crate) fn relayed(&self, text: String) {
    self.queue(Payload::Raw(text, None), 1);
  }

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
      Payload::Complete(version, _) if !version.active() => return Enqueue::Stale,
      _ => None,
    };
    let control = matches!(
      payload,
      Payload::Closed(_, _) | Payload::Wire(RelayMessage::Closed(_, _))
    );
    let bytes = match &payload {
      // The events' JSON is shared by every subscription that gets them (one `Arc` per event of a
      // search page or live step) and bounded by the frame limit; each EVENT reserves its own
      // bytes when it is written.
      Payload::Batch(batch) => batch.admitted.capacity() * std::mem::size_of::<Admission>(),
      Payload::Wire(message) => message.to_json().len(),
      Payload::Raw(text, _) => text.len(),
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
      control: true,
      frames: 0,
      bytes: 0,
      relayed: 0,
      _global: None,
    })
  }

  fn discard(&self, id: u64) {
    self
      .queue
      .lock()
      .unwrap()
      .retain(|frame| match &frame.payload {
        Payload::Batch(batch) => batch.version.number != id,
        Payload::Closed(version, _) | Payload::Complete(version, _) => version.number != id,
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
    self.reserve_local(frames, bytes, 0, Some(permit))
  }

  fn relayed_pending(&self) -> usize {
    self
      .server
      .upstream
      .as_ref()
      .map_or(0, |upstream| upstream.relayed_pending())
  }

  /// One frame from the upstream relay: this connection's relay allowance instead of the shared
  /// output budget (at most `upstream_max_connections` connections hold one each).
  fn reserve_relayed(&self, bytes: usize) -> Option<Reservation> {
    increment(&self.local.relayed, bytes, self.relayed_pending())?;
    let reserve = self.reserve_local(1, bytes, bytes, None);
    if reserve.is_none() {
      self.local.relayed.fetch_sub(bytes, Ordering::AcqRel);
    }
    reserve
  }

  fn reserve_local(
    &self,
    frames: usize,
    bytes: usize,
    relayed: usize,
    global: Option<OwnedSemaphorePermit>,
  ) -> Option<Reservation> {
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
      control: false,
      frames,
      bytes,
      relayed,
      _global: global,
    })
  }

  pub(crate) fn slow(&self) {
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

  /// NIP-50 has no warning of its own: words of a REQ or COUNT that look like operators of
  /// unknown keys (add-ons C) are named in one NOTICE before its answer, at most four keys.
  fn unknown_operators<'a>(&self, queries: impl IntoIterator<Item = &'a argus_query::ParsedQuery>) {
    if let Some(text) = unknown_operator_notice(queries) {
      self.queue(Payload::Wire(RelayMessage::Notice(sensitive(&text))), 1);
    }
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
  /// Growth for frames from the upstream relay, from the relay's own pool.
  relayed: Option<OwnedSemaphorePermit>,
}

/// The codec memory beyond its base that one frame of `frame_bytes` may need.
pub(crate) fn codec_growth(frame_bytes: usize) -> usize {
  // Tungstenite reserves frame.len() at once. If the Vec grows, its previous capacity was smaller
  // than the required length, so twice that length covers doubling as well as an already pending
  // control.
  (2 * (frame_bytes + CODEC_FRAME_OVERHEAD)).saturating_sub(WS_CODEC_BASE_BYTES)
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
      relayed: None,
    })
  }

  fn held(&self) -> usize {
    self.extra.num_permits() + self.relayed.as_ref().map_or(0, |p| p.num_permits())
  }

  /// The growth a frame needs beyond what the codec holds, from `pool`.
  fn reserve_growth_in(
    &self,
    pool: &Arc<Semaphore>,
    frame_bytes: usize,
  ) -> Option<OwnedSemaphorePermit> {
    let additional = codec_growth(frame_bytes).saturating_sub(self.held());
    Arc::clone(pool)
      .try_acquire_many_owned(u32::try_from(additional).ok()?)
      .ok()
  }

  fn reserve_growth(&self, frame_bytes: usize) -> Option<OwnedSemaphorePermit> {
    self.reserve_growth_in(self.extra.semaphore(), frame_bytes)
  }

  /// Keeps growth taken for a relayed frame (from the relay's pool).
  fn merge_relayed(&mut self, growth: OwnedSemaphorePermit) {
    match &mut self.relayed {
      Some(held) => held.merge(growth),
      None => self.relayed = Some(growth),
    }
  }
}

/// `warning: unknown_operator colour:, form: (did you mean from:?) are searched as words`.
fn unknown_operator_notice<'a>(
  queries: impl IntoIterator<Item = &'a argus_query::ParsedQuery>,
) -> Option<String> {
  const MAX_KEYS: usize = 4;
  let mut keys = Vec::new();
  let mut more = false;
  for unknown in queries
    .into_iter()
    .flat_map(|query| &query.unknown_operators)
  {
    let key = match (unknown.suggestion, unknown.planned) {
      (Some(suggestion), _) => format!("{}: (did you mean {suggestion}:?)", unknown.key),
      (None, true) => format!("{}: (not supported yet)", unknown.key),
      (None, false) => format!("{}:", unknown.key),
    };
    if keys.contains(&key) {
      continue;
    }
    if keys.len() == MAX_KEYS {
      more = true;
      break;
    }
    keys.push(key);
  }
  if keys.is_empty() {
    return None;
  }
  let verb = if keys.len() == 1 && !more {
    "is"
  } else {
    "are"
  };
  let more = if more { ", ..." } else { "" };
  Some(format!(
    "warning: {} {}{more} {verb} searched as words",
    argus_query::UNKNOWN_OPERATOR,
    keys.join(", ")
  ))
}

fn sensitive(value: &str) -> Sensitive<String> {
  Sensitive::new(value.into())
}

struct Session {
  output: Arc<Output>,
  versions: HashMap<String, Arc<Version>>,
  /// NIP-45 COUNTs being answered, by id (a COUNT again with the same id replaces it).
  counts: HashMap<String, tokio::task::AbortHandle>,
  initial: Arc<Semaphore>,
  initial_pending: Arc<Semaphore>,
  live_slots: Arc<Semaphore>,
  rate: CommandRate,
  connection: Connection,
  /// The entrance's upstream side (`upstream_url`), else Argus is read-only.
  relay: Option<crate::relay::Relay>,
}

impl Drop for Session {
  fn drop(&mut self) {
    for version in self.versions.values() {
      version.cancel(&self.output.server.live, false);
    }
    for count in self.counts.values() {
      count.abort();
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

  fn id_valid(&self, id: &str) -> bool {
    let max = self.output.server.limits.config.max_subid_length;
    !id.is_empty() && id.chars().count() <= max && !id.chars().any(char::is_control)
  }

  /// With an upstream relay: what is not a search goes there. True when the message is handled.
  fn route(&mut self, wire: &str) -> bool {
    use crate::relay::{Kind, MIXED, Route};
    if self.relay.is_none() {
      return false;
    }
    match crate::relay::classify(wire) {
      Route::Local => false,
      Route::Close(id) => {
        // a search of the id (if any) is closed by the search path after this
        if self.id_valid(&id)
          && let Some(relay) = self.relay.as_mut()
        {
          relay.release(&id, &[Claim::Req, Claim::Count]);
        }
        false
      }
      Route::Mixed(id, claim) => {
        if self.id_valid(&id) {
          // refused, and like any REQ (COUNT) it ends the REQ (COUNT) of the id on either side
          match claim {
            Claim::Req => self.remove(&id),
            Claim::Count => {
              if let Some(count) = self.counts.remove(&id) {
                count.abort();
              }
            }
          }
          if let Some(relay) = self.relay.as_mut() {
            relay.release(&id, &[claim]);
          }
          self.output.server.metrics.relay_rejected("mixed");
          self.output.closed(sensitive(&id), MIXED);
        } else {
          self.output.malformed();
        }
        true
      }
      Route::Relay(message) => {
        if message.kind.id().is_some_and(|id| !self.id_valid(id)) {
          self.output.malformed();
          return true;
        }
        // the id leaves Argus's side: a search of that id is replaced (as a REQ replaces one)
        match &message.kind {
          Kind::Req(id) => self.remove(id),
          Kind::Count(id) => {
            if let Some(count) = self.counts.remove(id) {
              count.abort();
            }
          }
          _ => {}
        }
        let output = Arc::clone(&self.output);
        if let Some(relay) = self.relay.as_mut() {
          relay.send(&output, message);
        }
        true
      }
    }
  }

  fn message(&mut self, wire: &str, received: Instant) {
    if self.route(wire) {
      return;
    }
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
        if let Some(relay) = self.relay.as_mut() {
          relay.release(id.expose(), &[Claim::Req]);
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
      ClientMessage::Count(id, filters) => {
        if !filters.iter().all(wire_tags_valid) {
          self.output.malformed();
          return;
        }
        if let Some(relay) = self.relay.as_mut() {
          relay.release(id.expose(), &[Claim::Count]);
        }
        self.count(id, filters, received);
      }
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

  /// NIP-45 COUNT of search filters, answered once with an approximate count. It is admitted like
  /// an initial search (request rate, the connection's and the server's initial capacity) and
  /// holds no subscription.
  fn count(&mut self, id: Sensitive<String>, filters: Vec<Filter>, received: Instant) {
    let output = Arc::clone(&self.output);
    let server = &output.server;
    let cfg = &server.limits.config;
    let ip = self.connection.ip();
    let admit = || {
      wire_list_size(&filters)
        .filter(|_| filters.len() <= cfg.max_filters)
        .ok_or(Failure::new(400, "filter_limit", "invalid: filter limit"))?;
      if filters.iter().any(|filter| filter.search.is_none()) {
        return Err(COUNT_SEARCH_REQUIRED);
      }
      let connection = Arc::clone(&self.initial_pending)
        .try_acquire_owned()
        .map_err(|_| INITIAL_CAPACITY)?;
      server.limits.initial_request(ip, connection)
    };
    let pending = match admit() {
      Ok(pending) => pending,
      Err(error) => {
        if error.code != COUNT_SEARCH_REQUIRED.code {
          server.metrics.rejected(error.code);
        }
        output.closed(id, error.message);
        return;
      }
    };
    if let Some(old) = self.counts.remove(id.expose()) {
      old.abort();
    }
    self.counts.retain(|_, task| !task.is_finished());
    let key = id.expose().clone();
    let initial = Arc::clone(&self.initial);
    let shape = crate::heavy::ShapeSlot::default();
    let task = tokio::spawn(async move {
      // the initial-request charge is held until the answer is queued, as a REQ holds it to EOSE
      let _pending = pending;
      let result = async {
        let limits = &output.server.limits;
        let admission_end = received + INITIAL_WAIT;
        limits.wait_request(ip, admission_end).await?;
        let slots = tokio::time::timeout_at(admission_end.into(), async {
          let connection = initial.acquire_owned().await.map_err(|_| Failure::BUSY)?;
          let global = Arc::clone(&limits.ws_initial_queries)
            .acquire_owned()
            .await
            .map_err(|_| Failure::BUSY)?;
          Ok::<_, Failure>((connection, global))
        })
        .await
        .map_err(|_| INITIAL_WAIT_EXCEEDED)??;
        count_search(&output, filters, admission_end, slots, Arc::clone(&shape)).await
      }
      .await;
      output.server.metrics.finish_search(
        "count",
        &shape.lock().unwrap(),
        received.elapsed(),
        result
          .as_ref()
          .err()
          .map(|failure| (failure.status, failure.code)),
      );
      match result {
        Ok(count) => {
          output.queue(
            Payload::Wire(RelayMessage::Count(
              id,
              argus_nostr::Count {
                count,
                approximate: Some(true),
                limited: None,
              },
            )),
            1,
          );
        }
        Err(error) => output.closed(id, error.message),
      }
    });
    self.counts.insert(key, task.abort_handle());
  }

  fn remove(&mut self, id: &str) {
    if let Some(old) = self.versions.remove(id) {
      old.cancel(&self.output.server.live, false);
    }
    // a CLOSE also withdraws an unanswered COUNT of that id (it then gets no answer)
    if let Some(count) = self.counts.remove(id) {
      count.abort();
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
    let shape = crate::heavy::ShapeSlot::default();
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
          shape: Arc::clone(&shape),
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
            InitialPlan::Once(memory, reason) => (InitialFinish::Once(memory, reason), None),
          };
          let frames = if matches!(finish, InitialFinish::Once(..)) {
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
                  .register(&request, queries, outcome.position, &outcome.store);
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
      output.server.metrics.finish_search(
        "req",
        &shape.lock().unwrap(),
        received.elapsed(),
        result
          .as_ref()
          .err()
          .map(|failure| (failure.status, failure.code)),
      );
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

pub(crate) fn wire_tags_valid(filter: &Filter) -> bool {
  filter.tags().all(|(name, values)| {
    values.iter().all(|value| {
      value.len() <= MAX_TAG_VALUE_BYTES
        && (!matches!(name, "e" | "p") || value.parse::<EventId>().is_ok())
    })
  })
}

pub(crate) fn wire_list_size(filters: &[Filter]) -> Option<usize> {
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

/// Distinct NIP-05 identifiers over all filters of a REQ or COUNT.
const MAX_REQUEST_NIP05: usize = 4;
const TOO_MANY_NIP05: Failure = Failure::new(400, "too_many_nip05", "invalid: NIP-05 limit");

const COUNT_SEARCH_REQUIRED: Failure = Failure::new(
  422,
  "count_search_required",
  "unsupported: COUNT needs search",
);

/// Counts what `filters` match: OpenSearch `_count` of the translated queries, bounded to P.
/// Expired events and events outside the NIP-01 conditions OpenSearch cannot check may be
/// counted.
async fn count_search(
  output: &Output,
  filters: Vec<Filter>,
  admission_end: Instant,
  slots: (OwnedSemaphorePermit, OwnedSemaphorePermit),
  shape: crate::heavy::ShapeSlot,
) -> Result<u64> {
  use crate::os::within;

  let server = &output.server;
  let (mut parsed, end) = server
    .limits
    .background_queries
    .run_initial(admission_end, None, move |budget| {
      let mut parsed = Vec::with_capacity(filters.len());
      for filter in filters {
        budget.check()?;
        let query = argus_query::parse(filter.search.as_ref().ok_or(Failure::INVALID)?.expose())?;
        shape.lock().unwrap().add(&query);
        if query.similar.is_some() {
          return Err(crate::semantic::SIMILAR_UNSUPPORTED);
        }
        parsed.push((query, filter));
      }
      Ok(parsed)
    })
    .await?;
  crate::feeds::expand(
    server,
    parsed.iter_mut().map(|(query, _)| query),
    false,
    end,
  )
  .await?;
  let mut ids = BTreeSet::new();
  for (query, _) in &mut parsed {
    // Similarity has no count: a semantic search has at most K results by construction.
    if crate::semantic::mode(query) != argus_query::Mode::Keyword {
      return Err(crate::semantic::UNSUPPORTED_MODE);
    }
    query.expand_synonyms();
    ids.extend(query.nip05.iter().cloned());
  }
  if ids.len() > MAX_REQUEST_NIP05 {
    return Err(TOO_MANY_NIP05);
  }
  output.unknown_operators(parsed.iter().map(|(query, _)| query));
  let keys = tokio::time::timeout_at(end.into(), server.resolver.keys(ids))
    .await
    .map_err(|_| Failure::EXPENSIVE)??;
  let _slots = slots;
  let os = &server.os;
  let view = server.views.selected()?;
  let now = server.views.now();
  let position = view.max_seq;
  drop(view);
  // `is:bot` (cheap checks first): over all filters, and the list loaded
  server
    .views
    .require_operators(parsed.iter().map(|(query, _)| query))?;
  server.bots.require(parsed.iter().map(|(query, _)| query))?;
  let following = server
    .follows
    .resolve(
      server,
      parsed.iter().map(|(query, _)| query),
      &keys,
      now,
      end,
    )
    .await?
    .following;
  let context = argus_os::Context {
    now,
    keys: &keys,
    following: &following,
    bots: &server.bots.bots,
    similar: None,
  };
  let mut translations = Vec::with_capacity(parsed.len());
  for (query, wire) in &parsed {
    let translation =
      argus_os::translate(query, &pushed(wire), &context, Some(position)).map_err(invalid)?;
    within(end, os.check_leaves(&translation.leaves)).await??;
    translations.push(translation);
  }
  within(end, async {
    os.count(&translations)
      .await
      .map_err(|error| os.os_failure(&error))
  })
  .await?
}

/// The NIP-01 conditions of `wire` that OpenSearch checks (all but `search` and `limit`).
fn pushed(wire: &Filter) -> Filter {
  let mut pushed = wire.clone();
  pushed.search = None;
  pushed.limit = None;
  pushed
}

fn invalid(error: argus_os::TranslateError) -> Failure {
  let argus_os::TranslateError::Invalid { span } = error;
  match span {
    Some(span) => Failure::INVALID.at(span),
    None => Failure::INVALID,
  }
}

/// Results to skip and to return for one filter: `limit` (capped by `max_limit`) shrinks so that
/// `offset:` pages never reach past [`argus_query::MAX_DEPTH`] results.
fn page_of(
  query: &argus_query::ParsedQuery,
  wire: &Filter,
  options: &argus_proto::ServeConfig,
) -> (usize, usize) {
  let offset = usize::from(query.offset.unwrap_or_default());
  let limit = wire
    .limit
    .unwrap_or(options.default_limit)
    .min(options.max_limit)
    .min(usize::from(argus_query::MAX_DEPTH) - offset);
  (offset, limit)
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
  /// The shape of the REQ's queries (heavy-query monitoring), left here as they are parsed.
  shape: crate::heavy::ShapeSlot,
}

enum InitialPlan {
  Live(Arc<QuerySet>),
  Once(SubscriptionMemory, &'static str),
}

struct InitialOutcome {
  plan: InitialPlan,
  results: Vec<Admission>,
  position: u64,
  /// The store `position` belongs to.
  store: String,
  end: Instant,
}

/// The initial search of a REQ: each filter is searched with its NIP-01 conditions pushed down
/// and bounded to P, every hit is checked (expiry, the conditions), and a live REQ registers its
/// text leaves in the percolator before EOSE and continues from P.
async fn initial_search(request: InitialSearch<'_>) -> Result<InitialOutcome> {
  use crate::os::{INDEX_BEHIND, MAX_EXTRA_PAGES, admit, page_size, select, within};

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
    shape,
  } = request;
  let server = &output.server;
  let parsing_pending = Arc::clone(pending);
  let metrics = Arc::clone(&server.metrics);
  let now = server.views.now();
  #[cfg(test)]
  let test_server = Arc::clone(server);
  let ((mut parsed, _slots, mut memory), end) = server
    .limits
    .background_queries
    .run_initial(admission_end, None, move |budget| {
      let _pending = parsing_pending;
      metrics
        .initial_wait
        .observe(received.elapsed().as_secs_f64());
      let _work = QueryWorkScope::enter(&metrics, QueryPath::Registration);
      #[cfg(test)]
      {
        let gate = test_server.initial_worker_gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
          gate.stop();
        }
      }
      let mut parsed = Vec::with_capacity(filters.len());
      for filter in filters {
        budget.check()?;
        let query = argus_query::parse(filter.search.as_ref().ok_or(Failure::INVALID)?.expose())?;
        shape.lock().unwrap().add(&query);
        parsed.push((query, filter));
      }
      Ok((parsed, slots, memory))
    })
    .await?;
  crate::feeds::expand(
    server,
    parsed.iter_mut().map(|(query, _)| query),
    false,
    end,
  )
  .await?;
  let mut ids = BTreeSet::new();
  // A search in newest order stays open after EOSE; one filter in relevance order or with an
  // `offset:` page makes the whole REQ a one-time search. So does a REQ that no post can start to
  // match any more (`until` in the past, in the text or beside it): an older page (a backdated
  // post indexed later is not delivered). `live:` is accepted and ignored.
  let mut intent = SearchIntent::Live;
  let mut edges = BTreeSet::new();
  let mut live_end = Some(0);
  for (query, filter) in &mut parsed {
    query.expand_synonyms();
    if crate::semantic::mode(query) != argus_query::Mode::Keyword {
      intent = SearchIntent::Once(ONCE_SEMANTIC);
    } else if query.similar.is_some() {
      // grammar 6: a ranking of posts like one, never live
      intent = SearchIntent::Once(ONCE_SIMILAR);
    } else if intent == SearchIntent::Live
      && (query
        .sort
        .is_some_and(|sort| sort != argus_query::Sort::Newest)
        || query.offset.unwrap_or_default() > 0)
    {
      intent = SearchIntent::Once(ONCE_ORDER);
    } else if intent == SearchIntent::Live && query.ast.counts_reactions() {
      // A post reaches a count long after it is published.
      intent = SearchIntent::Once(ONCE_REACTIONS);
    }
    let window = argus_os::window::Window::new(query, filter);
    edges.extend(window.edges);
    live_end = live_end.zip(window.end).map(|(a, b): (u64, u64)| a.max(b));
    ids.extend(query.nip05.iter().cloned());
  }
  if ids.len() > MAX_REQUEST_NIP05 {
    return Err(TOO_MANY_NIP05);
  }
  if intent == SearchIntent::Live && live_end.is_some_and(|end| end < now) {
    intent = SearchIntent::Once(ONCE_ENDED);
  }
  output.unknown_operators(parsed.iter().map(|(query, _)| query));
  // Refused before the live slot is taken: semantic search off, or the index without vectors.
  let semantic = if parsed
    .iter()
    .any(|(query, _)| crate::semantic::mode_for(server, query) != argus_query::Mode::Keyword)
  {
    Some(Arc::clone(crate::semantic::ready(server)?))
  } else {
    None
  };
  let mut intent = version.classify(output, live_slots, ip, intent)?;
  let keys = tokio::time::timeout_at(end.into(), server.resolver.keys(ids))
    .await
    .map_err(|_| Failure::EXPENSIVE)??;
  let _pending = Arc::clone(pending);
  let os = &server.os;
  let view = server.views.selected()?;
  let now = server.views.now();
  if intent == SearchIntent::Live && view.behind {
    // Live delivery would continue from P while the index is behind: answer once instead and
    // give the live slot back.
    server.metrics.rejected(INDEX_BEHIND.code);
    version.release();
    intent = SearchIntent::Once(LIVE_UNAVAILABLE_BEHIND);
  }
  let position = view.max_seq;
  let store = view.store_id.clone();
  drop(view);
  let options = server.limits.config.clone();
  // The newest lists of `following:` and `in:`; a live REQ keeps them until it ends (a new REQ, at the latest
  // after `ws_max_lifetime`, takes a newer list).
  // `is:bot` (cheap checks first): over all filters, and the list loaded
  server
    .views
    .require_operators(parsed.iter().map(|(query, _)| query))?;
  server.bots.require(parsed.iter().map(|(query, _)| query))?;
  let following = server
    .follows
    .resolve(
      server,
      parsed.iter().map(|(query, _)| query),
      &keys,
      now,
      end,
    )
    .await?
    .following;
  let mut searches = Vec::with_capacity(parsed.len());
  let mut leaves = Vec::new();
  for (query, wire) in &parsed {
    // `similar:` (grammar 6): the post's text
    let post = crate::semantic::similar_post(server, query, end).await?;
    let context = argus_os::Context {
      now,
      keys: &keys,
      following: &following,
      bots: &server.bots.bots,
      similar: post.as_ref(),
    };
    let (offset, limit) = page_of(query, wire, &options);
    let pushed = pushed(wire);
    let translation =
      argus_os::translate(query, &pushed, &context, Some(position)).map_err(invalid)?;
    let mode = crate::semantic::mode_for(server, query);
    let similar = match (mode, &semantic) {
      (argus_query::Mode::Keyword, _) | (_, None) => None,
      (_, Some(semantic)) => Some(
        argus_os::semantic::semantic_query(
          query,
          &pushed,
          &context,
          Some(position),
          &semantic.version,
        )
        .map_err(crate::semantic::failure)?,
      ),
    };
    // Semantic words are not keyword leaves: a semantic search checks its negated words only.
    let checked = match (&similar, mode) {
      (Some(similar), argus_query::Mode::Semantic) => &similar.leaves,
      _ => &translation.leaves,
    };
    within(end, os.check_leaves(checked)).await??;
    leaves.extend(translation.leaves.iter().cloned());
    // `similar:` is a ranking: by relevance unless `sort:newest`
    let sort = crate::os::order(query, query.sort)?;
    let newest = query.sort == Some(argus_query::Sort::Newest);
    searches.push((
      translation,
      sort,
      Arc::new(pushed),
      offset,
      limit,
      mode,
      similar,
      newest,
      query.per_author,
    ));
  }
  let mut dedup = HashSet::new();
  let mut results = Vec::new();
  for (translation, sort, wire, offset, limit, mode, similar, newest, per_author) in &searches {
    let mut authors = PerAuthor::new(*per_author);
    if *limit == 0 {
      continue;
    }
    if let (argus_query::Mode::Semantic, Some(similar), Some(semantic)) = (mode, similar, &semantic)
    {
      // One `knn` search: at most K hits, `offset:` skips into them.
      let mut hits = crate::semantic::hits(server, semantic, similar, None, *newest, end).await?;
      hits.drain(..(*offset).min(hits.len()));
      let accepted = admit_all(server, hits, Arc::clone(wire), *limit, authors, now, end).await?;
      results.extend(
        accepted
          .into_iter()
          .filter(|admission: &Admission| dedup.insert(admission.id)),
      );
      continue;
    }
    let mut hits = Vec::new();
    let mut extra = 0;
    let (mut accepted, keywords_exhausted) = loop {
      let after = hits.last().map(|hit: &argus_os::SearchHit| hit.key);
      let page = within(end, async {
        os.page(
          translation,
          *sort,
          page_size(*limit, *per_author),
          after.as_ref(),
          None,
          *offset,
        )
        .await
        .map_err(|error| os.os_failure(&error))
      })
      .await??;
      hits.extend(page.hits);
      let exhausted = page.exhausted;
      let wire = Arc::clone(wire);
      let (limit, per_author) = (*limit, *per_author);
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
          // every batch walks all hits again
          let mut authors = PerAuthor::new(per_author);
          let mut selection = select(&hits, exhausted, limit, |_, hit| {
            budget.check()?;
            Ok(admit(hit, &wire, now)?.filter(|found| authors.admit(found.author)))
          })?;
          // the metric counts what the recheck refused
          selection.dropped -= authors.thinned;
          Ok((hits, selection))
        })
        .await
        .map_err(crate::os::unavailable_when_spent)?;
      hits = returned;
      if !selection.short || exhausted || extra == MAX_EXTRA_PAGES {
        os.dropped(selection.dropped);
        let short = exhausted && selection.accepted.len() < limit;
        break (selection.accepted, short);
      }
      extra += 1;
      os.overfetched();
    };
    if let (argus_query::Mode::Hybrid, Some(similar), Some(semantic), true) =
      (mode, similar, &semantic, keywords_exhausted)
    {
      // Hybrid: the keyword hits ran out; semantic hits (not keyword hits) fill the rest. An
      // `offset:` past the keyword hits skips into the semantic hits.
      let skip = if *offset > 0 && hits.is_empty() {
        let keywords = within(end, async {
          os.count(std::slice::from_ref(translation))
            .await
            .map_err(|error| os.os_failure(&error))
        })
        .await??;
        offset.saturating_sub(usize::try_from(keywords).unwrap_or(usize::MAX))
      } else {
        0
      };
      let mut more = crate::semantic::hits(
        server,
        semantic,
        similar,
        Some(&translation.query),
        *newest,
        end,
      )
      .await?;
      more.drain(..skip.min(more.len()));
      let rest = *limit - accepted.len();
      for found in &accepted {
        authors.admit(found.author);
      }
      accepted.extend(admit_all(server, more, Arc::clone(wire), rest, authors, now, end).await?);
    }
    results.extend(
      accepted
        .into_iter()
        .filter(|admission: &Admission| dedup.insert(admission.id)),
    );
  }
  let mut taken = None;
  if intent == SearchIntent::Live {
    taken = server.live.take_edges(edges);
    if taken.is_none() {
      server.metrics.rejected("sliding_range_limit");
      version.release();
      intent = SearchIntent::Once(LIVE_UNAVAILABLE_SLIDING);
    }
  }
  let acquired = if intent == SearchIntent::Live {
    match within(end, os.acquire(&leaves)).await? {
      // grammar 6: the live word prefixes are capped; the search is answered in full but does
      // not stay open, and the live slot is given back
      Err(failure) if failure.code == crate::os::LIVE_PREFIX_LIMIT.code => {
        server.metrics.rejected(failure.code);
        version.release();
        intent = SearchIntent::Once(LIVE_UNAVAILABLE_PREFIX);
        None
      }
      guard => Some(guard?),
    }
  } else {
    None
  };
  let plan = if let SearchIntent::Once(reason) = intent {
    InitialPlan::Once(memory, reason)
  } else {
    let guard = acquired.expect("a live plan acquired its leaves");
    let mut filters = Vec::with_capacity(parsed.len());
    for (query, wire) in parsed {
      let filter = FilterQuery::new(query, wire, &keys, &following, &server.bots.bots, now)?;
      memory.grow(filter.bytes)?;
      filters.push(filter);
    }
    InitialPlan::Live(Arc::new(QuerySet {
      filters,
      _memory: Some(memory),
      _leaves: Some(guard),
      since: now,
      edges: taken.expect("a live plan has its edges"),
      end: live_end,
    }))
  };
  Ok(InitialOutcome {
    plan,
    results,
    position,
    store,
    end,
  })
}

/// Up to `limit` of `hits` (all of them fetched) that pass the checks and `authors`.
async fn admit_all(
  server: &Server,
  hits: Vec<argus_os::SearchHit>,
  wire: Arc<Filter>,
  limit: usize,
  mut authors: PerAuthor,
  now: u64,
  end: Instant,
) -> Result<Vec<Admission>> {
  let selection = server
    .limits
    .background_queries
    .run(end, move |budget| {
      let mut selection = crate::os::select(&hits, true, limit, |_, hit| {
        budget.check()?;
        Ok(crate::os::admit(hit, &wire, now)?.filter(|found| authors.admit(found.author)))
      })?;
      selection.dropped -= authors.thinned;
      Ok(selection)
    })
    .await
    .map_err(crate::os::unavailable_when_spent)?;
  server.os.dropped(selection.dropped);
  Ok(selection.accepted)
}

enum ReadEnd {
  Disconnected,
  PeerClose,
  Close(CloseCode),
  Lifetime,
  Shutdown,
  LivePark,
  Overload,
  RelayLost,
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
    drained: Notify::new(),
    relay_lost: Notify::new(),
    shutdown,
    server,
    local: Arc::new(Local {
      controls: AtomicUsize::new(0),
      frames: AtomicUsize::new(0),
      bytes: AtomicUsize::new(0),
      relayed: AtomicUsize::new(0),
    }),
  });
  let mut session = Session {
    output: Arc::clone(&output),
    versions: HashMap::new(),
    counts: HashMap::new(),
    initial: Arc::new(Semaphore::new(4)),
    initial_pending: Arc::new(Semaphore::new(INITIAL_REQUESTS_PER_WS)),
    live_slots: Arc::new(Semaphore::new(
      output.server.limits.config.max_subscriptions,
    )),
    rate: CommandRate::new(),
    relay: output
      .server
      .upstream
      .as_ref()
      .map(|upstream| crate::relay::Relay::new(Arc::clone(upstream), connection.ip())),
    connection,
  };
  let read = async {
    #[cfg(test)]
    let (live_ping_after, idle_timeout) = output
      .server
      .ws_idle
      .lock()
      .unwrap()
      .unwrap_or((LIVE_PING_AFTER, IDLE_TIMEOUT));
    #[cfg(not(test))]
    let (live_ping_after, idle_timeout) = (LIVE_PING_AFTER, IDLE_TIMEOUT);
    let code = loop {
      let idle_from = Instant::now();
      let mut pinged = false;
      let message = loop {
        let wait = if pinged {
          idle_timeout
        } else {
          live_ping_after
        };
        match tokio::time::timeout_at((idle_from + wait).into(), reader.next()).await {
          Ok(message) => break Some(message),
          Err(_) if pinged => break None,
          Err(_) => {
            pinged = true;
            let live = session.live_slots.available_permits()
              < output.server.limits.config.max_subscriptions
              || session
                .relay
                .as_ref()
                .is_some_and(crate::relay::Relay::holds_subscriptions);
            if live {
              let _ = output.try_queue(Payload::Ping, 1);
            }
          }
        }
      };
      let Some(message) = message else {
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
        () = output.relay_lost.notified() => ReadEnd::RelayLost,
    };
    if matches!(end, ReadEnd::Lifetime) {
      output.server.metrics.ws_lifetime_closed.inc();
    }
    if matches!(end, ReadEnd::LivePark) {
      output.server.metrics.ws_live_park_closed.inc();
    }
    if matches!(
      end,
      ReadEnd::Lifetime
        | ReadEnd::Shutdown
        | ReadEnd::Overload
        | ReadEnd::LivePark
        | ReadEnd::RelayLost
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
    | ReadEnd::LivePark
    | ReadEnd::RelayLost => {
      // A subscription CLOSED would stop clients from replaying their REQ.
      let (code, reason) = match end {
        ReadEnd::Close(code) => (code, ""),
        ReadEnd::Lifetime => (CloseCode::Away, LIFETIME_REACHED),
        ReadEnd::Shutdown => (CloseCode::Away, SERVER_SHUTTING_DOWN),
        ReadEnd::LivePark => (CloseCode::Away, LIVE_PARK_INTERRUPTED),
        ReadEnd::RelayLost => (CloseCode::Restart, crate::relay::LOST),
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
    let Queued {
      payload,
      _reserve,
      _version,
    } = *frame;
    let result = match payload {
      Payload::Batch(batch) => write_batch(&mut sink, &output, batch, backing).await,
      // closed or replaced by the client after it was queued
      Payload::Raw(_, Some(ticket)) if !ticket.alive() => true,
      // relayed frames grow the codec from the relay's own pool (they can be far larger than
      // search results)
      Payload::Raw(text, _) => match output
        .server
        .upstream
        .as_ref()
        .and_then(|upstream| backing.reserve_growth_in(&upstream.codec, text.len()))
      {
        Some(growth) => {
          send_text(&mut sink, text, |publish| {
            // Hold the increase only if the frame reaches the codec.
            backing.merge_relayed(growth);
            publish()
          })
          .await
        }
        // no codec memory left for a frame this large
        None => false,
      },
      Payload::Closed(version, reason) => {
        send_text(
          &mut sink,
          RelayMessage::Closed(version.id.clone(), sensitive(reason)).to_json(),
          |publish| version.handoff(CLOSED, publish),
        )
        .await
      }
      Payload::Complete(version, reason) => {
        send_text(
          &mut sink,
          RelayMessage::Closed(version.id.clone(), sensitive(reason)).to_json(),
          |publish| version.handoff_completion(publish),
        )
        .await
      }
      Payload::Wire(message) => send_text(&mut sink, message.to_json(), |publish| publish()).await,
      Payload::Ping => timeout(WORK, sink.send(Message::Ping(Default::default())))
        .await
        .is_ok_and(|result| result.is_ok()),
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
    drop((_reserve, _version));
    output.drained.notify_waiters();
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
  let views = &output.server.views;
  for admission in batch.admitted {
    if !version.active() {
      return true;
    }
    let event = &admission.event;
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
    if !send_text(sink, message, |publish| {
      version.handoff(ACTIVE, || {
        // An event that expired while queued is not sent (NIP-40).
        if event.expiration.is_none_or(|end| end > views.now()) {
          version.start_frame(|| {
            // Hold the increase only if the frame reaches the codec.
            backing.extra.merge(growth);
            publish()
          })?;
        }
        Ok(())
      })
    })
    .await
    {
      return false;
    }
  }
  if let Some((finish, _pending)) = batch.finish
    && version.active()
  {
    let sent = send_wire(
      sink,
      output,
      RelayMessage::Eose(version.id.clone()),
      |publish| version.handoff(ACTIVE, || version.start_frame(publish)),
    )
    .await;
    if sent && let InitialFinish::Once(_memory, reason) = finish {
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
        RelayMessage::Closed(version.id.clone(), sensitive(reason)),
        |publish| version.handoff_completion(publish),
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

pub(crate) struct ReadDeadline<T> {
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

  /// For a client connection (the entrance's upstream): the HTTP answer to the handshake comes
  /// first and is under the same deadline once it has begun.
  pub(crate) fn client(inner: T) -> Self {
    Self {
      framing: Framing {
        http: Some(0),
        ..Framing::default()
      },
      ..Self::new(inner)
    }
  }

  /// The reader paused on purpose (the client's output was full): a frame begun before gets a new
  /// deadline from now.
  pub(crate) fn resume(&mut self) {
    if self.timer.is_some() {
      self.timer = Some(Box::pin(tokio::time::sleep(WORK)));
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
  /// A client: bytes of the HTTP answer's final CRLF CRLF seen so far (None once it ended).
  http: Option<u8>,
}

impl Framing {
  fn receive(&mut self, mut input: &[u8], timer: &mut Option<Pin<Box<Sleep>>>) {
    while !input.is_empty() {
      timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(WORK)));
      if let Some(matched) = self.http.as_mut() {
        let byte = input[0];
        input = &input[1..];
        *matched = match (*matched, byte) {
          (0 | 2, b'\r') => *matched + 1,
          (1 | 3, b'\n') => *matched + 1,
          (_, b'\r') => 1,
          _ => 0,
        };
        if *matched == 4 {
          self.http = None;
          *timer = None;
        }
        continue;
      }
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
    let server = crate::test_fixture::test_server();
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
    let server = crate::test_fixture::test_server();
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
      drained: Notify::new(),
      relay_lost: Notify::new(),
      shutdown,
      local: Arc::new(Local {
        controls: AtomicUsize::new(0),
        frames: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
        relayed: AtomicUsize::new(0),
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

  /// Frames from the upstream relay wait in the client's own allowance only: a client that reads
  /// them slowly never takes the output budget the searches of other clients share.
  #[tokio::test]
  async fn relayed_frames_take_the_connections_allowance_not_the_shared_budget() {
    let server = crate::test_fixture::test_server_with(argus_proto::ServeConfig {
      upstream_url: Some("ws://127.0.0.1:9/".into()),
      ..argus_proto::ServeConfig::default()
    });
    let shared = server.limits.ws_output.available_permits();
    let output = Output {
      park_close: Arc::new(ParkClose {
        delay: Duration::ZERO,
        deadline: watch::channel(None).0,
      }),
      server: Arc::clone(&server),
      queue: Mutex::default(),
      expiring: AtomicBool::new(false),
      changed: Notify::new(),
      drained: Notify::new(),
      relay_lost: Notify::new(),
      shutdown: watch::channel(false).0,
      local: Arc::new(Local {
        controls: AtomicUsize::new(0),
        frames: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
        relayed: AtomicUsize::new(0),
      }),
    };
    let frame = "x".repeat(100 * 1024);
    let mut queued = 0;
    while output.try_relayed(frame.clone(), None) == Ok(true) {
      queued += 1;
    }
    assert_eq!(
      queued,
      output.relayed_pending() / (100 * 1024 + std::mem::size_of::<Queued>())
    );
    assert_eq!(server.limits.ws_output.available_permits(), shared);
    assert!(output.local.relayed.load(Ordering::Acquire) <= output.relayed_pending());
    // a full relay allowance leaves room for the connection's own search answers
    assert!(output.reserve(1, 1024).is_some());
    assert!(!*output.shutdown.borrow());
    output.expire();
    assert_eq!(output.local.relayed.load(Ordering::Acquire), 0);
    assert_eq!(output.local.bytes.load(Ordering::Acquire), 0);
  }

  /// A relayed frame queued before the client closed or replaced its upstream subscription is
  /// dropped by the writer.
  #[tokio::test]
  async fn relayed_frames_of_a_retired_subscription_are_not_written() {
    use crate::relay::Ticket;

    let server = crate::test_fixture::test_server_with(argus_proto::ServeConfig {
      upstream_url: Some("ws://127.0.0.1:9/".into()),
      ..argus_proto::ServeConfig::default()
    });
    let output = Arc::new(Output {
      park_close: Arc::new(ParkClose {
        delay: Duration::ZERO,
        deadline: watch::channel(None).0,
      }),
      server: Arc::clone(&server),
      queue: Mutex::default(),
      expiring: AtomicBool::new(false),
      changed: Notify::new(),
      drained: Notify::new(),
      relay_lost: Notify::new(),
      shutdown: watch::channel(false).0,
      local: Arc::new(Local {
        controls: AtomicUsize::new(0),
        frames: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
        relayed: AtomicUsize::new(0),
      }),
    });
    let (kept, retired) = (Ticket::new(), Ticket::new());
    for (text, ticket) in [
      ("[\"EVENT\",\"a\",{}]", Some(Arc::clone(&kept))),
      ("[\"EVENT\",\"b\",{}]", Some(Arc::clone(&retired))),
      ("[\"NOTICE\",\"c\"]", None),
    ] {
      assert_eq!(output.try_relayed(text.into(), ticket), Ok(true));
    }
    retired.retire();
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = futures_util::sink::unfold(
      Arc::clone(&written),
      |written, message: Message| async move {
        written
          .lock()
          .unwrap()
          .push(message.into_text().unwrap().to_string());
        Ok::<_, Error>(written)
      },
    );
    let mut backing = CodecBacking::admit(&server.limits).unwrap();
    let writer = {
      let output = Arc::clone(&output);
      tokio::spawn(async move { write_frames(Box::pin(sink), output, &mut backing).await })
    };
    timeout(WORK, async {
      while written.lock().unwrap().len() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .unwrap();
    output.expire();
    writer.await.unwrap();
    assert_eq!(
      *written.lock().unwrap(),
      ["[\"EVENT\",\"a\",{}]", "[\"NOTICE\",\"c\"]"]
    );
  }
}

#[cfg(test)]
mod unknown_operator_tests {
  use super::unknown_operator_notice;

  /// One NOTICE for all filters: each key once, at most four, the rest as `...`.
  #[test]
  fn the_notice_names_each_key_once_and_at_most_four() {
    let parse = |q: &str| argus_query::parse(q).unwrap();
    assert_eq!(unknown_operator_notice([&parse("猫")]), None);
    let queries = [
      parse("猫 colour:red -colour:blue form:x"),
      parse("猫 rating:9 colour:green"),
    ];
    assert_eq!(
      unknown_operator_notice(&queries).as_deref(),
      Some(
        "warning: unknown_operator colour:, form: (did you mean from:?), rating: are searched as words"
      )
    );
    let many = parse("猫 aa:x bb:x cc:x dd:x ee:x");
    assert_eq!(
      unknown_operator_notice([&many]).as_deref(),
      Some("warning: unknown_operator aa:, bb:, cc:, dd:, ... are searched as words")
    );
    let four = parse("猫 aa:x bb:x cc:x dd:x");
    assert_eq!(
      unknown_operator_notice([&four]).as_deref(),
      Some("warning: unknown_operator aa:, bb:, cc:, dd: are searched as words")
    );
  }
}
