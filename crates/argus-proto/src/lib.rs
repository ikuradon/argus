mod reaction;
pub mod score;
mod serve_config;
pub use reaction::{Reaction, ReactionKind, ReactionProgress, ReactionTarget};
pub use score::{EmbScore, MlScore, ScoreRecord};
pub use serve_config::{LiveAccess, MirrorMode, OpenSearchConfig, SemanticConfig, ServeConfig};
use std::collections::BTreeMap;
use std::io::BufRead;

use argus_nostr::{Event, EventId, Sensitive};
pub use argus_nostr::{JsonInputError, decode_json};
use serde::{
  Deserialize, Deserializer, Serialize,
  de::{MapAccess, Visitor, value::MapAccessDeserializer},
};

pub const FUTURE_TOLERANCE_SECONDS: u64 = 15 * 60;
pub const WIRE_VERSION: u16 = 1;

/// Version 1 readers ignore additive fields and reject a different major version.
/// New required fields and new enum variants require a coordinated upgrade.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct Version;

impl TryFrom<u16> for Version {
  type Error = &'static str;

  fn try_from(value: u16) -> Result<Self, Self::Error> {
    if value == WIRE_VERSION {
      Ok(Self)
    } else {
      Err("unsupported Argus message version")
    }
  }
}

impl From<Version> for u16 {
  fn from(_: Version) -> Self {
    WIRE_VERSION
  }
}

pub type SourceId = Sensitive<String>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
  Live,
  Catchup,
  Reconcile,
  Spool,
  RelayBackfill,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourcedEvent {
  pub version: Version,
  #[serde(deserialize_with = "deserialize_event_object")]
  pub event: Event,
  pub source_id: SourceId,
  pub received_at: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub acquisition_started_at: Option<u64>,
  pub via: Via,
  /// The relay delivered this copy in answer to a request for this exact ID (`REQ {ids}`). Only
  /// such a copy can show that the source's stored copy of the ID is bad
  /// (docs/history/invalid-rule.md). Left out when false, so staged and spooled records keep their format.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub exact_id: bool,
}

fn deserialize_event_object<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Event, D::Error> {
  struct EventObject;

  impl<'de> Visitor<'de> for EventObject {
    type Value = Event;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter.write_str("an event object")
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Event, M::Error> {
      Event::deserialize(MapAccessDeserializer::new(map))
    }
  }

  deserializer.deserialize_map(EventObject)
}

#[derive(Debug, thiserror::Error)]
pub enum SpoolReadError {
  #[error("cannot read spool record")]
  Read,
  #[error(transparent)]
  Json(#[from] JsonInputError),
}

impl SourcedEvent {
  pub fn from_json(input: &[u8], max_bytes: usize) -> Result<Self, JsonInputError> {
    decode_json(input, max_bytes)
  }

