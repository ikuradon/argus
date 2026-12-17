//! The entrance (v3 §6): with `upstream_url` set, a REQ or COUNT whose filters all carry `search`
//! stays with Argus and everything else goes to the upstream relay, over one upstream WebSocket
//! per client connection that carries the client's address in `X-Forwarded-For`. Relayed frames
//! pass through as text: they are never indexed, cached or logged. Argus reads only their verb and
//! ids: to route them, to keep the two sides' subscription ids apart, and to answer what was in
//! flight when the upstream connection ends.
//!
//! Subscription ids: the client's REQ and COUNT ids are one space shared with Argus's searches.
//! Each upstream REQ or COUNT gets an id of Argus's own on the upstream connection (`r1`, `c2`,
//! ...), so a frame of an old subscription can never be taken for a new one of the same client id.
//! Every frame of it is queued with that subscription's [`Ticket`]; the client's writer drops it
//! if the subscription was closed or replaced (by a search, a new REQ or a CLOSE) in the meantime.

use std::{
  collections::{HashMap, HashSet},
  net::IpAddr,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::{
  net::TcpStream,
  sync::{OwnedSemaphorePermit, Semaphore, mpsc},
  task::AbortHandle,
};
use tokio_tungstenite::{
  WebSocketStream, client_async_with_config,
  tungstenite::{
    Message,
    client::IntoClientRequest,
    http::{HeaderValue, Request},
    protocol::WebSocketConfig,
  },
};

use crate::ws::{Output, ReadDeadline};

/// The upstream relay could not be reached (or the client's connection to it is ending).
pub(crate) const UNAVAILABLE: &str = "error: relay unavailable";
/// The connection's queue towards the upstream relay is full, or no upstream connection is free.
pub(crate) const BUSY: &str = "error: relay busy";
/// The close reason when the client's upstream connection ended.
pub(crate) const LOST: &str = "relay connection lost";
/// A REQ or COUNT may not mix search filters (Argus) with other filters (the upstream relay).
pub(crate) const MIXED: &str = "unsupported: search and filters without search in one request";
/// The connection holds `upstream_max_subscriptions` upstream subscriptions (or COUNTs) already.
pub(crate) const TOO_MANY: &str = "error: too many subscriptions";
/// The upstream relay sent a message larger than Argus accepts; that upstream connection ended.
pub(crate) const TOO_LARGE: &str = "error: relay message too large";

/// Connect and WebSocket handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// After a failed connect, no client connects for about this long (jittered); their messages wait.
#[cfg(not(test))]
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(10);
#[cfg(test)]
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1);
/// How long messages for the upstream relay wait for it to come back before they are answered as
/// unavailable (a relay restart is usually shorter).
#[cfg(not(test))]
const HOLD_WHILE_DOWN: Duration = Duration::from_secs(30);
#[cfg(test)]
const HOLD_WHILE_DOWN: Duration = Duration::from_secs(3);
/// After a lost connection, about this long (jittered) before the client connection is closed.
const CLOSE_AFTER_LOSS: Duration = Duration::from_secs(2);
/// An upstream COUNT unanswered this long no longer counts against the limit.
const COUNT_ANSWER: Duration = Duration::from_secs(30);
/// Connects (and handshakes) in progress at once over all clients.
const CONNECTING: usize = 16;
/// Room for the client's id in place of Argus's in a relayed frame.
const ID_ROOM: usize = 64 * 1024;
/// The largest `upstream_max_message_length`: a relayed frame must fit the client's output.
const MAX_UPSTREAM_MESSAGE: usize = crate::ws::MAX_PENDING_BYTES - 2 * ID_ROOM;
/// Bytes waiting to be written upstream per client connection, at least (a follow list REQ is tens
/// of KiB, and a client replays all of its REQs at once after a reconnect).
const QUEUE_BYTES_MIN: usize = 512 * 1024;
/// How long a relayed frame may wait for room in the client's output before the client is
/// dropped as slow (the upstream connection is not read meanwhile).
const SLOW_CLIENT: Duration = Duration::from_secs(30);
/// Messages waiting to be written upstream, per client connection.
const QUEUE_MESSAGES: usize = 256;
/// EVENT and AUTH ids awaiting their `OK`, per client connection (beyond it they are not tracked
/// and get no answer if the connection is lost).
const PENDING_OK: usize = 256;

/// The configured upstream relay and the limits shared by all client connections.
pub(crate) struct Upstream {
  url: url::Url,
  host: String,
  port: u16,
  max_subscriptions: usize,
  /// Bytes waiting to be written upstream, per client connection.
  queue_bytes: usize,
  /// The largest message accepted from the relay (`upstream_max_message_length`).
  max_message: usize,
  /// Codec growth for relayed frames over all client connections: its own pool, so large relayed
  /// frames never take the codec memory searches share.
  pub(crate) codec: Arc<Semaphore>,
  /// Upstream connections open at once (`upstream_max_connections`).
  connections: Arc<Semaphore>,
  /// Upstream connections per client address (an IPv6 /64), `upstream_max_connections_per_ip`.
  clients: Mutex<HashMap<IpAddr, usize>>,
  per_ip: usize,
  connecting: Arc<Semaphore>,
  /// After a failed connect: no client connects before this.
  down_until: Mutex<Option<Instant>>,
  /// A connect failed and none has succeeded since: one connect at a time tries the relay.
  suspect: AtomicBool,
  probing: AtomicBool,
}

