//! Measurement, not a gate: how long the writer takes to answer a reconcile
//! snapshot for one small window as the store grows. Run with
//! `ARGUS_SNAPSHOT_COST_EVENTS=<n> cargo test --release -p argus-panoptes --test snapshot_cost -- --ignored --nocapture`.

use std::{
  collections::BTreeSet,
  time::{Duration, Instant},
};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer};
use argus_proto::{
  Judged, ReconcileRequest, SourceId, SourcedEvent, Verdict, Version, Via, Window,
};

fn id(n: u64, salt: u8) -> EventId {
  let mut bytes = [salt; 32];
  bytes[..8].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn event(kind: u16, created_at: u64, id: EventId, tags: Vec<Vec<String>>) -> Event {
  Event {
    id,
    pubkey: Pubkey::from_bytes([7; 32]),
    created_at,
    kind,
    tags,
    content: Sensitive::new("synthetic deletion request".into()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn judged(event: Event, source: &SourceId, now: u64) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event,
      source_id: source.clone(),
      received_at: now,
      acquisition_started_at: Some(now),
      via: Via::Catchup,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn time_snapshot(writer: &Writer, source: &SourceId, kind: u16, now: u64) -> (Duration, usize) {
  let started = Instant::now();
  let snapshot = writer
    .reconcile_snapshot(
      &ReconcileRequest {
        version: Version,
        source_id: source.clone(),
        window: Window {
          since: 1_000,
          until: 1_100,
        },
        kind: Some(kind),
        limit: None,
      },
      now,
      &|| false,
    )
    .unwrap()
    .unwrap();
  (started.elapsed(), snapshot.items.len())
}

#[test]
#[ignore = "measurement"]
fn snapshot_cost_grows_with_the_store() {
  let total: u64 = std::env::var("ARGUS_SNAPSHOT_COST_EVENTS")
    .ok()
    .and_then(|n| n.parse().ok())
    .unwrap_or(200_000);
  let root = tempfile::tempdir().unwrap();
  let source: SourceId = Sensitive::new("relay-a".into());
  let metrics = Metrics::new([source.expose().clone()], []).unwrap();
  let Startup::Ready(mut writer) = Writer::open(
    Options {
      root: root.path().join("data"),
      backup: root.path().join("backup"),
      signal: root.path().join("generation.sock"),
      retention: Duration::from_secs(600),
    },
    Recovery::Normal,
    &metrics,
  )
  .unwrap() else {
    panic!("fresh writer entered safe mode");
  };
  let now = 2_000_000_000;
  let batch = 2_000;
  let mut done = 0;
  let mut checkpoints: BTreeSet<u64> = [total / 8, total / 4, total / 2, total].into();
  while done < total {
    let mut events = Vec::new();
    for n in done..(done + batch).min(total) {
      // One target in four is an indexed note, so deletions also leave
      // tombstoned exclusions with receipts behind.
      let target = id(n, 2);
      if n % 4 == 0 {
        events.push(judged(event(1, 500 + n, target, vec![]), &source, now));
      }
      events.push(judged(
        event(
          5,
          2_000 + n,
          id(n, 5),
          vec![vec!["e".into(), target.to_hex()]],
        ),
        &source,
        now,
      ));
    }
    writer
      .commit(
        Changes {
          events,
          ..Changes::default()
        },
        now,
        &metrics,
      )
      .unwrap();
    done = (done + batch).min(total);
    if checkpoints.remove(&done) {
      let (kind5, items5) = time_snapshot(&writer, &source, 5, now);
      let (kind1, items1) = time_snapshot(&writer, &source, 1, now);
      println!(
        "deletions={done} kind5_window_ms={} kind5_items={items5} kind1_window_ms={} kind1_items={items1}",
        kind5.as_millis(),
        kind1.as_millis()
      );
    }
  }
  writer.close().unwrap();
}
