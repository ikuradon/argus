//! The OpenSearch document of an event.
//!
//! Fields (see [`crate::mapping`]): `id` and `pubkey` (lowercase hex), `kind`, `created_at`, `seq`,
//! `origin_seq`, `expiration` (absent when none), `content` ([`nfkc`]), `lang` (the post language of
//! [`crate::lang`], absent when none), and the keyword arrays `tag`, `reply_to`, `root`, `mention`,
//! `has`, `site`. The keyword values are the
//! [`DerivedTerms`], with references longer than the inline limit hashed by
//! [`os_keyword`] exactly as `tag_key` hashes long tag values. `_id` is the hex event id. The
//! fields of mapping 7 (`host`, `hashtag`, `title`, `len`, ...) and the further texts of `content`
//! are derived in [`crate::attributes`]; `likes`, `reposts`, `zaps`, `replies`, `sats` and
//! `labelled` are mapped and nothing fills them yet.
//!
//! Kept in `_source` only (`mapping::SOURCE_FIELDS`): `event` (the signed event), `sources` (the
//! names of the sources that have it) and `judge` (`{"version", "annotations"}` of the judges at
//! admission), so the store can be rebuilt from the index. The scores `spam`, `nsfw` and `ml` (the
//! scorer's percentages and model version, design §5.4) are absent until the scorer has scored the
//! post ([`scored_document`]); they are mapped and kept in `_source`. So is `emb_v`, the embedding
//! version (mapping 6), while `emb`, the vector, is indexed only: a rebuild takes it from
//! events.redb.
//!
//! A list of people ([`crate::HIDDEN_KINDS`]) gets a minimal document: the scalar fields and
//! `_source`, no `content`, no `lang` and no keyword arrays but the `d` tag of an addressable one, by
//! which `in:` finds it. Serve reads its `p` tags from `_source.event` for `following:` and `in:`
//! and never returns it, so its tags must not add `mention` postings (a serve without the
//! exclusion could otherwise tell which lists name a pubkey).

use std::{borrow::Cow, collections::BTreeSet};

use argus_nostr::{Event, Sensitive};
use argus_rules::{IndexedEvent, expiration, is_indexed_kind};

use crate::{
  attributes,
  lang::language,
  terms::{DerivedTerms, tag_key},
  translate::{FOLLOW_KIND, HIDDEN_KINDS},
};
use serde_json::{Map, Value, json};
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfkc_quick};

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum DocumentError {
  /// The kind is not indexed (`argus_rules::is_indexed_kind`).
  #[error("event kind cannot be indexed")]
  Kind,
}

/// The scorer's scores of a document (`spam` and `nsfw` in percent, `ml` the model version).
#[derive(Clone, Copy, Debug)]
pub struct Scores<'a> {
  pub version: &'a str,
  pub spam: u8,
  pub nsfw: u8,
}

/// The scorer's embedding of a document: its version, and the vector unless the cleaned text was
/// empty (design §5.7).
#[derive(Clone, Copy, Debug)]
pub struct Embedding<'a> {
  pub version: &'a str,
  pub vector: Option<&'a [f32]>,
}

/// The document of `indexed` at publication `seq`, first admitted at `origin_seq`.
pub fn document(indexed: &IndexedEvent, seq: u64, origin_seq: u64) -> Result<Value, DocumentError> {
  scored_document(indexed, seq, origin_seq, None, None, [0; 4])
}

/// The fields of `argus_rules::Steps`, in its order.
const REACTION_FIELDS: [&str; 4] = ["likes", "reposts", "zaps", "replies"];