impl Upstream {
  /// `None` without `upstream_url`; an error for a URL that is not `ws://host[:port][/path]`.
  pub fn from_config(config: &argus_proto::ServeConfig) -> anyhow::Result<Option<Arc<Self>>> {
    let Some(raw) = config.upstream_url.as_deref() else {
      return Ok(None);
    };
    let url = url::Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid upstream_url"))?;
    anyhow::ensure!(
      url.scheme() == "ws"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none(),
      "upstream_url must be a ws:// URL without credentials"
    );
    let host = url
      .host_str()
      .ok_or_else(|| anyhow::anyhow!("upstream_url needs a host"))?
      .trim_start_matches('[')
      .trim_end_matches(']')
      .to_owned();
    let port = url.port_or_known_default().unwrap_or(80);
    anyhow::ensure!(
      (1..=4096).contains(&config.upstream_max_subscriptions),
      "upstream_max_subscriptions must be between 1 and 4096"
    );
    anyhow::ensure!(
      (1..=config.ws_connections.min(4096)).contains(&config.upstream_max_connections),
      "upstream_max_connections must be between 1 and ws_connections (at most 4096)"
    );
    anyhow::ensure!(
      (1..=config.upstream_max_connections).contains(&config.upstream_max_connections_per_ip),
      "upstream_max_connections_per_ip must be between 1 and upstream_max_connections"
    );
    // a relayed frame, with the client's id, must fit the client's output and write buffer
    anyhow::ensure!(
      (64 * 1024..=MAX_UPSTREAM_MESSAGE).contains(&config.upstream_max_message_length),
      "upstream_max_message_length must be between 64 KiB and 3,968 KiB"
    );
    let max_message = config.upstream_max_message_length;
    let queue_bytes = QUEUE_BYTES_MIN.max(4 * config.max_message_length);
    let codec = crate::ws::codec_growth(max_message + ID_ROOM);
    // per upstream connection at worst: a frame being read and its copy with the client's id
    // waiting for room, the client's queued relayed frames, the queue towards the relay, the
    // message being written with tungstenite's buffer, and the client codec's growth for one
    // relayed frame
    let per_link =
      3 * max_message + 2 * ID_ROOM + queue_bytes + 3 * config.max_message_length + codec;
    anyhow::ensure!(
      config
        .upstream_max_connections
        .checked_mul(per_link)
        .is_some_and(|total| total <= 1 << 30),
      "upstream_max_connections x the per-connection buffers must stay within 1 GiB"
    );
    Ok(Some(Arc::new(Self {
      url,
      host,
      port,
      max_subscriptions: config.upstream_max_subscriptions,
      queue_bytes,
      max_message,
      codec: Arc::new(Semaphore::new(
        (config.upstream_max_connections * codec).min(Semaphore::MAX_PERMITS),
      )),
      connections: Arc::new(Semaphore::new(config.upstream_max_connections)),
      clients: Mutex::default(),
      per_ip: config.upstream_max_connections_per_ip,
      connecting: Arc::new(Semaphore::new(CONNECTING)),
      down_until: Mutex::default(),
      suspect: AtomicBool::new(false),
      probing: AtomicBool::new(false),
    })))
  }

  fn request(&self, ip: IpAddr) -> Option<Request<()>> {
    let mut request = self.url.as_str().into_client_request().ok()?;
    // the client's address only (no chain): the upstream relay trusts this header from Argus
    request.headers_mut().insert(
      "X-Forwarded-For",
      HeaderValue::from_str(&ip.to_string()).ok()?,
    );
    Some(request)
  }

  /// Bytes of relayed frames that may wait in one client's output: one largest upstream message
  /// with the client's id.
  pub(crate) fn relayed_pending(&self) -> usize {
    self.max_message + ID_ROOM
  }

  /// The end of the pause after a failed connect, while it lasts.
  fn down_until(&self) -> Option<Instant> {
    let at = (*self.down_until.lock().unwrap())?;
    (Instant::now() < at).then_some(at)
  }

  fn pause(&self) {
    self.suspect.store(true, Ordering::Release);
    let until = Instant::now() + jitter(RETRY_AFTER_FAILURE);
    let mut down = self.down_until.lock().unwrap();
    if down.is_none_or(|at| at < until) {
      *down = Some(until);
    }
  }

  /// One upstream connection for a client at `ip`: within the total and the address's share.
  fn slot(self: &Arc<Self>, ip: IpAddr) -> Option<Slot> {
    let key = address_key(ip);
    {
      let mut clients = self.clients.lock().unwrap();
      let count = clients.entry(key).or_default();
      if *count >= self.per_ip {
        return None;
      }
      *count += 1;
    }
    // dropped without a permit, it gives the address's share back
    let mut slot = Slot {
      upstream: Arc::clone(self),
      key,
      _permit: None,
    };
    slot._permit = Some(Arc::clone(&self.connections).try_acquire_owned().ok()?);
    Some(slot)
  }
}

/// The address a client's share is counted under: IPv4 as is, IPv6 by its /64.
fn address_key(ip: IpAddr) -> IpAddr {
  match ip.to_canonical() {
    IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from_bits(
      v6.to_bits() & (u128::MAX << 64),
    )),
    v4 => v4,
  }
}

/// The one connect that tries a relay that failed (released when it ends, however it ends).
struct Probe<'a>(&'a AtomicBool);

impl Drop for Probe<'_> {
  fn drop(&mut self) {
    self.0.store(false, Ordering::Release);
  }
}

/// A held upstream connection slot (released with the upstream task).
struct Slot {
  upstream: Arc<Upstream>,
  key: IpAddr,
  _permit: Option<OwnedSemaphorePermit>,
}

impl Drop for Slot {
  fn drop(&mut self) {
    let mut clients = self.upstream.clients.lock().unwrap();
    if let Some(count) = clients.get_mut(&self.key) {
      *count -= 1;
      if *count == 0 {
        clients.remove(&self.key);
      }
    }
  }
}

/// `base` scaled by a random factor in [0.5, 1.5): clients that lost the relay together do not
/// come back together.
fn jitter(base: Duration) -> Duration {
  let mut byte = [0];
  let _ = SystemRandom::new().fill(&mut byte);
  base / 2 + base * u32::from(byte[0]) / 256
}

/// Where a client message goes.
pub(crate) enum Route {
  /// Argus answers it (search REQ/COUNT, or a message the search path refuses as malformed).
  Local,
  /// `CLOSE` of a subscription id (Argus's or the upstream relay's).
  Close(String),
  /// A REQ or COUNT that mixes search filters with others.
  Mixed(String, Claim),
  /// To the upstream relay.
  Relay(Relayed),
}

pub(crate) struct Relayed {
  pub kind: Kind,
  text: String,
}

/// What a relayed message is, for the ids and for the answer when it cannot go.
pub(crate) enum Kind {
  Req(String),
  Count(String),
  /// EVENT or AUTH, with the event id (the answer is an `OK`).
  Event(Option<String>),
  /// `NEG-OPEN` (true) or `NEG-MSG` (false) of a negentropy session (NIP-77).
  Neg(String, bool),
  NegClose(String),
  Other,
}

