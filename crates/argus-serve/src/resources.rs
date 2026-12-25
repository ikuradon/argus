use std::{
  collections::HashMap,
  net::IpAddr,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
  },
  time::{Duration, Instant},
};

use argus_proto::ServeConfig;
use hyper::{HeaderMap, header::HeaderName};
use ipnet::IpNet;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

use crate::{Failure, Result, search::Budget, view::WORK};

pub(crate) const INITIAL_REQUESTS: usize = 1_024;
pub(crate) const INITIAL_REQUESTS_PER_WS: usize = 32;
const INITIAL_REQUESTS_PER_IP: usize = 512;
pub(crate) const INITIAL_CAPACITY: Failure = Failure::new(
  429,
  "initial_request_capacity",
  "rate-limited: initial request capacity",
);
pub(crate) const INITIAL_WAIT_EXCEEDED: Failure =
  Failure::new(503, "initial_wait_exceeded", "error: initial search busy");
pub(crate) const INITIAL_WORKER_UNHEALTHY: Failure = Failure::new(
  503,
  "initial_worker_unhealthy",
  "error: initial search worker unavailable",
);

const MAX_IPS: usize = 8192;
const IDLE: Duration = Duration::from_secs(300);
pub(crate) const HTTP_PAGE_CLASS_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const WS_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

const PROXY_HEADERS: usize = 64;
pub(crate) const SUBSCRIPTION_BYTES: usize = 64 * 1024 * 1024;
const SUBSCRIPTION_VERSION_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const WS_CODEC_BASE_BYTES: usize = 32 * 1024;
pub(crate) const WS_BACKING_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const CLIENT_SUBSCRIPTION_BYTES: usize = 8 * 1024 * 1024;
const SUBSCRIPTION_LIMIT: Failure = Failure::new(
  503,
  "subscription_limit_global",
  "error: subscription limit",
);
const SUBSCRIPTION_IP_LIMIT: Failure = Failure::new(
  503,
  "subscription_limit_ip",
  "error: client subscription limit",
);
const IP_RATE_TABLE_FULL: Failure =
  Failure::new(429, "ip_rate_table_full", "rate-limited: client table full");
const SUBSCRIPTION_MEMORY: Failure = Failure::new(
  503,
  "subscription_memory",
  "error: subscription memory limit",
);
const FORWARDING: Failure = Failure::new(
  400,
  "forwarded_client_required",
  "invalid: forwarded client required",
);

struct Tokens {
  at: Instant,
  tokens: f64,
}

impl Tokens {
  fn new(now: Instant, capacity: usize) -> Self {
    Self {
      at: now,
      tokens: capacity as f64,
    }
  }

  fn charge(&mut self, now: Instant, per_minute: usize, capacity: usize, cost: usize) -> bool {
    let added = now.saturating_duration_since(self.at).as_secs_f64() * per_minute as f64 / 60.0;
    self.tokens = (self.tokens + added).min(capacity as f64);
    self.at = now;
    if self.tokens < cost as f64 {
      return false;
    }
    self.tokens -= cost as f64;
    true
  }
}

struct Bucket {
  seen: Instant,
  requests: Tokens,
  static_requests: Tokens,
  ws_commands: Tokens,
  ws_bytes: Tokens,
  subscriptions: usize,
  subscription_bytes: usize,
  initial_requests: usize,
}

impl Bucket {
  fn new(now: Instant, config: &ServeConfig) -> Self {
    Self {
      seen: now,
      requests: Tokens::new(now, config.request_burst as usize),
      static_requests: Tokens::new(now, STATIC_BURST),
      ws_commands: Tokens::new(now, (config.request_burst as usize).max(64)),
      ws_bytes: Tokens::new(now, ws_byte_burst(config)),
      subscriptions: 0,
      subscription_bytes: 0,
      initial_requests: 0,
    }
  }
}

/// Static WebUI files use their own per-client bucket so that loading the page
/// never spends the search/NIP-11 request budget (docs/history/s5-design.md §10.1).
pub const STATIC_PER_MINUTE: usize = 120;
pub const STATIC_BURST: usize = 40;
pub const STATIC_CONCURRENCY: usize = 32;

fn ws_byte_burst(config: &ServeConfig) -> usize {
  (4 * config.max_message_length).max(64 * 1024)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
  Http,
  Ws,
}

struct AdmissionLimit {
  connections: Arc<Semaphore>,
  proxy_headers: Arc<Semaphore>,
  clients: Mutex<HashMap<IpAddr, usize>>,
  per_ip: usize,
  client_limit: Failure,
}

impl AdmissionLimit {
  fn new(total: usize, per_ip: usize, client_limit: Failure) -> Self {
    Self {
      connections: Arc::new(Semaphore::new(total)),
      proxy_headers: Arc::new(Semaphore::new(
        PROXY_HEADERS.min(total.saturating_sub(1).max(1)),
      )),
      clients: Mutex::default(),
      per_ip,
      client_limit,
    }
  }

  fn add_client(&self, ip: IpAddr) -> Result<()> {
    let mut clients = self.clients.lock().unwrap();
    let count = clients.entry(ip).or_default();
    if *count >= self.per_ip {
      return Err(self.client_limit);
    }
    *count += 1;
    Ok(())
  }

  fn remove_client(&self, ip: IpAddr) {
    let mut clients = self.clients.lock().unwrap();
    let count = clients.get_mut(&ip).expect("connection was charged");
    *count -= 1;
    if *count == 0 {
      clients.remove(&ip);
    }
  }
}

#[derive(Default)]
struct Buckets {
  entries: HashMap<IpAddr, Bucket>,
  last_prune: Option<Instant>,
}

