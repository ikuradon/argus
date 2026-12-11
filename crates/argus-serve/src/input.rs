use std::{collections::HashSet, fmt};

use http_body_util::BodyExt;
use hyper::{body::Incoming, header};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::{Failure, Result};

/// Count a value before decoding it into any request or response type.
pub(crate) fn preflight(input: &[u8]) -> Result<()> {
  let mut budget = 8192;
  let mut deserializer = serde_json::Deserializer::from_slice(input);
  Shape {
    depth: 0,
    budget: &mut budget,
  }
  .deserialize(&mut deserializer)
  .and_then(|()| deserializer.end())
  .map_err(|_| Failure::INVALID)
}

struct Shape<'a> {
  depth: u8,
  budget: &'a mut usize,
}

impl Shape<'_> {
  fn charge<E: de::Error>(&mut self) -> std::result::Result<(), E> {
    *self.budget = self
      .budget
      .checked_sub(1)
      .ok_or_else(|| E::custom("JSON element limit"))?;
    Ok(())
  }

  fn child(&mut self) -> Shape<'_> {
    Shape {
      depth: self.depth + 1,
      budget: self.budget,
    }
  }
}

impl<'de> DeserializeSeed<'de> for Shape<'_> {
  type Value = ();

  fn deserialize<D: de::Deserializer<'de>>(mut self, de: D) -> std::result::Result<(), D::Error> {
    if self.depth > 32 {
      return Err(de::Error::custom("JSON depth limit"));
    }
    self.charge()?;
    de.deserialize_any(self)
  }
}

impl<'de> Visitor<'de> for Shape<'_> {
  type Value = ();

  fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("a bounded JSON value with unique object keys")
  }

  fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<(), E> {
    Ok(())
  }
  fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<(), E> {
    Ok(())
  }
  fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<(), E> {
    Ok(())
  }
  fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<(), E> {
    Ok(())
  }
  fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<(), E> {
    Ok(())
  }
  fn visit_unit<E: de::Error>(self) -> std::result::Result<(), E> {
    Ok(())
  }

  fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> std::result::Result<(), S::Error> {
    while seq.next_element_seed(self.child())?.is_some() {}
    Ok(())
  }

  fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> std::result::Result<(), M::Error> {
    let mut keys = HashSet::new();
    while let Some(key) = map.next_key::<String>()? {
      self.charge()?;
      if !keys.insert(key) {
        return Err(de::Error::custom("duplicate JSON key"));
      }
      map.next_value_seed(self.child())?;
    }
    Ok(())
  }
}

pub(crate) const INPUT_LARGE: Failure =
  Failure::new(413, "body_too_large", "invalid: body too large");

pub(crate) fn check_length(headers: &hyper::HeaderMap, max: usize) -> Result<()> {
  if let Some(value) = headers.get(header::CONTENT_LENGTH)
    && value
      .to_str()
      .ok()
      .and_then(|n| n.parse::<u64>().ok())
      .is_none_or(|n| n > max as u64)
  {
    return Err(INPUT_LARGE);
  }
  Ok(())
}

pub(crate) async fn body_bytes(mut body: Incoming, max: usize) -> Result<Vec<u8>> {
  let mut bytes = Vec::new();
  while let Some(frame) = body.frame().await {
    let frame = frame.map_err(|_| Failure::INVALID)?;
    if let Some(data) = frame.data_ref() {
      if data.len() > max - bytes.len() {
        return Err(INPUT_LARGE);
      }
      bytes.extend_from_slice(data);
    }
  }
  Ok(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn json_preflight_rejects_duplicates_before_typed_decoding() {
    assert!(preflight(br##"["REQ","id",{"#t":[],"\u0023t":[]}]"##).is_err());
    assert!(preflight(br#"{"outer":{"a":1,"a":2}}"#).is_err());
    assert!(preflight(&format!("{}0{}", "[".repeat(32), "]".repeat(32)).into_bytes()).is_ok());
    assert!(preflight(&format!("{}0{}", "[".repeat(33), "]".repeat(33)).into_bytes()).is_err());
    assert!(preflight(serde_json::to_string(&vec![0; 8191]).unwrap().as_bytes()).is_ok());
    assert!(preflight(serde_json::to_string(&vec![0; 8192]).unwrap().as_bytes()).is_err());
  }
}
