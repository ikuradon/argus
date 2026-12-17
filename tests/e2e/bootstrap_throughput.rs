//! Measurements, not gates. `history_walk_throughput` reads the startup kind 5 history
//! of a relay that holds many kind 5 events with dense seconds, at the owner's rates (2,000 history
//! events/s, 4 requests/s in the boost), interrupted once by SIGTERM like a night cutoff and then
//! resumed to the end, and prints where the time and the budgets went (docs/history/kind5-walk.md §4). It
//! replaces the earlier `bootstrap_throughput`, which measured the window tree the walk removed.
//! `count_and_neg_latency` measures what a COUNT and a NEG cost the relay.
//!
//! Run optimized, keeping the debug assertions the test control socket needs (a `--release`
//! ingest has no control socket and the fixture cannot start it):
//!
//! `CARGO_TARGET_DIR=target/measure CARGO_PROFILE_DEV_OPT_LEVEL=3 CARGO_PROFILE_TEST_OPT_LEVEL=3
//! ARGUS_MEASURE_KIND5=300000 cargo test -p argus --features docker-e2e --test s2b
//! bootstrap_throughput::history_walk_throughput -- --ignored --nocapture`

use std::{
  collections::BTreeMap,
  io::Write,
  time::{Duration, Instant},
};

use super::*;

fn setting(name: &str, default: u64) -> u64 {
  std::env::var(name)
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(default)
}

/// `count` signed kind 5 events over about two years: two thirds spread
/// evenly, one third packed into twenty days.
fn history(count: usize, now: u64) -> Vec<Event> {
  let signers: Vec<_> = (1..=8).map(Signer::new).collect();
  let start = now - 730 * DAY;
  let burst = now - 200 * DAY;
  (0..count)
    .map(|n| {
      let time = if n % 3 == 2 {
        burst + (n as u64 * 7919) % (20 * DAY)
      } else {
        start + (n as u64 * 104_729) % (700 * DAY)
      };
      let target = format!("{:064x}", (n as u128) << 64 | 0x5eed);
      signers[n % signers.len()].event(5, time, n, vec![vec!["e".into(), target]])
    })
    .collect()
}

fn recorded(env: &Fixture) -> usize {
  let source = Sensitive::new(A.to_owned());
  env
    .meta_copy()
    .read()
    .unwrap()
    .kind5_rows()
    .unwrap()
    .filter(|row| row.as_ref().unwrap().0 == source)
    .count()
}

fn direct_relay(env: &Fixture) -> argus_artemis::relay::Relay {
  argus_artemis::relay::Relay {
    id: Sensitive::new(A.into()),
    url: url::Url::parse(&format!("ws://{}", env.a.relay.addr)).unwrap(),
    kinds: vec![5],
    input_bytes: 1 << 20,
    neg_control_bytes: 64 << 20,
    req_limit: Some(500),
    timeout: 600,
    clock: std::sync::Arc::new(fixture::unix_time),
    limits: argus_artemis::relay::RateLimits::new(1_000_000, 1_000_000),
    scan_deadline: None,
    scan_calendar: None,
    scan_run: None,
    #[cfg(debug_assertions)]
    monthly_dns_gate: None,
  }
}

#[test]
#[ignore = "measurement"]
// What a COUNT and a NEG cost the relay on one dense window,
// for a window Argus has not seen and for one it already holds completely.
fn count_and_neg_latency() {
  let sizes: Vec<usize> = std::env::var("ARGUS_MEASURE_DENSE")
    .unwrap_or_else(|_| "50000,150000,300000".into())
    .split(',')
    .map(|n| n.parse().unwrap())
    .collect();
  let env = Fixture::new(1, 10_000_000, 10_000_000);
  let relay = direct_relay(&env);
  let signer = Signer::new(3);
  let mut imported: Vec<(u64, EventId)> = Vec::new();
  let mut base = env.now - 600 * DAY;
  let time = |label: &str, run: &mut dyn FnMut()| {
    let mut best = Duration::MAX;
    for _ in 0..3 {
      let started = Instant::now();
      run();
      best = best.min(started.elapsed());
    }
    eprintln!("  {label}: {best:?} (best of 3)");
  };
  for size in sizes {
    // One dense day per size, so each window holds exactly `size` events.
    let window = argus_proto::Window {
      since: base,
      until: base + DAY - 1,
    };
    let events: Vec<_> = (0..size)
      .map(|n| signer.event(5, base + (n as u64 % DAY), imported.len() + n, vec![]))
      .collect();
    for chunk in events.chunks(50_000) {
      env.a.relay.import(chunk, false);
    }
    let local: Vec<_> = {
      let mut items: Vec<_> = events.iter().map(|e| (e.created_at, e.id)).collect();
      items.sort_unstable();
      items
    };
    imported.extend(local.iter().copied());
    eprintln!("dense window of {size} kind 5 events");
    time("COUNT", &mut || {
      assert_eq!(relay.count(window, 5).unwrap().count, size as u64);
    });
    time("NEG, nothing held locally", &mut || {
      let difference = relay.negotiate(window, 5, &[], 10_000_000).unwrap();
      assert_eq!(difference.missing.len(), size);
    });
    time("NEG, everything held locally", &mut || {
      let difference = relay.negotiate(window, 5, &local, 10_000_000).unwrap();
      assert!(difference.missing.is_empty() && difference.extra.is_empty());
    });
    base += 2 * DAY;
  }
}