impl Kind {
  /// The id space of a REQ or COUNT.
  pub fn claim(&self) -> Option<Claim> {
    match self {
      Self::Req(_) => Some(Claim::Req),
      Self::Count(_) => Some(Claim::Count),
      _ => None,
    }
  }

  /// The subscription id the client chose, checked like Argus's own ids.
  pub fn id(&self) -> Option<&str> {
    match self {
      Self::Req(id) | Self::Count(id) | Self::Neg(id, _) | Self::NegClose(id) => Some(id),
      Self::Event(_) | Self::Other => None,
    }
  }
}

#[derive(Deserialize)]
struct SearchProbe<'a> {
  #[serde(borrow, default)]
  search: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct IdProbe {
  #[serde(default)]
  id: Option<String>,
}

fn string(value: Option<&&RawValue>) -> Option<String> {
  serde_json::from_str(value?.get()).ok()
}

fn json(value: &str) -> String {
  serde_json::to_string(value).expect("a string serializes")
}

/// `text` (a JSON array) with its second element replaced by the string `id`.
fn with_id(text: &str, id: &str) -> Option<String> {
  let items = serde_json::from_str::<Vec<&RawValue>>(text).ok()?;
  let id = json(id);
  let mut out = String::with_capacity(text.len() + id.len());
  out.push('[');
  out.push_str(items.first()?.get());
  out.push(',');
  out.push_str(&id);
  for item in items.get(2..).unwrap_or_default() {
    out.push(',');
    out.push_str(item.get());
  }
  out.push(']');
  Some(out)
}

/// Routes one client message (text as received). Only the verb, the id and the presence of
/// `search` in each filter are read.
pub(crate) fn classify(text: &str) -> Route {
  let Ok(items) = serde_json::from_str::<Vec<&RawValue>>(text) else {
    return Route::Local;
  };
  let Some(verb) = string(items.first()) else {
    return Route::Local;
  };
  let relay = |kind| {
    Route::Relay(Relayed {
      kind,
      text: text.to_owned(),
    })
  };
  match verb.as_str() {
    "REQ" | "COUNT" => {
      let Some(id) = string(items.get(1)) else {
        return Route::Local;
      };
      let filters = &items[2..];
      let mut searches = 0;
      for filter in filters {
        match serde_json::from_str::<SearchProbe>(filter.get()) {
          Ok(probe) => searches += usize::from(probe.search.is_some()),
          // not an object: the search path reports it as malformed
          Err(_) => return Route::Local,
        }
      }
      if !filters.is_empty() && searches == filters.len() {
        Route::Local
      } else if searches > 0 {
        Route::Mixed(
          id,
          if verb == "REQ" {
            Claim::Req
          } else {
            Claim::Count
          },
        )
      } else if verb == "REQ" {
        relay(Kind::Req(id))
      } else {
        relay(Kind::Count(id))
      }
    }
    "CLOSE" => string(items.get(1)).map_or(Route::Local, Route::Close),
    "EVENT" | "AUTH" => {
      let id = items
        .get(1)
        .and_then(|event| serde_json::from_str::<IdProbe>(event.get()).ok())
        .and_then(|probe| probe.id);
      relay(Kind::Event(id))
    }
    "NEG-OPEN" | "NEG-MSG" | "NEG-CLOSE" => match string(items.get(1)) {
      Some(id) if verb == "NEG-CLOSE" => relay(Kind::NegClose(id)),
      Some(id) => relay(Kind::Neg(id, verb == "NEG-OPEN")),
      None => relay(Kind::Other),
    },
    _ => relay(Kind::Other),
  }
}

/// The answer to a relayed message that could not go (or whose outcome was lost).
fn refusal(kind: &Kind, reason: &str) -> Option<String> {
  Some(match kind {
    Kind::Req(id) | Kind::Count(id) => format!("[\"CLOSED\",{},{}]", json(id), json(reason)),
    Kind::Event(Some(id)) => format!("[\"OK\",{},false,{}]", json(id), json(reason)),
    Kind::Neg(id, _) => format!("[\"NEG-ERR\",{},{}]", json(id), json(reason)),
    Kind::Event(None) | Kind::NegClose(_) | Kind::Other => {
      format!("[\"NOTICE\",{}]", json(reason))
    }
  })
}

/// Whether frames of one upstream subscription may still reach the client: false once the client
/// closed or replaced it. Checked again by the client's writer just before a frame is sent.
#[derive(Default)]
pub(crate) struct Ticket(AtomicBool);

impl Ticket {
  pub(crate) fn new() -> Arc<Self> {
    Arc::new(Self(AtomicBool::new(true)))
  }

  pub fn alive(&self) -> bool {
    self.0.load(Ordering::Acquire)
  }

  pub(crate) fn retire(&self) {
    self.0.store(false, Ordering::Release);
  }
}

/// Which of the client's two upstream id spaces: a REQ and a COUNT of one id live side by side, as
/// on a relay of its own.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Claim {
  Req,
  Count,
}

/// An upstream REQ or COUNT of the client.
struct Owned {
  backend: String,
  ticket: Arc<Ticket>,
  /// Queued, then written (a COUNT's answer is awaited from here).
  since: Instant,
  /// Written upstream: only then does ending it need an upstream CLOSE.
  sent: bool,
  /// Its text and its bytes in the queue towards the relay until written (the queue carries only
  /// the id): both go at once if the client ends it first.
  text: Option<String>,
  queued: Option<OwnedSemaphorePermit>,
}

#[derive(Default)]
struct Routes {
  /// By the client's id.
  owned: HashMap<(Claim, String), Owned>,
  /// Argus's upstream id -> the client's.
  backend: HashMap<String, (Claim, String)>,
  /// EVENT and AUTH ids sent upstream whose `OK` has not come back.
  pending_ok: HashSet<String>,
  /// Open negentropy sessions (NIP-77), by the client's id.
  negs: HashSet<String>,
  next: u64,
}

impl Routes {
  fn claims(&self, claim: Claim) -> usize {
    self.owned.keys().filter(|(c, _)| *c == claim).count()
  }

