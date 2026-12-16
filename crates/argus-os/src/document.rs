//! The OpenSearch document of an event.
//!
//! Fields (see [`crate::mapping`]): `id` and `pubkey` (lowercase hex), `kind`, `created_at`, `seq`,
//! `origin_seq`, `expiration` (absent when none), `content` ([`nfkc`]), and the keyword arrays `tag`,
//! `reply_to`, `root`, `mention`, `has`, `site`. The keyword values are the tantivy terms
//! (`argus_index::DerivedTerms`), with references longer than the inline limit hashed by
//! [`os_keyword`] exactly as `tag_key` hashes long tag values. `_id` is the hex event id.

use std::{borrow::Cow, collections::BTreeSet};

use argus_index::{DerivedTerms, tag_key};
use argus_nostr::{Event, Sensitive};
use argus_rules::{expiration, is_indexed_kind};
use serde_json::{Map, Value, json};
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfkc_quick};

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum DocumentError {
  /// The kind is not indexed (`argus_rules::is_indexed_kind`).
  #[error("event kind cannot be indexed")]
  Kind,
}

/// The document of `event` at publication `seq`, first admitted at `origin_seq`.
pub fn document(event: &Event, seq: u64, origin_seq: u64) -> Result<Value, DocumentError> {
  if !is_indexed_kind(event.kind) {
    return Err(DocumentError::Kind);
  }
  let terms = DerivedTerms::of(event);
  let mut doc = Map::new();
  doc.insert("id".into(), event.id.to_hex().into());
  doc.insert("pubkey".into(), event.pubkey.to_hex().into());
  doc.insert("kind".into(), event.kind.into());
  doc.insert("created_at".into(), long(event.created_at).into());
  doc.insert("seq".into(), long(seq).into());
  doc.insert("origin_seq".into(), long(origin_seq).into());
  if let Some(at) = expiration(event) {
    doc.insert("expiration".into(), long(at).into());
  }
  doc.insert("content".into(), nfkc(event.content.expose()).into());
  let mut keywords = |field: &str, values: Vec<String>| {
    if !values.is_empty() {
      doc.insert(field.into(), values.into());
    }
  };
  keywords("tag", terms.tag);
  let references = |values: BTreeSet<Sensitive<String>>| -> Vec<String> {
    values
      .iter()
      .map(|value| os_keyword(value.expose()))
      .collect()
  };
  keywords("root", references(terms.root));
  keywords("reply_to", references(terms.reply_to));
  keywords("mention", references(terms.mention));
  keywords(
    "has",
    terms
      .has
      .iter()
      .map(|media| media.as_str().into())
      .collect(),
  );
  keywords("site", terms.site.into_iter().collect());
  Ok(Value::Object(doc))
}

/// The percolate document of `event` (the live path): `content` alone, as [`document`] has it.
/// Stored leaf queries touch only `content.*`; the rest of a query is evaluated in Rust.
pub fn percolate_document(event: &Event) -> Value {
  json!({"content": nfkc(event.content.expose())})
}

/// Text as OpenSearch is given it, in documents and in leaf queries alike: NFKC.
///
/// The analyzers start with an `nfkc_cf` char filter. When it expands one character into several
/// (`㋀` into `1月`, `㍻` into `平成`) the added characters get zero-width offsets, and `cjk_bigram`
/// then joins CJK tokens that are not adjacent: `㋀㋁㋂` gave offsets (2,2) then (1,3), and
/// OpenSearch rejects a document whose offsets go backwards. On NFKC text the char filter only case
/// folds (Latin, Greek, ...) and drops default ignorables, which keeps offsets in order; the tokens
/// are those of the raw text wherever its offsets were in order.
pub fn nfkc(text: &str) -> Cow<'_, str> {
  if is_nfkc_quick(text.chars()) == IsNormalized::Yes {
    Cow::Borrowed(text)
  } else {
    Cow::Owned(text.nfkc().collect())
  }
}

/// OpenSearch `long` is signed; larger values (never valid times) saturate.
fn long(value: u64) -> i64 {
  i64::try_from(value).unwrap_or(i64::MAX)
}

/// A derived reference term (`p:<hex>`, `e:<hex>`, `a:<addr>`, `i:<value>`) as stored in a keyword
/// field: unchanged up to `argus_index::INLINE_TAG_BYTES` value bytes, else `#<prefix>:<sha256 hex>`
/// as `tag_key` does. Used on both the index and the query side. Lucene rejects keyword terms
/// over 32,766 bytes; `i:` values are unbounded.
pub fn os_keyword(term: &str) -> String {
  if let Some((prefix, value)) = term.split_once(':')
    && let [letter] = prefix.as_bytes()
    && let Some(key) = tag_key(char::from(*letter), value)
  {
    return key;
  }
  term.to_owned()
}

