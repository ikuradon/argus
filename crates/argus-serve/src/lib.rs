mod api;
mod cursor;
mod drain;
mod http;
mod index;
mod input;
mod live;
mod metrics;
mod nip05;
mod os;
mod relay;
mod resources;
mod search;
#[cfg(test)]
mod test_fixture;
mod view;
mod web;
mod ws;

use std::{
  sync::{Arc, atomic::AtomicU64},
  time::Duration,
};

use argus_proto::{OpenSearchConfig, SearchBackend, ServeConfig};
use argus_query::{QueryError, Span};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize)]
struct Failure {
  #[serde(skip)]
  status: u16,
  code: &'static str,
  message: &'static str,
  #[serde(skip_serializing_if = "Option::is_none")]
  span: Option<Span>,
}

impl Failure {
  /// An internal failure (a worker lost, an event that cannot be encoded). The code keeps its
  /// pre-R2 name on purpose: clients and dashboards match it; do not rename it.
  const UNAVAILABLE: Self = Self::new(503, "snapshot_unavailable", "error: snapshot unavailable");
  const EXPENSIVE: Self = Self::new(422, "query_too_expensive", "error: query too expensive");
  const BUSY: Self = Self::new(503, "busy", "error: search busy");
  const RATE: Self = Self::new(429, "rate_limited", "rate-limited: retry later");
  const INVALID: Self = Self::new(400, "invalid_request", "invalid: request");
  const LARGE: Self = Self::new(422, "result_too_large", "error: result too large");

  const fn new(status: u16, code: &'static str, message: &'static str) -> Self {
    Self {
      status,
      code,
      message,
      span: None,
    }
  }

  fn at(self, span: Span) -> Self {
    Self {
      span: Some(span),
      ..self
    }
  }
}

impl From<QueryError> for Failure {
  fn from(error: QueryError) -> Self {
    let (status, message) = match error.code {
      "unsupported_has_zap" => (422, "unsupported: has:zap requires zap receipts"),
      "unsupported_mode" => (422, "unsupported: search mode"),
      "syntax" => (400, "invalid: query syntax"),
      "positive_required" => (400, "invalid: positive query term required"),
      "invalid_live_placement" => (
        400,
        "invalid: live: once per query, not negated, not alone as an OR branch",
      ),
      "invalid_sort_placement" => (
        400,
        "invalid: sort: once per query, not negated, not alone as an OR branch",
      ),
      "invalid_mode_placement" => (
        400,
        "invalid: mode: once per query, not negated, not alone as an OR branch",
      ),
      "invalid_offset_placement" => (
        400,
        "invalid: offset: once per query, not negated, not alone as an OR branch",
      ),
      "invalid_date" => (
        400,
        "invalid: since: and until: take a date as YYYY-MM-DD (JST)",
      ),
      _ => (400, "invalid: query value or limit"),
    };
    Self::new(status, error.code, message).at(error.span)
  }
}

type Result<T> = std::result::Result<T, Failure>;

struct Server {
  /// What the index holds now (the mirror's state, polled).
  views: Arc<view::Views>,
  os: Arc<os::OsBackend>,
  live: live::LiveHub,
  resolver: nip05::Nip05Resolver,
  /// The relay that receives everything but search (`upstream_url`, v3 §6).
  upstream: Option<Arc<relay::Upstream>>,
  limits: Arc<resources::Limits>,
  metrics: Arc<metrics::Metrics>,
  cursor: cursor::CursorCodec,
  next_version: AtomicU64,
  drain: Arc<drain::Drain>,
  #[cfg(test)]
  before_initial_fifo: std::sync::Mutex<Option<test_fixture::Gate>>,
  /// Stops the NIP-50 initial search between its page and the page's checks.
  #[cfg(test)]
  before_os_recheck: std::sync::Mutex<Option<test_fixture::Gate>>,
  #[cfg(test)]
  before_page_confirm: std::sync::Mutex<Option<test_fixture::BlockingGate>>,
  #[cfg(test)]
  before_http_handoff: std::sync::Mutex<Option<test_fixture::Gate>>,
  #[cfg(test)]
  before_ws_event_handoff: std::sync::Mutex<Option<test_fixture::Gate>>,
  #[cfg(test)]
  before_once_completion: std::sync::Mutex<Option<test_fixture::Gate>>,
  #[cfg(test)]
  ws_park_delay: std::sync::Mutex<Option<Duration>>,
  /// Test override of (live Ping after, idle close after).
  #[cfg(test)]
  ws_idle: std::sync::Mutex<Option<(Duration, Duration)>>,
  #[cfg(test)]
  initial_worker_gates: std::sync::Mutex<std::collections::VecDeque<test_fixture::BlockingGate>>,
}