  /// Ends the client's claim on `id` (its ticket too): `None` when it held none, else the upstream
  /// REQ id when one must be closed (a REQ not yet written is dropped from the queue instead).
  fn release(&mut self, claim: Claim, id: &str) -> Option<Option<String>> {
    let owned = self.owned.remove(&(claim, id.to_owned()))?;
    self.backend.remove(&owned.backend);
    owned.ticket.retire();
    Some((claim == Claim::Req && owned.sent).then_some(owned.backend))
  }

  /// The text of a queued REQ or COUNT about to be written, if the client still holds it; from now
  /// on ending it needs an upstream CLOSE, and a COUNT's answer is awaited from now.
  fn mark_sent(&mut self, backend: &str, now: Instant) -> Option<String> {
    let key = self.backend.get(backend)?.clone();
    let owned = self.owned.get_mut(&key)?;
    owned.sent = true;
    owned.since = now;
    owned.queued = None;
    owned.text.take()
  }

  /// COUNTs the relay has not answered for [`COUNT_ANSWER`] are forgotten (a relay without NIP-45
  /// may answer with a `NOTICE`, which names no id), so they do not hold the limit.
  fn expire_counts(&mut self, now: Instant) {
    let old: Vec<_> = self
      .owned
      .iter()
      .filter(|((claim, _), owned)| {
        *claim == Claim::Count && now.duration_since(owned.since) >= COUNT_ANSWER
      })
      .map(|((_, id), _)| id.clone())
      .collect();
    for id in old {
      self.release(Claim::Count, &id);
    }
  }

  /// Forgets a request that never went upstream (the client already got its refusal).
  fn forget(&mut self, kind: &Kind, backend: Option<&str>) {
    match kind {
      Kind::Req(id) | Kind::Count(id) => {
        let key = (kind.claim().unwrap_or(Claim::Req), id.clone());
        if let Some(backend) = backend
          && self.owned.get(&key).is_some_and(|o| o.backend == backend)
        {
          self.owned.remove(&key);
          self.backend.remove(backend);
        }
      }
      Kind::Event(Some(id)) => {
        self.pending_ok.remove(id);
      }
      Kind::Neg(id, true) => {
        self.negs.remove(id);
      }
      _ => {}
    }
  }
}

struct Shared {
  routes: Mutex<Routes>,
  /// Bytes of messages waiting to be written upstream.
  bytes: Arc<Semaphore>,
  /// The upstream slot of a connection that ended on an oversized message: the client connection
  /// keeps it (with the relay codec memory it took) until it closes or opens its next one.
  slot: Mutex<Option<Slot>>,
}

struct Outgoing {
  text: String,
  /// Argus's id of an upstream REQ or COUNT: not written if the client ended it meanwhile.
  backend: Option<String>,
  /// The queue bytes of other messages (a REQ's or COUNT's are held by its route).
  _bytes: Option<OwnedSemaphorePermit>,
}

struct Link {
  tx: mpsc::Sender<Outgoing>,
  /// CLOSEs of upstream subscriptions already written: never refused (at most one per
  /// subscription the client held), written before the queued messages. A REQ still queued is
  /// skipped instead, so a CLOSE never overtakes its REQ.
  closes: mpsc::UnboundedSender<String>,
  task: AbortHandle,
}

/// One client connection's side of the entrance.
pub(crate) struct Relay {
  upstream: Arc<Upstream>,
  ip: IpAddr,
  shared: Arc<Shared>,
  link: Option<Link>,
}

impl Drop for Relay {
  fn drop(&mut self) {
    if let Some(link) = &self.link {
      link.task.abort();
    }
  }
}

impl Relay {
  pub fn new(upstream: Arc<Upstream>, ip: IpAddr) -> Self {
    let bytes = Arc::new(Semaphore::new(upstream.queue_bytes));
    Self {
      upstream,
      ip,
      shared: Arc::new(Shared {
        routes: Mutex::default(),
        bytes,
        slot: Mutex::default(),
      }),
      link: None,
    }
  }

  /// Whether the client holds subscriptions upstream (they only receive, so they are pinged
  /// like live searches instead of closed as idle).
  pub fn holds_subscriptions(&self) -> bool {
    !self.shared.routes.lock().unwrap().owned.is_empty()
  }

  /// `id` leaves the upstream side for the given claims (a search, a CLOSE, a mixed request or a
  /// new REQ or COUNT of that id): an upstream subscription is closed and nothing more of it
  /// reaches the client. True when the upstream relay held the id.
  pub fn release(&mut self, id: &str, claims: &[Claim]) -> bool {
    let mut held = false;
    let mut closes = Vec::new();
    {
      let mut routes = self.shared.routes.lock().unwrap();
      for &claim in claims {
        if let Some(close) = routes.release(claim, id) {
          held = true;
          closes.extend(close);
        }
      }
    }
    if let Some(link) = &self.link {
      for backend in closes {
        // a closed channel: that connection is gone and holds nothing any more
        let _ = link.closes.send(format!("[\"CLOSE\",{}]", json(&backend)));
      }
    }
    held
  }