#[cfg(test)]
mod tests {
  use argus_index::INLINE_TAG_BYTES;
  use argus_nostr::{EventId, Pubkey, Signature};
  use serde_json::json;

  use super::*;

  fn tag(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
  }

  fn event(kind: u16, tags: Vec<Vec<String>>, content: &str) -> Event {
    Event {
      id: EventId::from_bytes([1; 32]),
      pubkey: Pubkey::from_bytes([2; 32]),
      kind,
      created_at: 7,
      tags,
      content: Sensitive::new(content.into()),
      sig: Signature::from_bytes([0; 64]),
    }
  }

  #[test]
  fn document_uses_the_tantivy_derivations() {
    let author = Pubkey::from_bytes([9; 32]).to_hex();
    let parent = EventId::from_bytes([3; 32]).to_hex();
    let long = "x".repeat(INLINE_TAG_BYTES + 1);
    let input = event(
      1,
      vec![
        tag(&["t", "Nostr"]),
        tag(&["t", &long]),
        tag(&["p", &author]),
        tag(&["e", &parent]),
        tag(&["expiration", "42"]),
      ],
      "雪 https://img.example.invalid/p.png https://share.yabu.me/abc",
    );
    let doc = document(&input, 10, 5).unwrap();
    let hashed = tag_key('t', &long).unwrap();
    assert!(hashed.starts_with("#t:"));
    let tags = [
      "t:Nostr".to_owned(),
      hashed,
      format!("p:{author}"),
      format!("e:{parent}"),
    ];
    assert_eq!(
      doc,
      json!({
        "id": EventId::from_bytes([1; 32]).to_hex(),
        "pubkey": Pubkey::from_bytes([2; 32]).to_hex(),
        "kind": 1,
        "created_at": 7,
        "seq": 10,
        "origin_seq": 5,
        "expiration": 42,
        "content": "雪 https://img.example.invalid/p.png https://share.yabu.me/abc",
        "tag": tags,
        "root": [format!("e:{parent}")],
        "reply_to": [format!("e:{parent}")],
        "mention": [format!("p:{author}")],
        "has": ["image", "url"],
        "site": ["example.invalid", "img.example.invalid", "share.yabu.me", "yabu.me"]
      })
    );
    let terms = DerivedTerms::of(&input);
    assert_eq!(doc["tag"], json!(terms.tag));
  }

  #[test]
  fn content_is_nfkc_in_documents_and_percolate_documents() {
    let input = event(1, vec![], "㋀㋁㋂と㍻元年、㌔は㈱で");
    let normalized = "1月2月3月と平成元年、キロは(株)で";
    assert_eq!(document(&input, 1, 1).unwrap()["content"], normalized);
    assert_eq!(percolate_document(&input), json!({"content": normalized}));
    // NFKC only: case and variation selectors are left to the analyzers.
    assert_eq!(nfkc("ｶﾞＡß❤\u{fe0f}"), "ガAß❤\u{fe0f}");
    assert!(matches!(nfkc("日本語 Nostr ❤\u{fe0f}"), Cow::Borrowed(_)));
  }

  #[test]
  fn long_references_are_hashed_like_tags() {
    let long = "u".repeat(40_000);
    let input = event(1111, vec![tag(&["I", &long]), tag(&["i", "isbn:1"])], "");
    let doc = document(&input, 1, 1).unwrap();
    let root = doc["root"][0].as_str().unwrap();
    assert_eq!(root, tag_key('i', &long).unwrap());
    assert!(root.len() < 100);
    assert_eq!(doc["reply_to"], json!(["i:isbn:1"]));
    assert_eq!(os_keyword("i:isbn:1"), "i:isbn:1");
    assert_eq!(os_keyword(&format!("i:{long}")), root);
    assert_eq!(os_keyword("no-prefix"), "no-prefix");
    assert!(doc.get("expiration").is_none());
    assert!(doc.get("has").is_none());
  }

  #[test]
  fn rejects_kinds_that_are_not_indexed_and_saturates_times() {
    assert_eq!(
      document(&event(5, vec![], ""), 1, 1),
      Err(DocumentError::Kind)
    );
    let mut input = event(1, vec![tag(&["expiration", "18446744073709551615"])], "");
    input.created_at = u64::MAX;
    let doc = document(&input, 1, 1).unwrap();
    assert_eq!(doc["created_at"], i64::MAX);
    assert_eq!(doc["expiration"], i64::MAX);
  }
}