pub(crate) struct Limits {
  pub config: ServeConfig,
  proxies: Vec<IpNet>,
  buckets: Mutex<Buckets>,
  http: AdmissionLimit,
  ws: AdmissionLimit,
  subscriptions: Arc<Semaphore>,
  initial_requests: Arc<Semaphore>,
  pub subscriptions_per_ip: usize,
  pub subscription_memory: Arc<Semaphore>,
  pub ws_decode: Arc<Semaphore>,
  pub cursor_requests: Arc<Semaphore>,
  pub body: Arc<Semaphore>,
  pub http_requests: Arc<Semaphore>,
  pub static_http: Arc<Semaphore>,
  pub responses: Arc<Semaphore>,
  pub http_first_output: Arc<Semaphore>,
  pub http_cursor_output: Arc<Semaphore>,
  pub ws_output: Arc<Semaphore>,
  pub ws_codec_base: Arc<Semaphore>,
  pub ws_backing: Arc<Semaphore>,
  pub queries: Workers,
  pub background_queries: Workers,
  pub ws_initial_queries: Arc<Semaphore>,
  /// Counts API requests (`/api/aggregate`) at once: [`AGGREGATES`].
  pub aggregates: Arc<Semaphore>,
  /// The clients with a counts API request in progress (one each).
  aggregate_ips: Mutex<std::collections::HashSet<IpAddr>>,
  pub live: LiveWorker,
}

/// The most counts API requests (`/api/aggregate`) answered at once, one per client.
pub(crate) const AGGREGATES: usize = 2;

/// A counts API request in progress: one of [`AGGREGATES`], and its client's only one.
pub(crate) struct AggregateSlot {
  _permit: OwnedSemaphorePermit,
  ip: IpAddr,
  limits: Arc<Limits>,
}

impl Drop for AggregateSlot {
  fn drop(&mut self) {
    self.limits.aggregate_ips.lock().unwrap().remove(&self.ip);
  }
}

impl Limits {
  /// A counts API slot for `ip`; None when all are taken or `ip` already holds one.
  pub fn aggregate(self: &Arc<Self>, ip: IpAddr) -> Option<AggregateSlot> {
    let permit = Arc::clone(&self.aggregates).try_acquire_owned().ok()?;
    if !self.aggregate_ips.lock().unwrap().insert(ip) {
      return None;
    }
    Some(AggregateSlot {
      _permit: permit,
      ip,
      limits: Arc::clone(self),
    })
  }
}

impl Limits {
  pub fn new(config: ServeConfig) -> anyhow::Result<Arc<Self>> {
    let proxies = config
      .trusted_proxies
      .iter()
      .map(|s| s.parse())
      .collect::<std::result::Result<_, _>>()
      .map_err(|_| anyhow::anyhow!("invalid serve trusted proxy"))?;
    let subscriptions_per_ip = config.max_subscriptions_per_ip.unwrap_or_else(|| {
      let connections = config
        .http_connections_per_ip
        .saturating_add(config.ws_connections_per_ip);
      connections
        .saturating_mul(4)
        .clamp(32, 1024)
        .min(config.max_total_subscriptions)
    });
    let isolated = [config.listen, config.ws_listen]
      .iter()
      .all(|addr| addr.ip().is_loopback());
    anyhow::ensure!(
      (1..=512).contains(&config.http_connections)
        && (1..=4096).contains(&config.ws_connections)
        && (1..=config.http_connections).contains(&config.http_connections_per_ip)
        && (1..=config.ws_connections).contains(&config.ws_connections_per_ip)
        && (1..=100).contains(&config.max_limit)
        && (1..=config.max_limit).contains(&config.default_limit)
        && (1..=32).contains(&config.max_subscriptions)
        && (1..=8).contains(&config.max_filters)
        && (1024..=512 * 1024).contains(&config.max_message_length)
        && config.ws_connections * (64 * 1024 + config.max_message_length * 3)
          <= 1024 * 1024 * 1024
        && (1..=4096).contains(&config.max_total_subscriptions)
        && (1..=config.max_total_subscriptions).contains(&subscriptions_per_ip)
        && (1..=SUBSCRIPTION_BYTES).contains(&config.subscription_memory_per_ip)
        && (isolated
          || (config.subscription_memory_per_ip <= CLIENT_SUBSCRIPTION_BYTES
            && config.http_connections_per_ip <= 64
            && config.ws_connections_per_ip <= 64
            && subscriptions_per_ip <= 512))
        && matches!(config.socket_buffer_bytes, 32768 | 65536)
        && (1..=64).contains(&config.max_subid_length)
        && config.requests_per_minute > 0
        && config.request_burst > 0
        && config.live_park_max > 0
        && config.ws_max_lifetime > 0,
      "invalid serve limits"
    );
    let ws_capacity = config.ws_connections;
    Ok(Arc::new(Self {
      http: AdmissionLimit::new(
        config.http_connections,
        config.http_connections_per_ip,
        Failure::RATE,
      ),
      ws: AdmissionLimit::new(
        config.ws_connections,
        config.ws_connections_per_ip,
        Failure::BUSY,
      ),
      subscriptions: Arc::new(Semaphore::new(config.max_total_subscriptions)),
      initial_requests: Arc::new(Semaphore::new(INITIAL_REQUESTS)),
      subscriptions_per_ip,
      config,
      proxies,
      buckets: Mutex::default(),
      subscription_memory: Arc::new(Semaphore::new(SUBSCRIPTION_BYTES)),
      ws_decode: Arc::new(Semaphore::new(16 * 1024 * 1024)),
      cursor_requests: Arc::new(Semaphore::new(4)),
      body: Arc::new(Semaphore::new(32)),
      http_requests: Arc::new(Semaphore::new(36)),
      static_http: Arc::new(Semaphore::new(STATIC_CONCURRENCY)),
      responses: Arc::new(Semaphore::new(8)),
      http_first_output: Arc::new(Semaphore::new(HTTP_PAGE_CLASS_BYTES)),
      http_cursor_output: Arc::new(Semaphore::new(HTTP_PAGE_CLASS_BYTES)),
      ws_output: Arc::new(Semaphore::new(WS_OUTPUT_BYTES)),
      ws_codec_base: Arc::new(Semaphore::new(ws_capacity)),
      ws_backing: Arc::new(Semaphore::new(
        WS_BACKING_BYTES - ws_capacity * WS_CODEC_BASE_BYTES,
      )),
      queries: Workers::new(4, 32),
      background_queries: Workers::new(4, 16),
      // Leave four admission slots for HTTP continuations.
      ws_initial_queries: Arc::new(Semaphore::new(16)),
      aggregates: Arc::new(Semaphore::new(AGGREGATES)),
      aggregate_ips: Mutex::default(),
      live: LiveWorker::default(),
    }))
  }

  pub fn ws_backing_bytes(&self) -> usize {
    WS_BACKING_BYTES
      - self.ws_backing.available_permits()
      - self.ws_codec_base.available_permits() * WS_CODEC_BASE_BYTES
  }

