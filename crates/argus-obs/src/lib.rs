mod config;
mod metrics;
pub mod metrics_http;
pub mod shutdown;

pub use argus_nostr::{Content, Npub, Pubkey, SearchTerm, Sensitive};
pub use config::{
  Config, ConfigError, DEFAULT_HISTORY_EVENTS_PER_SECOND, DEFAULT_REQUESTS_PER_SECOND,
  MAX_BOOTSTRAP_REQUESTS_PER_SECOND, ReactionsConfig, ScorerSection, SourceConfig, SourceTransport,
  VanishConfig, VanishMode, VanishReach, VanishScope, Weekday, WeeklyMetaCheck, relay_url_key,
};
pub use metrics::{BackupFailure, IngestResult, MalformedStage, Metrics};

pub fn json_logger() -> impl tracing::Subscriber + Send + Sync {
  let level = if cfg!(debug_assertions) && std::env::var_os("ARGUS_TEST_RELAY_CONTROL").is_some() {
    tracing::Level::DEBUG
  } else {
    tracing::Level::INFO
  };
  tracing_subscriber::fmt()
    .json()
    .with_target(false)
    .with_max_level(level)
    .finish()
}
