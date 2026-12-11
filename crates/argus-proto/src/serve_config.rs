#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveAccess {
  #[default]
  Anyone,
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServeConfig {
  pub listen: std::net::SocketAddr,
  pub ws_listen: std::net::SocketAddr,
  pub metrics_listen: std::net::SocketAddr,
  pub trusted_proxies: Vec<String>,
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
}

impl Default for ServeConfig {
  fn default() -> Self {
    Self {
      listen: ([127, 0, 0, 1], 8080).into(),
      ws_listen: ([127, 0, 0, 1], 8081).into(),
      metrics_listen: ([127, 0, 0, 1], 9090).into(),
      trusted_proxies: Vec::new(),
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
}
