use std::{
  io::Write,
  sync::Mutex,
  time::{Duration, Instant},
};

use prometheus::{
  CounterVec, Encoder, Gauge, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec,
  IntGauge, IntGaugeVec, Opts, Registry, TextEncoder,
};

pub(crate) struct Metrics {
  registry: Registry,
  queries: IntCounterVec,
  pub query: Histogram,
  pub initial_wait: Histogram,
  pub initial_processing: Histogram,
  pub live: Histogram,
  pub live_stages: CounterVec,
  pub live_cache: IntCounterVec,
  pub query_compiler_calls: IntCounterVec,
  pub registration_in_flight: IntGauge,
  live_publication: Mutex<LivePublication>,
  pub live_park_expired: IntCounter,
  pub ws_live_park_closed: IntCounter,
  pub live_credits: IntGauge,
  pub initial_worker_unhealthy: IntGauge,
  pub initial_worker_stuck: IntGauge,
  pub live_park_oldest: Gauge,
  pub live_reader_parked: IntGauge,
  http_search_started: IntCounter,
  http_search_in_flight: IntGauge,
  pub subscriptions: IntGauge,
  pub reserved_live_subscriptions: IntGauge,
  pub max_total_subscriptions: IntGauge,
  pub seq: IntGauge,
  pub reader_age: Gauge,
  pub reader_available: IntGauge,
  pub reload_failure: Gauge,
  pub slow_client: IntCounter,
  pub ws_upgrade_rejected: IntCounter,
  pub ws_lifetime_closed: IntCounter,
  pub ws_shutdown_close_sent: IntCounter,
  pub ws_shutdown_close_failed: IntCounter,
  rate: IntCounterVec,
  pub registered: IntGauge,
  pub work: IntGaugeVec,
  pub candidate: Histogram,
  pub raw_bytes: Histogram,
  http_stage: HistogramVec,
  pub search_backend: IntGaugeVec,
  pub os_errors: IntCounterVec,
  relay_connections: IntCounterVec,
  relay_messages: IntCounterVec,
  relay_rejected: IntCounterVec,
  pub os_dropped_hits: IntCounter,
  pub os_overfetch_pages: IntCounter,
  pub os_rejected_documents: IntCounter,
  pub mirror_behind: IntGauge,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LivePublication {
  pub batch: u64,
  pub seq: u64,
  pub state: PublicationState,
  pub targets: usize,
  pub samples: u64,
  pub incomplete: u64,
  pub elapsed: Duration,
  pub http_in_flight: i64,
  pub registration_in_flight: i64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PublicationState {
  #[default]
  NoTargets = 0,
  Pending = 1,
  Complete = 2,
  Incomplete = 3,
}

pub(crate) struct HttpSearchActivity<'a>(&'a IntGauge);

impl Drop for HttpSearchActivity<'_> {
  fn drop(&mut self) {
    self.0.dec();
  }
}

pub(crate) struct SearchTiming {
  pub class: &'static str,
  pub batch: u64,
  pub admission: Duration,
  pub cpu_wait: Duration,
  pub rank: Duration,
  pub prepare: Duration,
  pub write_started: Instant,
}