/// [`document`] with the scorer's scores and embedding, if it has any. A list of people never carries
/// them. A vector of other than [`crate::mapping::EMB_DIMENSIONS`] (another model's) is left out:
/// the document keeps `emb_v` and is not found by a semantic search.
pub fn scored_document(
  indexed: &IndexedEvent,
  seq: u64,
  origin_seq: u64,
  scores: Option<Scores<'_>>,
  embedding: Option<Embedding<'_>>,
  steps: argus_rules::Steps,
) -> Result<Value, DocumentError> {
  let event = &indexed.event;
  let mut doc = fields(event, seq, origin_seq)?;
  let hidden = HIDDEN_KINDS.contains(&event.kind);
  if let Some(scores) = scores.filter(|_| !hidden) {
    doc.insert("spam".into(), scores.spam.into());
    doc.insert("nsfw".into(), scores.nsfw.into());
    doc.insert("ml".into(), scores.version.into());
  }
  // Only what is there: a post without the field counts as 0.
  for (field, step) in REACTION_FIELDS.into_iter().zip(steps) {
    if step > 0 && !hidden {
      doc.insert(field.into(), step.into());
    }
  }
  if let Some(embedding) = embedding.filter(|_| !hidden) {
    doc.insert("emb_v".into(), embedding.version.into());
    if let Some(vector) = embedding
      .vector
      .filter(|vector| vector.len() == crate::mapping::EMB_DIMENSIONS)
    {
      // Each component as the shortest decimal of its f32 (~11 bytes), not as the f64 it widens
      // to (~20): half the bulk bytes of a rebuild with vectors, and the same f32 in OpenSearch.
      let vector: Vec<Value> = vector
        .iter()
        .map(|v| {
          v.to_string()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or(Value::Null, Value::Number)
        })
        .collect();
      doc.insert(crate::mapping::EMB_FIELD.into(), Value::Array(vector));
    }
  }
  doc.insert("event".into(), json!(event));
  doc.insert(
    "sources".into(),
    indexed
      .sources
      .iter()
      .map(|source| source.expose().clone())
      .collect::<Vec<_>>()
      .into(),
  );
  doc.insert(
    "judge".into(),
    json!({"version": indexed.judge_version, "annotations": indexed.annotations}),
  );
  Ok(Value::Object(doc))
}

/// The indexed fields of `event` alone, as [`document`] has them (no `_source`-only fields): what
/// the live path evaluates a query against ([`crate::eval`]).
pub fn match_document(event: &Event, origin_seq: u64) -> Result<Value, DocumentError> {
  fields(event, origin_seq, origin_seq).map(Value::Object)
}

fn fields(event: &Event, seq: u64, origin_seq: u64) -> Result<Map<String, Value>, DocumentError> {
  let hidden = HIDDEN_KINDS.contains(&event.kind);
  // A list of people is minimal whether or not this build stores it (a rollback from a release that
  // does must not index its tags).
  if !hidden && !is_indexed_kind(event.kind) {
    return Err(DocumentError::Kind);
  }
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
  if hidden {
    if let Some(address) = event.address().filter(|_| event.kind != FOLLOW_KIND)
      && let Some(d) = tag_key('d', address.identifier())
    {
      doc.insert("tag".into(), json!([d]));
    }
    return Ok(doc);
  }
  let terms = DerivedTerms::of(event);
  let content = nfkc(event.content.expose());
  if let Some(code) = language(event.kind, &content) {
    doc.insert("lang".into(), code.into());
  }
  doc.insert("content".into(), attributes::content(event));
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
  attributes::insert(event, &mut doc);
  Ok(doc)
}

