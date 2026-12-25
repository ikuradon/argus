//! `spool_relay` against an in-process relay that can leave a NEG or an ID fetch unanswered.
//! Every event is synthetic.

use std::{
  net::{TcpListener, TcpStream},
  sync::{Arc, Mutex},
  thread,
};

use argus_nostr::{EventId, Pubkey, Signature};
use argus_proto::Window;
use negentropy::{Id, Negentropy, NegentropyStorageVector};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, accept};

use super::*;

/// Which requests the stub leaves unanswered: `neg` sees the number of events a NEG-OPEN
/// matches, `fetch` the number of IDs of a REQ.
#[derive(Clone, Copy)]
struct Stall {
  neg: fn(usize) -> bool,
  fetch: fn(usize) -> bool,
}

const ANSWER_ALL: Stall = Stall {
  neg: |_| false,
  fetch: |_| false,
};

struct Request {
  verb: &'static str,
  since: u64,
  until: u64,
  /// Events a COUNT or NEG-OPEN matched, or IDs a REQ asked for.
  size: usize,
  at: Instant,
}

struct Stub {
  events: Vec<Event>,
  stall: Stall,
  log: Mutex<Vec<Request>>,
}

fn event(kind: u16, created_at: u64, nonce: usize) -> Event {
  let mut id = [0; 32];
  id[..2].copy_from_slice(&kind.to_be_bytes());
  id[24..].copy_from_slice(&(nonce as u64).to_be_bytes());
  Event {
    id: EventId::from_bytes(id),
    pubkey: Pubkey::from_bytes([1; 32]),
    created_at,
    kind,
    tags: Vec::new(),
    content: argus_nostr::Sensitive::new("synthetic".into()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
  (0..text.len())
    .step_by(2)
    .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
    .collect()
}

fn matching<'a>(events: &'a [Event], filter: &Value) -> Vec<&'a Event> {
  let kinds = filter["kinds"].as_array();
  let ids = filter["ids"].as_array();
  events
    .iter()
    .filter(|event| {
      kinds.is_none_or(|kinds| kinds.iter().any(|kind| kind == event.kind))
        && ids.is_none_or(|ids| {
          let id = serde_json::to_value(event.id).unwrap();
          ids.contains(&id)
        })
        && filter["since"]
          .as_u64()
          .is_none_or(|since| event.created_at >= since)
        && filter["until"]
          .as_u64()
          .is_none_or(|until| event.created_at <= until)
    })
    .collect()
}

fn send(socket: &mut WebSocket<TcpStream>, frame: Value) -> bool {
  socket.send(Message::text(frame.to_string())).is_ok()
}

fn session(stub: &Stub, stream: TcpStream) {
  let Ok(mut socket) = accept(stream) else {
    return;
  };
  let mut neg = None;
  while let Ok(message) = socket.read() {
    let Message::Text(text) = message else {
      continue;
    };
    let frame: Value = serde_json::from_str(&text).unwrap();
    let subscription = frame[1].clone();
    let filter = &frame[2];
    let record = |verb, size| {
      stub.log.lock().unwrap().push(Request {
        verb,
        since: filter["since"].as_u64().unwrap_or_default(),
        until: filter["until"].as_u64().unwrap_or_default(),
        size,
        at: Instant::now(),
      });
    };
    let alive = match frame[0].as_str().unwrap() {
      "COUNT" => {
        let count = matching(&stub.events, filter).len();
        record("COUNT", count);
        send(
          &mut socket,
          json!(["COUNT", subscription, {"count": count}]),
        )
      }
      "NEG-OPEN" => {
        let events = matching(&stub.events, filter);
        record("NEG-OPEN", events.len());
        if (stub.stall.neg)(events.len()) {
          continue;
        }
        let mut storage = NegentropyStorageVector::new();
        for event in events {
          storage
            .insert(event.created_at, Id::from_byte_array(*event.id.as_bytes()))
            .unwrap();
        }
        storage.seal().unwrap();
        let mut server = Negentropy::owned(storage, 500_000).unwrap();
        let reply = server
          .reconcile(&unhex(frame[3].as_str().unwrap()))
          .unwrap();
        neg = Some(server);
        send(&mut socket, json!(["NEG-MSG", subscription, hex(&reply)]))
      }
      "NEG-MSG" => {
        let reply = neg
          .as_mut()
          .unwrap()
          .reconcile(&unhex(frame[2].as_str().unwrap()))
          .unwrap();
        send(&mut socket, json!(["NEG-MSG", subscription, hex(&reply)]))
      }
      "REQ" => {
        let size = filter["ids"].as_array().map_or(0, Vec::len);
        record("REQ", size);
        if (stub.stall.fetch)(size) {
          continue;
        }
        matching(&stub.events, filter)
          .into_iter()
          .all(|event| send(&mut socket, json!(["EVENT", subscription, event])))
          && send(&mut socket, json!(["EOSE", subscription]))
      }
      _ => true,
    };
    if !alive {
      break;
    }
  }
}

