//! The byte forms of the `event` and `doc` rows and of the composite keys of events.redb.
//!
//! - `event`: `flags(1) pubkey(32) sig(64) created_at LE(8) kind LE(2) body`. The body holds the tags
//!   and the content as varint counts and lengths; it is zstd-compressed (flag bit 0) when it is
//!   above [`ZSTD_ABOVE`] bytes and the result is smaller. The id is the key. The records take about
//!   half the bytes of the same events as JSON.
//! - `doc`: varints and the author; small and rewritten on every change of the document. Schema 2
//!   adds a trailing `emb_v` (the number of the embedding version, [`super::EMB_VERSION`]) only to a
//!   row that has one, so every schema 1 row is a schema 2 row without it. Schema 3 adds the four
//!   reaction steps behind it in the same way (with `emb_v` as 0 if there is none).
//! - `vector`: `version no LE(2) scale f32 LE(4) int8[d]`.
//!
//! A row that does not decode is corruption: an error, never a panic.

use std::io::Read;

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_proto::Annotations;
use thiserror::Error;

/// Bodies above this many bytes are compressed.
pub(crate) const ZSTD_ABOVE: usize = 512;
const ZSTD_LEVEL: i32 = 3;
const COMPRESSED: u8 = 1;
const HEADER: usize = 1 + 32 + 64 + 8 + 2;
/// The most bytes a decompressed body may have: far above the input limit of an event.
const BODY_LIMIT: u64 = 64 << 20;

#[derive(Debug, Error)]
#[error("events.redb row does not decode: {0}")]
pub struct Corrupt(pub &'static str);

fn varint(out: &mut Vec<u8>, mut value: u64) {
  loop {
    let byte = (value & 0x7f) as u8;
    value >>= 7;
    if value == 0 {
      out.push(byte);
      return;
    }
    out.push(byte | 0x80);
  }
}

fn read_varint(input: &mut &[u8]) -> Result<u64, Corrupt> {
  let mut value = 0u64;
  let mut shift = 0;
  loop {
    let (&byte, rest) = input.split_first().ok_or(Corrupt("truncated varint"))?;
    *input = rest;
    if shift == 63 && byte > 1 {
      return Err(Corrupt("varint overflow"));
    }
    value |= u64::from(byte & 0x7f) << shift;
    if byte & 0x80 == 0 {
      return Ok(value);
    }
    shift += 7;
    if shift > 63 {
      return Err(Corrupt("varint too long"));
    }
  }
}

fn take<'a>(input: &mut &'a [u8], len: u64) -> Result<&'a [u8], Corrupt> {
  let len = usize::try_from(len).map_err(|_| Corrupt("length"))?;
  if input.len() < len {
    return Err(Corrupt("truncated field"));
  }
  let (value, rest) = input.split_at(len);
  *input = rest;
  Ok(value)
}

fn string(input: &mut &[u8]) -> Result<String, Corrupt> {
  let len = read_varint(input)?;
  String::from_utf8(take(input, len)?.to_vec()).map_err(|_| Corrupt("string"))
}

fn body(event: &Event) -> Vec<u8> {
  let content = event.content.expose();
  let mut out = Vec::with_capacity(content.len() + 64);
  varint(&mut out, event.tags.len() as u64);
  for tag in &event.tags {
    varint(&mut out, tag.len() as u64);
    for value in tag {
      varint(&mut out, value.len() as u64);
      out.extend_from_slice(value.as_bytes());
    }
  }
  varint(&mut out, content.len() as u64);
  out.extend_from_slice(content.as_bytes());
  out
}

/// The `event` row of `event`.
pub(crate) fn encode_event(event: &Event) -> Vec<u8> {
  let plain = body(event);
  let (flags, body) = if plain.len() > ZSTD_ABOVE {
    match zstd::bulk::compress(&plain, ZSTD_LEVEL) {
      Ok(packed) if packed.len() < plain.len() => (COMPRESSED, packed),
      _ => (0, plain),
    }
  } else {
    (0, plain)
  };
  let mut out = Vec::with_capacity(HEADER + body.len());
  out.push(flags);
  out.extend_from_slice(event.pubkey.as_bytes());
  out.extend_from_slice(event.sig.as_bytes());
  out.extend_from_slice(&event.created_at.to_le_bytes());
  out.extend_from_slice(&event.kind.to_le_bytes());
  out.extend_from_slice(&body);
  out
}