  /// Sends one message upstream, connecting first if needed. A message that cannot go is answered
  /// at once (`CLOSED`, `OK` false, `NEG-ERR` or `NOTICE`).
  pub fn send(&mut self, output: &Arc<Output>, message: Relayed) {
    let metrics = &output.server.metrics;
    let Relayed { kind, mut text } = message;
    // a REQ (COUNT) replaces the REQ (COUNT) the client held under that id
    if let (Some(claim), Some(id)) = (kind.claim(), kind.id()) {
      self.release(id, &[claim]);
    }
    let mut backend = None;
    {
      let mut routes = self.shared.routes.lock().unwrap();
      let max = self.upstream.max_subscriptions;
      if matches!(kind, Kind::Count(_)) {
        routes.expire_counts(Instant::now());
      }
      let full = match &kind {
        Kind::Req(_) => routes.claims(Claim::Req) >= max,
        Kind::Count(_) => routes.claims(Claim::Count) >= max,
        Kind::Neg(id, true) => !routes.negs.contains(id) && routes.negs.len() >= max,
        _ => false,
      };
      if full {
        drop(routes);
        metrics.relay_rejected("subscriptions");
        refuse(output, &kind, TOO_MANY);
        return;
      }
      match &kind {
        Kind::Req(id) | Kind::Count(id) => {
          let claim = kind.claim().unwrap_or(Claim::Req);
          routes.next += 1;
          let id_upstream = format!(
            "{}{:x}",
            if claim == Claim::Req { 'r' } else { 'c' },
            routes.next
          );
          let Some(rewritten) = with_id(&text, &id_upstream) else {
            return;
          };
          text = rewritten;
          routes
            .backend
            .insert(id_upstream.clone(), (claim, id.clone()));
          routes.owned.insert(
            (claim, id.clone()),
            Owned {
              backend: id_upstream.clone(),
              ticket: Ticket::new(),
              since: Instant::now(),
              sent: false,
              text: None,
              queued: None,
            },
          );
          backend = Some(id_upstream);
        }
        Kind::Event(Some(id)) if routes.pending_ok.len() < PENDING_OK => {
          routes.pending_ok.insert(id.clone());
        }
        Kind::Neg(id, true) => {
          routes.negs.insert(id.clone());
        }
        Kind::NegClose(id) => {
          routes.negs.remove(id);
        }
        _ => {}
      }
    }
    let fail = |this: &Self, reason: &'static str, why: &'static str| {
      this
        .shared
        .routes
        .lock()
        .unwrap()
        .forget(&kind, backend.as_deref());
      metrics.relay_rejected(why);
      refuse(output, &kind, reason);
    };
    let size = u32::try_from(text.len().max(1)).unwrap_or(u32::MAX);
    let Ok(permit) = Arc::clone(&self.shared.bytes).try_acquire_many_owned(size) else {
      fail(self, BUSY, "busy");
      return;
    };
    // a REQ's or COUNT's text and queue bytes go as soon as the client ends it, written or not:
    // its route keeps them, the queue only its id
    let (text, permit) = match (kind.claim(), kind.id(), &backend) {
      (Some(claim), Some(id), Some(_)) => {
        let mut routes = self.shared.routes.lock().unwrap();
        match routes.owned.get_mut(&(claim, id.to_owned())) {
          Some(owned) => {
            owned.queued = Some(permit);
            owned.text = Some(text);
            (String::new(), None)
          }
          None => (text, Some(permit)),
        }
      }
      _ => (text, Some(permit)),
    };
    let mut outgoing = Outgoing {
      text,
      backend: backend.clone(),
      _bytes: permit,
    };
    if let Some(link) = &self.link {
      if !link.tx.is_closed() {
        match link.tx.try_send(outgoing) {
          Ok(()) => return,
          Err(mpsc::error::TrySendError::Full(_)) => {
            fail(self, BUSY, "busy");
            return;
          }
          Err(mpsc::error::TrySendError::Closed(back)) => outgoing = back,
        }
      }
      // the connection ended: a lost one closes the client connection shortly; after a failed
      // one, a new one only once the old one has answered for what it held
      if !link.task.is_finished() {
        fail(self, UNAVAILABLE, "unavailable");
        return;
      }
      self.link = None;
    }
    let parked = self.shared.slot.lock().unwrap().take();
    let Some(slot) = parked.or_else(|| self.upstream.slot(self.ip)) else {
      fail(self, BUSY, "busy");
      return;
    };
    let (tx, rx) = mpsc::channel(QUEUE_MESSAGES);
    let (closes, closes_rx) = mpsc::unbounded_channel();
    tx.try_send(outgoing)
      .unwrap_or_else(|_| unreachable!("a new channel has room"));
    let task = tokio::spawn(run(
      Arc::clone(&self.upstream),
      self.ip,
      Arc::clone(&self.shared),
      (rx, closes_rx),
      Arc::clone(output),
      slot,
    ));
    self.link = Some(Link {
      tx,
      closes,
      task: task.abort_handle(),
    });
  }
}

fn refuse(output: &Output, kind: &Kind, reason: &str) {
  if let Some(text) = refusal(kind, reason) {
    output.relayed(text);
  }
}

type Socket = WebSocketStream<ReadDeadline<TcpStream>>;

/// The client connection is closing.
async fn stopped(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
  let _ = shutdown.wait_for(|stopped| *stopped).await;
}

enum Attempt {
  Connected(Box<Socket>),
  Failed,
  /// Another client's connect failed while this one waited for its turn: not tried.
  Paused,
}

async fn connect(upstream: &Upstream, ip: IpAddr) -> Attempt {
  let Some(request) = upstream.request(ip) else {
    return Attempt::Failed;
  };
  // small buffers: one upstream connection per client connection
  let config = WebSocketConfig::default()
    .read_buffer_size(16 * 1024)
    .write_buffer_size(0)
    .max_write_buffer_size(2 * upstream.max_message.max(upstream.queue_bytes))
    .max_message_size(Some(upstream.max_message))
    .max_frame_size(Some(upstream.max_message));
  let Ok(_connecting) = Arc::clone(&upstream.connecting).acquire_owned().await else {
    return Attempt::Failed;
  };
  if upstream.down_until().is_some() {
    return Attempt::Paused;
  }
  let socket = tokio::time::timeout(CONNECT_TIMEOUT, async {
    let tcp = TcpStream::connect((upstream.host.as_str(), upstream.port))
      .await
      .ok()?;
    let _ = tcp.set_nodelay(true);
    // the handshake answer, then every frame, must arrive within the read deadline once started
    client_async_with_config(request, ReadDeadline::client(tcp), Some(config))
      .await
      .ok()
      .map(|(socket, _)| socket)
  })
  .await
  .ok()
  .flatten();
  socket.map_or(Attempt::Failed, |socket| {
    Attempt::Connected(Box::new(socket))
  })
}

