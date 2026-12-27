use std::{
  io::Write,
  sync::{Arc, Mutex},
  time::Duration,
};

use argus_minos::Observer;
use argus_nostr::{ClientMessage, EventId, IdForm, Signature};
use argus_obs::{Config, IngestResult, Metrics, Npub, Pubkey, Sensitive, SourceTransport};
use serde_json::json;

struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
  fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
    self.0.lock().unwrap().write(buf)
  }
  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

#[test]
fn json_logs_redact_event_content_pubkey_npub_and_search() {
  let output = Arc::new(Mutex::new(Vec::new()));
  let writer = output.clone();
  let subscriber = tracing_subscriber::fmt()
    .json()
    .with_writer(move || Capture(writer.clone()))
    .finish();

  let content = "sentinel synthetic content";
  let query = "sentinel synthetic search";
  let pubkey = Pubkey::from_bytes([9; 32]);
  let npub =
    bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("npub").unwrap(), pubkey.as_bytes())
      .unwrap();

  let frame = json!(["EVENT", {
        "id": EventId::from_bytes([1; 32]), "pubkey": pubkey, "kind": 1, "created_at": 1,
        "tags": [["p", pubkey.to_hex()], ["x", npub]], "content": content, "sig": Signature::from_bytes([0; 64])
    }]).to_string();
  let parsed = ClientMessage::from_json(&frame).unwrap();
  let req = json!(["REQ", "synthetic", {"search": query, "#p": [pubkey.to_hex()]}]).to_string();
  let request = ClientMessage::from_json(&req).unwrap();
  let term = Sensitive::new(query.to_owned());
  let private_npub = Npub::new(npub.clone());
  tracing::subscriber::with_default(subscriber, || {
    tracing::info!(event = ?parsed, request = ?request, search = %term, npub = ?private_npub, pubkey = %pubkey, "diagnostics");
  });
  let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
  let json: serde_json::Value = serde_json::from_str(&output).unwrap();
  assert_eq!(json["fields"]["message"], "diagnostics");
  assert!(output.contains("[redacted]"));
  for value in [content, query, pubkey.to_hex().as_str(), npub.as_str()] {
    assert!(
      !output.contains(value),
      "sensitive fixture appeared in JSON logs"
    );
  }
}

#[test]
fn config_merges_environment_and_validates_source_scope() {
  let text = r#"
        data_dir = "/tmp/from-toml"
        artemis_capacity = 16
        [[sources]]
        id = "first"
        transport = { type = "relay", url = "ws://127.0.0.1:7999" }
        kinds = [1, 5, 30023]
        negentropy = true
        window_seconds = 600
        events_per_second = 100
        requests_per_second = 10
        trust = 1
        [[sources]]
        id = "second"
        transport = { type = "spool", directory = "data/spool" }
    "#;
  let cfg = Config::parse(Some(text), |name| {
    Ok((name == "ARGUS_ARTEMIS_CAPACITY").then(|| "42".into()))
  })
  .unwrap();
  assert_eq!(cfg.data_dir.to_str(), Some("/tmp/from-toml"));
  assert_eq!(cfg.artemis_capacity.get(), 42);
  assert_eq!(cfg.sources.len(), 2);
  assert!(matches!(
    cfg.sources[0].transport,
    SourceTransport::Relay { .. }
  ));
  assert!(matches!(
    cfg.sources[1].transport,
    SourceTransport::Spool { .. }
  ));
  assert!(Config::parse(Some(&text.replace("1, 5, 30023", "4")), |_| Ok(None)).is_err());
}

/// The follow-list limit is read and is not checked against `absolute_input_bytes` (which
/// bounds it anyway: a larger message is refused before the size policy).
#[test]
fn the_follow_list_limit_is_read() {
  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(defaults.size_limits.kind3_event_bytes, 1_048_576);
  let config = Config::parse(Some("[size_limits]\nkind3_event_bytes = 2097152\n"), |_| {
    Ok(None)
  })
  .unwrap();
  assert_eq!(config.size_limits.kind3_event_bytes, 2_097_152);
}