struct Run {
  result: Result<Report>,
  /// IDs in every published spool file, sorted, with repeats.
  spooled: Vec<EventId>,
  log: Vec<Request>,
}

impl Run {
  fn error(&self) -> String {
    match &self.result {
      Ok(_) => panic!("the backfill must fail"),
      Err(error) => error.to_string(),
    }
  }

  fn sizes(&self, verb: &str) -> Vec<usize> {
    self
      .log
      .iter()
      .filter(|request| request.verb == verb)
      .map(|request| request.size)
      .collect()
  }
}

/// The logical clock of a relay query counts whole seconds, so a query may time out up to one
/// second early: 2 seconds leaves an answered query at least 1.
const TIMEOUT: Duration = Duration::from_secs(2);
const SHORTEST_TIMEOUT: Duration = Duration::from_secs(1);
const PAUSE: Duration = Duration::from_millis(300);

fn tuning() -> Tuning {
  Tuning {
    query_timeout_seconds: TIMEOUT.as_secs(),
    timeout_pause: PAUSE,
    ..Tuning::default()
  }
}

fn run(events: &[Event], stall: Stall, tuning: Tuning, window: Window) -> Run {
  run_kinds(events, stall, tuning, window, None)
}

fn run_kinds(
  events: &[Event],
  stall: Stall,
  tuning: Tuning,
  window: Window,
  kinds: Option<&[u16]>,
) -> Run {
  let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
  let address = listener.local_addr().unwrap();
  let stub = Arc::new(Stub {
    events: events.to_vec(),
    stall,
    log: Mutex::default(),
  });
  let server = stub.clone();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let stub = server.clone();
      thread::spawn(move || session(&stub, stream.unwrap()));
    }
  });
  let root = tempfile::tempdir().unwrap();
  let data = root.path().join("data");
  fs::create_dir(&data).unwrap();
  let config = argus_obs::Config::parse(
    Some(&format!(
      r#"data_dir = {data:?}
[[sources]]
id = "stub"
kinds = [1]
negentropy = true
req_limit = 500
requests_per_second = 1000
events_per_second = 100000
transport = {{ type = "relay", url = "ws://{address}" }}
"#
    )),
    |_| Ok(None),
  )
  .unwrap();
  let result = spool_relay_with(&config, "stub", window, kinds, &tuning);
  let mut spooled = Vec::new();
  for entry in fs::read_dir(config.spool_dir()).into_iter().flatten() {
    let path = entry.unwrap().path();
    if path.extension().is_some_and(|e| e == "jsonl") {
      for line in fs::read_to_string(path).unwrap().lines() {
        let sourced: SourcedEvent = serde_json::from_str(line).unwrap();
        spooled.push(sourced.event.id);
      }
    }
  }
  spooled.sort();
  let log = std::mem::take(&mut *stub.log.lock().unwrap());
  Run {
    result,
    spooled,
    log,
  }
}

fn sorted_ids(events: &[Event]) -> Vec<EventId> {
  let mut ids: Vec<_> = events.iter().map(|event| event.id).collect();
  ids.sort();
  ids
}

/// One kind 1 event per second of `window`, and two kind 5 events.
fn one_per_second(window: Window) -> Vec<Event> {
  (window.since..=window.until)
    .enumerate()
    .map(|(n, time)| event(1, time, n))
    .chain([event(5, window.since, 1000), event(5, window.until, 1001)])
    .collect()
}

const WINDOW: Window = Window {
  since: 1000,
  until: 1039,
};

#[test]
fn a_neg_timeout_splits_the_window_and_spools_every_event_once() {
  let events = one_per_second(WINDOW);
  let stall = Stall {
    neg: |matched| matched > 10,
    ..ANSWER_ALL
  };
  let run = run(&events, stall, tuning(), WINDOW);
  let report = run.result.as_ref().unwrap();
  assert_eq!(report.written, events.len() as u64);
  assert_eq!(run.spooled, sorted_ids(&events));
  // The request after an unanswered NEG-OPEN waits for the timeout and the pause.
  let mut unanswered = 0;
  for pair in run.log.windows(2) {
    if pair[0].verb == "NEG-OPEN" && pair[0].size > 10 {
      unanswered += 1;
      assert!(pair[1].at - pair[0].at >= SHORTEST_TIMEOUT + PAUSE);
    }
  }
  assert_eq!(unanswered, 3, "40 events, then two halves of 20");
}