/// One upstream connection: connects, then writes what the client sends and passes back what the
/// relay answers, until either side ends. Holds one of `upstream_max_connections` meanwhile.
async fn run(
  upstream: Arc<Upstream>,
  ip: IpAddr,
  shared: Arc<Shared>,
  (mut rx, mut closes): (mpsc::Receiver<Outgoing>, mpsc::UnboundedReceiver<String>),
  output: Arc<Output>,
  slot: Slot,
) {
  let metrics = Arc::clone(&output.server.metrics);
  let mut shutdown = output.shutdown.subscribe();
  // While the relay is down (a restart), the client's messages wait in the queue for up to
  // HOLD_WHILE_DOWN, with one connect per pause over all clients; then they are answered.
  let hold_until = tokio::time::Instant::now() + HOLD_WHILE_DOWN;
  let socket = loop {
    if tokio::time::Instant::now() >= hold_until {
      break None;
    }
    if let Some(at) = upstream.down_until() {
      let at = tokio::time::Instant::from_std(at);
      if at >= hold_until {
        break None;
      }
      tokio::select! {
        () = tokio::time::sleep_until(at) => {}
        () = stopped(&mut shutdown) => return,
      }
    }
    // after a failure, one connect tries the relay again for everyone; the others wait for it
    let _probe = if upstream.suspect.load(Ordering::Acquire) {
      if upstream.probing.swap(true, Ordering::AcqRel) {
        tokio::select! {
          () = tokio::time::sleep(Duration::from_millis(100)) => {}
          () = stopped(&mut shutdown) => return,
        }
        continue;
      }
      Some(Probe(&upstream.probing))
    } else {
      None
    };
    let attempt = tokio::select! {
      attempt = tokio::time::timeout_at(hold_until, connect(&upstream, ip)) => attempt,
      () = stopped(&mut shutdown) => return,
    };
    match attempt {
      Ok(Attempt::Connected(socket)) => {
        upstream.suspect.store(false, Ordering::Release);
        break Some(*socket);
      }
      Ok(Attempt::Paused) => {}
      Ok(Attempt::Failed) => {
        metrics.relay_connection("failed");
        upstream.pause();
      }
      Err(_) => break None,
    }
  };
  let Some(mut socket) = socket else {
    refuse_all(&shared, &mut rx, &output, UNAVAILABLE).await;
    return;
  };
  metrics.relay_connection("connected");
  loop {
    let text = tokio::select! {
      biased;
      () = stopped(&mut shutdown) => return,
      close = closes.recv() => close,
      message = rx.recv() => {
        // the client connection ended: its Relay (and the senders) are gone
        let Some(message) = message else { return };
        // a REQ or COUNT the client ended while it waited is not written (nor closed later)
        match &message.backend {
          None => Some(message.text),
          Some(backend) => shared.routes.lock().unwrap().mark_sent(backend, Instant::now()),
        }
      }
      frame = socket.next() => match frame {
        Some(Ok(Message::Text(text))) => {
          if !deliver(&shared, &output, text.as_str()).await {
            return;
          }
          // reading stopped while the client's output was full: a frame begun meanwhile gets a
          // new deadline
          socket.get_mut().resume();
          None
        }
        // Pings are answered while reading; binary frames are not Nostr
        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_))) => None,
        // the relay sent more than Argus accepts: what the client held there is answered, and the
        // client connection stays (a reconnect would only meet the same message again)
        Some(Err(tokio_tungstenite::tungstenite::Error::Capacity(_))) => {
          metrics.relay_connection("too_large");
          drop(socket);
          // the client connection keeps its upstream slot: it holds relay codec memory now
          *shared.slot.lock().unwrap() = Some(slot);
          refuse_all(&shared, &mut rx, &output, TOO_LARGE).await;
          return;
        }
        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
      },
    };
    if let Some(text) = text {
      metrics.relay_message("to_upstream");
      let sent = tokio::time::timeout(
        crate::generation::WORK,
        socket.send(Message::Text(text.into())),
      )
      .await
      .is_ok_and(|result| result.is_ok());
      if !sent {
        break;
      }
    }
  }
  metrics.relay_connection("lost");
  // What the relay held for this client (subscriptions, authentication, publishes in flight) is
  // gone. As when a relay of its own drops it, the client connection is closed (after a short
  // random delay, so the clients of a restarting relay come back spread out) and the client
  // reconnects, subscribes and authenticates again. Until then, upstream messages are refused.
  rx.close();
  drop(socket);
  tokio::select! {
    () = tokio::time::sleep(jitter(CLOSE_AFTER_LOSS)) => output.relay_lost.notify_one(),
    () = stopped(&mut shutdown) => {}
  }
}

/// The connection never opened (or ended on an oversized message): every upstream REQ and COUNT
/// of the client gets `CLOSED` and every EVENT or AUTH awaiting its `OK` gets `OK` false, with
/// `reason`. Answers about a subscription the client replaced meanwhile are dropped by their
/// ticket.
async fn refuse_all(
  shared: &Shared,
  rx: &mut mpsc::Receiver<Outgoing>,
  output: &Output,
  reason: &'static str,
) {
  rx.close();
  while rx.try_recv().is_ok() {}
  let (subs, events, negs) = {
    let mut routes = shared.routes.lock().unwrap();
    let subs: Vec<_> = routes
      .owned
      .iter()
      .map(|((_, id), owned)| (id.clone(), Arc::clone(&owned.ticket)))
      .collect();
    let answers = (
      subs,
      routes.pending_ok.drain().collect::<Vec<_>>(),
      routes.negs.drain().collect::<Vec<_>>(),
    );
    // nothing of it is held any more (a search or new REQ that takes one of these ids later
    // finds nothing to close)
    routes.owned.clear();
    routes.backend.clear();
    answers
  };
  let mut answers = Vec::new();
  for (id, ticket) in subs {
    answers.extend(refusal(&Kind::Req(id), reason).map(|text| (text, Some(ticket))));
  }
  for id in events {
    answers.extend(refusal(&Kind::Event(Some(id)), reason).map(|text| (text, None)));
  }
  for id in negs {
    answers.extend(refusal(&Kind::Neg(id, false), reason).map(|text| (text, None)));
  }
  for (text, ticket) in answers {
    if !wait_queue(output, text, ticket).await {
      break;
    }
  }
}