/// Ingest reads `spool_dir` of `[scorer]` and accepts the scorer's own keys unread, so the
/// configuration of the scorer's release still starts a release without it (design §5.5).
#[test]
fn ingest_reads_the_score_spool_and_leaves_the_scorer_keys_alone() {
  let none = Config::parse(None, |_| Ok(None)).unwrap();
  assert!(none.score_spool_dir().is_none());
  let config = Config::parse(
    Some(
      "[scorer]\nspool_dir = \"/var/lib/argus/score-spool\"\nworkers = 4\n[scorer.laya]\nmodel = \"x\"\n",
    ),
    |_| Ok(None),
  )
  .unwrap();
  assert_eq!(
    config.score_spool_dir(),
    Some(std::path::Path::new("/var/lib/argus/score-spool"))
  );
  let section = config.scorer.unwrap();
  assert!(section.rest.contains_key("workers") && section.rest.contains_key("laya"));
  // Other unknown keys are still refused.
  assert!(Config::parse(Some("[scorers]\nspool_dir = \"x\"\n"), |_| Ok(None)).is_err());
}

/// The input limit is checked against the follow-list limit only when a source takes kind 3
/// (listed, or every indexed kind by an empty list); it is a warning, not a refusal.
#[test]
fn a_source_of_follow_lists_wants_the_input_limit_above_their_size() {
  let config = |input: usize, kinds: &str| {
    Config::parse(
      Some(&format!(
        "absolute_input_bytes = {input}\n[[sources]]\nid = \"a\"\ntransport = {{ type = \"spool\", directory = \"s\" }}\nkinds = {kinds}\n"
      )),
      |_| Ok(None),
    )
    .unwrap()
  };
  assert!(config(524_288, "[1, 3]").kind3_input_short());
  assert!(config(524_288, "[]").kind3_input_short());
  assert!(!config(524_288, "[0, 1]").kind3_input_short());
  assert!(!config(1_310_720, "[1, 3]").kind3_input_short());
  assert!(
    !Config::parse(None, |_| Ok(None))
      .unwrap()
      .kind3_input_short()
  );
}

#[test]
fn absolute_input_limit_is_validated_against_both_policy_byte_limits() {
  use argus_obs::ConfigError;

  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert!(defaults.absolute_input_bytes > defaults.size_limits.event_bytes);
  let settings = |absolute, content, event| {
    format!(
      "absolute_input_bytes = {absolute}\n[size_limits]\ncontent_bytes = {content}\nevent_bytes = {event}\n"
    )
  };
  let valid = settings(1024, 1024, 1024);
  assert_eq!(
    Config::parse(Some(&valid), |_| Ok(None))
      .unwrap()
      .absolute_input_bytes,
    1024
  );
  for invalid in [
    settings(1023, 1024, 512),
    settings(1023, 512, 1024),
    settings(0, 0, 0),
  ] {
    assert!(matches!(
      Config::parse(Some(&invalid), |_| Ok(None)),
      Err(ConfigError::SizeLimits)
    ));
  }
}

#[test]
fn neg_control_limit_must_allow_empty_neg_response() {
  use argus_obs::ConfigError;

  assert!(matches!(
    Config::parse(Some("neg_control_bytes = 127"), |_| Ok(None)),
    Err(ConfigError::NegControlBytes)
  ));
  assert!(Config::parse(Some("neg_control_bytes = 128"), |_| Ok(None)).is_ok());
}

