//! A process stop request ends every rate-limit wait and every relay step of a
//! source promptly, with the fixed `Shutdown` result, and sends nothing new.

use std::{
  net::TcpListener,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  thread,
  time::{Duration, Instant},
};

use argus_artemis::relay::{QueryError, RateLimits, Relay};
use argus_nostr::{EventId, Sensitive};
use argus_proto::Window;

/// Accepts WebSocket connections and counts the frames it receives. With
/// `answer`, every COUNT gets a reply; otherwise nothing is ever answered.
fn server(answer: bool, frames: Arc<AtomicUsize>) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let frames = frames.clone();
      thread::spawn(move || {
        let Ok(mut ws) = tungstenite::accept(stream.unwrap()) else {
          return;
        };
        while let Ok(tungstenite::Message::Text(text)) = ws.read() {
          frames.fetch_add(1, Ordering::SeqCst);
          if answer {
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            let reply = serde_json::json!(["COUNT", request[1], {"count": 0}]);
            ws.send(tungstenite::Message::text(reply.to_string()))
              .unwrap();
          }
        }
      });
    }
  });
  port
}

fn relay(port: u16, limits: RateLimits) -> Relay {
  Relay {
    id: Sensitive::new("test".into()),
    url: url::Url::parse(&format!("ws://127.0.0.1:{port}")).unwrap(),
    kinds: vec![5],
    input_bytes: 64 * 1024,
    neg_control_bytes: 64 * 1024,
    req_limit: Some(500),
    // Far longer than any wait below: only the stop request can end them.
    timeout: 60,
    clock: Arc::new(|| 0),
    limits,
    scan_deadline: None,
    scan_calendar: None,
    scan_run: None,
    #[cfg(debug_assertions)]
    monthly_dns_gate: None,
  }
}

fn stoppable(events: u32, requests: u32) -> (RateLimits, Arc<AtomicBool>) {
  let stop = Arc::new(AtomicBool::new(false));
  let flag = stop.clone();
  let limits = RateLimits::new(events, requests).stop_on(move || flag.load(Ordering::Acquire));
  (limits, stop)
}

const WINDOW: Window = Window {
  since: 0,
  until: 100,
};

/// Run `step` on a thread, raise the stop request after 200 ms, and return the
/// result and how long after the request it came.
fn stopped<T: Send + 'static>(
  stop: &Arc<AtomicBool>,
  step: impl FnOnce() -> Result<T, QueryError> + Send + 'static,
) -> (Result<T, QueryError>, Duration) {
  let worker = thread::spawn(step);
  thread::sleep(Duration::from_millis(200));
  assert!(!worker.is_finished(), "the step should still be waiting");
  stop.store(true, Ordering::Release);
  let requested = Instant::now();
  let result = worker.join().unwrap();
  (result, requested.elapsed())
}

const PROMPT: Duration = Duration::from_millis(250);

#[test]
fn a_stop_request_ends_a_wait_for_a_request_token() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, stop) = stoppable(1000, 1);
  let relay = relay(server(true, frames.clone()), limits);
  // The burst of one is spent; the next request waits about a second.
  relay.count(WINDOW, 5).unwrap();
  let (result, took) = stopped(&stop, move || relay.count(WINDOW, 5));
  assert_eq!(result.unwrap_err(), QueryError::Shutdown);
  assert!(took < PROMPT, "{took:?}");
  assert_eq!(frames.load(Ordering::SeqCst), 1, "nothing new was sent");
}

#[test]
fn a_stop_request_ends_a_wait_for_an_event_token() {
  let (limits, stop) = stoppable(1, 1000);
  let relay = relay(1, limits);
  relay.admit_event().unwrap();
  let (result, took) = stopped(&stop, move || relay.admit_event());
  assert_eq!(result.unwrap_err(), QueryError::Shutdown);
  assert!(took < PROMPT, "{took:?}");
}

#[test]
fn a_stop_request_ends_a_count_the_relay_does_not_answer() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, stop) = stoppable(1000, 1000);
  let relay = relay(server(false, frames.clone()), limits);
  let (result, took) = stopped(&stop, move || relay.count(WINDOW, 5));
  assert_eq!(result.unwrap_err(), QueryError::Shutdown);
  assert!(took < PROMPT, "{took:?}");
  assert_eq!(frames.load(Ordering::SeqCst), 1);
}

#[test]
fn a_stop_request_ends_a_neg_the_relay_does_not_answer() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, stop) = stoppable(1000, 1000);
  let relay = relay(server(false, frames.clone()), limits);
  let local = vec![(10, EventId::from_bytes([1; 32]))];
  let (result, took) = stopped(&stop, move || {
    relay.negotiate(WINDOW, 5, &local, 1000).map(|_| ())
  });
  assert_eq!(result.unwrap_err(), QueryError::Shutdown);
  assert!(took < PROMPT, "{took:?}");
  assert_eq!(frames.load(Ordering::SeqCst), 1, "only the NEG-OPEN");
}

#[test]
fn a_stop_request_ends_an_exact_id_fetch_the_relay_does_not_answer() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, stop) = stoppable(1000, 1000);
  let relay = relay(server(false, frames.clone()), limits);
  let ids = vec![EventId::from_bytes([2; 32])];
  let (result, took) = stopped(&stop, move || relay.fetch_positive(&ids).map(|_| ()));
  assert_eq!(result.unwrap_err(), QueryError::Shutdown);
  assert!(took < PROMPT, "{took:?}");
}

#[test]
fn after_a_stop_request_nothing_is_sent() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, stop) = stoppable(1000, 1000);
  let relay = relay(server(true, frames.clone()), limits);
  stop.store(true, Ordering::Release);
  assert_eq!(relay.count(WINDOW, 5).unwrap_err(), QueryError::Shutdown);
  assert_eq!(
    relay.fetch(vec![EventId::from_bytes([3; 32])]).unwrap_err(),
    QueryError::Shutdown
  );
  assert_eq!(relay.admit_event().unwrap_err(), QueryError::Shutdown);
  thread::sleep(Duration::from_millis(100));
  assert_eq!(frames.load(Ordering::SeqCst), 0);
}

#[test]
fn without_a_stop_request_the_steps_are_unchanged() {
  let frames = Arc::new(AtomicUsize::new(0));
  let (limits, _stop) = stoppable(1000, 1000);
  let relay = relay(server(true, frames.clone()), limits);
  assert_eq!(relay.count(WINDOW, 5).unwrap().count, 0);
  assert!(!relay.stopping());
}
