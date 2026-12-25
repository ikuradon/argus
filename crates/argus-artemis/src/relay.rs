use std::{
  collections::{BTreeMap, BTreeSet},
  io::{self, Read, Write},
  net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
  sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
  },
  thread,
  time::{Duration, Instant},
};

use argus_nostr::{
  ClientMessage, Count, Event, EventId, Filter, NegClient, RelayMessage, Sensitive,
};
use argus_proto::{SourceId, Window};
use tungstenite::{
  Message, WebSocket, client_tls_with_config, protocol::WebSocketConfig, stream::MaybeTlsStream,
};

pub const IDS_PER_REQUEST: usize = 500;
const HEARTBEAT_POLL: Duration = Duration::from_millis(25);
const NEG_FRAME_BYTES: u64 = 4096;
const MONTHLY_DNS_LIMIT: usize = 4;
static MONTHLY_DNS_ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct MonthlyDnsSlot;

impl Drop for MonthlyDnsSlot {
  fn drop(&mut self) {
    MONTHLY_DNS_ACTIVE.fetch_sub(1, Ordering::Relaxed);
  }
}

/// Bounds active work in a split tree. Callers may postpone a window
/// between attempts without spending the budget while waiting.
pub const MAX_WINDOW_SPLITS: usize = 2048;
pub const WINDOW_SCAN_BUDGET: Duration = Duration::from_secs(900);

#[derive(Clone)]
pub struct Relay {
  pub id: SourceId,
  pub url: url::Url,
  pub kinds: Vec<u16>,
  pub input_bytes: usize,
  pub neg_control_bytes: usize,
  pub req_limit: Option<usize>,
  pub timeout: u64,
  pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
  pub limits: RateLimits,
  pub scan_deadline: Option<Instant>,
  pub scan_calendar: Option<CalendarDeadline>,
  pub scan_run: Option<u64>,
  #[cfg(debug_assertions)]
  pub monthly_dns_gate: Option<std::path::PathBuf>,
}

#[derive(Clone)]
pub struct CalendarDeadline {
  until: u64,
  clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl CalendarDeadline {
  fn expired(&self) -> bool {
    (self.clock)() >= self.until
  }
}

#[derive(Clone)]
pub struct RateLimits {
  events: Arc<Mutex<Bucket>>,
  // The events budget of the kind 5 history lane (`history_scan` handles), when it has its own.
  history_events: Option<Arc<Mutex<Bucket>>>,
  requests: Arc<Mutex<Requests>>,
  epoch: Instant,
  rate_limited: Option<Arc<dyn Fn() + Send + Sync>>,
  boost: Option<Arc<Boost>>,
  // Only the handle made by `history_scan` takes from the total bucket alone.
  history: bool,
  // A process stop request. Every wait and relay step polls it.
  stop: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// While `active` holds, requests are also limited by a total bucket at the
/// boost rate. The condition is evaluated for every request, so the limits
/// fall back immediately.
struct Boost {
  rate: u32,
  active: Box<dyn Fn() -> bool + Send + Sync>,
  changed: Box<dyn Fn(bool) + Send + Sync>,
}

struct Bucket {
  rate: u32,
  available: f64,
  last: Instant,
}

impl Bucket {
  fn new(rate: u32, last: Instant) -> Self {
    assert!(rate > 0);
    Self {
      rate,
      available: f64::from(rate),
      last,
    }
  }

  fn refill(&mut self, now: Instant) {
    // Callers read the clock before taking the lock, so `now` can be older
    // than the last refill.
    if now <= self.last {
      return;
    }
    let rate = f64::from(self.rate);
    self.available =
      (self.available + now.saturating_duration_since(self.last).as_secs_f64() * rate).min(rate);
    self.last = now;
  }

  /// How long until a whole token is available.
  fn wait(&self) -> Duration {
    Duration::from_secs_f64(((1.0 - self.available) / f64::from(self.rate)).max(0.0))
  }

  fn take(&mut self, now: Instant) -> Result<(), Duration> {
    self.refill(now);
    if self.available >= 1.0 {
      self.available -= 1.0;
      Ok(())
    } else {
      Err(self.wait())
    }
  }
}

/// The request budgets of one source. The ordinary bucket always exists and
/// is the only one outside the boost. While the boost applies there is also a
/// total bucket: history-scan requests take from it alone, every other request
/// takes from both. Ordinary requests therefore never exceed their own rate,
/// and ordinary plus history requests never exceed the total.
struct Requests {
  ordinary: Bucket,
  total: Option<Total>,
}

struct Total {
  bucket: Bucket,
  on: bool,
}

impl Requests {
  fn new(rate: u32, now: Instant) -> Self {
    Self {
      ordinary: Bucket::new(rate, now),
      total: None,
    }
  }

  /// Follow the boost condition. The total bucket starts empty when the boost
  /// begins and its credit is dropped when it ends. Returns whether the state
  /// changed.
  fn follow(&mut self, active: bool, now: Instant) -> bool {
    let Some(total) = &mut self.total else {
      return false;
    };
    if total.on == active {
      return false;
    }
    total.on = active;
    total.bucket.available = 0.0;
    total.bucket.last = now;
    true
  }

  /// Take one request token, or say how long to wait. `history` marks the
  /// startup kind 5 history scan.
  fn admit(&mut self, now: Instant, history: bool) -> Result<(), Duration> {
    let Some(total) = self.total.as_mut().filter(|total| total.on) else {
      return self.ordinary.take(now);
    };
    if history {
      return total.bucket.take(now);
    }
    self.ordinary.refill(now);
    total.bucket.refill(now);
    if self.ordinary.available >= 1.0 && total.bucket.available >= 1.0 {
      self.ordinary.available -= 1.0;
      total.bucket.available -= 1.0;
      return Ok(());
    }
    let wait = |bucket: &Bucket| {
      if bucket.available >= 1.0 {
        Duration::ZERO
      } else {
        bucket.wait()
      }
    };
    Err(wait(&self.ordinary).max(wait(&total.bucket)))
  }
}

impl RateLimits {
  pub fn new(events: u32, requests: u32) -> Self {
    let epoch = Instant::now();
    Self {
      events: Arc::new(Mutex::new(Bucket::new(events, epoch))),
      history_events: None,
      requests: Arc::new(Mutex::new(Requests::new(requests, epoch))),
      epoch,
      rate_limited: None,
      boost: None,
      history: false,
      stop: None,
    }
  }