#[test]
fn prometheus_registers_closed_labels_and_both_serializers() {
  let metrics = Metrics::new(["fixture".into()], ["future"]).unwrap();
  metrics.count_event("fixture", IngestResult::Indexed);
  metrics.count_event("unconfigured", IngestResult::Indexed);
  metrics.judged("future", Duration::from_millis(1));
  metrics.judged("unconfigured", Duration::from_millis(1));
  metrics.verified(IdForm::Tao);
  metrics.verified(IdForm::Nip01Literal);
  let text = metrics.encode().unwrap();
  assert!(text.contains("argus_ingest_events_total{result=\"indexed\",source=\"fixture\"} 1"));
  assert!(text.contains("argus_ingest_id_serialization_total{form=\"tao\"} 1"));
  assert!(text.contains("argus_ingest_id_serialization_total{form=\"nip01_literal\"} 1"));
  assert!(text.contains("argus_minos_judge_seconds_count{judge=\"future\"} 1"));
  assert!(!text.contains("unconfigured"));
}

#[test]
fn failed_boundary_decodes_are_redacted() {
  use argus_nostr::{Event, Filter};
  use argus_proto::SourcedEvent;

  let lured = "synthetic private malformed value";
  let content = "synthetic private stored content";
  let pubkey = Pubkey::from_bytes([17; 32]);
  let mut event = json!({
      "id": EventId::from_bytes([1; 32]), "pubkey": pubkey, "created_at": 1, "kind": 1,
      "tags": [], "content": content, "sig": Signature::from_bytes([0; 64]),
  });
  let bytes = serde_json::to_vec(&event).unwrap();
  let valid = Event::from_json(&bytes, bytes.len()).unwrap();

  event["kind"] = json!(lured);
  let bytes = serde_json::to_vec(&event).unwrap();
  let event_error = Event::from_json(&bytes, bytes.len()).unwrap_err();
  let filter = serde_json::to_vec(&json!({"since": lured})).unwrap();
  let filter_error = Filter::from_json(&filter, filter.len()).unwrap_err();
  let spool = serde_json::to_vec(&json!({
      "version": 1, "event": event, "source_id": "fixture", "via": "spool", "received_at": 2,
  }))
  .unwrap();
  let spool_error =
    SourcedEvent::read_spool_record(&mut std::io::Cursor::new(&spool), spool.len()).unwrap_err();
  let wire = serde_json::to_vec(&json!(["EVENT", event])).unwrap();
  let wire_error = ClientMessage::from_wire(&wire, wire.len()).unwrap_err();

  let output = Arc::new(Mutex::new(Vec::new()));
  let writer = output.clone();
  let subscriber = tracing_subscriber::fmt()
    .json()
    .with_writer(move || Capture(writer.clone()))
    .finish();
  tracing::subscriber::with_default(subscriber, || {
    tracing::warn!(%event_error, ?event_error, %filter_error, ?filter_error, %spool_error, ?spool_error, %wire_error, ?wire_error, ?valid);
  });
  let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
  assert!(output.contains("invalid JSON input"));
  for secret in [
    lured.to_owned(),
    content.to_owned(),
    pubkey.to_hex(),
    format!("{:?}", content.as_bytes()),
    format!("{:?}", pubkey.as_bytes()),
  ] {
    assert!(
      !output.contains(&secret),
      "sensitive fixture appeared in JSON logs"
    );
  }
}
#[test]
fn monthly_night_accepts_deploy_toml_and_validates_the_environment() {
  use argus_obs::Config;

  let configured = "monthly_night_utc = [17, 20]";
  assert_eq!(
    Config::parse(None, |_| Ok(None)).unwrap().monthly_night_utc,
    [17, 20]
  );
  assert_eq!(
    Config::parse(Some(configured), |_| Ok(None))
      .unwrap()
      .monthly_night_utc,
    [17, 20]
  );
  for override_value in ["18,21", " [18, 21] "] {
    let config = Config::parse(Some(configured), |name| {
      Ok((name == "ARGUS_MONTHLY_NIGHT_UTC").then(|| override_value.to_owned()))
    })
    .unwrap();
    assert_eq!(config.monthly_night_utc, [18, 21]);
  }
  assert!(Config::parse(Some("monthly_night_utc = [20, 20]"), |_| Ok(None)).is_err());
  for invalid in ["", "17", "20,17", "17,25", "0,25", "17,20,21", "a,20"] {
    let result = Config::parse(None, |name| {
      Ok((name == "ARGUS_MONTHLY_NIGHT_UTC").then(|| invalid.to_owned()))
    });
    assert!(result.is_err(), "accepted invalid monthly night: {invalid}");
  }
}

