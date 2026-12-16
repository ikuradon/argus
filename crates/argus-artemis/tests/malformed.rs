//! A relay that serves an event Argus cannot decode must not fail an exact-ID
//! fetch for the other events, but only for IDs that were asked for.

use std::{
  net::TcpListener,
  sync::{Arc, Mutex},
  thread,
};

use argus_artemis::relay::{ProtocolDetail, QueryError, RateLimits, Relay};
use argus_nostr::EventId;
use serde_json::{Value, json};
use tungstenite::{Message, accept};

fn id(n: u8) -> EventId {
  EventId::from_bytes([n; 32])
}

fn event(n: u8) -> Value {
  json!({
    "id": id(n).to_hex(),
    "pubkey": "11".repeat(32),
    "created_at": 1_700_000_000u64,
    "kind": 1,
    "tags": [],
    "content": "hello",
    "sig": "22".repeat(64),
  })
}

fn null_content(n: u8) -> Value {
  let mut raw = event(n);
  raw["content"] = Value::Null;
  raw
}

/// An event whose `id` and `sig` are uppercase hex, as a relay can store it.
fn uppercase(n: u8) -> Value {
  let mut raw = event(n);
  raw["id"] = json!(id(n).to_hex().to_ascii_uppercase());
  raw["sig"] = json!("AB".repeat(64));
  raw
}

/// Answers every REQ with these EVENT frames (`"SUB"` stands for the request's
/// subscription ID) followed by EOSE. Returns the relay and the REQ filters.
fn serve(frames: Vec<Value>, req_limit: Option<usize>) -> (Relay, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  let seen = Arc::new(Mutex::new(Vec::new()));
  let record = seen.clone();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let frames = frames.clone();
      let record = record.clone();
      thread::spawn(move || {
        let Ok(mut ws) = accept(stream.unwrap()) else {
          return;
        };
        while let Ok(Message::Text(text)) = ws.read() {
          let request: Value = serde_json::from_str(&text).unwrap();
          if request[0] != "REQ" {
            continue;
          }
          record.lock().unwrap().push(request[2].clone());
          let sub = request[1].clone();
          for frame in &frames {
            // A string is a raw frame, sent as written.
            if let Value::String(raw) = frame {
              let raw = raw.replace("SUB", sub.as_str().unwrap());
              ws.send(Message::text(raw)).unwrap();
              continue;
            }
            let mut frame = frame.clone();
            if frame[1] == "SUB" {
              frame[1] = sub.clone();
            }
            ws.send(Message::text(frame.to_string())).unwrap();
          }
          ws.send(Message::text(json!(["EOSE", sub]).to_string()))
            .unwrap();
        }
      });
    }
  });
  let relay = Relay {
    id: argus_nostr::Sensitive::new("test".into()),
    url: url::Url::parse(&format!("ws://127.0.0.1:{port}")).unwrap(),
    kinds: vec![1],
    input_bytes: 64 * 1024,
    neg_control_bytes: 64 * 1024,
    req_limit,
    timeout: 5,
    clock: Arc::new(|| 0),
    limits: RateLimits::new(1000, 1000),
    scan_deadline: None,
    scan_calendar: None,
    scan_run: None,
    #[cfg(debug_assertions)]
    monthly_dns_gate: None,
  };
  (relay, seen)
}

fn events(frames: impl IntoIterator<Item = Value>) -> Vec<Value> {
  frames
    .into_iter()
    .map(|event| json!(["EVENT", "SUB", event]))
    .collect()
}

#[test]
fn requested_malformed_event_is_isolated_beside_decoded_ones() {
  let (relay, _) = serve(events([event(1), null_content(2), event(3)]), None);
  let fetched = relay.fetch_positive(&[id(1), id(2), id(3)]).unwrap();
  let delivered: Vec<_> = fetched.events.iter().map(|event| event.id).collect();
  assert_eq!(delivered, [id(1), id(3)]);
  assert_eq!(fetched.malformed.into_iter().collect::<Vec<_>>(), [id(2)]);
}

