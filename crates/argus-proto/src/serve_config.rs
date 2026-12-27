#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveAccess {
  #[default]
  Anyone,
}

/// Whether ingest runs the OpenSearch mirror.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorMode {
  /// When the OpenSearch URL is set explicitly (in the file or `ARGUS_OPENSEARCH_URL`).
  #[default]
  Auto,
  On,
  Off,
}

impl std::str::FromStr for MirrorMode {
  type Err = ();

  fn from_str(value: &str) -> Result<Self, ()> {
    match value {
      "auto" => Ok(Self::Auto),
      "on" => Ok(Self::On),
      "off" => Ok(Self::Off),
      _ => Err(()),
    }
  }
}

/// The `[opensearch]` table: the cluster serve searches and ingest's mirror writes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenSearchConfig {
  /// Base URL, `http://host:port` (no TLS or credentials).
  pub url: String,
  /// A file with one line, `user:password`: the account of OpenSearch's security plugin. Unset or
  /// empty: no account is sent. Env: `ARGUS_OPENSEARCH_CREDENTIALS_FILE`.
  pub credentials_file: Option<std::path::PathBuf>,
  /// Whole-request timeout in milliseconds.
  pub timeout_ms: u64,
  /// Whether ingest mirrors events.redb into OpenSearch. Env: `ARGUS_MIRROR`.
  pub mirror: MirrorMode,
  /// Whether `url` was set (in the file or the environment) rather than left at its default.
  #[serde(skip)]
  pub url_set: bool,
}

impl Default for OpenSearchConfig {
  fn default() -> Self {
    Self {
      url: "http://127.0.0.1:9200".into(),
      credentials_file: None,
      timeout_ms: 2000,
      mirror: MirrorMode::Auto,
      url_set: false,
    }
  }
}

impl OpenSearchConfig {
  /// Whether ingest runs the mirror.
  pub fn mirror_enabled(&self) -> bool {
    match self.mirror {
      MirrorMode::Auto => self.url_set,
      MirrorMode::On => true,
      MirrorMode::Off => false,
    }
  }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServeConfig {
  /// `[reactions] enabled`: reactions are counted, so their operators can be answered. Not a key
  /// of `[serve]`.
  #[serde(skip)]
  pub reaction_counts: bool,
  pub listen: std::net::SocketAddr,
  pub ws_listen: std::net::SocketAddr,
  pub metrics_listen: std::net::SocketAddr,
  pub trusted_proxies: Vec<String>,
  /// Addresses a NIP-05 lookup must never connect to, on top of the reserved and private ranges
  /// it always refuses: CIDR prefixes or single addresses, for example the host's own public
  /// address and the organisation's own public ranges. Env: `ARGUS_NIP05_DENY_CIDRS` (separated
  /// by spaces or commas; empty clears the list).
  pub nip05_deny_cidrs: Vec<String>,
  pub requests_per_minute: u32,
  pub request_burst: u32,
  pub http_connections: usize,
  pub http_connections_per_ip: usize,
  pub ws_connections: usize,
  pub ws_connections_per_ip: usize,
  pub ws_max_lifetime: u32,
  pub max_limit: usize,
  pub default_limit: usize,
  pub max_subscriptions: usize,
  pub max_total_subscriptions: usize,
  pub max_subscriptions_per_ip: Option<usize>,
  pub subscription_memory_per_ip: usize,
  pub socket_buffer_bytes: u32,
  pub max_filters: usize,
  pub max_message_length: usize,
  pub max_subid_length: usize,
  pub live_park_max: u32,
  pub live_access: LiveAccess,
  pub public_origin: Option<String>,
  /// Seconds `serve` may take to stop after SIGTERM or SIGINT: stop accepting, finish in-flight
  /// requests, close every WebSocket. A shutdown that takes longer exits 1.
  pub shutdown_seconds: u64,
  /// While the store has events the index has not (`_doc/source` ahead of `_doc/state`), live
  /// REQs are refused (`live updates unavailable: search index behind`) when the mirror's last
  /// state write is older than this many seconds. One-shot searches still answer.
  pub mirror_lag_limit_seconds: u64,
  /// Live REQs are also refused while the index trails the store by more than this many
  /// sequence numbers.
  pub mirror_lag_limit_seq: u64,
  /// The relay that receives everything except search (v3 §6): a `ws://` URL. A REQ or COUNT
  /// whose filters all carry `search` stays with Argus; every other message goes there over one
  /// connection per client, with the client's address in `X-Forwarded-For`. None: Argus is
  /// read-only. Env: `ARGUS_UPSTREAM_URL` (empty clears).
  pub upstream_url: Option<String>,
  /// Subscriptions (and, separately, COUNTs) one client connection may hold on the upstream relay.
  pub upstream_max_subscriptions: usize,
  /// Upstream connections open at once over all clients (at most `ws_connections`; each may
  /// hold about 7 MiB in buffers and queues in the worst case
  /// with the default message sizes).
  pub upstream_max_connections: usize,
  /// Upstream connections of one client address (an IPv6 /64) at once.
  pub upstream_max_connections_per_ip: usize,
  /// The largest message accepted from the upstream relay: at least the relay's own largest
  /// outgoing message (strfry: `maxWebsocketPayloadSize`), or every relay subscription of a client
  /// that meets a larger one is closed.
  pub upstream_max_message_length: usize,
  /// `mode:semantic` and `mode:hybrid` (design §7.2). Off: both answer `unsupported_mode`.
  pub semantic: SemanticConfig,
  /// `feed:` (named feeds, kind 31890). Off: it answers `unsupported_operator`.
  pub feeds: bool,
  /// `in:` (lists of people, kinds 30000 and 39089), typed or in a feed. Off: it answers
  /// `unsupported_operator`.
  pub lists: bool,
  /// `GET /api/stats` (public statistics). Not a key of `[serve]`: every service reads that file
  /// and an older one would refuse it. Env only: `ARGUS_STATS` (`on` or `off`).
  #[serde(skip)]
  pub stats: bool,
  /// Hashtags and clients the statistics never show, separated by commas. Never logged. Env only:
  /// `ARGUS_STATS_HIDDEN`.
  #[serde(skip)]
  pub stats_hidden: argus_nostr::Sensitive<String>,
}

/// `[serve.semantic]`: the query embedding of semantic and hybrid search. The model must be the
/// scorer's (`[scorer.ruri]`): serve searches only documents embedded with the same version.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SemanticConfig {
  pub enabled: bool,
  /// `tokenizer.json` and `model.onnx` (fp32) or `model_int8.onnx`.
  pub dir: std::path::PathBuf,
  /// `130m`, `310m`, ...: part of the embedding version.
  pub size: String,
  /// `fp32` or `int8`.
  pub precision: String,
  /// Query embeddings at once, one ONNX Runtime thread each.
  pub embed_permits: usize,
  /// A request that waits longer for a permit answers `semantic_busy`.
  pub permit_wait_millis: u64,
  /// Query vectors kept by their text.
  pub cache_entries: usize,
}