  /// Read one JSONL record without buffering beyond the limit plus one byte.
  /// Oversized lines are consumed so the next call starts at the next record.
  pub fn read_spool_record(
    reader: &mut impl BufRead,
    max_bytes: usize,
  ) -> Result<Option<Self>, SpoolReadError> {
    argus_nostr::read_jsonl(reader, max_bytes)
      .map_err(|_| SpoolReadError::Read)?
      .map(|line| Ok(Self::from_json(&line?, max_bytes)?))
      .transpose()
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Window {
  pub since: u64,
  pub until: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourcePosition {
  pub live: Option<u64>,
  pub spool: Option<u64>,
}

/// Position in an immutable, published spool file within a configured spool.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpoolPosition {
  pub file: String,
  pub offset: u64,
  pub complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Basis {
  pub generation: u64,
  pub position: SourcePosition,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReconcileRequest {
  pub version: Version,
  pub source_id: SourceId,
  pub window: Window,
  pub kind: Option<u16>,
  /// The most local rows the asker can use (its NEG limit). The snapshot stops as soon as the
  /// window holds more and answers `over_limit` instead of the rows. `None`: no
  /// limit.
  #[serde(default)]
  pub limit: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReconcileSnapshot {
  pub version: Version,
  pub basis: Basis,
  /// Highest document sequence in the baseline commit.
  #[serde(default)]
  pub max_seq: u64,
  pub items: Vec<(u64, EventId)>,
  pub exclusions: Vec<(EventId, Exclusion)>,
  /// The window holds more local rows than the request's `limit`: `items` and `exclusions` are
  /// empty, and the window is to be split.
  #[serde(default)]
  pub over_limit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotError {
  Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Exclusion {
  pub reason: ExclusionReason,
  pub judge_version: u64,
  pub reversible: bool,
  /// Earliest wall time to retry, where a timeout alone is sufficient.
  pub until: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
  Future,
  Size,
  Kind,
  Denied,
  Other,
  Expired,
  Tombstoned,
  Replaced,
}

impl ExclusionReason {
  pub const fn label(self) -> &'static str {
    match self {
      Self::Future => "future",
      Self::Size => "size",
      Self::Kind => "kind",
      Self::Denied => "denied",
      Self::Other => "other",
      Self::Expired => "expired",
      Self::Tombstoned => "tombstoned",
      Self::Replaced => "replaced",
    }
  }
}

#[derive(Clone, Copy)]
pub enum SkipReason {
  Excluded(ExclusionReason),
  Invalid(Rejection),
}

impl SkipReason {
  pub const fn label(self) -> &'static str {
    match self {
      Self::Excluded(reason) => reason.label(),
      Self::Invalid(Rejection::Id) => "invalid_id",
      Self::Invalid(Rejection::MALFORMED) => "malformed",
      Self::Invalid(_) => "invalid_signature",
    }
  }
}

#[derive(Default)]
pub struct Resolution {
  pub known: Vec<EventId>,
  pub originals: Vec<Event>,
  pub excluded: Vec<(EventId, SkipReason)>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceControl {
  pub version: Version,
  pub source_id: SourceId,
  #[serde(flatten)]
  pub action: SourceAction,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SourceAction {
  UpdatePosition {
    position: SourcePosition,
  },
  Reconcile {
    window: Window,
    /// The kind of the window the absent IDs were found in. Left out by older senders; then the
    /// writer looks an ID that is not a document up among the source's kind 5 events.
    #[serde(default)]
    kind: Option<u16>,
    basis: Basis,
    #[serde(default)]
    max_seq: u64,
    #[serde(default)]
    basis_at: u64,
    absent: Vec<EventId>,
    checked_at: u64,
  },
  /// Upstream events this source delivered in a shape Argus cannot decode.
  /// They are recorded as rejected for this source only. They are never a
  /// deletion, never absence and never a reason to remove an original.
  Malformed {
    ids: Vec<EventId>,
    recorded_at: u64,
  },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
  Id,
  Signature,
  Future,
  Size,
  Kind,
  Denied,
  Other,
}

impl Rejection {
  /// Stored for an upstream event that could not be decoded at all. It reuses
  /// `Other`, which no judge stores as an invalid record, so that a metadata
  /// file written by this version still opens after a rollback.
  pub const MALFORMED: Self = Self::Other;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verdict {
  Accept,
  Reject {
    reason: Rejection,
    judge: Sensitive<String>,
    version: u64,
  },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Annotation {
  Number(serde_json::Number),
  Label(Sensitive<String>),
}

pub type Annotations = BTreeMap<String, Annotation>;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Judged {
  pub sourced: SourcedEvent,
  pub verdict: Verdict,
  pub annotations: Annotations,
  pub judge_version: u64,
}

impl std::fmt::Debug for Judged {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Judged")
      .field("sourced", &self.sourced)
      .field("verdict", &self.verdict)
      .field("judge_version", &self.judge_version)
      .finish_non_exhaustive()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_nostr::{Pubkey, Signature};
  use serde_json::{json, to_value};

  fn round_trip<T>(value: &T)
  where
    T: Serialize + serde::de::DeserializeOwned + Eq + std::fmt::Debug,
  {
    assert_eq!(
      &serde_json::from_slice::<T>(&serde_json::to_vec(value).unwrap()).unwrap(),
      value
    );
  }

  #[test]
  fn boundary_round_trip_and_version_compatibility() {
    let source_id = SourceId::new("fixture".into());
    let sourced = SourcedEvent {
      version: Version,
      event: Event {
        id: EventId::from_bytes([1; 32]),
        pubkey: Pubkey::from_bytes([2; 32]),
        created_at: 42,
        kind: 1,
        tags: vec![],
        content: Sensitive::new("synthetic text".into()),
        sig: Signature::from_bytes([3; 64]),
      },
      source_id: source_id.clone(),
      received_at: 50,
      acquisition_started_at: Some(35),
      via: Via::Live,
      exact_id: false,
    };
    let control = SourceControl {
      version: Version,
      source_id,
      action: SourceAction::UpdatePosition {
        position: SourcePosition::default(),
      },
    };
    round_trip(&sourced);
    // `exact_id` is left out when false (older records and readers see no change) and kept when
    // true.
    assert!(
      !serde_json::to_string(&sourced)
        .unwrap()
        .contains("exact_id")
    );
    round_trip(&SourcedEvent {
      exact_id: true,
      ..sourced.clone()
    });
    round_trip(&control);
    let window = Window {
      since: 1,
      until: 60,
    };
    let basis = Basis {
      generation: 2,
      position: SourcePosition {
        live: Some(50),
        spool: None,
      },
    };
    let id = sourced.event.id;
    round_trip(&SourceControl {
      version: Version,
      source_id: control.source_id.clone(),
      action: SourceAction::Reconcile {
        window,
        kind: Some(5),
        basis,
        max_seq: 1,
        basis_at: 50,
        absent: vec![id],
        checked_at: 61,
      },
    });
    // A removal from a sender that predates `kind` reads as one of unknown kind.
    let older: SourceControl = serde_json::from_value(serde_json::json!({
      "version": 1,
      "source_id": "relay",
      "action": "reconcile",
      "window": {"since": 1, "until": 60},
      "basis": {"generation": 2, "position": {"live": 50, "spool": null}},
      "absent": [id],
      "checked_at": 61,
    }))
    .unwrap();
    assert!(matches!(
      older.action,
      SourceAction::Reconcile { kind: None, .. }
    ));
    round_trip(&ReconcileRequest {
      version: Version,
      source_id: control.source_id.clone(),
      window,
      kind: Some(5),
      limit: Some(4),
    });
    round_trip(&ReconcileSnapshot {
      version: Version,
      basis,
      max_seq: 1,
      items: vec![(42, id)],
      exclusions: vec![(
        id,
        Exclusion {
          reason: ExclusionReason::Denied,
          judge_version: 3,
          reversible: true,
          until: None,
        },
      )],
      over_limit: false,
    });
    round_trip(&Judged {
      sourced: sourced.clone(),
      verdict: Verdict::Accept,
      annotations: Annotations::new(),
      judge_version: 3,
    });

    let mut v = to_value(&sourced).unwrap();
    v["optional_future_field"] = json!({"foo": 1});
    assert_eq!(
      serde_json::from_value::<SourcedEvent>(v.clone()).unwrap(),
      sourced
    );
    let mut old = v.clone();
    old
      .as_object_mut()
      .unwrap()
      .remove("acquisition_started_at");
    assert!(
      serde_json::from_value::<SourcedEvent>(old)
        .unwrap()
        .acquisition_started_at
        .is_none()
    );
    v["version"] = json!(2);
    assert!(serde_json::from_value::<SourcedEvent>(v.clone()).is_err());
    v.as_object_mut().unwrap().remove("version");
    assert!(serde_json::from_value::<SourcedEvent>(v).is_err());

    let mut control = to_value(control).unwrap();
    control["version"] = json!(9);
    assert!(serde_json::from_value::<SourceControl>(control).is_err());
  }

  #[test]
  fn spool_event_array_returns_a_redacted_json_error() {
    let event = json!([
      EventId::from_bytes([0; 32]),
      Pubkey::from_bytes([0; 32]),
      1,
      1,
      [],
      "synthetic private event",
      Signature::from_bytes([0; 64]),
    ]);
    let line = json!({
        "version": 1, "source_id": "fixture", "received_at": 51, "via": "spool",
        "event": event,
    });
    let line = format!("{line}\n");
    let mut reader = std::io::Cursor::new(line.as_bytes());
    let error = SourcedEvent::read_spool_record(&mut reader, line.len()).unwrap_err();
    assert_eq!(error.to_string(), "invalid JSON input");
    assert!(matches!(
      error,
      SpoolReadError::Json(JsonInputError::Invalid)
    ));
  }

  #[test]
  fn spool_record_limit_precedes_json_and_recovers_at_next_line() {
    let short = json!({
        "version": 1, "source_id": "spool", "received_at": 51, "via": "spool",
        "event": {
            "id": EventId::from_bytes([0; 32]), "pubkey": Pubkey::from_bytes([0; 32]),
            "created_at": 1, "kind": 1, "tags": [], "content": "",
            "sig": Signature::from_bytes([0; 64]),
        },
    })
    .to_string();
    let limit = short.len();
    let mut input = vec![0xff; 2 * 1024 * 1024];
    input.push(b'\n');
    input.extend_from_slice(short.as_bytes());
    input.push(b'\n');
    input.extend_from_slice(short.as_bytes());
    input.push(b' ');
    let mut cursor = std::io::Cursor::new(input);
    assert!(matches!(
      SourcedEvent::read_spool_record(&mut cursor, limit),
      Err(SpoolReadError::Json(JsonInputError::TooLarge))
    ));
    assert!(
      SourcedEvent::read_spool_record(&mut cursor, limit)
        .unwrap()
        .is_some()
    );
    assert!(matches!(
      SourcedEvent::read_spool_record(&mut cursor, limit),
      Err(SpoolReadError::Json(JsonInputError::TooLarge))
    ));
    assert!(
      SourcedEvent::read_spool_record(&mut cursor, limit)
        .unwrap()
        .is_none()
    );
  }
}