#[test]
fn bootstrap_requests_per_second_is_off_by_default_and_validated() {
  use argus_obs::ConfigError;

  let source = |extra: &str| {
    format!(
      r#"
        [[sources]]
        id = "first"
        transport = {{ type = "relay", url = "ws://127.0.0.1:7999" }}
        {extra}
      "#
    )
  };
  let parse = |extra: &str| Config::parse(Some(&source(extra)), |_| Ok(None));

  // Unset: off, and the source keeps its configured rate.
  let config = parse("requests_per_second = 4").unwrap();
  assert_eq!(config.sources[0].bootstrap_requests_per_second, None);
  assert_eq!(config.sources[0].requests_per_second(), 4);
  assert_eq!(
    parse("").unwrap().sources[0].requests_per_second(),
    argus_obs::DEFAULT_REQUESTS_PER_SECOND
  );

  // Not lower than requests_per_second; equal is allowed.
  let config = parse("requests_per_second = 2\nbootstrap_requests_per_second = 4").unwrap();
  assert_eq!(
    config.sources[0]
      .bootstrap_requests_per_second
      .map(|n| n.get()),
    Some(4)
  );
  assert!(parse("requests_per_second = 4\nbootstrap_requests_per_second = 4").is_ok());
  assert!(parse("requests_per_second = 2\nbootstrap_requests_per_second = 3").is_ok());
  assert!(matches!(
    parse("requests_per_second = 4\nbootstrap_requests_per_second = 3"),
    Err(ConfigError::BootstrapRate)
  ));
  // The owner-approved total toward one relay is 4 requests per second.
  assert_eq!(argus_obs::MAX_BOOTSTRAP_REQUESTS_PER_SECOND, 4);
  assert!(matches!(
    parse("requests_per_second = 2\nbootstrap_requests_per_second = 5"),
    Err(ConfigError::BootstrapRate)
  ));
  assert!(matches!(
    parse("requests_per_second = 2\nbootstrap_requests_per_second = 40"),
    Err(ConfigError::BootstrapRate)
  ));
  // The default of 10 requests per second is already above the cap, so the
  // boost needs an explicit lower requests_per_second.
  assert!(matches!(
    parse("bootstrap_requests_per_second = 4"),
    Err(ConfigError::BootstrapRate)
  ));
  // Positive only.
  assert!(parse("bootstrap_requests_per_second = 0").is_err());
  assert!(parse("requests_per_second = 4\nbootstrap_requests_per_second = -1").is_err());
}

#[test]
// The kind 5 history lane reads at 2,000 events per second unless a
// source sets another rate. `events_per_second` (every other lane) is not changed by it.
fn history_events_per_second_defaults_to_the_owner_rate() {
  let source = |extra: &str| {
    format!(
      r#"
        [[sources]]
        id = "first"
        transport = {{ type = "relay", url = "ws://127.0.0.1:7999" }}
        {extra}
      "#
    )
  };
  let parse = |extra: &str| Config::parse(Some(&source(extra)), |_| Ok(None));

  assert_eq!(argus_obs::DEFAULT_HISTORY_EVENTS_PER_SECOND, 2000);
  let config = parse("events_per_second = 1000").unwrap();
  assert_eq!(config.sources[0].history_events_per_second(), 2000);
  assert_eq!(
    config.sources[0].events_per_second.map(|n| n.get()),
    Some(1000)
  );
  let config = parse("history_events_per_second = 500").unwrap();
  assert_eq!(config.sources[0].history_events_per_second(), 500);
  assert!(parse("history_events_per_second = 0").is_err());
}