/// The percolate document of `event` (the live path): `content` and `title` alone, as [`document`]
/// has them. Stored leaf queries touch only these; the rest of a query is evaluated in Rust.
pub fn percolate_document(event: &Event) -> Value {
  let mut doc = json!({"content": attributes::content(event)});
  if let Some(title) = attributes::title(event) {
    doc["title"] = nfkc(title).into();
  }
  doc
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
/// field: unchanged up to [`crate::terms::INLINE_TAG_BYTES`] value bytes, else `#<prefix>:<sha256 hex>`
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
  use argus_nostr::{EventId, Pubkey, Signature};
  use serde_json::json;

  use super::*;
  use crate::terms::INLINE_TAG_BYTES;

  fn indexed(event: Event) -> IndexedEvent {
    IndexedEvent {
      event,
      sources: BTreeSet::new(),
      judge_version: 0,
      annotations: Default::default(),
    }
  }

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
  fn document_uses_the_shared_terms() {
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
    let doc = document(&indexed(input.clone()), 10, 5).unwrap();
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
        "lang": "ja",
        "tag": tags,
        "root": [format!("e:{parent}")],
        "reply_to": [format!("e:{parent}")],
        "mention": [format!("p:{author}")],
        "has": ["image", "url", "hashtag"],
        "hashtag": ["nostr"],
        "host": ["img.example.invalid", "share.yabu.me"],
        "url": ["img.example.invalid/p.png", "share.yabu.me/abc"],
        "len": 61,
        "images": 1,
        "site": ["example.invalid", "img.example.invalid", "share.yabu.me", "yabu.me"],
        "event": serde_json::to_value(&input).unwrap(),
        "sources": [],
        "judge": {"version": 0, "annotations": {}}
      })
    );
    let terms = DerivedTerms::of(&input);
    assert_eq!(doc["tag"], json!(terms.tag));
  }

  /// A list found by its address says nothing else: not its members, its name or its text.
  #[test]
  fn a_list_of_people_is_indexed_by_its_address_alone() {
    for kind in argus_query::LIST_KINDS {
      let member = Pubkey::from_bytes([9; 32]).to_hex();
      let tags = vec![
        tag(&["title", "Secret plan"]),
        tag(&["d", "friends"]),
        tag(&["d", "other"]),
        tag(&["p", &member]),
        tag(&["t", "x"]),
      ];
      let mut doc = document(&indexed(event(kind, tags, "text")), 10, 5).unwrap();
      let doc = doc.as_object_mut().unwrap();
      assert_eq!(doc["tag"], json!(["d:friends"]));
      doc.remove("event");
      assert!(!json!(doc).to_string().contains(&member));
      let keys: Vec<_> = doc.keys().map(String::as_str).collect();
      let expected = [
        "created_at",
        "id",
        "judge",
        "kind",
        "origin_seq",
        "pubkey",
        "seq",
        "sources",
        "tag",
      ];
      assert_eq!(
        keys.iter().copied().collect::<BTreeSet<_>>(),
        expected.into()
      );
    }
  }

  /// A follow list is the scalar fields and `_source` only: its `p` tags give no `mention` or
  /// `tag` postings, and it has no content or language.
  #[test]
  fn a_follow_list_is_a_minimal_document() {
    let followed = Pubkey::from_bytes([9; 32]).to_hex();
    let input = event(
      3,
      vec![
        tag(&["p", &followed]),
        tag(&["t", "x"]),
        tag(&["expiration", "99"]),
      ],
      "The quick brown fox jumps over the lazy dog every single morning.",
    );
    let doc = document(&indexed(input.clone()), 10, 5).unwrap();
    let mut keys: Vec<_> = doc.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
      keys,
      [
        "created_at",
        "event",
        "expiration",
        "id",
        "judge",
        "kind",
        "origin_seq",
        "pubkey",
        "seq",
        "sources"
      ]
    );
    assert_eq!(doc["event"], serde_json::to_value(&input).unwrap());
    assert_eq!(match_document(&input, 5).unwrap()["kind"], 3);
    // A text post gets its language, a profile none.
    let post = event(
      1,
      vec![],
      "The quick brown fox jumps over the lazy dog every single morning.",
    );
    assert_eq!(document(&indexed(post), 1, 1).unwrap()["lang"], "en");
    let profile = event(
      0,
      vec![],
      "The quick brown fox jumps over the lazy dog every single morning.",
    );
    assert!(
      document(&indexed(profile), 1, 1)
        .unwrap()
        .get("lang")
        .is_none()
    );
    assert_eq!(
      document(&indexed(event(7, vec![], ""),), 1, 1).unwrap_err(),
      DocumentError::Kind
    );
  }

  #[test]
  fn content_is_nfkc_in_documents_and_percolate_documents() {
    let input = event(1, vec![], "㋀㋁㋂と㍻元年、㌔は㈱で");
    let normalized = "1月2月3月と平成元年、キロは(株)で";
    let doc = document(&indexed(input.clone()), 1, 1).unwrap();
    assert_eq!(doc["content"], normalized);
    // The original keeps its text as signed.
    assert_eq!(doc["event"]["content"], "㋀㋁㋂と㍻元年、㌔は㈱で");
    assert_eq!(percolate_document(&input), json!({"content": normalized}));
    // NFKC only: case and variation selectors are left to the analyzers.
    assert_eq!(nfkc("ｶﾞＡß❤\u{fe0f}"), "ガAß❤\u{fe0f}");
    assert!(matches!(nfkc("日本語 Nostr ❤\u{fe0f}"), Cow::Borrowed(_)));
  }

  #[test]
  fn long_references_are_hashed_like_tags() {
    let long = "u".repeat(40_000);
    let input = event(1111, vec![tag(&["I", &long]), tag(&["i", "isbn:1"])], "");
    let doc = document(&indexed(input), 1, 1).unwrap();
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
      document(&indexed(event(5, vec![], "")), 1, 1),
      Err(DocumentError::Kind)
    );
    let mut input = event(1, vec![tag(&["expiration", "18446744073709551615"])], "");
    input.created_at = u64::MAX;
    let doc = document(&indexed(input), 1, 1).unwrap();
    assert_eq!(doc["created_at"], i64::MAX);
    assert_eq!(doc["expiration"], i64::MAX);
  }

  #[test]
  fn source_keeps_the_event_its_sources_and_judgement() {
    let input = event(1, vec![tag(&["t", "nostr"])], "雪\n\"です\"");
    let stored = IndexedEvent {
      event: input.clone(),
      sources: ["b-relay", "a-relay"]
        .into_iter()
        .map(|name| Sensitive::new(name.to_owned()))
        .collect(),
      judge_version: 7,
      annotations: serde_json::from_value(json!({"lang": "ja", "score": 3})).unwrap(),
    };
    let doc = document(&stored, 9, 4).unwrap();
    assert_eq!(doc["sources"], json!(["a-relay", "b-relay"]));
    assert_eq!(
      doc["judge"],
      json!({"version": 7, "annotations": {"lang": "ja", "score": 3}})
    );
    for score in ["spam", "nsfw", "ml"] {
      assert!(doc.get(score).is_none(), "{score}");
    }
    let scored = scored_document(
      &stored,
      9,
      4,
      Some(Scores {
        version: "laya-x",
        spam: 12,
        nsfw: 100,
      }),
      None,
      [0; 4],
    )
    .unwrap();
    assert_eq!(
      (&scored["spam"], &scored["nsfw"], &scored["ml"]),
      (&json!(12), &json!(100), &json!("laya-x"))
    );
    assert!(scored.get("emb_v").is_none() && scored.get("emb").is_none());
    let vector = vec![0.5f32; crate::mapping::EMB_DIMENSIONS];
    let embedded = scored_document(
      &stored,
      9,
      4,
      None,
      Some(Embedding {
        version: "ruri-x",
        vector: Some(&vector),
      }),
      [0; 4],
    )
    .unwrap();
    assert_eq!(embedded["emb_v"], "ruri-x");
    assert_eq!(
      embedded["emb"].as_array().unwrap().len(),
      crate::mapping::EMB_DIMENSIONS
    );
    assert!(embedded.get("ml").is_none());
    // Empty after cleaning, or another model's dimensions: the version alone.
    for vector in [None, Some(&vector[..3])] {
      let doc = scored_document(
        &stored,
        9,
        4,
        None,
        Some(Embedding {
          version: "ruri-x",
          vector,
        }),
        [0; 4],
      )
      .unwrap();
      assert_eq!(doc["emb_v"], "ruri-x");
      assert!(doc.get("emb").is_none());
    }
    let mut list = stored.clone();
    list.event.kind = crate::FOLLOW_KIND;
    let list = scored_document(
      &list,
      9,
      4,
      Some(Scores {
        version: "laya-x",
        spam: 1,
        nsfw: 1,
      }),
      Some(Embedding {
        version: "ruri-x",
        vector: Some(&vector),
      }),
      [0; 4],
    )
    .unwrap();
    assert!(list.get("spam").is_none() && list.get("emb_v").is_none());
    // The original round-trips to the same event, so its id and signature still hold.
    let event: Event = serde_json::from_value(doc["event"].clone()).unwrap();
    assert!(event == input);
    for field in crate::mapping::SOURCE_FIELDS {
      let mapped = !matches!(field, "event" | "seq" | "origin_seq" | "sources" | "judge");
      assert_eq!(doc.get(field).is_some(), !mapped, "{field}");
    }
  }

  /// A step is indexed only where there is one, never on a follow list, and the steps a query can
  /// name are the steps a document can have.
  #[test]
  fn reaction_steps_are_fields_of_their_own() {
    assert_eq!(argus_query::REACTION_STEPS, argus_rules::REACTION_STEPS);
    let doc = |kind, steps| {
      scored_document(&indexed(event(kind, vec![], "x")), 1, 1, None, None, steps).unwrap()
    };
    let some = doc(1, [10, 0, 2, 0]);
    assert_eq!((&some["likes"], &some["zaps"]), (&json!(10), &json!(2)));
    assert!(some.get("reposts").is_none() && some.get("replies").is_none());
    for kind in HIDDEN_KINDS {
      assert!(doc(kind, [10, 1, 1, 1]).get("likes").is_none());
    }
  }
}