pub fn run(config: &ServeConfig, opensearch: &OpenSearchConfig) -> anyhow::Result<()> {
  let runtime = tokio::runtime::Builder::new_multi_thread()
    .worker_threads(4)
    .max_blocking_threads(24)
    .enable_all()
    .build()?;
  let result = runtime.block_on(run_server(config, opensearch));
  // Do not wait for blocking work that may never end: the shutdown bound has already been applied.
  runtime.shutdown_timeout(Duration::from_secs(1));
  result
}

/// The metrics listener is never reachable through a public listener: it is on loopback, or on an
/// address that neither the HTTP nor the WebSocket listener uses (the monitoring network). The
/// wildcard address is refused for any of the three then, because it would also listen on every
/// other network of the container.
fn metrics_listener_separate(config: &ServeConfig) -> bool {
  let metrics = config.metrics_listen;
  let public = [config.listen, config.ws_listen];
  let address_ok = metrics.ip().is_loopback()
    || !metrics.ip().is_unspecified()
      && public
        .iter()
        .all(|addr| addr.ip() != metrics.ip() && !addr.ip().is_unspecified());
  address_ok
    && public
      .iter()
      .all(|addr| *addr != metrics || addr.port() == 0)
}

/// The OpenSearch client of `opensearch`. `search_backend` is deprecated: `tantivy` is refused
/// (serve no longer reads the published generations), `opensearch` is logged.
fn os_client(
  config: &ServeConfig,
  opensearch: &OpenSearchConfig,
  metrics: &metrics::Metrics,
) -> anyhow::Result<argus_os::Client> {
  match config.search_backend {
    Some(SearchBackend::Tantivy) => anyhow::bail!(
      "search_backend = \"tantivy\" is no longer supported: serve searches OpenSearch only; \
       remove the setting (ARGUS_SEARCH_BACKEND)"
    ),
    Some(SearchBackend::Opensearch) => tracing::warn!(
      setting = "search_backend",
      "search_backend is deprecated and has no effect: serve searches OpenSearch only"
    ),
    None => {}
  }
  metrics
    .search_backend
    .with_label_values(&["opensearch"])
    .set(1);
  let client = argus_os::Client::new(argus_os::Config {
    url: opensearch.url.clone(),
    timeout: Duration::from_millis(opensearch.timeout_ms),
    ..argus_os::Config::default()
  })
  .map_err(|_| anyhow::anyhow!("invalid OpenSearch URL"))?;
  tracing::info!(backend = "opensearch", "search backend");
  Ok(client)
}

/// Begin a graceful shutdown and wait for it to complete within `bound`: stop accepting, let
/// in-flight HTTP finish, close every WebSocket with 1001 and no CLOSED. An error means the bound
/// ran out first.
async fn shutdown(server: &Server, bound: Duration) -> anyhow::Result<()> {
  tracing::info!(
    phase = "shutdown_started",
    active = server.drain.active(),
    bound_seconds = bound.as_secs_f64()
  );
  server.drain.begin();
  if server.drain.wait_idle(bound).await {
    tracing::info!(phase = "shutdown_finished", active = 0);
    Ok(())
  } else {
    tracing::error!(
      phase = "shutdown_timeout",
      reason = "bound_exceeded",
      active = server.drain.active()
    );
    anyhow::bail!("serve shutdown bound exceeded")
  }
}

/// SIGTERM and SIGINT, registered. Constructing this installs the handlers, so it must be done
/// before any listener is bound or advertised: an async fn would register only when first polled.
struct Signals {
  terminate: tokio::signal::unix::Signal,
  interrupt: tokio::signal::unix::Signal,
}

