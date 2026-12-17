use argus_proto::{OpenSearchConfig, ServeConfig};
use std::{
  collections::BTreeSet,
  env, fs,
  num::{NonZeroU32, NonZeroU64, NonZeroUsize},
  path::{Path, PathBuf},
};

use argus_minos::SizeLimits;
use argus_nostr::{DEFAULT_INPUT_BYTES, Sensitive};
use argus_rules::{Denylist, is_ingest_kind};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
  pub data_dir: PathBuf,
  pub denylist: Option<PathBuf>,
  pub artemis_capacity: NonZeroUsize,
  pub panoptes_capacity: NonZeroUsize,
  pub absolute_input_bytes: usize,
  pub neg_control_bytes: std::num::NonZeroUsize,
  pub size_limits: SizeLimits,
  pub batch_events: NonZeroUsize,
  pub batch_millis: NonZeroU64,
  pub spool_batch_events: NonZeroUsize,
  /// Ignored since R3 (no published generations); accepted until the release that removes it.
  pub snapshot_retention_seconds: u64,
  pub serve: ServeConfig,
  /// The OpenSearch cluster (`[opensearch]`) serve searches and ingest's mirror writes. Env: `ARGUS_OPENSEARCH_URL`.
  pub opensearch: OpenSearchConfig,
  /// Days a removal stays in events.redb's `gone` log after the mirror wrote it.
  pub gone_retention_days: NonZeroU64,
  /// Above this many bytes of journal archive, ingest takes an extra events copy.
  pub journal_archive_max_bytes: u64,
  /// How long `ingest --once` waits for the mirror to write the last commit; then it fails.
  pub mirror_once_wait_seconds: u64,
  /// How long a stopping ingest lets the mirror write the last commits.
  pub mirror_drain_seconds: u64,
  pub maintenance_seconds: NonZeroU64,
  /// Upper bound for a graceful ingest shutdown. A shutdown that takes longer exits non-zero.
  pub shutdown_seconds: NonZeroU64,
  pub monthly_night_utc: [u64; 2],
  /// The weekly stopped-store integrity check, run by ingest itself (D46): absent means never.
  pub weekly_meta_check: Option<WeeklyMetaCheck>,
  pub backup_dir: Option<PathBuf>,
  /// Ignored since R3 (no published generations); accepted until the release that removes it.
  pub signal_socket: Option<PathBuf>,
  pub spool_dir: Option<PathBuf>,
  pub backfill_threads: NonZeroUsize,
  pub backfill_source: Sensitive<String>,
  pub sources: Vec<SourceConfig>,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      data_dir: "data".into(),
      denylist: None,
      artemis_capacity: NonZeroUsize::new(1024).unwrap(),
      panoptes_capacity: NonZeroUsize::new(1024).unwrap(),
      absolute_input_bytes: DEFAULT_INPUT_BYTES,
      neg_control_bytes: std::num::NonZeroUsize::new(2 * 1024 * 1024).unwrap(),
      size_limits: SizeLimits::default(),
      batch_events: NonZeroUsize::new(1000).unwrap(),
      batch_millis: NonZeroU64::new(1000).unwrap(),
      spool_batch_events: NonZeroUsize::new(250).unwrap(),
      snapshot_retention_seconds: 600,
      serve: ServeConfig::default(),
      opensearch: OpenSearchConfig::default(),
      gone_retention_days: NonZeroU64::new(7).unwrap(),
      journal_archive_max_bytes: 2 << 30,
      mirror_once_wait_seconds: 3600,
      mirror_drain_seconds: 15,
      maintenance_seconds: NonZeroU64::new(60).unwrap(),
      shutdown_seconds: NonZeroU64::new(45).unwrap(),
      monthly_night_utc: [17, 20],
      weekly_meta_check: None,
      backup_dir: None,
      signal_socket: None,
      spool_dir: None,
      backfill_threads: NonZeroUsize::new(1).unwrap(),
      backfill_source: Sensitive::new("backfill".into()),
      sources: Vec::new(),
    }
  }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
  #[error("cannot read Argus configuration")]
  Read,
  #[error("invalid Argus configuration TOML")]
  Toml,
  #[error("invalid value in environment variable {0}")]
  Environment(&'static str),
  #[error("invalid source settings")]
  Source,
  #[error("monthly_night_utc must contain two increasing UTC hours between 0 and 24")]
  MonthlyNight,
  #[error(
    "weekly_meta_check must start inside monthly_night_utc, with margin_seconds of the window left"
  )]
  WeeklyMetaCheck,
  #[error("absolute_input_bytes must be positive and at least the size policy's byte limits")]
  SizeLimits,
  #[error(
    "bootstrap_requests_per_second must be positive, not lower than requests_per_second and at most 4"
  )]
  BootstrapRate,
  #[error("neg_control_bytes must be at least 128 bytes")]
  NegControlBytes,
  #[error("cannot read denylist JSON")]
  DenylistRead,
  #[error("invalid denylist JSON")]
  Denylist,
  #[error("opensearch.url must be an http:// base URL and opensearch.timeout_ms positive")]
  OpenSearch,
}