impl Default for SemanticConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      dir: "/usr/share/argus/models/ruri".into(),
      size: "130m".into(),
      precision: "fp32".into(),
      embed_permits: 2,
      permit_wait_millis: 500,
      cache_entries: 10_000,
    }
  }
}

impl Default for ServeConfig {
  fn default() -> Self {
    Self {
      reaction_counts: false,
      listen: ([127, 0, 0, 1], 8080).into(),
      ws_listen: ([127, 0, 0, 1], 8081).into(),
      metrics_listen: ([127, 0, 0, 1], 9090).into(),
      trusted_proxies: Vec::new(),
      nip05_deny_cidrs: Vec::new(),
      requests_per_minute: 120,
      request_burst: 30,
      http_connections: 64,
      http_connections_per_ip: 4,
      ws_connections: 448,
      ws_connections_per_ip: 28,
      ws_max_lifetime: 3600,
      max_limit: 100,
      default_limit: 20,
      max_subscriptions: 32,
      max_total_subscriptions: 1024,
      max_subscriptions_per_ip: None,
      subscription_memory_per_ip: 8 * 1024 * 1024,
      socket_buffer_bytes: 64 * 1024,
      max_filters: 8,
      max_message_length: 512 * 1024,
      max_subid_length: 64,
      live_park_max: 600,
      live_access: LiveAccess::Anyone,
      public_origin: None,
      shutdown_seconds: 20,
      mirror_lag_limit_seconds: 60,
      mirror_lag_limit_seq: 10_000,
      upstream_url: None,
      upstream_max_subscriptions: 64,
      upstream_max_connections: 64,
      upstream_max_connections_per_ip: 8,
      upstream_max_message_length: 1_376_256,
      semantic: SemanticConfig::default(),
      feeds: false,
      lists: false,
      stats: false,
      stats_hidden: argus_nostr::Sensitive::default(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn live_access_rejects_unsupported_config() {
    for input in [json!({}), json!({"live_access": "anyone"})] {
      let config = serde_json::from_value::<ServeConfig>(input).unwrap();
      assert!(matches!(config.live_access, LiveAccess::Anyone));
    }
    for value in [json!("authenticated"), json!("unknown"), json!(true)] {
      assert!(serde_json::from_value::<ServeConfig>(json!({"live_access": value})).is_err());
    }
  }

  #[test]
  fn opensearch_and_lag_defaults() {
    let config = serde_json::from_value::<ServeConfig>(json!({})).unwrap();
    assert_eq!(config.mirror_lag_limit_seconds, 60);
    assert_eq!(config.mirror_lag_limit_seq, 10_000);
    let config = serde_json::from_value::<ServeConfig>(json!({"mirror_lag_limit_seq": 5})).unwrap();
    assert_eq!(config.mirror_lag_limit_seq, 5);
    let os = serde_json::from_value::<OpenSearchConfig>(json!({"url": "http://os:9200"})).unwrap();
    assert_eq!((os.url.as_str(), os.timeout_ms), ("http://os:9200", 2000));
    assert!(serde_json::from_value::<OpenSearchConfig>(json!({"user": "x"})).is_err());
  }
}