/// The fixed fields of an `event` row, without its body.
pub(crate) struct EventHead {
  pub pubkey: Pubkey,
  pub created_at: u64,
  pub kind: u16,
}

pub(crate) fn event_head(bytes: &[u8]) -> Result<EventHead, Corrupt> {
  if bytes.len() < HEADER {
    return Err(Corrupt("short event"));
  }
  Ok(EventHead {
    pubkey: Pubkey::from_bytes(bytes[1..33].try_into().expect("32 bytes")),
    created_at: u64::from_le_bytes(bytes[97..105].try_into().expect("8 bytes")),
    kind: u16::from_le_bytes(bytes[105..107].try_into().expect("2 bytes")),
  })
}

pub(crate) fn decode_event(id: EventId, bytes: &[u8]) -> Result<Event, Corrupt> {
  let head = event_head(bytes)?;
  let flags = bytes[0];
  if flags & !COMPRESSED != 0 {
    return Err(Corrupt("event flags"));
  }
  let sig = Signature::from_bytes(bytes[33..97].try_into().expect("64 bytes"));
  let unpacked;
  let mut body: &[u8] = if flags & COMPRESSED != 0 {
    let mut out = Vec::new();
    zstd::stream::read::Decoder::new(&bytes[HEADER..])
      .map_err(|_| Corrupt("zstd"))?
      .take(BODY_LIMIT)
      .read_to_end(&mut out)
      .map_err(|_| Corrupt("zstd"))?;
    unpacked = out;
    &unpacked
  } else {
    &bytes[HEADER..]
  };
  let count = read_varint(&mut body)?;
  let mut tags = Vec::with_capacity(count.min(4096) as usize);
  for _ in 0..count {
    let values = read_varint(&mut body)?;
    let mut tag = Vec::with_capacity(values.min(64) as usize);
    for _ in 0..values {
      tag.push(string(&mut body)?);
    }
    tags.push(tag);
  }
  let content = string(&mut body)?;
  if !body.is_empty() {
    return Err(Corrupt("trailing event bytes"));
  }
  Ok(Event {
    id,
    pubkey: head.pubkey,
    created_at: head.created_at,
    kind: head.kind,
    tags,
    content: Sensitive::new(content),
    sig,
  })
}