#[test]
fn opensearch_settings_parse_with_env_overrides() {
  use argus_obs::ConfigError;

  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(defaults.serve.mirror_lag_limit_seconds, 60);
  assert_eq!(defaults.opensearch.timeout_ms, 2000);
  let text = "[opensearch]\nurl = \"http://search.example:9200\"\ntimeout_ms = 1500\n\
              [serve]\nmirror_lag_limit_seconds = 30\n";
  let cfg = Config::parse(Some(text), |_| Ok(None)).unwrap();
  assert_eq!(cfg.opensearch.url, "http://search.example:9200");
  assert_eq!(cfg.opensearch.timeout_ms, 1500);
  assert_eq!(cfg.serve.mirror_lag_limit_seconds, 30);
  let cfg = Config::parse(Some(text), |name| {
    Ok(match name {
      "ARGUS_OPENSEARCH_URL" => Some("http://other.example:9201".into()),
      _ => None,
    })
  })
  .unwrap();
  assert_eq!(cfg.opensearch.url, "http://other.example:9201");
  for (name, value) in [
    ("ARGUS_OPENSEARCH_URL", "https://search.example"),
    ("ARGUS_OPENSEARCH_URL", "http://user:pw@search.example"),
  ] {
    assert!(matches!(
      Config::parse(None, |n| Ok((n == name).then(|| value.into()))),
      Err(ConfigError::Environment(n)) if n == name
    ));
  }
  for invalid in [
    "[opensearch]\nurl = \"opensearch:9200\"\n",
    "[opensearch]\ntimeout_ms = 0\n",
  ] {
    assert!(matches!(
      Config::parse(Some(invalid), |_| Ok(None)),
      Err(ConfigError::OpenSearch)
    ));
  }
  assert!(Config::parse(Some("[opensearch]\nuser = \"x\"\n"), |_| Ok(None)).is_err());
  // The account: a path in the file or the environment; an empty value clears it.
  let text = "[opensearch]\ncredentials_file = \"/a\"\n";
  for (env, path) in [
    (None, Some("/a")),
    (Some("/b"), Some("/b")),
    (Some(""), None),
  ] {
    let cfg = Config::parse(Some(text), |name| {
      Ok(
        env
          .filter(|_| name == "ARGUS_OPENSEARCH_CREDENTIALS_FILE")
          .map(Into::into),
      )
    })
    .unwrap();
    assert_eq!(cfg.opensearch.credentials_file, path.map(Into::into));
  }
}

#[test]
fn settings_of_earlier_releases_are_ignored_and_named() {
  let clean = Config::parse(Some("[serve]\nmax_limit = 50\n"), |_| Ok(None)).unwrap();
  assert!(clean.removed_settings.is_empty());
  let old = "snapshot_retention_seconds = 600\nsignal_socket = \"/run/argus/s\"\n\
             [serve]\nmax_limit = 50\nsearch_backend = \"opensearch\"\n";
  let config = Config::parse(Some(old), |name| {
    Ok((name == "ARGUS_SEARCH_BACKEND").then(|| "opensearch".into()))
  })
  .unwrap();
  assert_eq!(
    config.removed_settings,
    [
      "snapshot_retention_seconds",
      "signal_socket",
      "search_backend",
      "ARGUS_SEARCH_BACKEND"
    ]
  );
  // The settings beside them count.
  assert_eq!(config.serve.max_limit, 50);
  // An empty variable is no setting, and any other unknown key still stops the start.
  let empty = |name| Ok((name == "ARGUS_SEARCH_BACKEND").then(String::new));
  assert!(
    Config::parse(None, empty)
      .unwrap()
      .removed_settings
      .is_empty()
  );
  for unknown in [
    "search_backend = \"opensearch\"\n",
    "[serve]\nsignal_socket = \"/s\"\n",
    "snapshot_retention = 1\n",
  ] {
    assert!(Config::parse(Some(unknown), |_| Ok(None)).is_err());
  }
}