#[test]
fn a_delivered_malformed_id_is_not_asked_for_again() {
  // No cap contract: missing IDs are retried one at a time, but a malformed
  // one counts as delivered.
  let (relay, seen) = serve(events([null_content(2), event(3)]), None);
  let fetched = relay.fetch_positive(&[id(2), id(3)]).unwrap();
  assert_eq!(fetched.len(), 2);
  assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn malformed_event_without_a_requested_id_still_fails_the_query() {
  let mut no_id = null_content(2);
  no_id.as_object_mut().unwrap().remove("id");
  let mut odd_id = null_content(2);
  odd_id["id"] = json!("not hex");
  // An uppercase ID is readable, but this one (`0a..`) was not asked for.
  let mut upper = null_content(2);
  upper["id"] = json!(id(2).to_hex().replace("02", "0A"));
  for frame in [
    no_id,
    odd_id,
    upper,
    uppercase(0xcd),
    null_content(9),
    json!(null),
    json!([null_content(2)]),
  ] {
    let (relay, _) = serve(events([event(1), frame.clone()]), None);
    let result = relay.fetch_positive(&[id(1), id(2)]);
    assert!(
      matches!(
        result,
        Err(QueryError::Protocol(ProtocolDetail::WireDecode))
      ),
      "{frame}"
    );
  }
}

#[test]
fn frame_that_is_not_a_plain_event_frame_still_fails_the_query() {
  let extra = json!(["EVENT", "SUB", null_content(2), 1]);
  let short = json!(["EVENT", "SUB"]);
  for frame in [extra, short] {
    let (relay, _) = serve(vec![frame.clone()], None);
    assert!(
      matches!(
        relay.fetch_positive(&[id(2)]),
        Err(QueryError::Protocol(ProtocolDetail::WireDecode))
      ),
      "{frame}"
    );
  }
}

#[test]
fn malformed_event_for_another_subscription_still_fails_the_query() {
  let (relay, _) = serve(vec![json!(["EVENT", "other", null_content(2)])], None);
  assert!(matches!(
    relay.fetch_positive(&[id(2)]),
    Err(QueryError::Protocol(ProtocolDetail::WireDecode))
  ));
}

#[test]
fn absence_checks_never_isolate() {
  // `fetch` is the absence-confirmation path: a malformed reply is neither
  // "present" nor "absent", it fails the check.
  let (relay, _) = serve(events([null_content(2)]), None);
  assert!(matches!(
    relay.fetch(vec![id(2)]),
    Err(QueryError::Protocol(ProtocolDetail::WireDecode))
  ));
  assert!(matches!(
    relay.query(argus_nostr::Filter::default()),
    Err(QueryError::Protocol(ProtocolDetail::WireDecode))
  ));
}

#[test]
fn a_repeated_or_excess_malformed_event_hits_the_result_limit() {
  let (relay, _) = serve(events([null_content(2), null_content(2)]), Some(2));
  assert!(matches!(
    relay.fetch_positive(&[id(2), id(3)]),
    Err(QueryError::Limit)
  ));
  // A decoded copy of an ID already delivered as malformed is also a repeat.
  let (relay, _) = serve(events([null_content(2), event(2)]), Some(2));
  assert!(matches!(
    relay.fetch_positive(&[id(2), id(3)]),
    Err(QueryError::Limit)
  ));
  // More frames than IDs requested.
  let (relay, _) = serve(events([null_content(2), event(3)]), Some(1));
  assert!(matches!(
    relay.fetch_positive(&[id(2)]),
    Err(QueryError::Limit)
  ));
}

#[test]
fn a_non_object_event_body_with_a_parseable_id_is_not_isolated() {
  for body in [json!([id(2).to_hex()]), json!(id(2).to_hex())] {
    let (relay, _) = serve(vec![json!(["EVENT", "SUB", body.clone()])], None);
    assert!(
      matches!(
        relay.fetch_positive(&[id(2)]),
        Err(QueryError::Protocol(ProtocolDetail::WireDecode))
      ),
      "{body}"
    );
  }
}

#[test]
fn an_escaped_event_verb_is_isolated_like_a_plain_one() {
  let raw = format!(r#"["EV\u0045NT","SUB",{}]"#, null_content(2));
  let (relay, _) = serve(vec![Value::String(raw)], None);
  let fetched = relay.fetch_positive(&[id(2)]).unwrap();
  assert_eq!(fetched.malformed.into_iter().collect::<Vec<_>>(), [id(2)]);
}

#[test]
fn a_requested_event_with_an_uppercase_id_is_isolated_beside_decoded_ones() {
  let (relay, seen) = serve(events([event(1), uppercase(0xab), event(3)]), None);
  let fetched = relay.fetch_positive(&[id(1), id(0xab), id(3)]).unwrap();
  let delivered: Vec<_> = fetched.events.iter().map(|event| event.id).collect();
  assert_eq!(delivered, [id(1), id(3)]);
  assert_eq!(fetched.malformed.iter().collect::<Vec<_>>(), [&id(0xab)]);
  assert_eq!(fetched.malformed_at.get(&id(0xab)), Some(&1_700_000_000));
  // It counts as delivered: it is not asked for again.
  assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn another_case_of_a_delivered_id_hits_the_result_limit() {
  let mut mixed = uppercase(0xab);
  mixed["id"] = json!("aB".repeat(32));
  for frames in [
    [uppercase(0xab), mixed],
    [uppercase(0xab), event(0xab)],
    [event(0xab), uppercase(0xab)],
  ] {
    let (relay, _) = serve(events(frames), Some(2));
    assert!(matches!(
      relay.fetch_positive(&[id(0xab), id(3)]),
      Err(QueryError::Limit)
    ));
  }
}

#[test]
fn absence_checks_do_not_isolate_an_uppercase_id() {
  let (relay, _) = serve(events([uppercase(0xab)]), None);
  assert!(matches!(
    relay.fetch(vec![id(0xab)]),
    Err(QueryError::Protocol(ProtocolDetail::WireDecode))
  ));
}

#[test]
fn a_history_page_names_an_event_with_an_uppercase_id() {
  let mut deletion = uppercase(0xab);
  deletion["kind"] = json!(5);
  let (relay, _) = serve(events([deletion.clone()]), None);
  let page = relay.history_page(None, 10).unwrap();
  assert_eq!(page.frames, 1);
  assert_eq!(page.malformed.iter().collect::<Vec<_>>(), [&id(0xab)]);
  assert_eq!((page.anonymous, page.untimed), (0, 0));
  // The same ID twice in a page, in any case, is a protocol failure.
  let mut valid = event(0xab);
  valid["kind"] = json!(5);
  let (relay, _) = serve(events([valid, deletion]), None);
  assert!(matches!(
    relay.history_page(None, 10),
    Err(QueryError::Limit)
  ));
}