impl Metrics {
  pub fn new() -> anyhow::Result<Self> {
    let registry = Registry::new();
    let opts = |name, help| Opts::new(format!("argus_serve_{name}"), help);
    let hist = |name, help, buckets| {
      Histogram::with_opts(HistogramOpts::new(format!("argus_serve_{name}"), help).buckets(buckets))
    };
    let standard = vec![
      0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0,
    ];
    let queries = IntCounterVec::new(
      opts("queries_total", "Completed search requests"),
      &["mode", "result"],
    )?;
    let query = hist("query_seconds", "Search request duration", standard.clone())?;
    let initial_wait = hist(
      "ws_initial_wait_seconds",
      "Time from REQ reception until WS initial worker start",
      standard.clone(),
    )?;
    let initial_processing = hist(
      "ws_initial_processing_seconds",
      "Successful initial REQ processing through enqueue",
      standard.clone(),
    )?;
    let live = hist(
      "live_match_seconds",
      "Adoption to queue admission duration for complete live publications",
      standard,
    )?;
    let live_stages = CounterVec::new(
      opts("live_stage_seconds_total", "Cumulative live stage time"),
      &["stage"],
    )?;
    let live_cache = IntCounterVec::new(
      opts("live_cache_total", "Live match cache outcomes"),
      &["result"],
    )?;
    let query_compiler_calls = IntCounterVec::new(
      opts(
        "query_compiler_calls_total",
        "Calls to the subscription query compiler",
      ),
      &["path"],
    )?;
    let registration_in_flight = IntGauge::with_opts(opts(
      "registration_in_flight",
      "Subscription registration workers in progress",
    ))?;
    for path in ["registration", "live"] {
      query_compiler_calls.with_label_values(&[path]);
    }
    for stage in ["prepare", "roundtrip", "compile", "enqueue", "percolate"] {
      live_stages.with_label_values(&[stage]);
    }
    for result in ["hit", "miss", "full"] {
      live_cache.with_label_values(&[result]);
    }
    let live_park_expired = IntCounter::with_opts(opts(
      "live_park_expired_total",
      "Live versions whose shared delivery wait limit expired",
    ))?;
    let ws_live_park_closed = IntCounter::with_opts(opts(
      "ws_live_park_closed_total",
      "WebSocket connections ended after live delivery wait",
    ))?;
    let live_credits = IntGauge::with_opts(opts(
      "live_replacement_credits",
      "Live slots awaiting same-ID replacement classification",
    ))?;
    let initial_worker_unhealthy = IntGauge::with_opts(opts(
      "initial_worker_unhealthy",
      "Initial search worker pool unhealthy until restart",
    ))?;
    let initial_worker_stuck = IntGauge::with_opts(opts(
      "initial_worker_stuck_jobs",
      "Jobs that exceeded the initial worker cancellation grace",
    ))?;
    let live_park_oldest = Gauge::with_opts(opts(
      "live_park_oldest_seconds",
      "Elapsed time of the oldest live subscription waiting to advance",
    ))?;
    let live_reader_parked = IntGauge::with_opts(opts(
      "live_reader_parked",
      "Whether live catch-up is waiting for a new publication after shared failures",
    ))?;
    let http_search_started = IntCounter::with_opts(opts(
      "http_search_started_total",
      "HTTP Search API requests that entered search",
    ))?;
    let http_search_in_flight = IntGauge::with_opts(opts(
      "http_search_in_flight",
      "HTTP Search API requests processing search or response handoff",
    ))?;
    let subscriptions = IntGauge::with_opts(opts(
      "open_subscriptions",
      "Reserved and registered live subscriptions, excluding replacement credits",
    ))?;
    let reserved_live_subscriptions = IntGauge::with_opts(opts(
      "reserved_live_subscriptions",
      "Global live subscription slots held by versions and replacement credits",
    ))?;
    let max_total_subscriptions = IntGauge::with_opts(opts(
      "max_total_subscriptions",
      "Effective global subscription limit",
    ))?;
    let registered = IntGauge::with_opts(opts(
      "registered_subscriptions",
      "Subscriptions registered with the generation manager",
    ))?;
    let seq = IntGauge::with_opts(opts("generation_seq", "Latest adopted commit sequence"))?;
    let reader_age = Gauge::with_opts(opts("reader_age_seconds", "Age of the adopted reader"))?;
    let reader_available = IntGauge::with_opts(opts(
      "reader_available",
      "Whether serve has an active reader with a valid lease",
    ))?;
    let reload_failure = Gauge::with_opts(opts(
      "reload_failure_seconds",
      "Age of the current uninterrupted reader reload failure",
    ))?;
    let slow_client = IntCounter::with_opts(opts(
      "slow_client_disconnects_total",
      "Connections dropped on output limits",
    ))?;
    let ws_upgrade_rejected = IntCounter::with_opts(opts(
      "ws_upgrade_rejected_total",
      "WebSocket connections refused by the listener or per-client connection limit",
    ))?;
    let ws_lifetime_closed = IntCounter::with_opts(opts(
      "ws_lifetime_closed_total",
      "WebSocket connections that reached their absolute lifetime",
    ))?;
    let ws_shutdown_close_sent = IntCounter::with_opts(opts(
      "ws_shutdown_close_sent_total",
      "WebSocket close frames (1001) delivered to the socket during a graceful serve shutdown",
    ))?;
    let ws_shutdown_close_failed = IntCounter::with_opts(opts(
      "ws_shutdown_close_failed_total",
      "WebSocket close frames that a graceful serve shutdown could not deliver (slow or gone peer)",
    ))?;
    let rate = IntCounterVec::new(
      opts("rate_limited_total", "Resource rejections"),
      &["reason"],
    )?;
    let work = IntGaugeVec::new(
      opts("work", "Work occupying bounded resources"),
      &["resource"],
    )?;
    let candidate = hist(
      "candidate_documents",
      "Candidate documents read per search",
      vec![10., 100., 1_000., 10_000., 100_000., 250_000.],
    )?;
    let raw_bytes = hist(
      "raw_bytes",
      "Stored JSON bytes decoded per search",
      vec![1_024., 65_536., 1_048_576., 16_777_216., 268_435_456.],
    )?;
    let http_stage = HistogramVec::new(
      HistogramOpts::new(
        "argus_serve_http_search_stage_seconds",
        "Search stage duration",
      )
      .buckets(vec![
        0.0001, 0.00025, 0.0005, 0.001, 0.002, 0.004, 0.008, 0.012, 0.02, 0.03, 0.05, 0.075, 0.1,
        0.15, 0.2, 0.3, 0.45, 0.6, 0.9, 1.5, 3.0, 5.0,
      ]),
      &["class", "generation", "stage"],
    )?;
    let search_backend = IntGaugeVec::new(
      opts(
        "search_backend_info",
        "The configured search backend (1 for the active one)",
      ),
      &["backend"],
    )?;
    let os_errors = IntCounterVec::new(
      opts("os_errors_total", "Failed OpenSearch requests by kind"),
      &["kind"],
    )?;
    for kind in [
      "url",
      "unreachable",
      "timeout",
      "status",
      "decode",
      "incomplete",
      "sentinel",
    ] {
      os_errors.with_label_values(&[kind]);
    }
    // the entrance (v3 §6): counts only, never content
    let relay_connections = IntCounterVec::new(
      opts(
        "relay_connections_total",
        "Upstream relay connections opened for clients, by outcome",
      ),
      &["result"],
    )?;
    for result in ["connected", "failed", "lost"] {
      relay_connections.with_label_values(&[result]);
    }
    let relay_messages = IntCounterVec::new(
      opts(
        "relay_messages_total",
        "Messages passed through to or from the upstream relay",
      ),
      &["direction"],
    )?;
    for direction in ["to_upstream", "from_upstream", "dropped"] {
      relay_messages.with_label_values(&[direction]);
    }
    let relay_rejected = IntCounterVec::new(
      opts(
        "relay_rejected_total",
        "Client messages for the upstream relay answered by Argus instead, by reason",
      ),
      &["reason"],
    )?;
    for reason in ["unavailable", "busy", "subscriptions", "mixed"] {
      relay_rejected.with_label_values(&[reason]);
    }
    let os_dropped_hits = IntCounter::with_opts(opts(
      "os_dropped_hits_total",
      "OpenSearch hits dropped by the recheck in the pinned generation",
    ))?;
    let os_overfetch_pages = IntCounter::with_opts(opts(
      "os_overfetch_pages_total",
      "Extra OpenSearch pages fetched because rechecks dropped hits",
    ))?;
    let os_rejected_documents = IntCounter::with_opts(opts(
      "os_rejected_documents_total",
      "Live documents OpenSearch could not percolate (taken as matching no leaves)",
    ))?;
    let mirror_behind = IntGauge::with_opts(opts(
      "mirror_behind",
      "1 while the OpenSearch mirror is unknown, of another store or behind the lag limit",
    ))?;
    for collector in [
      Box::new(search_backend.clone()) as Box<dyn prometheus::core::Collector>,
      Box::new(os_errors.clone()),
      Box::new(relay_connections.clone()),
      Box::new(relay_messages.clone()),
      Box::new(relay_rejected.clone()),
      Box::new(os_dropped_hits.clone()),
      Box::new(os_overfetch_pages.clone()),
      Box::new(os_rejected_documents.clone()),
      Box::new(mirror_behind.clone()),
      Box::new(queries.clone()),
      Box::new(query.clone()),
      Box::new(initial_wait.clone()),
      Box::new(initial_processing.clone()),
      Box::new(live.clone()),
      Box::new(live_stages.clone()),
      Box::new(live_cache.clone()),
      Box::new(query_compiler_calls.clone()),
      Box::new(registration_in_flight.clone()),
      Box::new(live_park_expired.clone()),
      Box::new(ws_live_park_closed.clone()),
      Box::new(live_credits.clone()),
      Box::new(initial_worker_unhealthy.clone()),
      Box::new(initial_worker_stuck.clone()),
      Box::new(live_park_oldest.clone()),
      Box::new(live_reader_parked.clone()),
      Box::new(http_search_started.clone()),
      Box::new(http_search_in_flight.clone()),
      Box::new(subscriptions.clone()),
      Box::new(reserved_live_subscriptions.clone()),
      Box::new(max_total_subscriptions.clone()),
      Box::new(registered.clone()),
      Box::new(seq.clone()),
      Box::new(reader_age.clone()),
      Box::new(reader_available.clone()),
      Box::new(reload_failure.clone()),
      Box::new(slow_client.clone()),
      Box::new(ws_upgrade_rejected.clone()),
      Box::new(ws_lifetime_closed.clone()),
      Box::new(ws_shutdown_close_sent.clone()),
      Box::new(ws_shutdown_close_failed.clone()),
      Box::new(rate.clone()),
      Box::new(work.clone()),
      Box::new(candidate.clone()),
      Box::new(raw_bytes.clone()),
      Box::new(http_stage.clone()),
    ] {
      registry.register(collector)?;
    }
    Ok(Self {
      registry,
      queries,
      query,
      initial_wait,
      initial_processing,
      live,
      live_stages,
      live_cache,
      query_compiler_calls,
      registration_in_flight,
      live_publication: Mutex::default(),
      live_park_expired,
      ws_live_park_closed,
      live_credits,
      initial_worker_unhealthy,
      initial_worker_stuck,
      live_park_oldest,
      live_reader_parked,
      http_search_started,
      http_search_in_flight,
      subscriptions,
      reserved_live_subscriptions,
      max_total_subscriptions,
      seq,
      reader_age,
      reader_available,
      reload_failure,
      slow_client,
      ws_upgrade_rejected,
      ws_lifetime_closed,
      ws_shutdown_close_sent,
      ws_shutdown_close_failed,
      rate,
      registered,
      work,
      candidate,
      raw_bytes,
      http_stage,
      search_backend,
      os_errors,
      relay_connections,
      relay_messages,
      relay_rejected,
      os_dropped_hits,
      os_overfetch_pages,
      os_rejected_documents,
      mirror_behind,
    })
  }