impl Signals {
  fn register() -> std::io::Result<Self> {
    use tokio::signal::unix::{SignalKind, signal};
    Ok(Self {
      terminate: signal(SignalKind::terminate())?,
      interrupt: signal(SignalKind::interrupt())?,
    })
  }

  async fn wait(mut self) {
    tokio::select! {
      _ = self.terminate.recv() => (),
      _ = self.interrupt.recv() => (),
    }
  }
}

async fn run_server(config: &ServeConfig, opensearch: &OpenSearchConfig) -> anyhow::Result<()> {
  // Before anything is bound or advertised: a stop right after the readiness line is a graceful one.
  let signals = Signals::register()?;
  if let Some(origin) = config.public_origin.as_deref() {
    web::csp(Some(origin)).map_err(|error| anyhow::anyhow!(error))?;
  }
  tracing::info!(web_stub = web::STUB, "WebUI assets");
  anyhow::ensure!(
    metrics_listener_separate(config),
    "serve metrics must have a separate internal listener: loopback, or an address of its own \
     (the monitoring network), never an address of the public listeners"
  );
  anyhow::ensure!(
    config.listen != config.ws_listen || config.listen.port() == 0,
    "serve HTTP and WebSocket listeners must be separate"
  );
  let nip05_deny = nip05::deny_list(&config.nip05_deny_cidrs)?;
  tracing::info!(entries = nip05_deny.len(), "NIP-05 deny list");
  let upstream = relay::Upstream::from_config(config)?;
  tracing::info!(entrance = upstream.is_some(), "upstream relay");
  let limits = resources::Limits::new(config.clone())?;
  let metrics = Arc::new(metrics::Metrics::new()?);
  let index = index::Index::Os(os_client(config, opensearch, &metrics)?);
  let views = Arc::new(view::Views::new(
    index.clone(),
    view::Lag {
      seconds: config.mirror_lag_limit_seconds,
      seq: config.mirror_lag_limit_seq,
    },
    Arc::clone(&metrics),
  ));
  let os = Arc::new(os::OsBackend::new(index, Arc::clone(&metrics)));
  let server = Arc::new(Server {
    live: live::LiveHub::new(
      Arc::clone(&views),
      Arc::clone(&limits),
      Arc::clone(&metrics),
      Arc::clone(&os),
    ),
    views,
    os,
    limits,
    metrics,
    resolver: nip05::Nip05Resolver::new(nip05_deny),
    upstream,
    cursor: cursor::CursorCodec::new()?,
    next_version: AtomicU64::new(1),
    drain: Arc::default(),
    #[cfg(test)]
    before_initial_fifo: std::sync::Mutex::default(),
    #[cfg(test)]
    before_os_recheck: std::sync::Mutex::default(),
    #[cfg(test)]
    before_page_confirm: std::sync::Mutex::default(),
    #[cfg(test)]
    before_http_handoff: std::sync::Mutex::default(),
    #[cfg(test)]
    before_ws_event_handoff: std::sync::Mutex::default(),
    #[cfg(test)]
    before_once_completion: std::sync::Mutex::default(),
    #[cfg(test)]
    ws_park_delay: std::sync::Mutex::default(),
    #[cfg(test)]
    ws_idle: std::sync::Mutex::default(),
    #[cfg(test)]
    initial_worker_gates: std::sync::Mutex::default(),
  });
  let public = http::bind(config.listen, config.socket_buffer_bytes)?;
  let ws = http::bind(config.ws_listen, config.socket_buffer_bytes)?;
  let metrics = http::bind(config.metrics_listen, config.socket_buffer_bytes)?;
  http::bound(
    public.local_addr()?,
    ws.local_addr()?,
    metrics.local_addr()?,
  );
  #[cfg(debug_assertions)]
  if let Some(millis) = std::env::var("ARGUS_TEST_SERVE_STARTUP_DELAY_MS")
    .ok()
    .and_then(|value| value.parse::<u64>().ok())
  {
    // Test hook: stay between the readiness line and the first poll of the signal future.
    tokio::time::sleep(Duration::from_millis(millis)).await;
  }
  let signal = signals.wait();
  tokio::pin!(signal);
  #[cfg(debug_assertions)]
  if std::env::var_os("ARGUS_TEST_SERVE_STUCK").is_some() {
    // Test hook: something that never finishes, to exercise the shutdown bound.
    let guard = server.drain.guard();
    tokio::spawn(async move {
      let _guard = guard;
      std::future::pending::<()>().await;
    });
  }
  let serving = async {
    tokio::select! {
        result = http::listen(public, Arc::clone(&server), resources::Endpoint::Http) => result,
        result = http::listen(ws, Arc::clone(&server), resources::Endpoint::Ws) => result,
        result = http::metrics(metrics, Arc::clone(&server)) => result,
        _ = server.views.run() => Ok(()),
        _ = server.live.run() => Ok(()),
        _ = os::run(&server.os) => Ok(()),
    }
  };
  tokio::pin!(serving);
  tokio::select! {
    result = &mut serving => result,
    () = &mut signal => {
      // The listeners stay in `serving` (they close themselves and idle) while sessions drain; the
      // metrics listener keeps answering for a last scrape.
      let drained = shutdown(&server, Duration::from_secs(config.shutdown_seconds.max(1)));
      tokio::select! {
        result = drained => result,
        result = &mut serving => result,
      }
    }
  }
}