  fn with_bucket<T>(
    &self,
    ip: IpAddr,
    use_bucket: impl FnOnce(&mut Bucket, Instant) -> Result<T>,
  ) -> Result<T> {
    let now = Instant::now();
    let mut buckets = self.buckets.lock().unwrap();
    if buckets.entries.len() >= MAX_IPS && !buckets.entries.contains_key(&ip) {
      if buckets
        .last_prune
        .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
      {
        buckets.last_prune = Some(now);
        buckets.entries.retain(|_, value| {
          value.subscriptions != 0
            || value.initial_requests != 0
            || value.subscription_bytes != 0
            || now.saturating_duration_since(value.seen) < IDLE
        });
      }
      if buckets.entries.len() >= MAX_IPS {
        return Err(IP_RATE_TABLE_FULL);
      }
    }
    let bucket = buckets
      .entries
      .entry(ip)
      .or_insert_with(|| Bucket::new(now, &self.config));
    bucket.seen = now;
    use_bucket(bucket, now)
  }

  fn admission(&self, endpoint: Endpoint) -> &AdmissionLimit {
    match endpoint {
      Endpoint::Http => &self.http,
      Endpoint::Ws => &self.ws,
    }
  }

  pub fn connect(self: &Arc<Self>, endpoint: Endpoint, peer: IpAddr) -> Result<Connection> {
    let limit = self.admission(endpoint);
    let slot = Arc::clone(&limit.connections)
      .try_acquire_owned()
      .map_err(|_| Failure::BUSY)?;
    let peer = peer.to_canonical();
    let pending = if self.trusted(peer) {
      Some(
        Arc::clone(&limit.proxy_headers)
          .try_acquire_owned()
          .map_err(|_| Failure::BUSY)?,
      )
    } else {
      limit.add_client(peer)?;
      None
    };
    Ok(Connection {
      limits: Arc::clone(self),
      endpoint,
      ip: pending.is_none().then_some(peer),
      peer,
      pending,
      _slot: slot,
    })
  }

  pub fn request(&self, ip: IpAddr) -> Result<()> {
    match self.request_delay(ip)? {
      None => Ok(()),
      Some(_) => Err(Failure::RATE),
    }
  }

  pub fn static_request(&self, ip: IpAddr) -> Result<()> {
    self.with_bucket(ip, |bucket, now| {
      if bucket
        .static_requests
        .charge(now, STATIC_PER_MINUTE, STATIC_BURST, 1)
      {
        Ok(())
      } else {
        Err(Failure::RATE)
      }
    })
  }

  pub async fn wait_request(&self, ip: IpAddr, until: Instant) -> Result<()> {
    loop {
      if Instant::now() >= until {
        return Err(Failure::RATE);
      }
      let Some(delay) = self.request_delay(ip)? else {
        return Ok(());
      };
      let wakes = (Instant::now() + delay).min(until);
      tokio::time::sleep_until(wakes.into()).await;
    }
  }

  fn request_delay(&self, ip: IpAddr) -> Result<Option<Duration>> {
    self.with_bucket(ip, |bucket, now| {
      let rate = self.config.requests_per_minute as usize;
      if bucket
        .requests
        .charge(now, rate, self.config.request_burst as usize, 1)
      {
        Ok(None)
      } else {
        let next = (1.0 - bucket.requests.tokens) * 60.0 / rate as f64;
        Ok(Some(
          Duration::from_secs_f64(next).max(Duration::from_millis(1)),
        ))
      }
    })
  }

  pub fn ws_message(&self, ip: IpAddr, bytes: usize) -> Result<()> {
    self.with_bucket(ip, |bucket, now| {
      if bucket.ws_commands.charge(
        now,
        (self.config.requests_per_minute as usize).max(600),
        (self.config.request_burst as usize).max(64),
        1,
      ) && bucket.ws_bytes.charge(
        now,
        ws_byte_burst(&self.config) * 8,
        ws_byte_burst(&self.config),
        bytes,
      ) {
        Ok(())
      } else {
        Err(Failure::new(
          429,
          "ws_input_rate",
          "rate-limited: retry later",
        ))
      }
    })
  }

  #[cfg(test)]
  pub fn subscription_slots_available(&self) -> usize {
    self.subscriptions.available_permits()
  }

  pub fn reserved_live_subscriptions(&self) -> usize {
    self.config.max_total_subscriptions - self.subscriptions.available_permits()
  }

  pub fn subscription_slot(self: &Arc<Self>, ip: IpAddr) -> Result<SubscriptionSlot> {
    let permit = Arc::clone(&self.subscriptions)
      .try_acquire_owned()
      .map_err(|_| SUBSCRIPTION_LIMIT)?;
    self.with_bucket(ip, |bucket, _| {
      if bucket.subscriptions >= self.subscriptions_per_ip {
        return Err(SUBSCRIPTION_IP_LIMIT);
      }
      bucket.subscriptions += 1;
      Ok(SubscriptionSlot {
        limits: Arc::clone(self),
        ip,
        _permit: permit,
      })
    })
  }

  pub fn initial_count(&self) -> usize {
    INITIAL_REQUESTS - self.initial_requests.available_permits()
  }

  pub fn initial_request(
    self: &Arc<Self>,
    ip: IpAddr,
    connection: OwnedSemaphorePermit,
  ) -> Result<InitialRequest> {
    let global = Arc::clone(&self.initial_requests)
      .try_acquire_owned()
      .map_err(|_| INITIAL_CAPACITY)?;
    self.with_bucket(ip, |bucket, _| {
      if bucket.initial_requests >= INITIAL_REQUESTS_PER_IP {
        return Err(INITIAL_CAPACITY);
      }
      bucket.initial_requests += 1;
      Ok(InitialRequest {
        limits: Arc::clone(self),
        ip,
        _global: global,
        _connection: connection,
      })
    })
  }

  pub fn reserve_subscription(
    self: &Arc<Self>,
    ip: IpAddr,
    bytes: usize,
  ) -> Result<SubscriptionMemory> {
    if bytes > SUBSCRIPTION_VERSION_BYTES {
      return Err(SUBSCRIPTION_MEMORY);
    }
    let memory = self.charge_subscription(ip, bytes)?;
    Ok(SubscriptionMemory {
      limits: Arc::clone(self),
      ip,
      bytes,
      memory,
    })
  }

