//! `bootstrap_requests_per_second` is the total request rate toward the relay
//! (history scan and ordinary requests together) only while the startup kind 5
//! history check is open and the clock is inside the night window. Ordinary
//! requests keep their own rate. It is off unless configured.

use super::*;

const NORMAL: u32 = 2;
// The owner-approved total toward one relay, and the configuration cap.
const BOOST: u32 = 4;
const HOUR: u64 = 3600;
const GAUGE: &str = "argus_artemis_source_request_rate";

fn rate(env: &Fixture, expected: u32) {
  let sample = format!(r#"{GAUGE}{{source="{A}"}} {expected}"#);
  wait(&sample.clone(), || {
    env
      .metrics()
      .lines()
      .any(|line| line == sample)
      .then_some(())
  });
}

fn switches(ingest: &Ingest) -> Vec<(bool, u64)> {
  ingest
    .logs()
    .iter()
    .filter(|f| f["phase"] == "request_rate_switched" && f["source"] == A)
    .map(|f| {
      (
        f["bootstrap_boost"].as_bool().unwrap(),
        f["requests_per_second"].as_u64().unwrap(),
      )
    })
    .collect()
}

fn switched(ingest: &mut Ingest, boosted: bool, rate: u32) {
  ingest.logged(0, "request_rate_switched", |f| {
    f["source"] == A && f["bootstrap_boost"] == boosted && f["requests_per_second"] == rate
  });
}

/// Start with the startup kind 5 history held open, at `hour` UTC, with a
/// 17:00-20:00 night window.
fn start_held(env: &mut Fixture, hour: u64) -> (Ingest, proxy::Gate) {
  env.bootstrap_rate(BOOST);
  let day = env.now - env.now % DAY;
  let hold = env.a.proxy.hold(Request, history_page);
  let ingest = env.start(
    &[(A, &env.a, 1000, NORMAL)],
    json!({
      "monthly_night_utc": [17, 20],
      "initial_unix_seconds": day + hour * HOUR,
    }),
  );
  env
    .a
    .proxy
    .seen(0, |f| f.action == "held" && history_page(&f.body));
  (ingest, hold)
}

#[test]
fn is_off_unless_configured() {
  let env = Fixture::new(1, 10_000, 10_000);
  let day = env.now - env.now % DAY;
  let mut ingest = env.start(
    &[(A, &env.a, 1000, NORMAL)],
    json!({"monthly_night_utc": [17, 20], "initial_unix_seconds": day + 18 * HOUR}),
  );
  ready(&mut ingest, A);
  rate(&env, NORMAL);
  assert!(switches(&ingest).is_empty());
}

#[test]
fn applies_inside_the_night_window_and_ends_with_the_window() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  let (mut ingest, hold) = start_held(&mut env, 12);
  // The fence is open but it is daytime: the configured rate applies.
  rate(&env, NORMAL);
  assert!(switches(&ingest).is_empty());

  // 12:00 + 6 h = 18:00 is inside 17:00..20:00.
  ingest.send(json!({"op": "advance_calendar", "seconds": 6 * HOUR}));
  switched(&mut ingest, true, BOOST);
  rate(&env, BOOST);

  // 20:00 is the end of the window, which is exclusive.
  ingest.send(json!({"op": "advance_calendar", "seconds": 2 * HOUR}));
  switched(&mut ingest, false, NORMAL);
  rate(&env, NORMAL);
  assert_eq!(
    switches(&ingest),
    [(true, BOOST.into()), (false, NORMAL.into())]
  );

  drop(hold);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  assert_eq!(
    switches(&ingest).len(),
    2,
    "no further switch after the fence"
  );
  rate(&env, NORMAL);
}

#[test]
fn falls_back_when_the_fence_opens() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  let (mut ingest, hold) = start_held(&mut env, 18);
  switched(&mut ingest, true, BOOST);
  rate(&env, BOOST);

  drop(hold);
  ingest.logged(0, "kind5_bootstrap_finished", |f| f["source"] == A);
  ready(&mut ingest, A);
  switched(&mut ingest, false, NORMAL);
  rate(&env, NORMAL);
  assert_eq!(
    switches(&ingest),
    [(true, BOOST.into()), (false, NORMAL.into())]
  );
}

fn rate_limited(env: &Fixture) -> u64 {
  let prefix = format!(r#"argus_artemis_source_rate_limited_total{{source="{A}"}} "#);
  env
    .metrics()
    .lines()
    .find_map(|line| line.strip_prefix(&prefix))
    .map_or(0, |value| value.parse().unwrap())
}

// The admission times of one run's requests. The history walk keeps making its
// own requests meanwhile (its held page is asked again once it times out), and
// those are not bound by the configured rate.
fn admitted(ingest: &Ingest, run: &Value) -> Vec<u64> {
  ingest
    .logs()
    .iter()
    .filter(|f| f["phase"] == "source_wire_request" && f["source"] == A && f["run"] == *run)
    .map(|f| f["monotonic_ns"].as_u64().unwrap())
    .collect()
}

#[test]
// The higher total belongs to the startup kind 5 history scan. Another
// reconcile stage that runs while that scan is still open (here a manual
// window over every kind) keeps its own rate: it is rate limited, and never
// admitted faster than requests_per_second plus its initial burst.
fn other_stages_keep_their_own_rate_while_the_history_scan_is_open() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  let (mut ingest, hold) = start_held(&mut env, 18);
  switched(&mut ingest, true, BOOST);
  rate(&env, BOOST);
  // The total bucket starts empty with the boost, so the history scan itself
  // may already have waited for a token.
  let limited = rate_limited(&env);

  let run = ingest.sync(A, env.now - 10, env.now);
  assert_complete(&mut ingest, &run);
  assert!(
    rate_limited(&env) > limited,
    "a stage outside the history scan was not rate limited"
  );
  let times = admitted(&ingest, &run);
  assert!(times.len() > 3, "the manual window made too few requests");
  let seconds = (times.last().unwrap() - times.first().unwrap()) as f64 / 1e9;
  assert!(
    times.len() as f64 <= f64::from(NORMAL) * seconds + f64::from(NORMAL) + 1.0,
    "{} ordinary requests in {seconds}s at {NORMAL}/s",
    times.len()
  );
  drop(hold);
}