  /// While `stop` returns true, every rate-limit wait and every relay step of this source ends
  /// at its next poll (at most `HEARTBEAT_POLL` later) with [`QueryError::Shutdown`], and no new
  /// request is sent. A window that ends this way is incomplete, never complete or absent.
  pub fn stop_on(mut self, stop: impl Fn() -> bool + Send + Sync + 'static) -> Self {
    self.stop = Some(Arc::new(stop));
    self
  }

  pub fn stopping(&self) -> bool {
    self.stop.as_ref().is_some_and(|stop| stop())
  }

  /// While `active` returns true (for example during a startup check) the
  /// source's requests are also limited by a total of `rate` per second, and
  /// the handle made by `history_scan` takes from that total alone, so the
  /// history scan may use whatever ordinary traffic leaves of it. `rate` is at
  /// least the configured rate. `changed` receives the new state once per
  /// switch. Events keep their own rate.
  pub fn with_boost(
    mut self,
    rate: u32,
    active: impl Fn() -> bool + Send + Sync + 'static,
    changed: impl Fn(bool) + Send + Sync + 'static,
  ) -> Self {
    {
      let mut requests = self.requests.lock().unwrap();
      assert!(rate >= requests.ordinary.rate);
      requests.total = Some(Total {
        bucket: Bucket::new(rate, self.epoch),
        on: false,
      });
    }
    self.boost = Some(Arc::new(Boost {
      rate,
      active: Box::new(active),
      changed: Box::new(changed),
    }));
    self
  }

  /// Give the kind 5 history lane (the handles `history_scan` makes) its own events budget of
  /// `rate` per second. Every other handle keeps the events rate of [`RateLimits::new`], and
  /// neither takes from the other.
  pub fn with_history_events(mut self, rate: u32) -> Self {
    self.history_events = Some(Arc::new(Mutex::new(Bucket::new(rate, self.epoch))));
    self
  }

  /// The events bucket this handle takes from.
  fn event_bucket(&self) -> &Mutex<Bucket> {
    match &self.history_events {
      Some(bucket) if self.history => bucket,
      _ => &self.events,
    }
  }

  /// The handle for the startup history scan: the only one that takes from
  /// the total bucket alone. It shares both buckets with `self`.
  pub fn history_scan(&self) -> Self {
    let mut limits = self.clone();
    limits.history = true;
    limits
  }

  /// The request rate in effect now for this handle: the total for the history
  /// scan while the boost applies, otherwise the configured rate.
  pub fn requests_per_second(&self) -> u32 {
    let mut requests = self.requests.lock().unwrap();
    let boosted = self.follow_boost(&mut requests, Instant::now());
    match &self.boost {
      Some(boost) if self.history && boosted => boost.rate,
      _ => requests.ordinary.rate,
    }
  }

  /// Notice a switch of the boost even when no request is waiting.
  pub fn observe(&self) {
    let mut requests = self.requests.lock().unwrap();
    self.follow_boost(&mut requests, Instant::now());
  }

  /// Sample the boost condition and apply a switch. The caller holds the
  /// request lock and took `now` inside it, so the condition, the switch (the
  /// total bucket enabled or disabled, its credit reset) and the admission that
  /// follows are one critical section: no caller can act on a reading that
  /// another caller has already replaced. `active` and `changed` run under the
  /// lock, so they must not call back into these limits; this also keeps the
  /// `changed` calls in the order of the switches.
  fn follow_boost(&self, requests: &mut Requests, now: Instant) -> bool {
    let Some(boost) = &self.boost else {
      return false;
    };
    let active = (boost.active)();
    if requests.follow(active, now) {
      (boost.changed)(active);
    }
    active
  }

  pub fn on_limit(mut self, observe: impl Fn() + Send + Sync + 'static) -> Self {
    self.rate_limited = Some(Arc::new(observe));
    self
  }

  fn acquire_event(
    &self,
    source: &SourceId,
    deadline: Option<Instant>,
    calendar: Option<&CalendarDeadline>,
  ) -> Result<u64, QueryError> {
    self.acquire(source, "events", deadline, calendar, |expired| {
      let mut bucket = self.event_bucket().lock().unwrap();
      let now = Instant::now();
      if expired(now) {
        return Err(QueryError::Timeout);
      }
      Ok(Step::of(now, bucket.take(now)))
    })
  }

  fn acquire_request(
    &self,
    source: &SourceId,
    deadline: Option<Instant>,
    calendar: Option<&CalendarDeadline>,
  ) -> Result<u64, QueryError> {
    self.acquire(source, "requests", deadline, calendar, |expired| {
      let mut requests = self.requests.lock().unwrap();
      let now = Instant::now();
      if expired(now) {
        return Err(QueryError::Timeout);
      }
      self.follow_boost(&mut requests, now);
      Ok(Step::of(now, requests.admit(now, self.history)))
    })
  }