#[test]
fn ingest_mirrors_when_a_url_is_given_or_the_mirror_is_switched_on() {
  use argus_obs::ConfigError;
  use argus_proto::MirrorMode;

  // auto: on only with a URL set explicitly (a test or a local run without OpenSearch stays off).
  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(defaults.opensearch.mirror, MirrorMode::Auto);
  assert!(!defaults.opensearch.mirror_enabled());
  let toml = "[opensearch]\nurl = \"http://search.example:9200\"\n";
  assert!(
    Config::parse(Some(toml), |_| Ok(None))
      .unwrap()
      .opensearch
      .mirror_enabled()
  );
  let from_env = Config::parse(Some("[opensearch]\ntimeout_ms = 1500\n"), |name| {
    Ok((name == "ARGUS_OPENSEARCH_URL").then(|| "http://search.example:9200".into()))
  })
  .unwrap();
  assert!(from_env.opensearch.mirror_enabled());
  // off wins over a URL; on works with the default URL.
  let off = Config::parse(Some(toml), |name| {
    Ok((name == "ARGUS_MIRROR").then(|| "off".into()))
  })
  .unwrap();
  assert!(!off.opensearch.mirror_enabled());
  let on = Config::parse(Some("[opensearch]\nmirror = \"on\"\n"), |_| Ok(None)).unwrap();
  assert!(on.opensearch.mirror_enabled());
  assert!(matches!(
    Config::parse(None, |name| Ok(
      (name == "ARGUS_MIRROR").then(|| "yes".into())
    )),
    Err(ConfigError::Environment("ARGUS_MIRROR"))
  ));
  assert_eq!(defaults.gone_retention_days.get(), 7);
  assert_eq!(defaults.journal_archive_max_bytes, 2 << 30);
  assert_eq!(defaults.mirror_once_wait_seconds, 3600);
  assert_eq!(defaults.mirror_drain_seconds, 15);
}

#[test]
fn the_upstream_relay_comes_from_toml_or_the_environment() {
  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(defaults.serve.upstream_url, None);
  assert_eq!(defaults.serve.upstream_max_subscriptions, 64);
  let text =
    "[serve]\nupstream_url = \"ws://relay.example:7777/\"\nupstream_max_subscriptions = 20\n";
  let cfg = Config::parse(Some(text), |_| Ok(None)).unwrap();
  assert_eq!(
    cfg.serve.upstream_url.as_deref(),
    Some("ws://relay.example:7777/")
  );
  assert_eq!(cfg.serve.upstream_max_subscriptions, 20);
  let env = |value: &'static str| {
    move |name: &'static str| Ok((name == "ARGUS_UPSTREAM_URL").then(|| value.into()))
  };
  let cfg = Config::parse(Some(text), env("ws://other.example/")).unwrap();
  assert_eq!(
    cfg.serve.upstream_url.as_deref(),
    Some("ws://other.example/")
  );
  // empty: no upstream relay (Argus stays read-only)
  let cfg = Config::parse(Some(text), env("")).unwrap();
  assert_eq!(cfg.serve.upstream_url, None);
}

/// The public statistics are off unless the environment says `on`; `argus.toml` has no key for
/// them, and the hidden list is in no `Debug` output.
#[test]
fn the_statistics_come_from_the_environment_only() {
  let parse = |stats: &'static str| {
    Config::parse(None, move |name| {
      Ok(match name {
        "ARGUS_STATS" => Some(stats.into()),
        "ARGUS_STATS_HIDDEN" => Some("secretword".into()),
        _ => None,
      })
    })
  };
  assert!(!Config::parse(None, |_| Ok(None)).unwrap().serve.stats);
  assert!(!parse("").unwrap().serve.stats);
  assert!(!parse("off").unwrap().serve.stats);
  let config = parse("on").unwrap();
  assert!(config.serve.stats);
  assert_eq!(config.serve.stats_hidden.expose(), "secretword");
  assert!(!format!("{:?}", config.serve).contains("secretword"));
  assert!(parse("yes").is_err());
  assert!(Config::parse(Some("[serve]\nstats = true\n"), |_| Ok(None)).is_err());
}

