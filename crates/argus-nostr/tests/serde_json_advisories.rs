//! RUSTSEC-2026-0649 and RUSTSEC-2026-0650: the advisories' input shapes, fed
//! through the decoders Argus uses on untrusted input. Both abuse the private
//! object key `serde_json` uses for `RawValue`.

use argus_nostr::{
  ClientMessage, DEFAULT_INPUT_BYTES, Event, Filter, RelayMessage, decode_json, peek_event_frame,
};
use serde::Deserialize;
use serde_json::{Map, Value, value::RawValue};

const KEY: &str = "$serde_json::private::RawValue";
// The default stack of a tokio worker and of a Rust thread.
const STACK: usize = 2 * 1024 * 1024;

/// The RUSTSEC-2026-0650 payload: each layer hides another 120 nested arrays in
/// a string, so the nesting limit of 128 started again for every layer.
fn nested(layers: usize) -> String {
  let mut nested = "1".to_string();
  for _ in 0..layers {
    let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
      .replace('\\', "\\u005c")
      .replace('"', "\\u0022");
    nested = format!(r#"{{"{KEY}":"{text}"}}"#);
  }
  nested
}

/// The deepest payload that still leaves `spare` bytes of the input limit.
fn deepest(spare: usize) -> String {
  let mut layers = 2;
  while nested(layers + 8).len() + spare <= DEFAULT_INPUT_BYTES {
    layers += 8;
  }
  nested(layers)
}

fn bounded_thread(test: impl FnOnce() + Send + 'static) {
  std::thread::Builder::new()
    .stack_size(STACK)
    .spawn(test)
    .unwrap()
    .join()
    .unwrap();
}

fn reject_everywhere(value: &str) {
  assert!(value.len() + 256 <= DEFAULT_INPUT_BYTES);
  // The fallback decoder for relay frames that are not valid NIP-01.
  for text in [value.to_string(), format!(r#"["NEG-ERR","s",{value}]"#)] {
    assert!(decode_json::<Value>(text.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
  }
  // Unknown filter keys and tag keys are both read as a `Value`.
  for filter in [
    format!(r#"{{"x":{value}}}"#),
    format!(r##"{{"#t":{value}}}"##),
  ] {
    assert!(Filter::from_json(filter.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    for frame in [
      format!(r#"["REQ","s",{filter}]"#),
      format!(r#"["COUNT","s",{filter}]"#),
      format!(r#"["NEG-OPEN","s",{filter},"61"]"#),
    ] {
      assert!(ClientMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    }
  }
  for event in [
    value.to_string(),
    format!(r#"{{"content":{value}}}"#),
    format!(r#"{{"tags":{value}}}"#),
    format!(r#"{{"x":{value}}}"#),
  ] {
    assert!(Event::from_json(event.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    for frame in [
      format!(r#"["EVENT",{event}]"#),
      format!(r#"["AUTH",{event}]"#),
    ] {
      assert!(ClientMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    }
    let frame = format!(r#"["EVENT","s",{event}]"#);
    assert!(RelayMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    // Only routing fields are read here; the event itself is skipped.
    let head = peek_event_frame(frame.as_bytes(), DEFAULT_INPUT_BYTES);
    assert!(head.is_none_or(|head| head.id.is_none()));
  }
  for frame in [
    format!("[{value}]"),
    format!(r#"["REQ",{value},{{}}]"#),
    format!(r#"["NOTICE",{value}]"#),
  ] {
    assert!(ClientMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
    assert!(RelayMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES).is_err());
  }
  // As the filter itself, the private key is only an unknown key with a string
  // value. It is ignored, never expanded: accepted or not, it must return.
  let _ = Filter::from_json(value.as_bytes(), DEFAULT_INPUT_BYTES);
  let frame = format!(r#"["COUNT","s",{value}]"#);
  let _ = ClientMessage::from_wire(frame.as_bytes(), DEFAULT_INPUT_BYTES);
}

#[test]
fn nested_raw_value_keys_are_rejected_without_a_stack_overflow() {
  bounded_thread(|| {
    reject_everywhere(&nested(2));
    reject_everywhere(&deepest(256));
  });
}

#[test]
fn raw_value_text_that_is_not_one_value_is_rejected() {
  let value = format!(r#"{{"{KEY}":"1,\"role\":\"admin\""}}"#);
  reject_everywhere(&value);
  // Argus only reads `RawValue` from JSON text. This guards the dependency for
  // the other source the advisory names.
  let map: Map<String, Value> = Map::from_iter([(KEY.into(), r#"1,"role":"admin""#.into())]);
  assert!(<&RawValue>::deserialize(&map).is_err());
  assert!(Box::<RawValue>::deserialize(&map).is_err());
}