  /// Retry `step` until it admits. `step` takes the budget's lock, reads the
  /// clock inside it, and returns `Timeout` if `expired(now)`, as before the
  /// boost existed.
  fn acquire(
    &self,
    source: &SourceId,
    budget: &'static str,
    deadline: Option<Instant>,
    calendar: Option<&CalendarDeadline>,
    mut step: impl FnMut(&dyn Fn(Instant) -> bool) -> Result<Step, QueryError>,
  ) -> Result<u64, QueryError> {
    let expired = |now: Instant| {
      deadline.is_some_and(|until| now >= until) || calendar.is_some_and(CalendarDeadline::expired)
    };
    let mut waited = false;
    loop {
      if self.stopping() {
        return Err(QueryError::Shutdown);
      }
      let delay = match step(&expired)? {
        Step::Admitted(now) => {
          tracing::debug!(
            phase = "source_rate_admitted",
            source = source.expose(),
            budget,
            monotonic_ns = now.duration_since(self.epoch).as_nanos() as u64
          );
          return Ok(now.duration_since(self.epoch).as_nanos() as u64);
        }
        Step::Wait(delay) => delay,
      };
      if !waited {
        if let Some(observe) = &self.rate_limited {
          observe();
        }
        tracing::info!(
          phase = "source_rate_limited",
          source = source.expose(),
          budget
        );
        waited = true;
      }
      let delay = deadline.map_or(delay, |until| {
        delay.min(until.saturating_duration_since(Instant::now()))
      });
      thread::sleep(if calendar.is_some() || self.stop.is_some() {
        delay.min(HEARTBEAT_POLL)
      } else {
        delay
      });
    }
  }
}

enum Step {
  Admitted(Instant),
  Wait(Duration),
}

impl Step {
  fn of(now: Instant, admission: Result<(), Duration>) -> Self {
    match admission {
      Ok(()) => Self::Admitted(now),
      Err(delay) => Self::Wait(delay),
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolDetail {
  WireType,
  WireDecode,
  ResponseFilter,
  Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum QueryError {
  #[error("relay disconnected")]
  Disconnected,
  #[error("relay query timed out")]
  Timeout,
  #[error("relay query was closed")]
  Closed,
  #[error("relay response used a different subscription")]
  Subscription,
  #[error("relay protocol error")]
  Protocol(ProtocolDetail),
  #[error("relay query reached its result limit")]
  Limit,
  #[error("relay control message reached its byte limit")]
  Capacity,
  #[error("relay has no configured positive minimum for absence confirmation")]
  Unconfirmed,
  #[error("relay query stopped by a shutdown request")]
  Shutdown,
}

/// An EVENT frame for a subscription the caller isolates, whose event failed
/// the strict decode. Only routing fields are kept; never the content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MalformedEvent {
  pub subscription: Sensitive<String>,
  /// Present only when the frame is a plain EVENT frame with a readable `id`
  /// (`EventFrameHead::id`).
  pub id: Option<EventId>,
  /// Present only when the frame is a plain EVENT frame with a `u64` `created_at`.
  pub created_at: Option<u64>,
}

pub enum Incoming {
  Nostr(RelayMessage),
  /// Returned only on a connection that called `Connection::isolate_events`.
  Malformed(MalformedEvent),
  Pong(Vec<u8>),
  ProtocolError,
  NegLimit,
}

struct DeadlineStream {
  tcp: TcpStream,
  deadline: Option<Instant>,
  calendar: Option<CalendarDeadline>,
}

impl Read for DeadlineStream {
  fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
    if self
      .deadline
      .is_some_and(|deadline| Instant::now() >= deadline)
      || self
        .calendar
        .as_ref()
        .is_some_and(CalendarDeadline::expired)
    {
      return Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "relay read deadline",
      ));
    }
    self.tcp.read(buffer)
  }
}

impl Write for DeadlineStream {
  fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
    if let Some(calendar) = &self.calendar {
      let now = Instant::now();
      let remaining = Duration::from_secs(calendar.until.saturating_sub((calendar.clock)()));
      let timeout = remaining.min(Duration::from_secs(3));
      let timeout = self.deadline.map_or(timeout, |end| {
        timeout.min(end.saturating_duration_since(now))
      });
      if timeout.is_zero() {
        return Err(io::Error::new(
          io::ErrorKind::TimedOut,
          "relay write deadline",
        ));
      }
      self.tcp.set_write_timeout(Some(timeout))?;
    }
    self.tcp.write(buffer)
  }

  fn flush(&mut self) -> io::Result<()> {
    self.tcp.flush()
  }
}

pub struct Connection {
  ws: WebSocket<MaybeTlsStream<DeadlineStream>>,
  limit: usize,
  event_limit: usize,
  isolated: Vec<Sensitive<String>>,
}

impl Connection {
  /// Report an EVENT frame for one of these subscriptions that fails the strict
  /// decode as `Incoming::Malformed` instead of failing the connection. Frames
  /// for other subscriptions and every other frame keep their behavior.
  pub fn isolate_events(&mut self, subscriptions: impl IntoIterator<Item = Sensitive<String>>) {
    self.isolated = subscriptions.into_iter().collect();
  }

  fn set_deadline(&mut self, deadline: Instant) {
    match self.ws.get_mut() {
      MaybeTlsStream::Plain(stream) => stream.deadline = Some(deadline),
      MaybeTlsStream::Rustls(stream) => stream.sock.deadline = Some(deadline),
      _ => unreachable!("unsupported relay transport"),
    }
  }

  pub fn send(&mut self, message: ClientMessage) -> Result<(), QueryError> {
    self
      .ws
      .send(Message::text(message.to_json()))
      .map_err(|_| QueryError::Disconnected)
  }

  pub fn ping(&mut self, nonce: u64) -> Result<(), QueryError> {
    self
      .ws
      .send(Message::Ping(nonce.to_be_bytes().to_vec().into()))
      .map_err(|_| QueryError::Disconnected)
  }

  pub fn read_until(&mut self, deadline: Instant) -> Result<Option<Incoming>, QueryError> {
    if Instant::now() >= deadline {
      return Err(QueryError::Timeout);
    }
    self.set_deadline(deadline);
    let message = self.read();
    if Instant::now() >= deadline {
      return Err(QueryError::Timeout);
    }
    message
  }