  fn charge_subscription(&self, ip: IpAddr, bytes: usize) -> Result<OwnedSemaphorePermit> {
    let memory = Arc::clone(&self.subscription_memory)
      .try_acquire_many_owned(u32::try_from(bytes).map_err(|_| SUBSCRIPTION_MEMORY)?)
      .map_err(|_| SUBSCRIPTION_MEMORY)?;
    self.with_bucket(ip, |bucket, _| {
      if bucket.subscription_bytes + bytes > self.config.subscription_memory_per_ip {
        return Err(SUBSCRIPTION_MEMORY);
      }
      bucket.subscription_bytes += bytes;
      Ok(memory)
    })
  }

  fn trusted(&self, ip: IpAddr) -> bool {
    self.proxies.iter().any(|subnet| subnet.contains(&ip))
  }

  fn client(&self, peer: IpAddr, headers: &HeaderMap) -> Result<IpAddr> {
    if !self.trusted(peer) {
      return Ok(peer);
    }
    let header = HeaderName::from_static("x-forwarded-for");
    let mut list = Vec::new();
    for field in headers.get_all(header) {
      let value = field.to_str().map_err(|_| FORWARDING)?;
      for part in value.split(',') {
        let ip: IpAddr = part.trim().parse().map_err(|_| FORWARDING)?;
        list.push(ip.to_canonical());
        if list.len() > 32 {
          return Err(FORWARDING);
        }
      }
    }
    list
      .into_iter()
      .rev()
      .find(|ip| !self.trusted(*ip))
      .ok_or(FORWARDING)
  }
}

pub(crate) struct InitialRequest {
  limits: Arc<Limits>,
  ip: IpAddr,
  _global: OwnedSemaphorePermit,
  _connection: OwnedSemaphorePermit,
}

impl Drop for InitialRequest {
  fn drop(&mut self) {
    let mut buckets = self.limits.buckets.lock().unwrap();
    buckets
      .entries
      .get_mut(&self.ip)
      .expect("initial request charged")
      .initial_requests -= 1;
  }
}

pub(crate) struct SubscriptionSlot {
  limits: Arc<Limits>,
  ip: IpAddr,
  _permit: OwnedSemaphorePermit,
}

impl Drop for SubscriptionSlot {
  fn drop(&mut self) {
    let mut buckets = self.limits.buckets.lock().unwrap();
    buckets
      .entries
      .get_mut(&self.ip)
      .expect("subscription slot charged")
      .subscriptions -= 1;
  }
}

pub(crate) struct SubscriptionMemory {
  limits: Arc<Limits>,
  ip: IpAddr,
  bytes: usize,
  memory: OwnedSemaphorePermit,
}

impl SubscriptionMemory {
  pub fn grow(&mut self, additional: usize) -> Result<()> {
    if additional > SUBSCRIPTION_VERSION_BYTES - self.bytes {
      return Err(SUBSCRIPTION_MEMORY);
    }
    self
      .memory
      .merge(self.limits.charge_subscription(self.ip, additional)?);
    self.bytes += additional;
    Ok(())
  }
}

impl Drop for SubscriptionMemory {
  fn drop(&mut self) {
    let mut buckets = self.limits.buckets.lock().unwrap();
    buckets
      .entries
      .get_mut(&self.ip)
      .expect("subscription memory charged")
      .subscription_bytes -= self.bytes;
  }
}

pub(crate) struct Connection {
  limits: Arc<Limits>,
  pub endpoint: Endpoint,
  ip: Option<IpAddr>,
  peer: IpAddr,
  pending: Option<OwnedSemaphorePermit>,
  _slot: OwnedSemaphorePermit,
}

impl Connection {
  pub fn ip(&self) -> IpAddr {
    self.ip.expect("connection passed header admission")
  }

  pub fn forwarded(&mut self, headers: &HeaderMap) -> Result<IpAddr> {
    if let Some(ip) = self.ip {
      return Ok(ip);
    }
    let client = self.limits.client(self.peer, headers)?;
    self.limits.admission(self.endpoint).add_client(client)?;
    self.ip = Some(client);
    self.pending = None;
    Ok(client)
  }
}

impl Drop for Connection {
  fn drop(&mut self) {
    if let Some(ip) = self.ip {
      self.limits.admission(self.endpoint).remove_client(ip);
    }
  }
}

pub(crate) struct CommandRate(Tokens);

impl CommandRate {
  pub fn new() -> Self {
    Self(Tokens::new(Instant::now(), 64))
  }

  pub fn allow(&mut self) -> bool {
    self.0.charge(Instant::now(), 600, 64, 1)
  }
}

enum InitialStart {
  Queued,
  Started { deadline: Instant },
  Cancelled,
}

impl InitialStart {
  fn cancel_queued(&mut self) -> Option<Instant> {
    match *self {
      Self::Started { deadline } => Some(deadline),
      Self::Queued | Self::Cancelled => {
        *self = Self::Cancelled;
        None
      }
    }
  }
}

struct InitialJobRequest {
  start: Arc<Mutex<InitialStart>>,
  _abandoned: oneshot::Sender<()>,
}

impl Drop for InitialJobRequest {
  fn drop(&mut self) {
    // Cancel before waking the supervisor, even if that task cannot run yet.
    let _ = self.start.lock().unwrap().cancel_queued();
  }
}

pub(crate) struct Workers {
  active: Arc<Semaphore>,
  admitted: Arc<Semaphore>,
  unhealthy: Arc<watch::Sender<bool>>,
  stuck: Arc<AtomicU64>,
}

impl Workers {
  fn new(active: usize, pending: usize) -> Self {
    Self {
      active: Arc::new(Semaphore::new(active)),
      admitted: Arc::new(Semaphore::new(active + pending)),
      unhealthy: Arc::new(watch::channel(false).0),
      stuck: Arc::new(AtomicU64::new(0)),
    }
  }

  #[cfg(test)]
  pub async fn wait_for_idle(&self) {
    let _idle = tokio::time::timeout(WORK, self.active.acquire_many(4))
      .await
      .unwrap()
      .unwrap();
  }

