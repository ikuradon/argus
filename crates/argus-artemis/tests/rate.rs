//! The bootstrap request rate switches per request, never persists, leaves the
//! event budget alone, and applies only to the handle made for the startup
//! history scan.

use std::{
  net::TcpListener,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  thread,
  time::{Duration, Instant},
};

use argus_artemis::relay::{RateLimits, Relay};
use argus_nostr::Sensitive;

fn relay(limits: RateLimits) -> Relay {
  Relay {
    id: Sensitive::new("test".into()),
    url: url::Url::parse("ws://127.0.0.1:1").unwrap(),
    kinds: vec![1],
    input_bytes: 1024,
    neg_control_bytes: 1024,
    req_limit: None,
    timeout: 1,
    clock: Arc::new(|| 0),
    limits,
    scan_deadline: None,
    scan_calendar: None,
    scan_run: None,
    #[cfg(debug_assertions)]
    monthly_dns_gate: None,
  }
}

fn boosted(active: &Arc<AtomicBool>, log: &Arc<Mutex<Vec<bool>>>) -> RateLimits {
  let (flag, log) = (active.clone(), log.clone());
  RateLimits::new(1000, 4).with_boost(
    400,
    move || flag.load(Ordering::Acquire),
    move |on| log.lock().unwrap().push(on),
  )
}

#[test]
fn rate_follows_the_condition_and_each_switch_is_reported_once() {
  let active = Arc::new(AtomicBool::new(false));
  let log = Arc::default();
  let limits = boosted(&active, &log);
  let history = limits.history_scan();
  assert_eq!(history.requests_per_second(), 4);
  history.observe();
  assert!(log.lock().unwrap().is_empty());

  active.store(true, Ordering::Release);
  assert_eq!(history.requests_per_second(), 400);
  history.observe();
  history.observe();
  assert_eq!(*log.lock().unwrap(), [true]);

  active.store(false, Ordering::Release);
  history.observe();
  assert_eq!(history.requests_per_second(), 4);
  assert_eq!(*log.lock().unwrap(), [true, false]);
}

#[test]
fn only_the_history_scan_handle_uses_the_boost() {
  let active = Arc::new(AtomicBool::new(true));
  let limits = boosted(&active, &Arc::default());
  assert_eq!(limits.requests_per_second(), 4, "a plain handle");
  assert_eq!(limits.history_scan().requests_per_second(), 400);
  assert_eq!(
    limits.requests_per_second(),
    4,
    "making the handle changes nothing"
  );
}

#[test]
fn without_a_boost_the_rate_is_the_configured_one() {
  let limits = RateLimits::new(1000, 4);
  limits.observe();
  assert_eq!(limits.requests_per_second(), 4);
}

#[test]
#[should_panic]
fn a_boost_below_the_configured_rate_is_refused() {
  let _ = RateLimits::new(1000, 4).with_boost(3, || true, |_| ());
}

/// Answers every COUNT, so each `Relay::count` costs exactly one request token.
fn counting_server() -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  thread::spawn(move || {
    for stream in listener.incoming() {
      thread::spawn(move || {
        let Ok(mut ws) = tungstenite::accept(stream.unwrap()) else {
          return;
        };
        while let Ok(tungstenite::Message::Text(text)) = ws.read() {
          let request: serde_json::Value = serde_json::from_str(&text).unwrap();
          let reply = serde_json::json!(["COUNT", request[1], {"count": 0}]);
          ws.send(tungstenite::Message::text(reply.to_string()))
            .unwrap();
        }
      });
    }
  });
  port
}

fn spend(relay: &Relay, requests: usize) -> Duration {
  let started = Instant::now();
  for _ in 0..requests {
    relay
      .count(argus_proto::Window { since: 0, until: 0 }, 1)
      .unwrap();
  }
  started.elapsed()
}