#[test]
fn nip05_deny_cidrs_come_from_toml_or_the_environment() {
  assert!(
    Config::parse(None, |_| Ok(None))
      .unwrap()
      .serve
      .nip05_deny_cidrs
      .is_empty()
  );
  let text = "[serve]\nnip05_deny_cidrs = [\"192.0.2.10/32\", \"198.51.100.0/24\"]\n";
  let cfg = Config::parse(Some(text), |_| Ok(None)).unwrap();
  assert_eq!(
    cfg.serve.nip05_deny_cidrs,
    ["192.0.2.10/32", "198.51.100.0/24"]
  );
  // The environment replaces the TOML list; spaces, commas and line breaks separate entries.
  let cfg = Config::parse(Some(text), |name| {
    Ok(
      (name == "ARGUS_NIP05_DENY_CIDRS").then(|| " 203.0.113.7, 2001:db8::/32\n198.18.0.1 ".into()),
    )
  })
  .unwrap();
  assert_eq!(
    cfg.serve.nip05_deny_cidrs,
    ["203.0.113.7", "2001:db8::/32", "198.18.0.1"]
  );
  let cfg = Config::parse(Some(text), |name| {
    Ok((name == "ARGUS_NIP05_DENY_CIDRS").then(String::new))
  })
  .unwrap();
  assert!(cfg.serve.nip05_deny_cidrs.is_empty());
  assert!(
    Config::parse(
      Some("[serve]\nnip05_deny_cidrs = \"1.2.3.4/32\"\n"),
      |_| Ok(None)
    )
    .is_err()
  );
}

#[test]
fn weekly_meta_check_is_optional_and_must_fit_the_night_window() {
  use argus_obs::{Weekday, WeeklyMetaCheck};
  assert_eq!(
    Config::parse(None, |_| Ok(None)).unwrap().weekly_meta_check,
    None
  );
  let config = Config::parse(
    Some("monthly_night_utc = [17, 20]\n[weekly_meta_check]\nweekday_utc = \"sun\"\n"),
    |_| Ok(None),
  )
  .unwrap();
  let weekly = config.weekly_meta_check.unwrap();
  assert_eq!(
    weekly,
    WeeklyMetaCheck {
      weekday_utc: Weekday::Sun,
      start_delay_seconds: 300,
      margin_seconds: 5400,
    }
  );
  // 2026-12-20 is a Sunday: 17:05 UTC (Monday 02:05 JST) to 18:30 UTC.
  let sunday = 20_807;
  assert_eq!(
    weekly.window(sunday, config.monthly_night_utc),
    Some(sunday * 86_400 + 17 * 3600 + 300..sunday * 86_400 + 18 * 3600 + 1800)
  );
  for other in sunday + 1..sunday + 7 {
    assert_eq!(weekly.window(other, config.monthly_night_utc), None);
  }
  for invalid in [
    // No room left: the delay reaches the end of the window less the margin.
    "[weekly_meta_check]\nweekday_utc = \"mon\"\nstart_delay_seconds = 5400\n",
    "[weekly_meta_check]\nweekday_utc = \"mon\"\nmargin_seconds = 10800\n",
    "[weekly_meta_check]\nweekday_utc = \"monday\"\n",
    "[weekly_meta_check]\nweekday_utc = \"mon\"\nhour = 3\n",
  ] {
    assert!(
      Config::parse(Some(invalid), |_| Ok(None)).is_err(),
      "{invalid}"
    );
  }
}