  pub fn read(&mut self) -> Result<Option<Incoming>, QueryError> {
    let text = match self.ws.read() {
      Ok(Message::Text(text)) => text,
      Ok(Message::Pong(payload)) => return Ok(Some(Incoming::Pong(payload.to_vec()))),
      Ok(Message::Ping(_)) => {
        self.ws.flush().map_err(|_| QueryError::Disconnected)?;
        return Ok(None);
      }
      Ok(Message::Close(_)) => return Err(QueryError::Disconnected),
      Ok(_) => return Err(QueryError::Protocol(ProtocolDetail::WireType)),
      Err(tungstenite::Error::Io(err))
        if matches!(
          err.kind(),
          io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) =>
      {
        return Ok(None);
      }
      Err(tungstenite::Error::Capacity(_)) => return Err(QueryError::Capacity),
      Err(_) => return Err(QueryError::Disconnected),
    };
    if text.len() > self.event_limit {
      // Only large NEG control messages may use the separate budget.
      // Borrow raw fields to avoid allocating a large event in this lane.
      let fields: Vec<&serde_json::value::RawValue> =
        argus_nostr::decode_json(text.as_bytes(), self.limit)
          .map_err(|_| QueryError::Protocol(ProtocolDetail::WireDecode))?;
      let name = fields
        .first()
        .and_then(|value| serde_json::from_str::<&str>(value.get()).ok());
      if !matches!(name, Some("NEG-MSG" | "NEG-ERR")) {
        return Err(QueryError::Capacity);
      }
    }
    if let Ok(message) = RelayMessage::from_wire(text.as_bytes(), self.limit) {
      return Ok(Some(Incoming::Nostr(message)));
    }
    if !self.isolated.is_empty()
      && let Some(head) = argus_nostr::peek_event_frame(text.as_bytes(), self.limit)
      && self.isolated.contains(&head.subscription)
    {
      return Ok(Some(Incoming::Malformed(MalformedEvent {
        subscription: head.subscription,
        id: head.id,
        created_at: head.created_at,
      })));
    }
    // strfry's NEG-ERR extension can include its result count. Accept
    // those messages only as failures, never as evidence of absence.
    let value: serde_json::Value = argus_nostr::decode_json(text.as_bytes(), self.limit)
      .map_err(|_| QueryError::Protocol(ProtocolDetail::WireDecode))?;
    match value[0].as_str() {
      Some("NEG-ERR")
        if value[2]
          .as_str()
          .is_some_and(|s| s.contains("too many query results")) =>
      {
        Ok(Some(Incoming::NegLimit))
      }
      Some("PROTOCOL-ERROR") => Ok(Some(Incoming::ProtocolError)),
      _ => Err(QueryError::Protocol(ProtocolDetail::WireDecode)),
    }
  }
}

/// Result of an exact-ID fetch that isolates undecodable events.
#[derive(Default)]
pub struct Fetched {
  pub events: Vec<Event>,
  /// Requested IDs the relay delivered as an event Argus cannot decode.
  pub malformed: BTreeSet<EventId>,
  /// The `created_at` of those undecodable copies, where it can be read.
  pub malformed_at: BTreeMap<EventId, u64>,
}

impl Fetched {
  pub fn len(&self) -> usize {
    self.events.len() + self.malformed.len()
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }
}

/// One page of the kind 5 history walk: what the relay answered to
/// `REQ {kinds:[5], until, limit}`. The walk decides what each frame is worth; the page only sorts
/// them by what can be read.
#[derive(Debug, Default)]
pub struct Page {
  /// The events that decoded (not yet checked: ID and signature are the walk's to verify).
  pub events: Vec<Event>,
  /// Readable IDs of EVENT frames that failed the strict decode and whose `created_at` can be read.
  pub malformed: BTreeSet<EventId>,
  /// EVENT frames whose `created_at` nobody could read, whatever their ID.
  pub untimed: usize,
  /// EVENT frames that failed the strict decode with a readable `created_at` but no readable ID.
  pub anonymous: usize,
  /// Every EVENT frame of the answer, decodable or not.
  pub frames: usize,
  /// The oldest `created_at` that could be read, of the events and of the malformed frames.
  pub oldest: Option<u64>,
}

impl Page {
  fn see(&mut self, created_at: u64) {
    self.oldest = Some(
      self
        .oldest
        .map_or(created_at, |oldest| oldest.min(created_at)),
    );
  }

  /// Where a walk goes on below this page, asked for with `until` and `limit`; none at the end.
  /// `until` is inclusive, so the next page repeats the oldest second; one that holds nothing older
  /// is stepped over. Frames that do not decode never stop the walk: their time counts too, and a
  /// page without any readable time ends it unless the page was full.
  pub fn next(&self, until: Option<u64>, limit: usize) -> Result<Option<u64>, QueryError> {
    match self.oldest {
      Some(oldest) if until == Some(oldest) => Ok(oldest.checked_sub(1)),
      Some(oldest) => Ok(Some(oldest)),
      None if self.frames < limit => Ok(None),
      None => Err(QueryError::Limit),
    }
  }