  pub async fn run<T: Send + 'static>(
    &self,
    deadline: Instant,
    job: impl FnOnce(&mut Budget) -> Result<T> + Send + 'static,
  ) -> Result<T> {
    self
      .run_with_wait_error(deadline, Failure::EXPENSIVE, job)
      .await
  }

  pub fn unhealthy(&self) -> bool {
    *self.unhealthy.borrow()
  }

  pub async fn wait_unhealthy(&self) {
    let mut health = self.unhealthy.subscribe();
    let _ = health.wait_for(|unhealthy| *unhealthy).await;
  }

  pub fn stuck_count(&self) -> u64 {
    self.stuck.load(Ordering::Relaxed)
  }

  pub async fn run_initial<T: Send + 'static>(
    &self,
    admission_end: Instant,
    processing_end: Option<Instant>,
    job: impl FnOnce(&mut Budget) -> Result<T> + Send + 'static,
  ) -> Result<(T, Instant)> {
    let mut health = self.unhealthy.subscribe();
    if *health.borrow() {
      return Err(INITIAL_WORKER_UNHEALTHY);
    }
    let (wait_end, wait_error) = match processing_end {
      Some(end) if end < admission_end => (end, Failure::EXPENSIVE),
      _ => (admission_end, INITIAL_WAIT_EXCEEDED),
    };
    let admitted = Arc::clone(&self.admitted)
      .try_acquire_owned()
      .map_err(|_| Failure::BUSY)?;
    let active = tokio::select! {
        biased;
        _ = health.changed() => return Err(INITIAL_WORKER_UNHEALTHY),
        result = tokio::time::timeout_at(wait_end.into(), Arc::clone(&self.active).acquire_owned()) => {
            result.map_err(|_| wait_error)?.map_err(|_| Failure::BUSY)?
        }
    };
    let (started, starting) = oneshot::channel();
    let (caller, mut abandoned) = oneshot::channel::<()>();
    let start = Arc::new(Mutex::new(InitialStart::Queued));
    let request = InitialJobRequest {
      start: Arc::clone(&start),
      _abandoned: caller,
    };
    let worker_start = Arc::clone(&start);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_health = Arc::clone(&self.unhealthy);
    let mut join = tokio::task::spawn_blocking(move || {
      let (_admitted, _active) = (admitted, active);
      let end = {
        let mut start = worker_start.lock().unwrap();
        if *worker_health.borrow() {
          return Err(INITIAL_WORKER_UNHEALTHY);
        }
        let now = Instant::now();
        if now >= wait_end || !matches!(*start, InitialStart::Queued) {
          return Err(wait_error);
        }
        let end = processing_end.unwrap_or(now + WORK);
        *start = InitialStart::Started { deadline: end };
        let _ = started.send(end);
        end
      };
      let mut budget = Budget::new(end);
      budget.cancelled = Some(worker_cancelled);
      budget.check()?;
      let result = job(&mut budget)?;
      budget.check()?;
      Ok((result, end))
    });
    let unhealthy = Arc::clone(&self.unhealthy);
    let stuck = Arc::clone(&self.stuck);
    let supervisor = tokio::spawn(async move {
      let (start_result, parent_abandoned) = tokio::select! {
          biased;
          result = starting => match result {
              Ok(end) => (Some(end), false),
              Err(_) => return join.await.map_err(|_| Failure::UNAVAILABLE)?,
          },
          _ = &mut abandoned => (start.lock().unwrap().cancel_queued(), true),
          _ = health.changed() => (start.lock().unwrap().cancel_queued(), false),
          _ = tokio::time::sleep_until(wait_end.into()) => {
              (start.lock().unwrap().cancel_queued(), false)
          },
      };
      let Some(end) = start_result else {
        // Tokio may retain the cancelled closure until it dequeues the task.
        // Its permits and captured request memory stay owned by the closure.
        join.abort();
        // Health can become known while the deadline branch claims the queued job.
        return Err(if *health.borrow() {
          INITIAL_WORKER_UNHEALTHY
        } else {
          wait_error
        });
      };
      if !parent_abandoned {
        tokio::select! {
            biased;
            result = &mut join => return result.map_err(|_| Failure::UNAVAILABLE)?,
            _ = &mut abandoned => {},
            _ = tokio::time::sleep_until(end.into()) => {},
        }
      }
      cancelled.store(true, Ordering::Release);
      if tokio::time::timeout(WORK, &mut join).await.is_err() {
        mark_stuck(&unhealthy, &stuck);
        // Dropping the handle leaves the actual job and its reservations in place.
        return Err(INITIAL_WORKER_UNHEALTHY);
      }
      if *unhealthy.borrow() {
        return Err(INITIAL_WORKER_UNHEALTHY);
      }
      Err(Failure::EXPENSIVE)
    });
    let result = supervisor.await.map_err(|_| Failure::UNAVAILABLE)?;
    drop(request);
    result
  }

  async fn run_with_wait_error<T: Send + 'static>(
    &self,
    deadline: Instant,
    wait_error: Failure,
    job: impl FnOnce(&mut Budget) -> Result<T> + Send + 'static,
  ) -> Result<T> {
    if self.unhealthy() {
      return Err(Failure::BUSY);
    }
    let admitted = Arc::clone(&self.admitted)
      .try_acquire_owned()
      .map_err(|_| Failure::BUSY)?;
    let active = tokio::time::timeout_at(deadline.into(), Arc::clone(&self.active).acquire_owned())
      .await
      .map_err(|_| wait_error)?
      .map_err(|_| Failure::BUSY)?;
    let cancel = Cancellation(Arc::new(AtomicBool::new(false)));
    let cancelled = cancel.0.clone();
    let mut join = tokio::task::spawn_blocking(move || {
      let (_admitted, _active) = (admitted, active);
      let mut budget = Budget::new(deadline);
      budget.cancelled = Some(cancelled);
      budget.check()?;
      let output = job(&mut budget)?;
      budget.check()?;
      Ok(output)
    });
    let result = tokio::time::timeout_at(deadline.into(), &mut join).await;
    drop(cancel);
    match result {
      Ok(result) => result.map_err(|_| Failure::UNAVAILABLE)?,
      Err(_) => {
        let unhealthy = Arc::clone(&self.unhealthy);
        let stuck = Arc::clone(&self.stuck);
        tokio::spawn(async move {
          if tokio::time::timeout(WORK, &mut join).await.is_err() {
            mark_stuck(&unhealthy, &stuck);
          }
        });
        Err(Failure::EXPENSIVE)
      }
    }
  }
}