/// One frame from the upstream relay, with the client's id back in place of Argus's upstream id.
/// Frames of a subscription the client no longer holds are dropped. False when the client is gone
/// or too slow.
async fn deliver(shared: &Shared, output: &Output, text: &str) -> bool {
  let metrics = &output.server.metrics;
  let mut ticket = None;
  let mut frame = None;
  if let Ok(items) = serde_json::from_str::<Vec<&RawValue>>(text)
    && let Some(verb) = string(items.first())
    && let Some(id) = string(items.get(1))
  {
    let mut routes = shared.routes.lock().unwrap();
    match verb.as_str() {
      "EVENT" | "EOSE" | "CLOSED" | "COUNT" => {
        let Some(key) = routes.backend.get(&id).cloned() else {
          drop(routes);
          metrics.relay_message("dropped");
          return true;
        };
        let Some(owned) = routes.owned.get(&key) else {
          return true;
        };
        ticket = Some(Arc::clone(&owned.ticket));
        // a CLOSED ends the subscription (or answers a refused COUNT), a COUNT answers once
        if verb == "CLOSED" || verb == "COUNT" {
          routes.owned.remove(&key);
          routes.backend.remove(&id);
        }
        frame = with_id(text, &key.1);
      }
      "OK" => {
        routes.pending_ok.remove(&id);
      }
      "NEG-ERR" => {
        routes.negs.remove(&id);
      }
      _ => {}
    }
  }
  metrics.relay_message("from_upstream");
  wait_queue(output, frame.unwrap_or_else(|| text.to_owned()), ticket).await
}