/// The `doc` row: what changes with a document, and what the rules read of it without its event.
#[derive(Clone, Debug, PartialEq)]
pub struct DocRow {
  pub seq: u64,
  pub origin_seq: u64,
  pub judge_version: u64,
  pub created_at: u64,
  pub kind: u16,
  pub expiration: Option<u64>,
  pub author: Pubkey,
  /// Source numbers (`source_no`), ascending.
  pub sources: Vec<u16>,
  pub annotations: Annotations,
  /// The scoring version and its scores (design §5.4), written only by `IndexOp::Annotate`.
  pub ml: Option<Ml>,
  /// The number of the embedding version of the document ([`super::EMB_VERSION`]), written only by
  /// `IndexOp::Annotate`. Set with no `vector` row when the cleaned text was empty.
  pub emb_v: Option<u16>,
  /// The steps of the reaction counts, written only by `IndexOp::Steps` (schema 3).
  pub steps: argus_rules::Steps,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ml {
  pub version: String,
  pub spam: u8,
  pub nsfw: u8,
}

pub(crate) fn encode_doc(doc: &DocRow) -> Vec<u8> {
  let annotations = if doc.annotations.is_empty() {
    Vec::new()
  } else {
    serde_json::to_vec(&doc.annotations).expect("annotations serialize")
  };
  let mut out = Vec::with_capacity(64 + 2 * doc.sources.len() + annotations.len());
  varint(&mut out, doc.seq);
  varint(&mut out, doc.origin_seq);
  varint(&mut out, doc.judge_version);
  varint(&mut out, doc.created_at);
  varint(&mut out, u64::from(doc.kind));
  // 0 is none; an expiration of 0 is stored as 1.
  varint(
    &mut out,
    doc.expiration.map_or(0, |at| at.saturating_add(1)),
  );
  out.extend_from_slice(doc.author.as_bytes());
  varint(&mut out, doc.sources.len() as u64);
  for source in &doc.sources {
    out.extend_from_slice(&source.to_le_bytes());
  }
  varint(&mut out, annotations.len() as u64);
  out.extend_from_slice(&annotations);
  match &doc.ml {
    None => varint(&mut out, 0),
    Some(ml) => {
      varint(&mut out, ml.version.len() as u64 + 1);
      out.extend_from_slice(ml.version.as_bytes());
      out.push(ml.spam);
      out.push(ml.nsfw);
    }
  }
  let reacted = doc.steps != [0; 4];
  if doc.emb_v.is_some() || reacted {
    varint(&mut out, doc.emb_v.map_or(0, |no| u64::from(no) + 1));
  }
  if reacted {
    for step in doc.steps {
      varint(&mut out, u64::from(step));
    }
  }
  out
}

pub(crate) fn decode_doc(mut bytes: &[u8]) -> Result<DocRow, Corrupt> {
  let input = &mut bytes;
  let seq = read_varint(input)?;
  let origin_seq = read_varint(input)?;
  let judge_version = read_varint(input)?;
  let created_at = read_varint(input)?;
  let kind = u16::try_from(read_varint(input)?).map_err(|_| Corrupt("kind"))?;
  let expiration = match read_varint(input)? {
    0 => None,
    at => Some(at - 1),
  };
  let author = Pubkey::from_bytes(take(input, 32)?.try_into().expect("32 bytes"));
  let count = read_varint(input)?;
  let raw = take(input, count.checked_mul(2).ok_or(Corrupt("sources"))?)?;
  let sources = raw
    .as_chunks::<2>()
    .0
    .iter()
    .map(|pair| u16::from_le_bytes(*pair))
    .collect();
  let len = read_varint(input)?;
  let annotations = match take(input, len)? {
    [] => Annotations::new(),
    json => serde_json::from_slice(json).map_err(|_| Corrupt("annotations"))?,
  };
  let ml = match read_varint(input)? {
    0 => None,
    len => {
      let version =
        String::from_utf8(take(input, len - 1)?.to_vec()).map_err(|_| Corrupt("ml version"))?;
      let scores = take(input, 2)?;
      Some(Ml {
        version,
        spam: scores[0],
        nsfw: scores[1],
      })
    }
  };
  let emb_v = if input.is_empty() {
    None
  } else {
    match read_varint(input)? {
      0 => None,
      no => Some(u16::try_from(no - 1).map_err(|_| Corrupt("emb version"))?),
    }
  };
  let mut steps = [0; 4];
  if !input.is_empty() {
    for step in &mut steps {
      *step = u32::try_from(read_varint(input)?).map_err(|_| Corrupt("reaction step"))?;
    }
  }
  if !input.is_empty() {
    return Err(Corrupt("trailing doc bytes"));
  }
  Ok(DocRow {
    seq,
    origin_seq,
    judge_version,
    created_at,
    kind,
    expiration,
    author,
    sources,
    annotations,
    ml,
    emb_v,
    steps,
  })
}

/// A stored vector: int8 values and the scale that maps them back (`value * scale`).
#[derive(Clone, Debug, PartialEq)]
pub struct Vector {
  pub version: u16,
  pub scale: f32,
  pub values: Vec<i8>,
}

pub(crate) fn encode_vector(version: u16, scale: f32, values: &[i8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(6 + values.len());
  out.extend_from_slice(&version.to_le_bytes());
  out.extend_from_slice(&scale.to_le_bytes());
  out.extend(values.iter().map(|&v| v as u8));
  out
}

pub(crate) fn decode_vector(bytes: &[u8]) -> Result<Vector, Corrupt> {
  if bytes.len() < 7 {
    return Err(Corrupt("short vector"));
  }
  Ok(Vector {
    version: u16::from_le_bytes(bytes[..2].try_into().expect("2 bytes")),
    scale: f32::from_le_bytes(bytes[2..6].try_into().expect("4 bytes")),
    values: bytes[6..].iter().map(|&b| b as i8).collect(),
  })
}

/// Only the `seq` of a `doc` row (its first field).
pub(crate) fn doc_seq(mut bytes: &[u8]) -> Result<u64, Corrupt> {
  read_varint(&mut bytes)
}

/// `by_author` key: pubkey then id.
pub(crate) fn author_key(author: &Pubkey, id: &EventId) -> [u8; 64] {
  let mut key = [0; 64];
  key[..32].copy_from_slice(author.as_bytes());
  key[32..].copy_from_slice(id.as_bytes());
  key
}

/// The expiration a document is stored with: `u64::MAX` counts as none (part of the format: stores
/// were written so from the start), so a `by_expiry` key always decodes back to its row's value.
pub(crate) fn stored_expiration(event: &argus_nostr::Event) -> Option<u64> {
  argus_rules::expiration(event).filter(|&at| at != u64::MAX)
}

/// `by_expiry` key: big-endian expiration then id.
pub(crate) fn expiry_key(at: u64, id: &EventId) -> [u8; 40] {
  let mut key = [0; 40];
  key[..8].copy_from_slice(&at.to_be_bytes());
  key[8..].copy_from_slice(id.as_bytes());
  key
}

/// `by_source` key: big-endian source number and `created_at`, then id.
pub(crate) fn source_key(source: u16, created_at: u64, id: &EventId) -> [u8; 42] {
  let mut key = [0; 42];
  key[..2].copy_from_slice(&source.to_be_bytes());
  key[2..10].copy_from_slice(&created_at.to_be_bytes());
  key[10..].copy_from_slice(id.as_bytes());
  key
}

pub(crate) fn id_of(bytes: &[u8]) -> Result<EventId, Corrupt> {
  Ok(EventId::from_bytes(
    bytes.try_into().map_err(|_| Corrupt("id"))?,
  ))
}

/// The `gone` row: the removed id and when (UNIX seconds).
pub(crate) fn encode_gone(id: &EventId, at: u64) -> [u8; 40] {
  let mut row = [0; 40];
  row[..32].copy_from_slice(id.as_bytes());
  row[32..].copy_from_slice(&at.to_le_bytes());
  row
}

pub(crate) fn decode_gone(bytes: &[u8]) -> Result<(EventId, u64), Corrupt> {
  if bytes.len() != 40 {
    return Err(Corrupt("gone row"));
  }
  Ok((
    id_of(&bytes[..32])?,
    u64::from_le_bytes(bytes[32..].try_into().expect("8 bytes")),
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_proto::Annotation;

  fn event(content: &str, tags: Vec<Vec<String>>) -> Event {
    Event {
      id: EventId::from_bytes([3; 32]),
      pubkey: Pubkey::from_bytes([4; 32]),
      created_at: 1_700_000_123,
      kind: 30023,
      tags,
      content: Sensitive::new(content.into()),
      sig: Signature::from_bytes([5; 64]),
    }
  }

  #[test]
  fn events_round_trip_with_and_without_compression() {
    let small = event("日本語 short", vec![vec!["d".into(), "x".into()], vec![]]);
    let large = event(
      &"ねこ cat ".repeat(400),
      vec![vec!["t".into(), "a".repeat(300)], vec!["e".into()]],
    );
    for event in [small, large] {
      let bytes = encode_event(&event);
      let back = decode_event(event.id, &bytes).unwrap();
      assert_eq!(
        serde_json::to_vec(&back).unwrap(),
        serde_json::to_vec(&event).unwrap()
      );
      let head = event_head(&bytes).unwrap();
      assert_eq!(
        (head.pubkey, head.created_at, head.kind),
        (event.pubkey, event.created_at, event.kind)
      );
    }
    let large = encode_event(&event(&"x".repeat(5000), vec![]));
    assert_eq!(large[0], COMPRESSED);
    assert!(large.len() < 1000);
  }

  #[test]
  fn damaged_rows_are_errors() {
    let bytes = encode_event(&event("hello", vec![vec!["p".into(), "q".into()]]));
    for cut in [0, 10, HEADER, bytes.len() - 1] {
      assert!(decode_event(EventId::from_bytes([3; 32]), &bytes[..cut]).is_err());
    }
    let mut flagged = bytes.clone();
    flagged[0] = 0x80;
    assert!(decode_event(EventId::from_bytes([3; 32]), &flagged).is_err());
    let mut packed = encode_event(&event(&"y".repeat(5000), vec![]));
    let end = packed.len() - 4;
    packed[HEADER + 8..end].fill(0xff);
    assert!(decode_event(EventId::from_bytes([3; 32]), &packed).is_err());
    assert!(decode_doc(&[0x80]).is_err());
  }

  #[test]
  fn doc_rows_round_trip() {
    let mut annotations = Annotations::new();
    annotations.insert(
      "lang".into(),
      Annotation::Label(Sensitive::new("ja".into())),
    );
    annotations.insert("score".into(), Annotation::Number((-3).into()));
    for doc in [
      DocRow {
        seq: 1,
        origin_seq: 1,
        judge_version: 0,
        created_at: 0,
        kind: 1,
        expiration: None,
        author: Pubkey::from_bytes([1; 32]),
        sources: vec![0],
        annotations: Annotations::new(),
        ml: None,
        emb_v: None,
        steps: [0; 4],
      },
      DocRow {
        seq: u64::MAX,
        origin_seq: 77,
        judge_version: 12,
        created_at: 1_700_000_000,
        kind: 30023,
        expiration: Some(0),
        author: Pubkey::from_bytes([9; 32]),
        sources: vec![2, 7, 65535],
        annotations,
        ml: Some(Ml {
          version: "m1".into(),
          spam: 3,
          nsfw: 100,
        }),
        emb_v: Some(0),
        steps: [0; 4],
      },
      DocRow {
        seq: 5,
        origin_seq: 2,
        judge_version: 1,
        created_at: 9,
        kind: 1,
        expiration: None,
        author: Pubkey::from_bytes([2; 32]),
        sources: vec![1],
        annotations: Annotations::new(),
        ml: None,
        emb_v: Some(u16::MAX),
        steps: [0; 4],
      },
    ] {
      let bytes = encode_doc(&doc);
      assert_eq!(decode_doc(&bytes).unwrap(), doc);
      assert_eq!(doc_seq(&bytes).unwrap(), doc.seq);
    }
  }

  #[test]
  fn a_schema_one_row_is_a_schema_two_row_without_emb_v() {
    let doc = DocRow {
      seq: 3,
      origin_seq: 3,
      judge_version: 4,
      created_at: 5,
      kind: 1,
      expiration: None,
      author: Pubkey::from_bytes([1; 32]),
      sources: vec![0],
      annotations: Annotations::new(),
      ml: Some(Ml {
        version: "v".into(),
        spam: 1,
        nsfw: 2,
      }),
      emb_v: None,
      steps: [0; 4],
    };
    let bytes = encode_doc(&doc);
    // Exactly the bytes of schema 1 (no trailing field), which R3 decodes.
    assert_eq!(*bytes.last().unwrap(), 2);
    let mut zero = bytes.clone();
    zero.push(0);
    assert_eq!(decode_doc(&zero).unwrap(), doc);
    let mut extra = bytes.clone();
    extra.extend([1, 0]);
    assert!(decode_doc(&extra).is_err());
    let mut big = bytes;
    big.extend([0x82, 0x80, 0x04]);
    assert!(decode_doc(&big).is_err());
  }

  #[test]
  fn vectors_round_trip() {
    let bytes = encode_vector(3, -0.25, &[-128, 0, 127]);
    assert_eq!(bytes.len(), 9);
    assert_eq!(
      decode_vector(&bytes).unwrap(),
      Vector {
        version: 3,
        scale: -0.25,
        values: vec![-128, 0, 127]
      }
    );
    assert!(decode_vector(&bytes[..6]).is_err());
  }

  #[test]
  fn keys_sort_by_their_leading_number() {
    let id = EventId::from_bytes([0xff; 32]);
    let low = EventId::from_bytes([0; 32]);
    assert!(expiry_key(255, &id) < expiry_key(256, &low));
    assert!(source_key(1, u64::MAX, &id) < source_key(2, 0, &low));
    assert!(source_key(1, 255, &id) < source_key(1, 256, &low));
    let (back, at) = decode_gone(&encode_gone(&id, 42)).unwrap();
    assert_eq!((back, at), (id, 42));
  }
}