/// `count` kind 5 events over about two years, with `bursts` seconds of 700 to 1,300 events each.
fn history_with_bursts(count: usize, bursts: usize, now: u64) -> Vec<Event> {
  let mut events = history(count, now);
  let signers: Vec<_> = (11..=14).map(Signer::new).collect();
  let mut n = count;
  for burst in 0..bursts {
    let second = now - 600 * DAY + burst as u64 * 7 * DAY + 17;
    for _ in 0..700 + (burst * 137) % 600 {
      let target = format!("{:064x}", (n as u128) << 64 | 0xb0b);
      events.push(signers[n % signers.len()].event(5, second, n, vec![vec!["e".into(), target]]));
      n += 1;
    }
  }
  events
}

fn verbs(logs: &[Value]) -> BTreeMap<String, usize> {
  let mut verbs = BTreeMap::new();
  for f in logs
    .iter()
    .filter(|f| f["phase"] == "source_wire_request" && f["source"] == A)
  {
    *verbs.entry(f["verb"].as_str().unwrap().into()).or_default() += 1;
  }
  verbs
}

#[test]
#[ignore = "measurement"]
// The newest-first walk at 2,000 history events/s and the 4 requests/s boost (2/s ordinary),
// stopped once by SIGTERM and resumed (the resume re-checks the walked range by NEG first).
fn history_walk_throughput() {
  let total = setting("ARGUS_MEASURE_KIND5", 300_000) as usize;
  let bursts = setting("ARGUS_MEASURE_BURSTS", 6) as usize;
  let first_night = Duration::from_secs(setting("ARGUS_MEASURE_FIRST_SECONDS", 60));
  let mut env = Fixture::new(1, 1_000_000, 1_000_000);
  env.bootstrap_rate(4);
  env.history_events(setting("ARGUS_MEASURE_HISTORY_EPS", 2000) as u32);
  let signed = Instant::now();
  let events = history_with_bursts(total, bursts, env.now);
  let total = events.len();
  eprintln!("signed {total} kind 5 events in {:?}", signed.elapsed());
  for chunk in events.chunks(50_000) {
    env.a.relay.import(chunk, false);
  }
  let day = env.now - env.now % DAY;
  let options = json!({
    "monthly_night_utc": [17, 20],
    "initial_unix_seconds": day + 18 * 3600,
  });
  let sources = [(A, &env.a, 1000, 2)];

  // Night 1, stopped by SIGTERM.
  let started = Instant::now();
  let mut ingest = env.start(&sources, options.clone());
  std::thread::sleep(first_night);
  let (status, took) = ingest.stop();
  assert_eq!(status.code(), Some(0), "night 1 stop took {took:?}");
  let night1_seconds = started.elapsed().as_secs_f64();
  let first = recorded(&env);
  let logs1 = ingest.logs();
  drop(ingest);

  // Night 2: the re-check of the walked range, then the rest of the walk.
  let started = Instant::now();
  let mut ingest = env.start(&sources, options);
  let deadline = Instant::now() + Duration::from_secs(setting("ARGUS_MEASURE_LIMIT_SECONDS", 3600));
  let mut rechecked = None;
  while !ingest.log_contains(r#""phase":"kind5_bootstrap_finished""#) {
    ingest.assert_running();
    if rechecked.is_none() && ingest.log_contains(r#""phase":"history_rechecked""#) {
      rechecked = Some(started.elapsed().as_secs_f64());
    }
    assert!(
      Instant::now() < deadline,
      "the history check did not finish"
    );
    std::thread::sleep(Duration::from_millis(200));
  }
  let night2_seconds = started.elapsed().as_secs_f64();
  let all = recorded(&env);
  let logs2 = ingest.logs();
  assert_eq!(all, total, "every kind 5 is recorded");

  let walk = |logs: &[Value]| {
    let pages: Vec<_> = logs
      .iter()
      .filter(|f| f["phase"] == "history_progress")
      .collect();
    let sum = |key: &str| pages.iter().map(|f| f[key].as_u64().unwrap()).sum::<u64>();
    let page_ms: Vec<u64> = pages.iter().map(|f| f["ms"].as_u64().unwrap()).collect();
    let mut sorted = page_ms.clone();
    sorted.sort_unstable();
    let seconds = pages.iter().filter(|f| f["step"] == "second").count();
    format!(
      "pages={} frames={} events={} duplicates={} one_second_negs={seconds} page_ms_median={} page_ms_p99={}",
      pages.len(),
      sum("frames"),
      sum("events"),
      sum("duplicates"),
      sorted.get(sorted.len() / 2).copied().unwrap_or(0),
      sorted.get(sorted.len() * 99 / 100).copied().unwrap_or(0),
    )
  };
  let rate =
    |verbs: &BTreeMap<String, usize>, seconds: f64| verbs.values().sum::<usize>() as f64 / seconds;
  let (verbs1, verbs2) = (verbs(&logs1), verbs(&logs2));
  let report = format!(
    "kind5={total} bursts={bursts}\n\
     night1 seconds={night1_seconds:.1} new={first} events_per_second={:.0} requests={verbs1:?} requests_per_second={:.2}\n  {}\n\
     night2 seconds={night2_seconds:.1} recheck_seconds={:.1} new={} events_per_second={:.0} requests={verbs2:?} requests_per_second={:.2}\n  {}\n",
    first as f64 / night1_seconds,
    rate(&verbs1, night1_seconds),
    walk(&logs1),
    rechecked.unwrap_or(f64::NAN),
    all - first,
    (all - first) as f64 / (night2_seconds - rechecked.unwrap_or(0.0)),
    rate(&verbs2, night2_seconds),
    walk(&logs2),
  );
  eprintln!("{report}");
  if let Ok(path) = std::env::var("ARGUS_MEASURE_OUT") {
    std::fs::File::create(path)
      .unwrap()
      .write_all(report.as_bytes())
      .unwrap();
  }
}