fn mark_stuck(unhealthy: &watch::Sender<bool>, stuck: &AtomicU64) {
  stuck.fetch_add(1, Ordering::Relaxed);
  if !unhealthy.send_replace(true) {
    tracing::error!(
      reason = "worker_stuck",
      "serve worker exceeded its cancellation grace period"
    );
  }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LiveWorkerState {
  id: u64,
  pub busy: bool,
  pub stalled: bool,
}

#[derive(Default)]
pub(crate) struct LiveWorker {
  state: watch::Sender<LiveWorkerState>,
  #[cfg(test)]
  pub grace_exceeded: Arc<tokio::sync::Notify>,
}

pub(crate) enum LiveWorkError {
  Unstarted,
  WorkerDeadline(Instant),
  Failed(Failure),
}

struct LiveDeadline {
  work: Instant,
}

impl LiveDeadline {
  fn first(&self) -> (Instant, LiveWorkError) {
    (self.work, LiveWorkError::WorkerDeadline(self.work))
  }

  fn expired(&self) -> Option<LiveWorkError> {
    let (end, reason) = self.first();
    (Instant::now() >= end).then_some(reason)
  }
}

struct LiveJob {
  state: watch::Sender<LiveWorkerState>,
  id: u64,
}

struct LiveInvocation<F> {
  job: F,
  guard: LiveJob,
}

const LIVE_QUEUED: u8 = 0;
const LIVE_STARTED: u8 = 1;
const LIVE_CANCELLED: u8 = 2;

impl<F> LiveInvocation<F> {
  fn invoke<T>(
    self,
    budget: &mut Budget,
    started: &AtomicU8,
    deadline: &LiveDeadline,
  ) -> std::result::Result<T, LiveWorkError>
  where
    F: FnOnce(&mut Budget) -> Result<T>,
  {
    if budget.check().is_err()
      || started
        .compare_exchange(
          LIVE_QUEUED,
          LIVE_STARTED,
          Ordering::AcqRel,
          Ordering::Acquire,
        )
        .is_err()
    {
      return Err(LiveWorkError::Unstarted);
    }
    let Self { job, guard: _guard } = self;
    let output = job(budget);
    if let Some(reason) = deadline.expired() {
      return Err(reason);
    }
    budget
      .check()
      .map_err(|error| deadline.expired().unwrap_or(LiveWorkError::Failed(error)))?;
    output.map_err(LiveWorkError::Failed)
  }
}

impl Drop for LiveJob {
  fn drop(&mut self) {
    self.state.send_modify(|state| {
      debug_assert_eq!(state.id, self.id);
      state.busy = false;
      state.stalled = false;
    });
  }
}

impl LiveWorker {
  pub fn updates(&self) -> watch::Receiver<LiveWorkerState> {
    self.state.subscribe()
  }

  pub fn stalled(&self) -> bool {
    self.state.borrow().stalled
  }

  pub async fn run<T: Send + 'static>(
    &self,
    job: impl FnOnce(&mut Budget) -> Result<T> + Send + 'static,
  ) -> std::result::Result<T, LiveWorkError> {
    let bound = Arc::new(LiveDeadline {
      work: Instant::now() + WORK,
    });
    let (deadline, _) = bound.first();
    let mut id = 0;
    let reserved = self.state.send_if_modified(|state| {
      if state.busy || Instant::now() >= deadline {
        return false;
      }
      state.id = state.id.wrapping_add(1);
      id = state.id;
      state.busy = true;
      true
    });
    if !reserved {
      return Err(LiveWorkError::Unstarted);
    }
    let invocation = LiveInvocation {
      job,
      guard: LiveJob {
        state: self.state.clone(),
        id,
      },
    };
    let cancel = Cancellation(Arc::new(AtomicBool::new(false)));
    let cancelled = Arc::clone(&cancel.0);
    let started = Arc::new(AtomicU8::new(LIVE_QUEUED));
    let began = Arc::clone(&started);
    let worker_bound = Arc::clone(&bound);
    let mut join = tokio::task::spawn_blocking(move || {
      let mut budget = Budget::new(deadline);
      budget.cancelled = Some(cancelled);
      invocation.invoke(&mut budget, &began, &worker_bound)
    });
    let result = tokio::time::timeout_at(deadline.into(), &mut join).await;
    drop(cancel);
    match result {
      Ok(result) => result.map_err(|_| LiveWorkError::Failed(Failure::UNAVAILABLE))?,
      Err(_) => {
        let state = self.state.clone();
        #[cfg(test)]
        let grace_exceeded = Arc::clone(&self.grace_exceeded);
        // A blocking task that has not started can still be removed from Tokio's queue.
        join.abort();
        tokio::spawn(async move {
          tokio::time::sleep(WORK).await;
          if state.send_if_modified(|state| {
            if state.busy && state.id == id {
              state.stalled = true;
              return true;
            }
            false
          }) {
            tracing::error!(
              reason = "worker_stuck",
              "live worker exceeded its cancellation grace period"
            );
            #[cfg(test)]
            grace_exceeded.notify_one();
          }
        });
        if started.swap(LIVE_CANCELLED, Ordering::AcqRel) == LIVE_STARTED {
          Err(bound.first().1)
        } else {
          Err(LiveWorkError::Unstarted)
        }
      }
    }
  }
}

struct Cancellation(Arc<AtomicBool>);

impl Drop for Cancellation {
  fn drop(&mut self) {
    self.0.store(true, Ordering::Release);
  }
}

