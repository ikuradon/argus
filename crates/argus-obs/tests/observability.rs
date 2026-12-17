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
fn failed_boundary_decodes_and_index_documents_are_redacted() {
  use argus_index::Fields;
  use argus_nostr::{Event, Filter};
  use argus_proto::{Annotations, SourcedEvent};
  use argus_rules::IndexedEvent;
  use std::collections::BTreeSet;

  let lured = "synthetic private malformed value";
  let content = "synthetic private stored content";
  let pubkey = Pubkey::from_bytes([17; 32]);
  let mut event = json!({
      "id": EventId::from_bytes([1; 32]), "pubkey": pubkey, "created_at": 1, "kind": 1,
      "tags": [], "content": content, "sig": Signature::from_bytes([0; 64]),
  });
  let bytes = serde_json::to_vec(&event).unwrap();
  let valid = Event::from_json(&bytes, bytes.len()).unwrap();
  let doc = Fields::default()
    .document(
      &IndexedEvent {
        event: valid,
        sources: BTreeSet::new(),
        judge_version: 1,
        annotations: Annotations::new(),
      },
      1,
      1,
    )
    .unwrap();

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
    tracing::warn!(%event_error, ?event_error, %filter_error, ?filter_error, %spool_error, ?spool_error, %wire_error, ?wire_error, ?doc);
  });
  let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
  assert!(output.contains("IndexDocument([redacted])"));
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
  use argus_proto::SearchBackend;

  let defaults = Config::parse(None, |_| Ok(None)).unwrap();
  assert_eq!(defaults.serve.search_backend, None);
  assert_eq!(defaults.serve.mirror_lag_limit_seconds, 60);
  assert_eq!(defaults.opensearch.timeout_ms, 2000);
  let text = "[opensearch]\nurl = \"http://search.example:9200\"\ntimeout_ms = 1500\n\
              [serve]\nsearch_backend = \"opensearch\"\nmirror_lag_limit_seconds = 30\n";
  let cfg = Config::parse(Some(text), |_| Ok(None)).unwrap();
  assert_eq!(cfg.opensearch.url, "http://search.example:9200");
  assert_eq!(cfg.opensearch.timeout_ms, 1500);
  assert_eq!(cfg.serve.search_backend, Some(SearchBackend::Opensearch));
  assert_eq!(cfg.serve.mirror_lag_limit_seconds, 30);
  let cfg = Config::parse(Some(text), |name| {
    Ok(match name {
      "ARGUS_OPENSEARCH_URL" => Some("http://other.example:9201".into()),
      "ARGUS_SEARCH_BACKEND" => Some("tantivy".into()),
      _ => None,
    })
  })
  .unwrap();
  assert_eq!(cfg.opensearch.url, "http://other.example:9201");
  // Parsed (serve then refuses to start on it); an empty value clears the setting.
  assert_eq!(cfg.serve.search_backend, Some(SearchBackend::Tantivy));
  let cfg = Config::parse(Some(text), |name| {
    Ok((name == "ARGUS_SEARCH_BACKEND").then(String::new))
  })
  .unwrap();
  assert_eq!(cfg.serve.search_backend, None);
  for (name, value) in [
    ("ARGUS_SEARCH_BACKEND", "OpenSearch"),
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