#[test]
fn requests_are_paced_by_the_rate_in_effect() {
  let active = Arc::new(AtomicBool::new(false));
  let limits = boosted(&active, &Arc::default());
  let mut relay = relay(limits).history_scan();
  relay.url = url::Url::parse(&format!("ws://127.0.0.1:{}", counting_server())).unwrap();
  // 4 per second: the initial burst of 4 is free, 4 more need about a second.
  let slow = spend(&relay, 8);
  assert!(slow >= Duration::from_millis(700), "{slow:?}");

  active.store(true, Ordering::Release);
  let fast = spend(&relay, 40);
  assert!(fast < Duration::from_millis(700), "{fast:?}");

  // Falling back returns to the configured pace at once.
  active.store(false, Ordering::Release);
  let slow = spend(&relay, 8);
  assert!(slow >= Duration::from_millis(700), "{slow:?}");
}

#[test]
fn a_plain_relay_keeps_the_configured_pace_while_the_boost_is_active() {
  let active = Arc::new(AtomicBool::new(true));
  let limits = boosted(&active, &Arc::default());
  let mut relay = relay(limits);
  relay.url = url::Url::parse(&format!("ws://127.0.0.1:{}", counting_server())).unwrap();
  let plain = spend(&relay, 8);
  assert!(plain >= Duration::from_millis(700), "{plain:?}");

  // The history scan handle of the same relay shares the bucket but not the pace.
  let history = relay.history_scan();
  let fast = spend(&history, 40);
  assert!(fast < Duration::from_millis(700), "{fast:?}");
}

fn counting_relay(limits: RateLimits) -> Relay {
  let mut relay = relay(limits);
  relay.url = url::Url::parse(&format!("ws://127.0.0.1:{}", counting_server())).unwrap();
  relay
}

#[test]
// The reviewer's example: normal 2/s, boost 4/s. The
// history scan earns credit at the boost rate; ordinary requests must not be
// able to spend it.
fn ordinary_requests_cannot_spend_credit_the_history_scan_earned() {
  let active = Arc::new(AtomicBool::new(false));
  let limits = boosted_at(2, 4, &active);
  let ordinary = counting_relay(limits);
  let history = ordinary.history_scan();
  // Empty the ordinary bucket before the boost starts.
  spend(&ordinary, 2);

  active.store(true, Ordering::Release);
  ordinary.limits.observe();
  thread::sleep(Duration::from_millis(750));
  spend(&history, 1);

  // Ordinary traffic has earned 1.5 tokens of its own in 750 ms: one request is
  // admitted now, the next one waits for the rest of its own refill.
  let first = spend(&ordinary, 1);
  let second = spend(&ordinary, 1);
  assert!(first < Duration::from_millis(100), "{first:?}");
  assert!(second >= Duration::from_millis(150), "{second:?}");
}

fn boosted_at(normal: u32, boost: u32, active: &Arc<AtomicBool>) -> RateLimits {
  let flag = active.clone();
  RateLimits::new(1000, normal).with_boost(boost, move || flag.load(Ordering::Acquire), |_| ())
}

#[test]
// Ordinary and history requests race for two seconds while the boost is on.
// Ordinary traffic stays within its own rate and the two together within the
// total, whoever asks first.
fn interleaved_requests_keep_both_budgets() {
  let active = Arc::new(AtomicBool::new(true));
  let limits = boosted_at(2, 4, &active);
  let ordinary = counting_relay(limits);
  let history = ordinary.history_scan();
  ordinary.limits.observe();
  let started = Instant::now();
  let run = |relay: Relay| {
    thread::spawn(move || {
      let mut done = 0u64;
      while started.elapsed() < Duration::from_secs(2) {
        relay
          .count(argus_proto::Window { since: 0, until: 0 }, 1)
          .unwrap();
        done += 1;
      }
      done
    })
  };
  let (a, b, c) = (run(ordinary.clone()), run(ordinary), run(history));
  let (ordinary_done, history_done) = (a.join().unwrap() + b.join().unwrap(), c.join().unwrap());
  let seconds = started.elapsed().as_secs_f64();
  // A request is admitted before it is counted, so allow one in flight per
  // thread, and the ordinary bucket's initial burst of 2.
  assert!(
    ordinary_done as f64 <= 2.0 * seconds + 2.0 + 2.0,
    "ordinary {ordinary_done} in {seconds}s"
  );
  assert!(
    (ordinary_done + history_done) as f64 <= 4.0 * seconds + 3.0,
    "total {} in {seconds}s",
    ordinary_done + history_done
  );
  assert!(history_done >= 1, "the history scan makes progress");
}

