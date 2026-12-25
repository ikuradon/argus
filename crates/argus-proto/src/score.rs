//! A score record: what the scorer writes to the score spool and what ingest journals as
//! `IndexOp::Annotate` (design §5.3–§5.4).
//!
//! One line of `score-spool/<20-digit counter>.jsonl`:
//! `{"id": hex, "ml": {"v", "spam", "nsfw"} | null, "emb": {"v", "q": base64 int8[d] | null, "s": f32 | null} | null}`.
//! `ml` carries the spam and NSFW percentages (0–100, uncalibrated) of one model version; `emb` the
//! int8 vector of one embedding model version and its scale (`q` and `s` both absent: the cleaned
//! text was empty, the post is done for that version and has no vector).

use argus_nostr::EventId;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The longest model version string a record may carry.
pub const MAX_VERSION_BYTES: usize = 128;
/// The most dimensions a vector may have.
pub const MAX_DIMENSIONS: usize = 4096;
/// The longest spool line ingest reads (a 4096-d vector in base64 is ~5.5 KB).
pub const MAX_SCORE_LINE_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreRecord {
  pub id: EventId,
  #[serde(default)]
  pub ml: Option<MlScore>,
  #[serde(default)]
  pub emb: Option<EmbScore>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MlScore {
  pub v: String,
  pub spam: u8,
  pub nsfw: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbScore {
  pub v: String,
  #[serde(default, with = "base64_i8")]
  pub q: Option<Vec<i8>>,
  #[serde(default)]
  pub s: Option<f32>,
}

// The scale is finite in every checked record, so equality is reflexive.
impl Eq for EmbScore {}
impl Eq for ScoreRecord {}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum ScoreError {
  #[error("a score record carries neither ml nor emb")]
  Empty,
  #[error("a model version is empty, too long or not printable ASCII")]
  Version,
  #[error("a score is above 100")]
  Range,
  #[error("a vector and its scale must come together, finite and of 1 to 4096 dimensions")]
  Vector,
}

fn version_ok(version: &str) -> bool {
  !version.is_empty()
    && version.len() <= MAX_VERSION_BYTES
    && version.bytes().all(|b| b.is_ascii_graphic())
}

impl ScoreRecord {
  /// Parse one spool line and check it.
  pub fn parse(line: &[u8]) -> Result<Self, ScoreParseError> {
    let record: Self = serde_json::from_slice(line).map_err(|_| ScoreParseError::Json)?;
    record.check().map_err(ScoreParseError::Invalid)?;
    Ok(record)
  }

  pub fn check(&self) -> Result<(), ScoreError> {
    if self.ml.is_none() && self.emb.is_none() {
      return Err(ScoreError::Empty);
    }
    if let Some(ml) = &self.ml {
      if !version_ok(&ml.v) {
        return Err(ScoreError::Version);
      }
      if ml.spam > 100 || ml.nsfw > 100 {
        return Err(ScoreError::Range);
      }
    }
    if let Some(emb) = &self.emb {
      if !version_ok(&emb.v) {
        return Err(ScoreError::Version);
      }
      match (&emb.q, emb.s) {
        (None, None) => (),
        (Some(q), Some(s)) if (1..=MAX_DIMENSIONS).contains(&q.len()) && s.is_finite() => (),
        _ => return Err(ScoreError::Vector),
      }
    }
    Ok(())
  }

  /// The JSON line of this record, without the newline.
  pub fn to_line(&self) -> Vec<u8> {
    serde_json::to_vec(self).expect("score records serialize")
  }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum ScoreParseError {
  #[error("score record is not valid JSON of the record shape")]
  Json,
  #[error(transparent)]
  Invalid(ScoreError),
}

mod base64_i8 {
  use super::*;

  pub fn serialize<S: Serializer>(
    value: &Option<Vec<i8>>,
    serializer: S,
  ) -> Result<S::Ok, S::Error> {
    match value {
      None => serializer.serialize_none(),
      Some(values) => {
        let bytes: Vec<u8> = values.iter().map(|&v| v as u8).collect();
        serializer.serialize_some(&STANDARD.encode(bytes))
      }
    }
  }

  pub fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
  ) -> Result<Option<Vec<i8>>, D::Error> {
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
      return Ok(None);
    };
    let bytes = STANDARD
      .decode(text.as_bytes())
      .map_err(serde::de::Error::custom)?;
    Ok(Some(bytes.into_iter().map(|b| b as i8).collect()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn id() -> EventId {
    EventId::from_bytes([7; 32])
  }

  #[test]
  fn records_round_trip_through_their_line() {
    let record = ScoreRecord {
      id: id(),
      ml: Some(MlScore {
        v: "laya-1".into(),
        spam: 12,
        nsfw: 100,
      }),
      emb: Some(EmbScore {
        v: "ruri130m-x".into(),
        q: Some(vec![-128, -1, 0, 1, 127]),
        s: Some(0.012_5),
      }),
    };
    let line = record.to_line();
    let text = String::from_utf8(line.clone()).unwrap();
    assert!(text.contains("\"q\":\"gP8AAX8=\""), "{text}");
    assert_eq!(ScoreRecord::parse(&line).unwrap(), record);
    let empty = ScoreRecord {
      id: id(),
      ml: None,
      emb: Some(EmbScore {
        v: "r".into(),
        q: None,
        s: None,
      }),
    };
    assert_eq!(ScoreRecord::parse(&empty.to_line()).unwrap(), empty);
    let only_id = format!(
      r#"{{"id":"{}","ml":{{"v":"a","spam":1,"nsfw":2}}}}"#,
      id().to_hex()
    );
    assert!(
      ScoreRecord::parse(only_id.as_bytes())
        .unwrap()
        .emb
        .is_none()
    );
  }

  #[test]
  fn bad_records_are_refused() {
    let hex = id().to_hex();
    for (line, error) in [
      (
        format!(r#"{{"id":"{hex}"}}"#),
        ScoreParseError::Invalid(ScoreError::Empty),
      ),
      (
        format!(r#"{{"id":"{hex}","ml":{{"v":"","spam":1,"nsfw":2}}}}"#),
        ScoreParseError::Invalid(ScoreError::Version),
      ),
      (
        format!(r#"{{"id":"{hex}","ml":{{"v":"a b","spam":1,"nsfw":2}}}}"#),
        ScoreParseError::Invalid(ScoreError::Version),
      ),
      (
        format!(r#"{{"id":"{hex}","ml":{{"v":"a","spam":101,"nsfw":2}}}}"#),
        ScoreParseError::Invalid(ScoreError::Range),
      ),
      (
        format!(r#"{{"id":"{hex}","emb":{{"v":"a","q":"AAE=","s":null}}}}"#),
        ScoreParseError::Invalid(ScoreError::Vector),
      ),
      (
        format!(r#"{{"id":"{hex}","emb":{{"v":"a","q":"","s":1.0}}}}"#),
        ScoreParseError::Invalid(ScoreError::Vector),
      ),
      (
        format!(r#"{{"id":"{hex}","ml":{{"v":"a","spam":1,"nsfw":2}},"x":1}}"#),
        ScoreParseError::Json,
      ),
      (r#"{"id":"zz","ml":null}"#.to_owned(), ScoreParseError::Json),
      (
        format!(r#"{{"id":"{hex}","emb":{{"v":"a","q":"!!","s":1.0}}}}"#),
        ScoreParseError::Json,
      ),
    ] {
      assert_eq!(ScoreRecord::parse(line.as_bytes()), Err(error), "{line}");
    }
  }
}