/// When ingest stops itself for the weekly stopped-store check (D46): on `weekday_utc`, from
/// `start_delay_seconds` after the start of `monthly_night_utc` until `margin_seconds` before its
/// end, once per window. The restarted ingest then keeps most of the night for the monthly pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeeklyMetaCheck {
  /// The UTC weekday on which the night window starts (`sun` is Monday 02:00 JST for 17:00 UTC).
  pub weekday_utc: Weekday,
  #[serde(default = "WeeklyMetaCheck::default_start_delay")]
  pub start_delay_seconds: u64,
  #[serde(default = "WeeklyMetaCheck::default_margin")]
  pub margin_seconds: u64,
}

impl WeeklyMetaCheck {
  fn default_start_delay() -> u64 {
    300
  }

  fn default_margin() -> u64 {
    5400
  }

  /// The UNIX-second range in which the step may start on the UTC day `day` (days since the
  /// epoch), or `None` when `day` is not the configured weekday.
  pub fn window(&self, day: u64, night: [u64; 2]) -> Option<std::ops::Range<u64>> {
    // 1970-01-01 was a Thursday.
    let weekday = (day + 4) % 7;
    (weekday == self.weekday_utc as u64).then(|| {
      let midnight = day * 86_400;
      midnight + night[0] * 3600 + self.start_delay_seconds
        ..(midnight + night[1] * 3600).saturating_sub(self.margin_seconds)
    })
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
  Sun = 0,
  Mon,
  Tue,
  Wed,
  Thu,
  Fri,
  Sat,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
  pub id: Sensitive<String>,
  pub transport: SourceTransport,
  #[serde(default)]
  pub kinds: Vec<u16>,
  #[serde(default)]
  pub negentropy: bool,
  pub window_seconds: Option<NonZeroU64>,
  pub events_per_second: Option<NonZeroU32>,
  /// The events rate of the kind 5 history lane alone (the first fetch of the history and its
  /// NEG steps, before the startup fence opens). Default
  /// [`DEFAULT_HISTORY_EVENTS_PER_SECOND`]. Every other lane keeps `events_per_second`.
  pub history_events_per_second: Option<NonZeroU32>,
  /// Guaranteed minimum positive REQ result limit across every public
  /// route for this source. With no contract, omitted IDs are inconclusive.
  pub req_limit: Option<std::num::NonZeroUsize>,
  pub requests_per_second: Option<NonZeroU32>,
  /// The total request rate toward the relay while the startup kind 5 history
  /// check is open and the clock is inside `monthly_night_utc`: the history
  /// scan and ordinary requests together. Unset means off. Ordinary requests
  /// keep `requests_per_second`. At most `MAX_BOOTSTRAP_REQUESTS_PER_SECOND`.
  #[serde(default)]
  pub bootstrap_requests_per_second: Option<NonZeroU32>,
  pub trust: Option<u32>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceTransport {
  Relay { url: Sensitive<String> },
  Spool { directory: PathBuf },
}

/// The most `bootstrap_requests_per_second` may be: the total toward one relay
/// that the owner approved on 2026-12-07.
pub const MAX_BOOTSTRAP_REQUESTS_PER_SECOND: u32 = 4;

/// The events rate of the kind 5 history lane when `history_events_per_second` is unset: the rate
/// the owner approved for that lane on 2026-12-08.
pub const DEFAULT_HISTORY_EVENTS_PER_SECOND: u32 = 2000;

/// The request rate when `requests_per_second` is unset.
pub const DEFAULT_REQUESTS_PER_SECOND: u32 = 10;

impl SourceConfig {
  pub fn requests_per_second(&self) -> u32 {
    self
      .requests_per_second
      .map_or(DEFAULT_REQUESTS_PER_SECOND, NonZeroU32::get)
  }

  pub fn history_events_per_second(&self) -> u32 {
    self
      .history_events_per_second
      .map_or(DEFAULT_HISTORY_EVENTS_PER_SECOND, NonZeroU32::get)
  }
}

/// `http://host[:port]` with an optional path, no credentials, query or fragment (the client has
/// no TLS or authentication).
fn opensearch_url_valid(value: &str) -> bool {
  url::Url::parse(value).is_ok_and(|url| {
    url.scheme() == "http"
      && url.has_host()
      && url.username().is_empty()
      && url.password().is_none()
      && url.query().is_none()
      && url.fragment().is_none()
  })
}

impl Config {
  pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
    let contents = path
      .map(fs::read_to_string)
      .transpose()
      .map_err(|_| ConfigError::Read)?;
    Self::parse(contents.as_deref(), |name| match env::var(name) {
      Ok(value) => Ok(Some(value)),
      Err(env::VarError::NotPresent) => Ok(None),
      Err(env::VarError::NotUnicode(_)) => Err(ConfigError::Environment(name)),
    })
  }

  pub fn parse(
    toml: Option<&str>,
    env: impl Fn(&'static str) -> Result<Option<String>, ConfigError>,
  ) -> Result<Self, ConfigError> {
    let mut config = match toml {
      Some(contents) => {
        let mut config = toml::from_str::<Self>(contents).map_err(|_| ConfigError::Toml)?;
        config.opensearch.url_set = toml::from_str::<toml::Table>(contents)
          .ok()
          .and_then(|table| {
            table
              .get("opensearch")
              .and_then(|value| value.as_table())
              .map(|opensearch| opensearch.contains_key("url"))
          })
          .unwrap_or(false);
        config
      }
      None => Self::default(),
    };
    if let Some(value) = env("ARGUS_DATA_DIR")? {
      config.data_dir = value.into();
    }
    if let Some(value) = env("ARGUS_DENYLIST")? {
      config.denylist = Some(value.into());
    }
    const MONTHLY_NIGHT: &str = "ARGUS_MONTHLY_NIGHT_UTC";
    let night_env = env(MONTHLY_NIGHT)?;
    if let Some(value) = &night_env {
      let value = value.trim();
      let pair = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(value);
      let (start, end) = pair
        .split_once(',')
        .ok_or(ConfigError::Environment(MONTHLY_NIGHT))?;
      let hour = |value: &str| {
        value
          .trim()
          .parse()
          .map_err(|_| ConfigError::Environment(MONTHLY_NIGHT))
      };
      config.monthly_night_utc = [hour(start)?, hour(end)?];
    }
    let [start, end] = config.monthly_night_utc;
    if start >= end || end > 24 {
      return Err(if night_env.is_some() {
        ConfigError::Environment(MONTHLY_NIGHT)
      } else {
        ConfigError::MonthlyNight
      });
    }
    if let Some(weekly) = &config.weekly_meta_check {
      let window = start * 3600 + weekly.start_delay_seconds
        ..(end * 3600).saturating_sub(weekly.margin_seconds);
      if window.is_empty() {
        return Err(ConfigError::WeeklyMetaCheck);
      }
    }
    if config.absolute_input_bytes == 0
      || config.absolute_input_bytes
        < config
          .size_limits
          .content_bytes
          .max(config.size_limits.event_bytes)
    {
      return Err(ConfigError::SizeLimits);
    }
    if config.neg_control_bytes.get() < 128 {
      return Err(ConfigError::NegControlBytes);
    }
    const OPENSEARCH_URL: &str = "ARGUS_OPENSEARCH_URL";
    let url_env = env(OPENSEARCH_URL)?;
    if let Some(value) = &url_env {
      config.opensearch.url = value.clone();
      config.opensearch.url_set = true;
    }
    const MIRROR: &str = "ARGUS_MIRROR";
    if let Some(value) = env(MIRROR)? {
      config.opensearch.mirror = value
        .trim()
        .parse()
        .map_err(|()| ConfigError::Environment(MIRROR))?;
    }
    if !opensearch_url_valid(&config.opensearch.url) {
      return Err(if url_env.is_some() {
        ConfigError::Environment(OPENSEARCH_URL)
      } else {
        ConfigError::OpenSearch
      });
    }
    if config.opensearch.timeout_ms == 0 {
      return Err(ConfigError::OpenSearch);
    }
    if let Some(value) = env("ARGUS_NIP05_DENY_CIDRS")? {
      // Checked by serve at start, which refuses an entry that is not an address or a prefix.
      config.serve.nip05_deny_cidrs = value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    }
    if let Some(value) = env("ARGUS_UPSTREAM_URL")? {
      // Checked by serve at start (a ws:// URL without credentials); empty: no upstream relay.
      config.serve.upstream_url = (!value.is_empty()).then_some(value);
    }
    const SEARCH_BACKEND: &str = "ARGUS_SEARCH_BACKEND";
    if let Some(value) = env(SEARCH_BACKEND)? {
      // Deprecated; empty clears it.
      config.serve.search_backend = (!value.is_empty())
        .then(|| value.parse())
        .transpose()
        .map_err(|()| ConfigError::Environment(SEARCH_BACKEND))?;
    }
    for (name, capacity) in [
      ("ARGUS_ARTEMIS_CAPACITY", &mut config.artemis_capacity),
      ("ARGUS_PANOPTES_CAPACITY", &mut config.panoptes_capacity),
    ] {
      if let Some(value) = env(name)? {
        *capacity = value.parse().map_err(|_| ConfigError::Environment(name))?;
      }
    }
    let mut ids = BTreeSet::new();
    for source in &config.sources {
      let id = source.id.expose();
      let transport_valid = match &source.transport {
        SourceTransport::Relay { url } => url::Url::parse(url.expose())
          .is_ok_and(|url| matches!(url.scheme(), "ws" | "wss") && url.has_host()),
        SourceTransport::Spool { directory } => !directory.as_os_str().is_empty(),
      };
      if id.is_empty()
        || !id
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || !ids.insert(id)
        || !source.kinds.iter().copied().all(is_ingest_kind)
        || !transport_valid
      {
        return Err(ConfigError::Source);
      }
      if source.bootstrap_requests_per_second.is_some_and(|boost| {
        boost.get() < source.requests_per_second()
          || boost.get() > MAX_BOOTSTRAP_REQUESTS_PER_SECOND
      }) {
        return Err(ConfigError::BootstrapRate);
      }
    }
    Ok(config)
  }

  pub fn spool_dir(&self) -> PathBuf {
    self
      .spool_dir
      .clone()
      .or_else(|| {
        self
          .sources
          .iter()
          .find_map(|source| match &source.transport {
            SourceTransport::Spool { directory } => Some(directory.clone()),
            SourceTransport::Relay { .. } => None,
          })
      })
      .unwrap_or_else(|| self.data_dir.join("spool"))
  }

  pub fn denylist(&self) -> Result<Denylist, ConfigError> {
    let fallback = self.data_dir.join("denylist.json");
    let data = fs::read(self.denylist.as_ref().unwrap_or(&fallback))
      .map_err(|_| ConfigError::DenylistRead)?;
    Denylist::parse(&data).map_err(|_| ConfigError::Denylist)
  }
}