/// Queues a relayed frame for the client, waiting while its relay allowance is full (the upstream
/// connection is not read meanwhile). False when the client is gone or stayed full too long.
async fn wait_queue(output: &Output, mut text: String, ticket: Option<Arc<Ticket>>) -> bool {
  let deadline = tokio::time::Instant::now() + SLOW_CLIENT;
  loop {
    let drained = output.drained.notified();
    tokio::pin!(drained);
    drained.as_mut().enable();
    match output.try_relayed(text, ticket.clone()) {
      Ok(true) => return true,
      Ok(false) => return false,
      Err(back) => text = back,
    }
    // room frees when this client's writer sends a frame
    if tokio::time::timeout_at(deadline, drained).await.is_err() {
      output.slow();
      return false;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn kind(text: &str) -> &'static str {
    match classify(text) {
      Route::Local => "local",
      Route::Close(_) => "close",
      Route::Mixed(..) => "mixed",
      Route::Relay(Relayed { kind, .. }) => match kind {
        Kind::Req(_) => "req",
        Kind::Count(_) => "count",
        Kind::Event(Some(_)) => "event",
        Kind::Event(None) => "event-no-id",
        Kind::Neg(_, true) => "neg-open",
        Kind::Neg(_, false) => "neg-msg",
        Kind::NegClose(_) => "neg-close",
        Kind::Other => "other",
      },
    }
  }

  #[test]
  fn search_requests_stay_and_the_rest_is_relayed() {
    assert_eq!(kind(r#"["REQ","a",{"search":"猫"}]"#), "local");
    assert_eq!(
      kind(r#"["REQ","a",{"search":"猫"},{"search":"犬","kinds":[1]}]"#),
      "local"
    );
    assert_eq!(kind(r#"["REQ","a",{"kinds":[1]}]"#), "req");
    assert_eq!(kind(r#"["REQ","a",{"search":null,"kinds":[1]}]"#), "req");
    assert_eq!(kind(r#"["REQ","a"]"#), "req");
    assert_eq!(
      kind(r#"["REQ","a",{"search":"猫"},{"kinds":[1]}]"#),
      "mixed"
    );
    assert_eq!(kind(r#"["COUNT","a",{"search":"猫"}]"#), "local");
    assert_eq!(kind(r#"["COUNT","a",{"kinds":[4]}]"#), "count");
    assert_eq!(
      kind(r#"["COUNT","a",{"kinds":[4]},{"search":"x"}]"#),
      "mixed"
    );
    assert_eq!(kind(r#"["CLOSE","a"]"#), "close");
    assert_eq!(kind(r#"["EVENT",{"id":"ab","kind":1}]"#), "event");
    assert_eq!(kind(r#"["AUTH",{"id":"ab","kind":22242}]"#), "event");
    assert_eq!(kind(r#"["EVENT",{"kind":1}]"#), "event-no-id");
    assert_eq!(kind(r#"["NEG-OPEN","n",{},"61"]"#), "neg-open");
    assert_eq!(kind(r#"["NEG-MSG","n","61"]"#), "neg-msg");
    assert_eq!(kind(r#"["NEG-CLOSE","n"]"#), "neg-close");
    assert_eq!(kind(r#"["SOMETHING"]"#), "other");
    // malformed: the search path answers it as before
    assert_eq!(kind(r#"{"REQ":1}"#), "local");
    assert_eq!(kind(r#"["REQ",1,{}]"#), "local");
    assert_eq!(kind(r#"["REQ","a",1]"#), "local");
    assert_eq!(kind("not json"), "local");
  }

  #[test]
  fn ids_are_swapped_and_the_rest_kept_byte_for_byte() {
    assert_eq!(
      with_id(r##"["REQ","a",{"kinds":[1]}, {"#e":["x"]}]"##, "r1").unwrap(),
      r##"["REQ","r1",{"kinds":[1]},{"#e":["x"]}]"##
    );
    assert_eq!(
      with_id(r#"["EVENT","r1",{"content":"あ \"q\""}]"#, "a\"b").unwrap(),
      r#"["EVENT","a\"b",{"content":"あ \"q\""}]"#
    );
    assert_eq!(with_id(r#"["REQ","a"]"#, "r2").unwrap(), r#"["REQ","r2"]"#);
    assert!(with_id("[]", "x").is_none());
  }

  #[test]
  fn refusals_name_the_request() {
    assert_eq!(
      refusal(&Kind::Req("a\"b".into()), UNAVAILABLE).unwrap(),
      r#"["CLOSED","a\"b","error: relay unavailable"]"#
    );
    assert_eq!(
      refusal(&Kind::Event(Some("ab".into())), BUSY).unwrap(),
      r#"["OK","ab",false,"error: relay busy"]"#
    );
    assert_eq!(
      refusal(&Kind::Neg("n".into(), true), TOO_MANY).unwrap(),
      r#"["NEG-ERR","n","error: too many subscriptions"]"#
    );
    assert_eq!(
      refusal(&Kind::Other, UNAVAILABLE).unwrap(),
      r#"["NOTICE","error: relay unavailable"]"#
    );
  }

  #[test]
  fn jitter_stays_within_half_and_one_and_a_half() {
    for _ in 0..100 {
      let d = jitter(Duration::from_secs(10));
      assert!(
        d >= Duration::from_secs(5) && d < Duration::from_secs(15),
        "{d:?}"
      );
    }
  }

  /// A relay without NIP-45 answers COUNT with a NOTICE (no id): such COUNTs stop holding the
  /// limit after a while; REQs are kept.
  #[test]
  fn unanswered_counts_stop_holding_the_limit() {
    let mut routes = Routes::default();
    let now = Instant::now();
    let long_ago = now.checked_sub(COUNT_ANSWER * 2).unwrap();
    for (claim, id, since) in [
      (Claim::Count, "old", long_ago),
      (Claim::Count, "new", now),
      (Claim::Req, "old", long_ago),
    ] {
      let backend = format!("{claim:?}-{id}");
      routes.backend.insert(backend.clone(), (claim, id.into()));
      routes.owned.insert(
        (claim, id.into()),
        Owned {
          backend,
          ticket: Ticket::new(),
          since,
          sent: true,
          text: None,
          queued: None,
        },
      );
    }
    routes.expire_counts(now);
    assert_eq!(routes.claims(Claim::Count), 1);
    assert_eq!(routes.claims(Claim::Req), 1);
    assert!(routes.owned.contains_key(&(Claim::Count, "new".into())));
    assert!(!routes.backend.contains_key("Count-old"));
    // a CLOSE also ends a COUNT the relay never answered, and closes only the REQ upstream
    assert_eq!(routes.release(Claim::Count, "new"), Some(None));
    assert_eq!(
      routes.release(Claim::Req, "old"),
      Some(Some("Req-old".into()))
    );
    assert_eq!(routes.release(Claim::Req, "old"), None);
  }

  #[test]
  fn an_address_share_is_counted_per_ipv4_address_and_ipv6_64() {
    let key = |ip: &str| address_key(ip.parse().unwrap());
    assert_eq!(key("192.0.2.1"), key("192.0.2.1"));
    assert_ne!(key("192.0.2.1"), key("192.0.2.2"));
    assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
    assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
    assert_eq!(key("::ffff:192.0.2.1"), key("192.0.2.1"));
  }

  /// A queued REQ keeps its text in its route: ending it drops the text and its queue bytes at
  /// once; writing it takes the text and starts a COUNT's wait for its answer.
  #[test]
  fn a_queued_request_lives_in_its_route_until_written() {
    let mut routes = Routes::default();
    let queue = Arc::new(Semaphore::new(1000));
    let long_ago = Instant::now().checked_sub(COUNT_ANSWER * 2).unwrap();
    for (claim, id, backend) in [(Claim::Req, "a", "r1"), (Claim::Count, "c", "c2")] {
      routes.backend.insert(backend.into(), (claim, id.into()));
      routes.owned.insert(
        (claim, id.into()),
        Owned {
          backend: backend.into(),
          ticket: Ticket::new(),
          since: long_ago,
          sent: false,
          text: Some(format!("[\"REQ\",\"{backend}\"]")),
          queued: Some(Arc::clone(&queue).try_acquire_many_owned(400).unwrap()),
        },
      );
    }
    assert_eq!(queue.available_permits(), 200);
    // ended before it was written: text and bytes go, no upstream CLOSE
    assert_eq!(routes.release(Claim::Req, "a"), Some(None));
    assert_eq!(queue.available_permits(), 600);
    assert_eq!(routes.mark_sent("r1", Instant::now()), None);
    // written: the text comes out, the bytes go back, the COUNT's 30 s start now
    let now = Instant::now();
    assert_eq!(
      routes.mark_sent("c2", now).as_deref(),
      Some(r#"["REQ","c2"]"#)
    );
    assert_eq!(queue.available_permits(), 1000);
    routes.expire_counts(now);
    assert_eq!(routes.claims(Claim::Count), 1);
  }

  #[test]
  fn the_upstream_message_limit_fits_the_clients_output() {
    let config = |length: usize| argus_proto::ServeConfig {
      upstream_url: Some("ws://relay/".into()),
      upstream_max_message_length: length,
      upstream_max_connections: 8,
      ..Default::default()
    };
    assert!(Upstream::from_config(&config(1_376_256)).is_ok());
    assert!(Upstream::from_config(&config(MAX_UPSTREAM_MESSAGE)).is_ok());
    assert!(Upstream::from_config(&config(MAX_UPSTREAM_MESSAGE + 1)).is_err());
    assert!(Upstream::from_config(&config(8 << 20)).is_err());
    const { assert!(MAX_UPSTREAM_MESSAGE + ID_ROOM < crate::ws::MAX_PENDING_BYTES) };
  }

  #[test]
  fn only_plain_ws_urls_without_credentials_are_accepted() {
    let config = |url: &str| argus_proto::ServeConfig {
      upstream_url: Some(url.into()),
      ..Default::default()
    };
    let upstream = Upstream::from_config(&config("ws://relay:7777/"))
      .unwrap()
      .unwrap();
    assert_eq!((upstream.host.as_str(), upstream.port), ("relay", 7777));
    let upstream = Upstream::from_config(&config("ws://[::1]/"))
      .unwrap()
      .unwrap();
    assert_eq!((upstream.host.as_str(), upstream.port), ("::1", 80));
    for bad in [
      "wss://relay/",
      "http://relay/",
      "ws://user:pw@relay/",
      "ws://relay/#x",
      "relay:7777",
    ] {
      assert!(Upstream::from_config(&config(bad)).is_err(), "{bad}");
    }
    assert!(
      Upstream::from_config(&argus_proto::ServeConfig::default())
        .unwrap()
        .is_none()
    );
    let request = Upstream::from_config(&config("ws://relay:7777/"))
      .unwrap()
      .unwrap()
      .request("192.0.2.7".parse().unwrap())
      .unwrap();
    assert_eq!(request.headers()["X-Forwarded-For"], "192.0.2.7");
  }
}
