use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};

use crate::{
  DEFAULT_INPUT_BYTES, Event, EventId, Filter, JsonInputError, Pubkey, Sensitive, decode_json,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientMessage {
  Req(Sensitive<String>, Vec<Filter>),
  Close(Sensitive<String>),
  Event(Event),
  Count(Sensitive<String>, Vec<Filter>),
  Auth(Event),
  NegOpen(Sensitive<String>, Filter, Sensitive<Vec<u8>>),
  NegMsg(Sensitive<String>, Sensitive<Vec<u8>>),
  NegClose(Sensitive<String>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelayMessage {
  Event(Sensitive<String>, Event),
  Eose(Sensitive<String>),
  Closed(Sensitive<String>, Sensitive<String>),
  Notice(Sensitive<String>),
  Ok(EventId, bool, Sensitive<String>),
  Count(Sensitive<String>, Count),
  Auth(Sensitive<String>),
  NegMsg(Sensitive<String>, Sensitive<Vec<u8>>),
  NegErr(Sensitive<String>, Sensitive<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Count {
  pub count: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub approximate: Option<bool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub limited: Option<bool>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelayInfo {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub name: Option<Sensitive<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub description: Option<Sensitive<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub pubkey: Option<Pubkey>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub contact: Option<Sensitive<String>>,
  #[serde(default)]
  pub supported_nips: Vec<u16>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub software: Option<Sensitive<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub version: Option<Sensitive<String>>,
}

pub type WireError = JsonInputError;

/// The routing fields of a relay EVENT frame whose event did not decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventFrameHead {
  pub subscription: Sensitive<String>,
  /// Set only when the frame is exactly `["EVENT", subscription, {..}]` and
  /// the object has one `id` of 64 hex digits, in any case. It names the event
  /// for isolation only: an uppercase digit still fails the strict decode.
  pub id: Option<EventId>,
  /// Set under the same frame condition when the object has one `created_at` that is a `u64`.
  /// The kind 5 history walk moves its cursor by it.
  pub created_at: Option<u64>,
}

/// Read only the subscription, the event `id` and its `created_at` of an EVENT frame, for a
/// caller that must isolate an event it cannot decode. Everything else,
/// content included, is skipped without being copied or kept. The frame
/// must still be a bounded, valid JSON array. Returns `None` for any other
/// frame, so the caller keeps treating it as a protocol error.
pub fn peek_event_frame(input: &[u8], max_bytes: usize) -> Option<EventFrameHead> {
  #[derive(Deserialize)]
  struct Head {
    id: String,
  }
  #[derive(Deserialize)]
  struct Time {
    created_at: u64,
  }
  let mut fields = decode_json::<Vec<&RawValue>>(input, max_bytes)
    .ok()?
    .into_iter();
  // An owned string, as the strict parser reads it, so both accept the same
  // JSON escapes in the verb.
  let name: String = serde_json::from_str(fields.next()?.get()).ok()?;
  if name != "EVENT" {
    return None;
  }
  let subscription: String = serde_json::from_str(fields.next()?.get()).ok()?;
  let event = fields
    .next()
    .filter(|_| fields.len() == 0)
    // Serde reads a sequence as a one-field struct; only an object is an event.
    .filter(|event| event.get().starts_with('{'));
  // A relay can store an event with an uppercase hex `id`, list it in NEG and
  // serve it for the lowercase ID asked for, so the case is folded here.
  let id = event
    .and_then(|event| serde_json::from_str::<Head>(event.get()).ok())
    .map(|head| head.id)
    // An ID is 64 bytes: do not copy a longer string just to fold its case.
    .filter(|id| id.len() == 64)
    .and_then(|id| id.to_ascii_lowercase().parse().ok());
  let created_at = event
    .and_then(|event| serde_json::from_str::<Time>(event.get()).ok())
    .map(|time| time.created_at);
  Some(EventFrameHead {
    subscription: Sensitive::new(subscription),
    id,
    created_at,
  })
}

struct Frame<'a>(std::vec::IntoIter<&'a RawValue>);

impl<'a> Frame<'a> {
  fn parse(input: &'a [u8], max_bytes: usize) -> Result<(String, Self), WireError> {
    // Borrow raw arguments to preserve object shape and duplicate fields until decoding.
    let mut values = Self(decode_json::<Vec<&RawValue>>(input, max_bytes)?.into_iter());
    Ok((values.take()?, values))
  }

  fn take<T: DeserializeOwned>(&mut self) -> Result<T, WireError> {
    let bytes = self.raw()?;
    decode_json(bytes, bytes.len())
  }

  fn raw(&mut self) -> Result<&'a [u8], WireError> {
    Ok(self.0.next().ok_or(WireError::Invalid)?.get().as_bytes())
  }

  fn event(&mut self) -> Result<Event, WireError> {
    let bytes = self.raw()?;
    Event::from_json(bytes, bytes.len())
  }

  fn hex(&mut self) -> Result<Sensitive<Vec<u8>>, WireError> {
    hex::decode(self.take::<String>()?)
      .map(Sensitive::new)
      .map_err(|_| WireError::Invalid)
  }

  fn filters(&mut self) -> Result<Vec<Filter>, WireError> {
    if self.0.len() == 0 {
      return Err(WireError::Invalid);
    }
    (0..self.0.len()).map(|_| self.take()).collect()
  }

  fn finish<T>(self, value: T) -> Result<T, WireError> {
    if self.0.len() == 0 {
      Ok(value)
    } else {
      Err(WireError::Invalid)
    }
  }
}

fn filtered_frame(name: &str, id: &Sensitive<String>, filters: &[Filter]) -> Value {
  let mut frame = vec![json!(name), json!(id)];
  frame.extend(filters.iter().map(|filter| json!(filter)));
  Value::Array(frame)
}

impl ClientMessage {
  pub fn from_json(input: &str) -> Result<Self, WireError> {
    Self::from_wire(input.as_bytes(), DEFAULT_INPUT_BYTES)
  }

  pub fn from_wire(input: &[u8], max_bytes: usize) -> Result<Self, WireError> {
    let (name, mut frame) = Frame::parse(input, max_bytes)?;
    let message = match name.as_str() {
      "REQ" => Self::Req(frame.take()?, frame.filters()?),
      "CLOSE" => Self::Close(frame.take()?),
      "EVENT" => Self::Event(frame.event()?),
      "COUNT" => Self::Count(frame.take()?, frame.filters()?),
      "AUTH" => Self::Auth(frame.event()?),
      "NEG-OPEN" => Self::NegOpen(frame.take()?, frame.take()?, frame.hex()?),
      "NEG-MSG" => Self::NegMsg(frame.take()?, frame.hex()?),
      "NEG-CLOSE" => Self::NegClose(frame.take()?),
      _ => return Err(WireError::Invalid),
    };
    frame.finish(message)
  }

  pub fn to_json(&self) -> String {
    match self {
      Self::Req(id, filters) => filtered_frame("REQ", id, filters),
      Self::Close(id) => json!(["CLOSE", id]),
      Self::Event(event) => json!(["EVENT", event]),
      Self::Count(id, filters) => filtered_frame("COUNT", id, filters),
      Self::Auth(event) => json!(["AUTH", event]),
      Self::NegOpen(id, filter, frame) => {
        json!(["NEG-OPEN", id, filter, hex::encode(frame.expose())])
      }
      Self::NegMsg(id, frame) => json!(["NEG-MSG", id, hex::encode(frame.expose())]),
      Self::NegClose(id) => json!(["NEG-CLOSE", id]),
    }
    .to_string()
  }
}

impl RelayMessage {
  pub fn from_json(input: &str) -> Result<Self, WireError> {
    Self::from_wire(input.as_bytes(), DEFAULT_INPUT_BYTES)
  }

  pub fn from_wire(input: &[u8], max_bytes: usize) -> Result<Self, WireError> {
    let (name, mut frame) = Frame::parse(input, max_bytes)?;
    let message = match name.as_str() {
      "EVENT" => Self::Event(frame.take()?, frame.event()?),
      "EOSE" => Self::Eose(frame.take()?),
      "CLOSED" => Self::Closed(frame.take()?, frame.take()?),
      "NOTICE" => Self::Notice(frame.take()?),
      "OK" => Self::Ok(frame.take()?, frame.take()?, frame.take()?),
      "COUNT" => Self::Count(frame.take()?, frame.take()?),
      "AUTH" => Self::Auth(frame.take()?),
      "NEG-MSG" => Self::NegMsg(frame.take()?, frame.hex()?),
      "NEG-ERR" => Self::NegErr(frame.take()?, frame.take()?),
      _ => return Err(WireError::Invalid),
    };
    frame.finish(message)
  }

  pub fn to_json(&self) -> String {
    match self {
      Self::Event(id, event) => json!(["EVENT", id, event]),
      Self::Eose(id) => json!(["EOSE", id]),
      Self::Closed(id, reason) => json!(["CLOSED", id, reason]),
      Self::Notice(reason) => json!(["NOTICE", reason]),
      Self::Ok(id, accepted, reason) => json!(["OK", id, accepted, reason]),
      Self::Count(id, count) => json!(["COUNT", id, count]),
      Self::Auth(challenge) => json!(["AUTH", challenge]),
      Self::NegMsg(id, frame) => json!(["NEG-MSG", id, hex::encode(frame.expose())]),
      Self::NegErr(id, reason) => json!(["NEG-ERR", id, reason]),
    }
    .to_string()
  }
}