  pub fn record_search(&self, timing: SearchTiming, end_batch: Option<u64>) {
    let generation = if end_batch == Some(timing.batch) {
      "steady"
    } else {
      "switch"
    };
    for (stage, elapsed) in [
      ("admission", timing.admission),
      ("cpu_wait", timing.cpu_wait),
      ("rank", timing.rank),
      ("resolve_json", timing.prepare),
      ("write", timing.write_started.elapsed()),
    ] {
      self
        .http_stage
        .with_label_values(&[timing.class, generation, stage])
        .observe(elapsed.as_secs_f64());
    }
  }

  pub fn query_result(&self, result: &'static str) {
    self.queries.with_label_values(&["keyword", result]).inc();
  }

  pub fn rejected(&self, reason: &'static str) {
    self.rate.with_label_values(&[reason]).inc();
  }

  pub fn relay_connection(&self, result: &'static str) {
    self.relay_connections.with_label_values(&[result]).inc();
  }

  pub fn relay_message(&self, direction: &'static str) {
    self.relay_messages.with_label_values(&[direction]).inc();
  }

  pub fn relay_rejected(&self, reason: &'static str) {
    self.relay_rejected.with_label_values(&[reason]).inc();
  }

  pub fn begin_http_search(&self) -> HttpSearchActivity<'_> {
    self.http_search_in_flight.inc();
    self.http_search_started.inc();
    HttpSearchActivity(&self.http_search_in_flight)
  }

  pub fn http_search_in_flight(&self) -> i64 {
    self.http_search_in_flight.get()
  }

  pub fn set_live_publication(&self, sample: LivePublication) {
    let mut latest = self.live_publication.lock().unwrap();
    if sample.samples > latest.samples {
      self.live.observe(sample.elapsed.as_secs_f64());
    }
    *latest = sample;
  }

  pub fn encode(&self) -> Vec<u8> {
    let latest = self.live_publication.lock().unwrap();
    let mut bytes = Vec::new();
    TextEncoder::new()
      .encode(&self.registry.gather(), &mut bytes)
      .expect("Prometheus metrics encode");
    for (name, kind, help, value) in [
      (
        "batch",
        "gauge",
        "Batch of the current live publication",
        latest.batch.to_string(),
      ),
      (
        "seq",
        "gauge",
        "Maximum sequence of the current live publication",
        latest.seq.to_string(),
      ),
      (
        "state",
        "gauge",
        "Live publication state (0 no targets, 1 pending, 2 complete, 3 incomplete)",
        (latest.state as u8).to_string(),
      ),
      (
        "targets",
        "gauge",
        "Number of live versions targeted when the publication was adopted",
        latest.targets.to_string(),
      ),
      (
        "samples",
        "gauge",
        "Number of complete live publication samples",
        latest.samples.to_string(),
      ),
      (
        "incomplete_total",
        "counter",
        "Number of incomplete live publications",
        latest.incomplete.to_string(),
      ),
      (
        "seconds",
        "gauge",
        "Adoption to enqueue time of the current complete live publication",
        latest.elapsed.as_secs_f64().to_string(),
      ),
      (
        "http_in_flight",
        "gauge",
        "HTTP searches in progress at live publication adoption",
        latest.http_in_flight.to_string(),
      ),
      (
        "registration_in_flight",
        "gauge",
        "Subscription registration workers in progress at live publication adoption",
        latest.registration_in_flight.to_string(),
      ),
    ] {
      let name = format!("argus_serve_live_publication_{name}");
      writeln!(
        bytes,
        "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}"
      )
      .expect("Prometheus metrics encode");
    }
    bytes
  }
}