#[test]
fn a_window_above_the_neg_threshold_splits_before_neg() {
  let events = one_per_second(WINDOW);
  let tuning = Tuning {
    neg_split_count: 10,
    ..tuning()
  };
  let run = run(&events, ANSWER_ALL, tuning, WINDOW);
  assert_eq!(run.result.as_ref().unwrap().written, events.len() as u64);
  assert_eq!(run.spooled, sorted_ids(&events));
  let negotiated = run.sizes("NEG-OPEN");
  assert!(negotiated.iter().all(|&size| size <= 10), "{negotiated:?}");
}

#[test]
fn one_second_above_the_neg_threshold_is_negotiated_whole() {
  let window = Window {
    since: 1000,
    until: 1000,
  };
  let events: Vec<_> = (0..20).map(|n| event(1, window.since, n)).collect();
  let tuning = Tuning {
    neg_split_count: 10,
    ..tuning()
  };
  let run = run(&events, ANSWER_ALL, tuning, window);
  assert_eq!(run.result.as_ref().unwrap().written, 20);
  assert_eq!(run.spooled, sorted_ids(&events));
}

#[test]
fn a_fetch_timeout_halves_the_batch_and_spools_every_event_once() {
  let events = one_per_second(WINDOW);
  let stall = Stall {
    fetch: |ids| ids > 10,
    ..ANSWER_ALL
  };
  let run = run(&events, stall, tuning(), WINDOW);
  assert_eq!(run.result.as_ref().unwrap().written, events.len() as u64);
  assert_eq!(run.spooled, sorted_ids(&events));
  assert_eq!(run.sizes("REQ"), [2, 40, 20, 10, 10, 20, 10, 10]);
}

#[test]
fn a_single_second_that_times_out_is_an_error() {
  let window = Window {
    since: 1000,
    until: 1003,
  };
  let events: Vec<_> = (0..4).map(|n| event(1, 1002, n)).collect();
  let stall = Stall {
    neg: |matched| matched > 0,
    ..ANSWER_ALL
  };
  let run = run(&events, stall, tuning(), window);
  assert_eq!(run.error(), "relay query timed out");
  assert!(run.spooled.is_empty());
  let last = run.log.last().unwrap();
  assert_eq!(
    (last.verb, last.since, last.until),
    ("NEG-OPEN", 1002, 1002)
  );
}

#[test]
fn a_single_id_that_times_out_is_an_error() {
  let events: Vec<_> = (0..4).map(|n| event(1, 1000 + n as u64, n)).collect();
  let stall = Stall {
    fetch: |_| true,
    ..ANSWER_ALL
  };
  let run = run(&events, stall, tuning(), WINDOW);
  assert_eq!(run.error(), "relay query timed out");
  assert!(run.spooled.is_empty());
  assert_eq!(run.sizes("REQ"), [4, 2, 1]);
}

#[test]
fn timeouts_stop_at_the_split_budget() {
  let window = Window {
    since: 0,
    until: 1 << 40,
  };
  let stall = Stall {
    neg: |_| true,
    ..ANSWER_ALL
  };
  let tuning = Tuning {
    max_splits: 2,
    ..tuning()
  };
  let run = run(&[], stall, tuning, window);
  assert_eq!(run.error(), "relay backfill split budget exhausted");
  assert!(run.spooled.is_empty());
  assert_eq!(run.sizes("NEG-OPEN").len(), 3);
}

/// `--kinds` fetches only the kinds listed, not the source's kinds and not the deletions.
#[test]
fn listed_kinds_replace_the_source_kinds_and_the_deletions() {
  let mut events = one_per_second(WINDOW);
  let lists: Vec<_> = (0..3)
    .map(|n| event(3, WINDOW.since + n, 2000 + n as usize))
    .collect();
  events.extend(lists.iter().cloned());
  let run = run_kinds(&events, ANSWER_ALL, tuning(), WINDOW, Some(&[3]));
  assert_eq!(run.result.as_ref().unwrap().written, 3);
  assert_eq!(run.spooled, sorted_ids(&lists));
  // Only indexed kinds.
  for kinds in [&[5][..], &[4], &[]] {
    let run = run_kinds(&events, ANSWER_ALL, tuning(), WINDOW, Some(kinds));
    assert!(run.result.is_err(), "{kinds:?}");
  }
}