pub(crate) fn deadline() -> Instant {
  Instant::now() + WORK
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn s3r_initial_queued_blocking_job_expires_without_poisoning_the_pool() {
    queued_initial_job(false);
  }

  #[test]
  fn s3r_initial_parent_cancel_of_queued_blocking_job_preserves_its_reservations() {
    queued_initial_job(true);
  }

  fn queued_initial_job(cancel_parent: bool) {
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .max_blocking_threads(1)
      .build()
      .unwrap()
      .block_on(async {
        let workers = Arc::new(Workers::new(1, 0));
        let (gate, started, release) = crate::test_fixture::BlockingGate::pair();
        let blocker = tokio::task::spawn_blocking(move || gate.stop_for(WORK + WORK));
        started.await.unwrap();

        let limits = Arc::new(Limits::new(ServeConfig::default()).unwrap());
        let memory = limits
          .reserve_subscription("192.0.2.1".parse().unwrap(), 4096)
          .unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let job_calls = Arc::clone(&calls);
        let owner = Arc::clone(&workers);
        let received = Instant::now();
        let admission_end = received
          + if cancel_parent {
            WORK + WORK
          } else {
            Duration::from_millis(100)
          };
        let request = tokio::spawn(async move {
          owner
            .run_initial(admission_end, None, move |_| {
              let _memory = memory;
              job_calls.fetch_add(1, Ordering::Relaxed);
              Ok(())
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
          while workers.active.available_permits() != 0 {
            tokio::task::yield_now().await;
          }
        })
        .await
        .unwrap();

        if cancel_parent {
          request.abort();
          assert!(request.await.unwrap_err().is_cancelled());
          tokio::time::sleep(WORK + Duration::from_millis(150)).await;
        } else {
          let error = request.await.unwrap().unwrap_err();
          eprintln!(
            "queued worker elapsed={:?}, result={}, unhealthy={}, stuck={}",
            received.elapsed(),
            error.code,
            workers.unhealthy(),
            workers.stuck_count()
          );
          assert_eq!(error.code, INITIAL_WAIT_EXCEEDED.code);
          assert!(received.elapsed() < Duration::from_secs(1));
        }
        assert!(!workers.unhealthy());
        assert_eq!(workers.stuck_count(), 0);
        assert_eq!(workers.active.available_permits(), 0);
        assert_eq!(workers.admitted.available_permits(), 0);
        assert_eq!(
          SUBSCRIPTION_BYTES - limits.subscription_memory.available_permits(),
          4096
        );

        release.send(()).unwrap();
        blocker.await.unwrap();
        tokio::time::timeout(WORK, async {
          while workers.active.available_permits() == 0
            || workers.admitted.available_permits() == 0
            || limits.subscription_memory.available_permits() != SUBSCRIPTION_BYTES
          {
            tokio::task::yield_now().await;
          }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(
          workers
            .run_initial(Instant::now() + WORK, None, |_| Ok(7))
            .await
            .unwrap()
            .0,
          7
        );
      });
  }

  #[test]
  fn s3r_initial_blocking_queue_wakes_when_a_running_worker_is_unhealthy() {
    blocking_queue_worker_health(false);
  }

  #[test]
  fn s3r_initial_blocking_queue_prefers_confirmed_unhealthiness_at_the_deadline() {
    blocking_queue_worker_health(true);
  }

  fn blocking_queue_worker_health(overlap_deadline: bool) {
    tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let workers = Arc::new(Workers::new(2, 0));
                let (gate, started, release) = crate::test_fixture::BlockingGate::pair();
                let owner = Arc::clone(&workers);
                let first_deadline = Instant::now()
                    + if overlap_deadline {
                        WORK * 2
                    } else {
                        Duration::from_millis(200)
                    };
                let mut first = tokio::spawn(async move {
                    owner
                        .run_initial(first_deadline, Some(first_deadline), move |_| {
                            gate.stop_for(WORK * 3);
                            Ok(7)
                        })
                        .await
                });
                tokio::time::timeout(WORK, started).await.unwrap().unwrap();

                let limits = Arc::new(Limits::new(ServeConfig::default()).unwrap());
                let memory = limits
                    .reserve_subscription("192.0.2.1".parse().unwrap(), 4096)
                    .unwrap();
                let owner = Arc::clone(&workers);
                let received = Instant::now();
                let queued_end = if overlap_deadline {
                    received + Duration::from_millis(250)
                } else {
                    first_deadline + WORK + Duration::from_millis(750)
                };
                let queued = tokio::spawn(async move {
                    owner
                        .run_initial(queued_end, None, move |_| -> Result<()> {
                            let _memory = memory;
                            panic!("a cancelled queued job must never run")
                        })
                        .await
                });
                tokio::time::timeout(Duration::from_secs(1), async {
                    while workers.active.available_permits() != 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();

                if overlap_deadline {
                    // Make the health notification and the timer ready before
                    // the current-thread runtime can poll the supervisor again.
                    mark_stuck(&workers.unhealthy, &workers.stuck);
                    std::thread::sleep(
                        queued_end.saturating_duration_since(Instant::now())
                            + Duration::from_millis(10),
                    );
                } else {
                    assert_eq!(
                        (&mut first).await.unwrap().unwrap_err().code,
                        INITIAL_WORKER_UNHEALTHY.code
                    );
                }

                let error = queued.await.unwrap().unwrap_err();
                eprintln!(
                    "queued after health change: overlap={overlap_deadline}, elapsed={:?}, result={}, unhealthy={}, stuck={}",
                    received.elapsed(),
                    error.code,
                    workers.unhealthy(),
                    workers.stuck_count()
                );
                assert_eq!(error.code, INITIAL_WORKER_UNHEALTHY.code);
                if !overlap_deadline {
                    assert!(Instant::now() < queued_end, "health must wake the queued job");
                }
                assert_eq!(workers.stuck_count(), 1);
                assert_eq!(workers.active.available_permits(), 0);
                assert_eq!(workers.admitted.available_permits(), 0);
                assert_eq!(
                    limits.subscription_memory.available_permits(),
                    SUBSCRIPTION_BYTES - 4096
                );

                release.send(()).unwrap();
                if overlap_deadline {
                    // This job had already started when health changed.
                    assert_eq!(first.await.unwrap().unwrap().0, 7);
                }
                tokio::time::timeout(WORK, async {
                    while workers.active.available_permits() != 2
                        || workers.admitted.available_permits() != 2
                        || limits.subscription_memory.available_permits() != SUBSCRIPTION_BYTES
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            });
  }

  #[tokio::test]
  async fn s3r_initial_worker_grace_preserves_the_slot_until_the_job_exits() {
    let workers = Arc::new(Workers::new(1, 0));
    let (gate, started, release) = crate::test_fixture::BlockingGate::pair();
    let owner = Arc::clone(&workers);
    let request = tokio::spawn(async move {
      let now = Instant::now();
      owner
        .run_initial(
          now + WORK,
          Some(now + Duration::from_millis(300)),
          move |_| {
            gate.stop_for(WORK + WORK);
            Ok(())
          },
        )
        .await
    });
    started.await.unwrap();
    let error = request.await.unwrap().unwrap_err();
    assert_eq!(error.code, INITIAL_WORKER_UNHEALTHY.code);
    assert!(workers.unhealthy());
    assert_eq!(workers.stuck_count(), 1);
    assert_eq!(workers.active.available_permits(), 0);
    assert_eq!(workers.admitted.available_permits(), 0);
    release.send(()).unwrap();
    let permit = tokio::time::timeout(WORK, workers.active.acquire())
      .await
      .unwrap()
      .unwrap();
    drop(permit);
    let result: Result<((), Instant)> = workers
      .run_initial(Instant::now() + WORK, None, |_| {
        panic!("an unhealthy pool started a new job")
      })
      .await;
    assert_eq!(result.unwrap_err().code, INITIAL_WORKER_UNHEALTHY.code);
  }

  #[test]
  fn limits_private_overrides() {
    let mut config = ServeConfig {
      subscription_memory_per_ip: SUBSCRIPTION_BYTES,
      ..Default::default()
    };
    assert!(Limits::new(config.clone()).is_ok());
    config.ws_listen = "192.0.2.1:8081".parse().unwrap();
    assert!(Limits::new(config).is_err());
  }

  #[test]
  fn limits_rate_table_recovers() {
    let limits = Limits::new(ServeConfig::default()).unwrap();
    let ip = |i| IpAddr::V6(std::net::Ipv6Addr::from(i as u128 + 1));
    for i in 0..MAX_IPS {
      limits.request(ip(i)).unwrap();
    }
    assert_eq!(
      limits.request(ip(MAX_IPS)).unwrap_err().code,
      IP_RATE_TABLE_FULL.code
    );
    limits.request(ip(0)).unwrap();
    {
      let mut buckets = limits.buckets.lock().unwrap();
      buckets.last_prune = Some(Instant::now() - Duration::from_secs(1));
      buckets.entries.get_mut(&ip(1)).unwrap().seen = Instant::now() - IDLE;
    }
    limits.request(ip(MAX_IPS)).unwrap();
  }

  #[test]
  fn request_rate_is_per_client_and_connections_release() {
    let config = ServeConfig {
      http_connections_per_ip: 1,
      request_burst: 2,
      ..Default::default()
    };
    let limits = Limits::new(config).unwrap();
    let one = "127.0.0.1".parse().unwrap();
    let two = "127.0.0.2".parse().unwrap();
    let first = limits.connect(Endpoint::Http, one).unwrap();
    assert!(limits.connect(Endpoint::Http, one).is_err());
    assert!(limits.connect(Endpoint::Http, two).is_ok());
    drop(first);
    assert!(limits.connect(Endpoint::Http, one).is_ok());
    assert!(limits.request(one).is_ok());
    assert!(limits.request(one).is_ok());
    assert!(limits.request(one).is_err());
    assert!(limits.request(two).is_ok());
  }

  #[test]
  fn forwarded_header_uses_rightmost_untrusted_address() {
    let config = ServeConfig {
      trusted_proxies: vec!["10.0.0.0/8".into()],
      ..Default::default()
    };
    let limits = Limits::new(config).unwrap();
    let peer = "10.0.0.1".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
      "x-forwarded-for",
      "203.0.113.9, ::ffff:192.0.2.5, 10.0.0.3".parse().unwrap(),
    );
    assert_eq!(
      limits.client(peer, &headers).unwrap(),
      "192.0.2.5".parse::<IpAddr>().unwrap()
    );
    let untrusted = "192.0.2.4".parse().unwrap();
    assert_eq!(limits.client(untrusted, &headers).unwrap(), untrusted);
    headers.append("x-forwarded-for", "bad".parse().unwrap());
    assert_eq!(
      limits.client(peer, &headers).unwrap_err().code,
      FORWARDING.code
    );
  }

  #[test]
  fn unresolved_proxy_connections_have_their_own_bounded_admission() {
    let limits = Limits::new(ServeConfig {
      http_connections: 4,
      http_connections_per_ip: 1,
      trusted_proxies: vec!["127.0.0.1/32".into()],
      ..Default::default()
    })
    .unwrap();
    let peer = "127.0.0.1".parse().unwrap();
    let mut a = limits.connect(Endpoint::Http, peer).unwrap();
    let mut b = limits.connect(Endpoint::Http, peer).unwrap();
    let mut unresolved = limits.connect(Endpoint::Http, peer).unwrap();
    assert!(limits.connect(Endpoint::Http, peer).is_err());
    assert!(unresolved.forwarded(&HeaderMap::new()).is_err());
    let forwarded = |ip: &'static str| {
      let mut headers = HeaderMap::new();
      headers.insert("x-forwarded-for", ip.parse().unwrap());
      headers
    };
    a.forwarded(&forwarded("192.0.2.1")).unwrap();
    let mut new = limits.connect(Endpoint::Http, peer).unwrap();
    assert!(b.forwarded(&forwarded("192.0.2.1")).is_err());
    new.forwarded(&forwarded("192.0.2.2")).unwrap();
    drop((b, unresolved));
    assert!(limits.connect(Endpoint::Http, peer).is_ok());
  }

  #[tokio::test]
  async fn cancelled_work_holds_its_slot_until_the_blocking_worker_stops() {
    let worker = Arc::new(Workers::new(1, 0));
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::sync_channel(0);
    let task = tokio::spawn({
      let worker = Arc::clone(&worker);
      async move {
        worker
          .run(deadline(), move |budget| {
            started.send(()).unwrap();
            blocked.recv_timeout(WORK).unwrap();
            budget.check()
          })
          .await
      }
    });
    tokio::time::timeout(WORK, ready).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let error = worker.run(deadline(), |_| Ok(())).await.unwrap_err();
    assert_eq!(error.code, Failure::BUSY.code);
    release.send(()).unwrap();
    let end = deadline();
    loop {
      if worker.run(end, |_| Ok(())).await.is_ok() {
        break;
      }
      assert!(Instant::now() < end);
      tokio::task::yield_now().await;
    }
  }
}