#[test]
fn a_request_to_vanish_reaches_argus_by_the_relays_it_names() {
  use argus_obs::{VanishMode, VanishReach, relay_url_key};
  let default = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(default.vanish.mode, VanishMode::Off);
  assert!(
    Config::parse(Some("[vanish]\nown_urls = [\"example.com\"]\n"), |_| Ok(
      None
    ))
    .is_err()
  );
  assert!(Config::parse(Some("[vanish]\nmode = \"on\"\n"), |_| Ok(None)).is_err());

  let key = relay_url_key("wss://relay.example.com").unwrap();
  for same in [
    "wss://relay.example.com/",
    "ws://relay.example.com:80",
    " WSS://Relay.Example.COM:443/ ",
    "wss://relay.example.com./?x=1#y",
  ] {
    assert_eq!(relay_url_key(same).as_ref(), Some(&key), "{same}");
  }
  for other in [
    "wss://relay.example.com:4848",
    "wss://relay.example.com/inbox",
    "wss://example.com",
    "wss://relay.example.com.example.org",
  ] {
    assert_ne!(relay_url_key(other).unwrap(), key, "{other}");
  }
  for none in [
    "",
    "ALL_RELAYS",
    "relay.example.com",
    "https://relay.example.com",
  ] {
    assert_eq!(relay_url_key(none), None, "{none}");
  }

  let config = Config::parse(
    Some(
      r#"
[vanish]
mode = "dry_run"
own_urls = ["wss://search.example.com"]
source_urls = ["wss://relay.example.com"]
[[sources]]
id = "a"
transport = { type = "relay", url = "ws://relay-internal:7777" }
[[sources]]
id = "b"
transport = { type = "relay", url = "wss://second.example.com/" }
"#,
    ),
    |_| Ok(None),
  )
  .unwrap();
  let scope = config.vanish_scope();
  let reach = |relays: &[&str]| {
    scope.reach(&argus_nostr::Event {
      id: argus_nostr::EventId::from_bytes([1; 32]),
      pubkey: argus_nostr::Pubkey::from_bytes([1; 32]),
      created_at: 1,
      kind: 62,
      tags: relays
        .iter()
        .map(|relay| vec!["relay".into(), (*relay).into()])
        .collect(),
      content: argus_nostr::Sensitive::new(String::new()),
      sig: argus_nostr::Signature::from_bytes([0; 64]),
    })
  };
  assert_eq!(
    reach(&["wss://x.example", "ALL_RELAYS"]),
    VanishReach::AllRelays
  );
  assert_eq!(
    reach(&["all_relays"]),
    VanishReach::Other,
    "the NIP: upper case"
  );
  assert_eq!(reach(&["wss://search.example.com/"]), VanishReach::Own);
  assert_eq!(reach(&["wss://relay.example.com/"]), VanishReach::Source);
  assert_eq!(reach(&["wss://second.example.com"]), VanishReach::Source);
  assert_eq!(reach(&["wss://x.example"]), VanishReach::Other);
  assert_eq!(reach(&[]), VanishReach::Other);
}

#[test]
fn counting_reactions_is_off_by_default_and_keeps_its_key_out_of_the_data_and_the_backups() {
  let default = Config::parse(None, |_| Ok(None)).unwrap();
  assert!(!default.reactions.enabled);
  assert_eq!(default.reactions.documents_per_second.get(), 50);
  let parse = |file: &str| {
    Config::parse(
      Some(&format!(
        "data_dir = \"/data\"\nbackup_dir = \"/backup\"\n[reactions]\nenabled = true\n{file}"
      )),
      |_| Ok(None),
    )
  };
  let config = parse("secret_file = \"/etc/argus-policy/reactions.key\"").unwrap();
  assert!(
    config.serve.reaction_counts,
    "serve knows from the same section"
  );
  assert!(!Config::default().serve.reaction_counts);
  for refused in [
    "",
    "secret_file = \"/data/reactions.key\"",
    "secret_file = \"/backup/reactions.key\"",
    "secret_file = \"/etc/key\"\ndocuments_per_second = 0",
  ] {
    assert!(parse(refused).is_err(), "{refused}");
  }
}