  /// EVENT frames that did not decode.
  pub fn unreadable(&self) -> usize {
    self.malformed.len() + self.anonymous + self.untimed
  }
}

#[derive(Default)]
pub struct Difference {
  pub missing: BTreeSet<EventId>,
  pub extra: BTreeSet<EventId>,
}

fn subscription(prefix: &str) -> Sensitive<String> {
  use std::sync::atomic::{AtomicU64, Ordering};
  static NEXT: AtomicU64 = AtomicU64::new(0);
  Sensitive::new(format!("{prefix}-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
}

impl Relay {
  /// This relay for the startup kind 5 history scan, the only requests that
  /// may use the bootstrap request rate.
  pub fn history_scan(&self) -> Self {
    let mut relay = self.clone();
    relay.limits = self.limits.history_scan();
    relay
  }

  pub fn before(&self, deadline: Instant) -> Self {
    let mut relay = self.clone();
    relay.scan_deadline = Some(deadline);
    relay
  }

  pub fn before_calendar(&self, until: u64, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
    let mut relay = self.clone();
    relay.scan_calendar = Some(CalendarDeadline { until, clock });
    relay
  }

  /// Whether the process asked to stop (see [`RateLimits::stop_on`]).
  pub fn stopping(&self) -> bool {
    self.limits.stopping()
  }

  pub fn scan_expired(&self) -> bool {
    self
      .scan_deadline
      .is_some_and(|deadline| Instant::now() >= deadline)
      || self
        .scan_calendar
        .as_ref()
        .is_some_and(CalendarDeadline::expired)
  }

  fn time_left(&self, limit: Duration) -> Option<Duration> {
    if self.scan_expired() {
      return None;
    }
    let duration = self.scan_deadline.map_or(limit, |deadline| {
      limit.min(deadline.saturating_duration_since(Instant::now()))
    });
    (!duration.is_zero()).then_some(duration)
  }

  pub fn connect(&self) -> Result<Connection, QueryError> {
    self.connect_with_limit(self.input_bytes)
  }

  fn resolve_addresses(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, QueryError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
      return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let resolve = move |host: &str| {
      (host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .map_err(|_| QueryError::Disconnected)
    };
    if self.scan_calendar.is_none() {
      return resolve(host);
    }
    let deadline = Instant::now()
      + self
        .time_left(Duration::from_secs(self.timeout))
        .ok_or(QueryError::Timeout)?;
    MONTHLY_DNS_ACTIVE
      .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
        (active < MONTHLY_DNS_LIMIT).then_some(active + 1)
      })
      .map_err(|_| QueryError::Disconnected)?;
    // The OS lookup may outlive its caller. Keep the slot until the
    // lookup itself exits so repeated deadlines cannot grow a queue.
    let slot = MonthlyDnsSlot;
    let host = host.to_owned();
    let (reply, receive) = mpsc::sync_channel(1);
    #[cfg(debug_assertions)]
    let (gate, run) = (self.monthly_dns_gate.clone(), self.scan_run);
    thread::Builder::new()
      .name("argus-monthly-dns".into())
      .spawn(move || {
        let _slot = slot;
        #[cfg(debug_assertions)]
        if let Some(gate) = gate.filter(|gate| gate.exists()) {
          tracing::debug!(phase = "monthly_dns_waiting", run);
          while gate.exists() {
            thread::sleep(HEARTBEAT_POLL);
          }
        }
        let _ = reply.send(resolve(&host));
      })
      .map_err(|_| QueryError::Disconnected)?;
    loop {
      if self.stopping() {
        return Err(QueryError::Shutdown);
      }
      let left = deadline.saturating_duration_since(Instant::now());
      if left.is_zero() || self.scan_expired() {
        return Err(QueryError::Timeout);
      }
      match receive.recv_timeout(left.min(HEARTBEAT_POLL)) {
        Ok(_) if self.scan_expired() || Instant::now() >= deadline => {
          return Err(QueryError::Timeout);
        }
        Ok(result) => return result,
        Err(mpsc::RecvTimeoutError::Timeout) => (),
        Err(mpsc::RecvTimeoutError::Disconnected) => return Err(QueryError::Disconnected),
      }
    }
  }

  fn connect_with_limit(&self, limit: usize) -> Result<Connection, QueryError> {
    if self.stopping() {
      return Err(QueryError::Shutdown);
    }
    if self.scan_expired() {
      return Err(QueryError::Timeout);
    }
    let host = self.url.host_str().ok_or(QueryError::Disconnected)?;
    let port = self
      .url
      .port_or_known_default()
      .ok_or(QueryError::Disconnected)?;
    let socket = self
      .resolve_addresses(host.trim_matches(['[', ']']), port)?
      .into_iter()
      .find_map(|addr| {
        let timeout = self.time_left(Duration::from_secs(2))?;
        TcpStream::connect_timeout(&addr, timeout).ok()
      })
      .ok_or(QueryError::Disconnected)?;
    let handshake = self
      .time_left(Duration::from_secs(3))
      .ok_or(QueryError::Timeout)?;
    let handshake_timeout = Some(handshake);
    socket
      .set_nodelay(true)
      .map_err(|_| QueryError::Disconnected)?;
    socket
      .set_read_timeout(handshake_timeout)
      .map_err(|_| QueryError::Disconnected)?;
    socket
      .set_write_timeout(handshake_timeout)
      .map_err(|_| QueryError::Disconnected)?;
    let config = WebSocketConfig::default()
      .max_message_size(Some(limit))
      .max_frame_size(Some(limit));
    let transport = DeadlineStream {
      tcp: socket,
      deadline: Some(Instant::now() + handshake),
      calendar: self.scan_calendar.clone(),
    };
    let (mut ws, _) = client_tls_with_config(self.url.as_str(), transport, Some(config), None)
      .map_err(|_| QueryError::Disconnected)?;
    let socket = match ws.get_mut() {
      MaybeTlsStream::Plain(socket) => socket,
      MaybeTlsStream::Rustls(stream) => &mut stream.sock,
      _ => return Err(QueryError::Disconnected),
    };
    socket.deadline = None;
    socket
      .tcp
      .set_read_timeout(Some(HEARTBEAT_POLL))
      .map_err(|_| QueryError::Disconnected)?;
    Ok(Connection {
      ws,
      limit,
      event_limit: self.input_bytes,
      isolated: Vec::new(),
    })
  }

  pub fn admit_event(&self) -> Result<(), QueryError> {
    self
      .limits
      .acquire_event(&self.id, self.scan_deadline, self.scan_calendar.as_ref())
      .map(|_| ())
  }

  pub fn request(&self, ws: &mut Connection, message: ClientMessage) -> Result<(), QueryError> {
    self.request_before(ws, message, None)
  }

  fn request_before(
    &self,
    ws: &mut Connection,
    message: ClientMessage,
    deadline: Option<(u64, Instant)>,
  ) -> Result<(), QueryError> {
    let admitted = self.limits.acquire_request(
      &self.id,
      deadline.map(|(_, at)| at).or(self.scan_deadline),
      self.scan_calendar.as_ref(),
    )?;
    if self.stopping() {
      return Err(QueryError::Shutdown);
    }
    if self.scan_expired()
      || deadline.is_some_and(|(logical, at)| (self.clock)() >= logical || Instant::now() >= at)
    {
      return Err(QueryError::Timeout);
    }
    if self.scan_calendar.is_some()
      && let Some(at) = deadline.map(|(_, at)| at).or(self.scan_deadline)
    {
      ws.set_deadline(at);
    }
    let (verb, wire_id) = match &message {
      ClientMessage::Req(id, _) => ("REQ", id),
      ClientMessage::Count(id, _) => ("COUNT", id),
      ClientMessage::NegOpen(id, ..) => ("NEG-OPEN", id),
      ClientMessage::NegMsg(id, _) => ("NEG-MSG", id),
      _ => return Err(QueryError::Protocol(ProtocolDetail::Other)),
    };
    tracing::debug!(
      phase = "source_wire_request",
      source = self.id.expose(),
      run = self.scan_run,
      verb,
      wire_id = wire_id.expose(),
      monotonic_ns = admitted
    );
    ws.send(message)
  }

  fn receive<T>(
    &self,
    ws: &mut Connection,
    accept: impl FnMut(Incoming) -> Result<Option<T>, QueryError>,
  ) -> Result<T, QueryError> {
    self.receive_before(ws, self.deadline(1), accept)
  }

  fn deadline(&self, factor: u64) -> (u64, Instant) {
    let duration = self.timeout.saturating_mul(factor);
    let until = Instant::now() + Duration::from_secs(duration);
    (
      (self.clock)().saturating_add(duration),
      self
        .scan_deadline
        .map_or(until, |deadline| deadline.min(until)),
    )
  }

  fn receive_before<T>(
    &self,
    ws: &mut Connection,
    (expires, real_time): (u64, Instant),
    mut accept: impl FnMut(Incoming) -> Result<Option<T>, QueryError>,
  ) -> Result<T, QueryError> {
    ws.set_deadline(real_time);
    loop {
      // Reads wake every `HEARTBEAT_POLL`, so a stop request is seen that soon.
      if self.stopping() {
        return Err(QueryError::Shutdown);
      }
      if (self.clock)() >= expires || Instant::now() >= real_time || self.scan_expired() {
        return Err(QueryError::Timeout);
      }
      if let Some(message) = ws.read()? {
        if self.stopping() {
          return Err(QueryError::Shutdown);
        }
        if (self.clock)() >= expires || Instant::now() >= real_time || self.scan_expired() {
          return Err(QueryError::Timeout);
        }
        if let Some(result) = accept(message)? {
          return Ok(result);
        }
      }
    }
  }

  pub fn filter(window: Window, kind: u16) -> Filter {
    let mut filter = Filter::default();
    filter.kinds = Some(vec![kind]);
    filter.since = Some(window.since);
    filter.until = Some(window.until);
    filter
  }

  pub fn subscribe(&self, ws: &mut Connection, id: &Sensitive<String>) -> Result<(), QueryError> {
    self.subscribe_kinds(ws, id, &self.kinds)
  }

  pub fn subscribe_kinds(
    &self,
    ws: &mut Connection,
    id: &Sensitive<String>,
    kinds: &[u16],
  ) -> Result<(), QueryError> {
    let mut filter = Filter::default();
    filter.kinds = Some(kinds.to_vec());
    filter.limit = Some(0);
    self.request(ws, ClientMessage::Req(id.clone(), vec![filter]))
  }

  pub fn count(&self, window: Window, kind: u16) -> Result<Count, QueryError> {
    let mut ws = self.connect()?;
    let id = subscription("count");
    self.request(
      &mut ws,
      ClientMessage::Count(id.clone(), vec![Self::filter(window, kind)]),
    )?;
    self.receive(&mut ws, |message| match message {
      Incoming::Nostr(RelayMessage::Count(reply, count)) if reply == id => Ok(Some(count)),
      Incoming::Nostr(RelayMessage::Closed(..)) => Err(QueryError::Closed),
      _ => Ok(None),
    })
  }

  pub fn negotiate(
    &self,
    window: Window,
    kind: u16,
    local: &[(u64, EventId)],
    max_events: usize,
  ) -> Result<Difference, QueryError> {
    if local.len() > max_events {
      return Err(QueryError::Limit);
    }
    let total_deadline = self.deadline(4);
    let mut ws = self.connect_with_limit(self.neg_control_bytes)?;
    let mut client = NegClient::new(local.iter().copied(), NEG_FRAME_BYTES)
      .map_err(|_| QueryError::Protocol(ProtocolDetail::Other))?;
    let id = subscription("neg");
    let initial = client
      .start()
      .map_err(|_| QueryError::Protocol(ProtocolDetail::Other))?;
    self.request_before(
      &mut ws,
      ClientMessage::NegOpen(
        id.clone(),
        Self::filter(window, kind),
        Sensitive::new(initial),
      ),
      Some(total_deadline),
    )?;
    let mut difference = Difference::default();
    let mut stagnant = 0;
    for _ in 0..4096 {
      let before = difference.missing.len() + difference.extra.len();
      let per_round = self.deadline(1);
      let deadline = (
        total_deadline.0.min(per_round.0),
        total_deadline.1.min(per_round.1),
      );
      let frame = self.receive_before(&mut ws, deadline, |message| match message {
        Incoming::Nostr(RelayMessage::NegMsg(reply, frame)) if reply == id => Ok(Some(frame)),
        Incoming::Nostr(RelayMessage::NegErr(..)) | Incoming::ProtocolError => {
          Err(QueryError::Protocol(ProtocolDetail::Other))
        }
        Incoming::NegLimit => Err(QueryError::Limit),
        _ => Ok(None),
      })?;
      let round = client
        .receive(frame.expose())
        .map_err(|_| QueryError::Protocol(ProtocolDetail::Other))?;
      difference.missing.extend(round.remote_only);
      difference.extra.extend(round.local_only);
      if difference.missing.len() > max_events || difference.extra.len() > local.len() {
        return Err(QueryError::Limit);
      }
      let Some(next) = round.next else {
        if local.len() - difference.extra.len() + difference.missing.len() > max_events {
          return Err(QueryError::Limit);
        }
        ws.send(ClientMessage::NegClose(id))?;
        return Ok(difference);
      };
      if before == difference.missing.len() + difference.extra.len() {
        stagnant += 1;
        if stagnant >= 32 {
          return Err(QueryError::Protocol(ProtocolDetail::Other));
        }
      } else {
        stagnant = 0;
      }
      self.request_before(
        &mut ws,
        ClientMessage::NegMsg(id.clone(), Sensitive::new(next)),
        Some(total_deadline),
      )?;
    }
    Err(QueryError::Protocol(ProtocolDetail::Other))
  }

  pub fn query(&self, filter: Filter) -> Result<Vec<Event>, QueryError> {
    Ok(self.query_with(filter, None)?.events)
  }

  /// With `isolate`, an event that fails the strict decode is not a protocol
  /// failure if its readable `id` is one of the requested IDs. Anything else
  /// (no id, an unreadable id, an ID nobody asked for) still fails the query.
  fn query_with(
    &self,
    filter: Filter,
    isolate: Option<&BTreeSet<EventId>>,
  ) -> Result<Fetched, QueryError> {
    let id = subscription("req");
    let mut ws = self.connect()?;
    if isolate.is_some() {
      ws.isolate_events([id.clone()]);
    }
    self.request(
      &mut ws,
      ClientMessage::Req(id.clone(), vec![filter.clone()]),
    )?;
    let mut fetched = Fetched::default();
    let limit = filter.limit.unwrap_or(IDS_PER_REQUEST);
    let mut unique = BTreeSet::new();
    self.receive(&mut ws, |message| match message {
      Incoming::Nostr(RelayMessage::Event(reply, event)) if reply == id => {
        if fetched.events.len() + fetched.malformed.len() == limit || !unique.insert(event.id) {
          return Err(QueryError::Limit);
        }
        if !filter.matches(&event) {
          return Err(QueryError::Protocol(ProtocolDetail::ResponseFilter));
        }
        fetched.events.push(event);
        Ok(None)
      }
      Incoming::Malformed(frame) if frame.subscription == id => {
        let Some(malformed) = frame
          .id
          .filter(|id| isolate.is_some_and(|ids| ids.contains(id)))
        else {
          return Err(QueryError::Protocol(ProtocolDetail::WireDecode));
        };
        if fetched.events.len() + fetched.malformed.len() == limit || !unique.insert(malformed) {
          return Err(QueryError::Limit);
        }
        fetched.malformed.insert(malformed);
        if let Some(created_at) = frame.created_at {
          fetched.malformed_at.insert(malformed, created_at);
        }
        Ok(None)
      }
      Incoming::Nostr(RelayMessage::Eose(reply)) if reply == id => Ok(Some(())),
      Incoming::Nostr(RelayMessage::Closed(reply, _)) if reply == id => Err(QueryError::Closed),
      _ => Ok(None),
    })?;
    Ok(fetched)
  }

  pub fn fetch_limit(&self) -> usize {
    self
      .req_limit
      .unwrap_or(IDS_PER_REQUEST)
      .min(IDS_PER_REQUEST)
  }

  pub fn confirm_limit(&self) -> usize {
    self.req_limit.map_or(1, |n| n.min(IDS_PER_REQUEST))
  }

  /// Absence checks use this: a malformed reply is a protocol failure there,
  /// never "present" and never "absent".
  pub fn fetch(&self, ids: Vec<EventId>) -> Result<Vec<Event>, QueryError> {
    Ok(self.fetch_ids(ids, false)?.events)
  }

  fn fetch_ids(&self, ids: Vec<EventId>, isolate: bool) -> Result<Fetched, QueryError> {
    let requested = isolate.then(|| ids.iter().copied().collect::<BTreeSet<_>>());
    let mut filter = Filter::default();
    filter.limit = Some(ids.len());
    filter.ids = Some(ids);
    self.query_with(filter, requested.as_ref())
  }

  /// Fetch events the relay listed but Argus does not have. An event that
  /// cannot be decoded is reported in `malformed`, so it can be skipped on its
  /// own. Missing positive results can be retried when a relay has no cap
  /// contract.
  pub fn fetch_positive(&self, ids: &[EventId]) -> Result<Fetched, QueryError> {
    let mut fetched = self.fetch_ids(ids.to_vec(), true)?;
    if self.req_limit.is_none() && ids.len() > 1 && fetched.len() != ids.len() {
      let delivered: BTreeSet<_> = fetched
        .events
        .iter()
        .map(|event| event.id)
        .chain(fetched.malformed.iter().copied())
        .collect();
      for id in ids.iter().filter(|id| !delivered.contains(id)) {
        let more = self.fetch_ids(vec![*id], true)?;
        fetched.events.extend(more.events);
        fetched.malformed.extend(more.malformed);
        fetched.malformed_at.extend(more.malformed_at);
      }
    }
    Ok(fetched)
  }

  /// One page of the kind 5 history, newest first: `REQ {kinds:[5], until, limit}` (`until`
  /// inclusive; none for the newest). The relay answers the newest `limit` (or fewer, if it caps
  /// lower) events at or before `until`. An EVENT frame that fails the strict decode is counted
  /// and isolated, never a failure of the page; one that names another kind, a later time, an ID
  /// twice or more frames than `limit` is a protocol failure.
  /// `COUNT {kinds:[5], until}` (no `until` when `None`): the check that an empty page of the
  /// kind 5 history is its end, not a relay that answers with a bare EOSE.
  pub fn history_count(&self, until: Option<u64>) -> Result<Count, QueryError> {
    let mut filter = Filter::default();
    filter.kinds = Some(vec![5]);
    filter.until = until;
    let mut ws = self.connect()?;
    let id = subscription("count");
    self.request(&mut ws, ClientMessage::Count(id.clone(), vec![filter]))?;
    self.receive(&mut ws, |message| match message {
      Incoming::Nostr(RelayMessage::Count(reply, count)) if reply == id => Ok(Some(count)),
      Incoming::Nostr(RelayMessage::Closed(..)) => Err(QueryError::Closed),
      _ => Ok(None),
    })
  }

  pub fn history_page(&self, until: Option<u64>, limit: usize) -> Result<Page, QueryError> {
    self.page_of(vec![5], until, limit)
  }

  /// [`Self::history_page`] of other kinds.
  pub fn page_of(
    &self,
    kinds: Vec<u16>,
    until: Option<u64>,
    limit: usize,
  ) -> Result<Page, QueryError> {
    self.page_between(kinds, 0, until, limit)
  }

  /// [`Self::page_of`] back to `since`.
  pub fn page_between(
    &self,
    kinds: Vec<u16>,
    since: u64,
    until: Option<u64>,
    limit: usize,
  ) -> Result<Page, QueryError> {
    let mut filter = Filter::default();
    // Always name the kind: the relay refuses a filter that can match kinds 4 and 1059.
    filter.kinds = Some(kinds);
    filter.since = (since > 0).then_some(since);
    filter.until = until;
    filter.limit = Some(limit);
    let id = subscription("page");
    let mut ws = self.connect()?;
    ws.isolate_events([id.clone()]);
    self.request(
      &mut ws,
      ClientMessage::Req(id.clone(), vec![filter.clone()]),
    )?;
    let mut page = Page::default();
    let mut unique = BTreeSet::new();
    self.receive(&mut ws, |message| match message {
      Incoming::Nostr(RelayMessage::Event(reply, event)) if reply == id => {
        if page.frames == limit || !unique.insert(event.id) {
          return Err(QueryError::Limit);
        }
        if !filter.matches(&event) {
          return Err(QueryError::Protocol(ProtocolDetail::ResponseFilter));
        }
        page.frames += 1;
        page.see(event.created_at);
        page.events.push(event);
        Ok(None)
      }
      Incoming::Malformed(frame) if frame.subscription == id => {
        if page.frames == limit || frame.id.is_some_and(|id| !unique.insert(id)) {
          return Err(QueryError::Limit);
        }
        if frame
          .created_at
          .is_some_and(|created_at| until.is_some_and(|until| created_at > until))
        {
          return Err(QueryError::Protocol(ProtocolDetail::ResponseFilter));
        }
        page.frames += 1;
        frame.created_at.into_iter().for_each(|at| page.see(at));
        match (frame.created_at, frame.id) {
          (None, _) => page.untimed += 1,
          (Some(_), Some(id)) => {
            page.malformed.insert(id);
          }
          (Some(_), None) => page.anonymous += 1,
        }
        Ok(None)
      }
      Incoming::Nostr(RelayMessage::Eose(reply)) if reply == id => Ok(Some(())),
      Incoming::Nostr(RelayMessage::Closed(reply, _)) if reply == id => Err(QueryError::Closed),
      _ => Ok(None),
    })?;
    Ok(page)
  }

  pub fn latest(&self, since: u64, until: Option<u64>) -> Result<Option<Event>, QueryError> {
    let mut filter = Filter::default();
    filter.kinds = Some(self.kinds.clone());
    filter.limit = Some(1);
    filter.since = Some(since);
    filter.until = until;
    Ok(self.query(filter)?.pop())
  }
}

#[cfg(test)]
mod request_budget_tests {
  use super::*;

  fn at(base: Instant, ms: u64) -> Instant {
    base + Duration::from_millis(ms)
  }

  fn boosted(normal: u32, total: u32, base: Instant) -> Requests {
    let mut requests = Requests::new(normal, base);
    requests.total = Some(Total {
      bucket: Bucket::new(total, base),
      on: false,
    });
    requests
  }

  /// The reviewer's example: normal 2/s, total 4/s.
  #[test]
  fn history_credit_after_750_ms_is_not_spendable_by_ordinary_requests() {
    let base = Instant::now();
    let mut requests = boosted(2, 4, base);
    // Empty the ordinary bucket before the boost.
    assert!(requests.admit(base, false).is_ok());
    assert!(requests.admit(base, false).is_ok());
    assert!(requests.admit(base, false).is_err());
    assert!(requests.follow(true, base));

    let now = at(base, 750);
    assert!(
      requests.admit(now, true).is_ok(),
      "3 tokens earned in 750 ms"
    );
    // Ordinary traffic has earned 1.5 tokens in 750 ms, not the 2 that the
    // history request left behind in a shared balance.
    assert!(requests.admit(now, false).is_ok());
    let wait = requests.admit(now, false).unwrap_err();
    assert!(wait >= Duration::from_millis(240), "{wait:?}");
  }

  /// Greedy callers in both orders, a tick of 5 ms for 20 s.
  #[test]
  fn interleaved_admission_stays_within_both_budgets() {
    for ordinary_first in [true, false] {
      let base = Instant::now();
      let mut requests = boosted(2, 4, base);
      requests.follow(true, base);
      let (mut ordinary, mut history) = (0u32, 0u32);
      for tick in 1..=4000u64 {
        let now = at(base, tick * 5);
        for turn in 0..2 {
          let first = (turn == 0) == ordinary_first;
          while requests.admit(now, !first).is_ok() {
            if first {
              ordinary += 1;
            } else {
              history += 1;
            }
          }
        }
        let seconds = (tick * 5) as f64 / 1000.0;
        // Each bucket's burst is its rate; the total starts empty.
        assert!(
          f64::from(ordinary) <= 2.0 * seconds + 2.0 + 1e-9,
          "ordinary {ordinary} at {seconds}s"
        );
        assert!(
          f64::from(ordinary + history) <= 4.0 * seconds + 1e-9,
          "total {} at {seconds}s",
          ordinary + history
        );
      }
      // Nothing is wasted: the total is used up. Who gets it depends on who
      // asks first, which the budgets do not decide: a history scan that
      // always asks first can take all of it, but never more.
      assert!(ordinary + history >= 79, "{ordinary} + {history}");
      if ordinary_first {
        assert!(ordinary >= 39, "{ordinary} ordinary requests");
      }
    }
  }

  #[test]
  fn history_requests_use_only_what_ordinary_traffic_leaves_of_the_total() {
    let base = Instant::now();
    let mut requests = boosted(2, 4, base);
    requests.follow(true, base);
    let (mut ordinary, mut history) = (0u32, 0u32);
    // Ordinary traffic asks first every tick and is limited by its own rate.
    for tick in 1..=2000u64 {
      let now = at(base, tick * 5);
      while requests.admit(now, false).is_ok() {
        ordinary += 1;
      }
      while requests.admit(now, true).is_ok() {
        history += 1;
      }
    }
    // 10 s: ordinary at most 2/s (+ burst), the history scan the remaining 2/s.
    assert!((20..=22).contains(&ordinary), "{ordinary}");
    assert!((17..=20).contains(&history), "{history}");
  }

  #[test]
  fn outside_the_boost_only_the_ordinary_bucket_exists() {
    let base = Instant::now();
    let mut off = boosted(2, 4, base);
    let mut plain = Requests::new(2, base);
    // Same decisions as a source without the setting, for history and ordinary
    // requests alike.
    for tick in 0..400u64 {
      let now = at(base, tick * 7);
      let history = tick % 3 == 0;
      assert_eq!(
        off.admit(now, history).is_ok(),
        plain.admit(now, history).is_ok(),
        "tick {tick}"
      );
    }
  }

  #[test]
  fn the_boost_starts_empty_and_drops_its_credit_when_it_ends() {
    let base = Instant::now();
    let mut requests = boosted(2, 4, base);
    assert!(!requests.follow(false, base), "no change while off");
    assert!(requests.follow(true, at(base, 100)));
    assert!(!requests.follow(true, at(base, 100)), "reported once");
    // The history scan waits for its own tokens at the start...
    assert!(requests.admit(at(base, 100), true).is_err());
    // ...earns up to the total...
    assert!(requests.admit(at(base, 100 + 2000), true).is_ok());
    // ...and what it saved is gone when the boost ends and starts again.
    assert!(requests.follow(false, at(base, 2200)));
    assert!(requests.follow(true, at(base, 2300)));
    assert!(requests.admit(at(base, 2300), true).is_err());
    // While off, a history request is an ordinary one.
    assert!(requests.follow(false, at(base, 2400)));
    assert!(requests.admit(at(base, 2400), true).is_ok());
  }

  /// The kind 5 history lane has its own events budget (2,000/s by
  /// default); every other lane keeps `events_per_second`, and neither takes from the other.
  #[test]
  fn the_history_scan_takes_events_from_its_own_bucket() {
    let limits = RateLimits::new(3, 10).with_history_events(5);
    let history = limits.history_scan();
    let now = Instant::now();
    let take = |limits: &RateLimits| limits.event_bucket().lock().unwrap().take(now).is_ok();
    for _ in 0..5 {
      assert!(take(&history));
    }
    assert!(!take(&history), "the history budget is 5");
    for _ in 0..3 {
      assert!(take(&limits), "ordinary events kept their 3");
    }
    assert!(!take(&limits));

    // Without the setting the history scan shares the ordinary bucket.
    let plain = RateLimits::new(3, 10);
    let history = plain.history_scan();
    for _ in 0..3 {
      assert!(take(&history));
    }
    assert!(!take(&plain));
  }

  #[test]
  fn a_waiting_ordinary_request_is_told_the_longer_wait() {
    let base = Instant::now();
    let mut requests = boosted(2, 4, base);
    requests.follow(true, base);
    // Total empty, ordinary full: the wait is the total's (250 ms).
    let wait = requests.admit(base, false).unwrap_err();
    assert!(
      wait >= Duration::from_millis(249) && wait <= Duration::from_millis(251),
      "{wait:?}"
    );
  }
}

#[cfg(test)]
mod page_tests {
  use super::*;

  #[test]
  fn a_walk_passes_what_it_cannot_read() {
    let page = |oldest, frames| Page {
      oldest,
      frames,
      ..Page::default()
    };
    assert_eq!(page(Some(7), 3).next(None, 10).unwrap(), Some(7));
    assert_eq!(page(Some(7), 1).next(Some(7), 10).unwrap(), Some(6));
    assert_eq!(page(Some(0), 1).next(Some(0), 10).unwrap(), None);
    assert_eq!(page(None, 0).next(Some(7), 10).unwrap(), None);
    assert_eq!(page(None, 1).next(Some(7), 10).unwrap(), None);
    assert!(page(None, 10).next(Some(7), 10).is_err());
  }
}