#[cfg(test)]
mod listener_tests {
  use super::*;

  fn config(listen: &str, ws: &str, metrics: &str) -> ServeConfig {
    ServeConfig {
      listen: listen.parse().unwrap(),
      ws_listen: ws.parse().unwrap(),
      metrics_listen: metrics.parse().unwrap(),
      ..ServeConfig::default()
    }
  }

  #[test]
  fn metrics_on_loopback_or_on_an_address_of_its_own() {
    for (listen, ws, metrics) in [
      ("10.88.0.3:8080", "10.88.0.3:8081", "127.0.0.1:9090"),
      ("0.0.0.0:8080", "0.0.0.0:8081", "127.0.0.1:9090"),
      ("10.88.0.3:8080", "10.88.0.3:8081", "10.88.3.3:9090"),
      ("127.0.0.1:0", "127.0.0.1:0", "127.0.0.1:0"),
    ] {
      assert!(
        metrics_listener_separate(&config(listen, ws, metrics)),
        "{listen} {ws} {metrics}"
      );
    }
  }

  #[test]
  fn metrics_never_beside_a_public_listener() {
    for (listen, ws, metrics) in [
      // The wildcard listens on every interface, the public ones too.
      ("10.88.0.3:8080", "10.88.0.3:8081", "0.0.0.0:9090"),
      // The address of a public listener.
      ("10.88.0.3:8080", "10.88.0.3:8081", "10.88.0.3:9090"),
      ("10.88.0.3:8080", "10.88.3.3:8081", "10.88.3.3:9090"),
      // A public listener on the wildcard also listens on the metrics address.
      ("0.0.0.0:8080", "10.88.0.3:8081", "10.88.3.3:9090"),
      // The same socket address as a public listener.
      ("127.0.0.1:9090", "127.0.0.1:8081", "127.0.0.1:9090"),
    ] {
      assert!(
        !metrics_listener_separate(&config(listen, ws, metrics)),
        "{listen} {ws} {metrics}"
      );
    }
  }
}

#[cfg(test)]
mod backend_tests {
  use super::*;

  /// An old `.env` with `ARGUS_SEARCH_BACKEND=tantivy` stops serve before it binds; `opensearch`
  /// and unset both start on OpenSearch.
  #[test]
  fn search_backend_tantivy_is_refused() {
    let metrics = metrics::Metrics::new().unwrap();
    let opensearch = OpenSearchConfig::default();
    let with = |backend| ServeConfig {
      search_backend: backend,
      ..ServeConfig::default()
    };
    let refused = os_client(&with(Some(SearchBackend::Tantivy)), &opensearch, &metrics);
    assert!(
      refused
        .err()
        .is_some_and(|error| error.to_string().contains("no longer supported"))
    );
    for backend in [None, Some(SearchBackend::Opensearch)] {
      assert!(os_client(&with(backend), &opensearch, &metrics).is_ok());
    }
    assert_eq!(
      metrics
        .search_backend
        .with_label_values(&["opensearch"])
        .get(),
      1
    );
  }
}