/// A boost whose condition can be paused at the moment it is sampled. The
/// first sample reads the condition, announces itself, and returns the value
/// it read only after `go` arrives, so the caller acts on what it saw.
struct PausedSample {
  condition: Arc<AtomicBool>,
  sampled: std::sync::mpsc::Receiver<()>,
  go: std::sync::mpsc::Sender<()>,
  switches: Arc<Mutex<Vec<bool>>>,
  /// Set to pause the next sample.
  armed: Arc<AtomicBool>,
  limits: RateLimits,
}

fn paused_sample(initial: bool) -> PausedSample {
  use std::sync::mpsc;

  let condition = Arc::new(AtomicBool::new(initial));
  let switches: Arc<Mutex<Vec<bool>>> = Arc::default();
  let (sampled_tx, sampled) = mpsc::channel();
  let (go, go_rx) = mpsc::channel::<()>();
  let (flag, log) = (condition.clone(), switches.clone());
  let armed = Arc::new(AtomicBool::new(false));
  let (gate, armed_in) = (Mutex::new((sampled_tx, go_rx)), armed.clone());
  let limits = RateLimits::new(1000, 2).with_boost(
    4,
    move || {
      let seen = flag.load(Ordering::Acquire);
      // Only the sample taken while armed pauses.
      if armed_in.swap(false, Ordering::AcqRel) {
        let gate = gate.lock().unwrap();
        gate.0.send(()).unwrap();
        let _ = gate.1.recv_timeout(Duration::from_secs(10));
      }
      seen
    },
    move |on| log.lock().unwrap().push(on),
  );
  PausedSample {
    condition,
    sampled,
    go,
    switches,
    armed,
    limits,
  }
}

/// Run `spend(1)` on a thread whose boost sample is paused, flip the boost
/// from another thread (the scheduler's `observe`) while it is paused, then let
/// it go. Returns what the boost reported, in order.
fn flip_while_paused(initial: bool) -> Vec<bool> {
  let state = paused_sample(initial);
  if initial {
    // The boost is already on: the first sample before the pause reports it.
    state.limits.observe();
  }
  let ordinary = counting_relay(state.limits.clone());
  state.armed.store(true, Ordering::Release);
  let caller = thread::spawn(move || spend(&ordinary, 1));
  state.sampled.recv_timeout(Duration::from_secs(10)).unwrap();
  // The caller has read the condition and is paused. Another caller (the
  // scheduler tick) now flips the boost.
  state.condition.store(!initial, Ordering::Release);
  let limits = state.limits.clone();
  let scheduler = thread::spawn(move || limits.observe());
  // Whether the scheduler can finish while the caller is paused depends on
  // whether the sample is inside the critical section; either way the outcome
  // must be the same.
  thread::sleep(Duration::from_millis(300));
  state.go.send(()).unwrap();
  caller.join().unwrap();
  scheduler.join().unwrap();
  state.switches.lock().unwrap().clone()
}

#[test]
// A caller reads "off", pauses, and meanwhile the scheduler turns the boost
// on. Acting on the stale reading must not turn it off again: the total bucket
// stays enabled and nobody spends ordinary credit without paying the total.
fn a_stale_off_sample_does_not_switch_the_boost_off_again() {
  assert_eq!(flip_while_paused(false), [true]);
}

#[test]
// The reverse at the end of the night: a stale "on" must not re-enable the
// total bucket after the scheduler turned the boost off.
fn a_stale_on_sample_does_not_switch_the_boost_on_again() {
  assert_eq!(flip_while_paused(true), [true, false]);
}
