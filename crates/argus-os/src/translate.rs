//! Query translation.
//!
//! A word or quote leaf is matched as a phrase on `content.gram` AND a phrase on `content.sym`
//! (`zero_terms_query: all`, so a side with no tokens does not constrain), with a phrase on
//! `content` as a scoring `should` (requirements-v2 §7.8, `jk2/kq2.py`). A leaf with no tokens on
//! both sides is rejected before searching ([`crate::Client::find_empty_leaf`]).
//!
//! Attribute keys become term/range filters on the keyword fields derived as in tantivy. The NIP-01
//! wire filter is pushed down whole (an empty list matches nothing); `origin_seq <= P` bounds an
//! initial search to what the mirror has published; expired events (`expiration <= now`) are
//! excluded.

use std::collections::BTreeMap;

use argus_index::tag_key;
use argus_nostr::{EventId, Filter, Pubkey};
use argus_query::{Author, Expr, ExprKind, Nip05, ParsedQuery, Predicate, Span};
use argus_text::{is_cjk, normalize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::document::{nfkc, os_keyword};

/// What a query is evaluated against.
pub struct Context<'a> {
  /// Unix seconds; events with `expiration <= now` are excluded.
  pub now: u64,
  /// The reference time of relative dates (`今日`, `先週`, `N日前`). A cursor keeps the first
  /// page's value so later pages do not drift across midnight.
  pub evaluated: u64,
  /// Resolved NIP-05 identifiers of `from:`. A missing key is [`TranslateError::Invalid`].
  pub keys: &'a BTreeMap<Nip05, Pubkey>,
}

/// A word or quote leaf of the query, in source order. Both are matched by [`leaf_query`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextLeaf {
  pub text: String,
  pub quote: bool,
  pub span: Span,
}

impl TextLeaf {
  pub fn id(&self) -> LeafId {
    leaf_id(&self.text)
  }
}

/// The percolator document id of a text leaf: lowercase hex SHA-256 of its text. Word and quote
/// leaves with the same text share one id because they share one query.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LeafId(pub String);

impl LeafId {
  pub fn as_str(&self) -> &str {
    &self.0
  }
}

pub fn leaf_id(text: &str) -> LeafId {
  LeafId(hex::encode(Sha256::digest(text.as_bytes())))
}

/// The query of one word/quote leaf. `scored` adds the `content` phrase as a `should` (search
/// path); the percolator stores the unscored form. The query text is [`nfkc`], as documents are.
///
/// `content.gram` holds CJK bigrams only, so a CJK run of one character in the leaf (`2024年`,
/// `iPhoneの`, `第3回`) is a unigram the document holds only inside a bigram. Such leaves match on
/// `content.uni` (every CJK character alone, other tokens as in `gram`, with positions):
/// - one CJK character (and maybe symbols): that character on `content.uni`;
/// - a CJK run of one character next to other tokens: a phrase on `content.uni` (whitespace
///   between CJK runs is then not significant: `猫 犬` also matches `猫犬`);
/// - anything else: a phrase on `content.gram`.
pub fn leaf_query(text: &str, scored: bool) -> Value {
  let text = nfkc(text);
  let text = text.as_ref();
  let phrase = |field: &str, boost: Option<f64>| {
    let mut options = json!({"query": text, "zero_terms_query": "all"});
    if let Some(boost) = boost {
      options["boost"] = json!(boost);
    }
    json!({"match_phrase": {field: options}})
  };
  let letters = if single_cjk(text) {
    json!({"match": {"content.uni": {"query": text}}})
  } else if isolated_cjk(text) {
    phrase("content.uni", None)
  } else {
    phrase("content.gram", None)
  };
  let mut leaf = json!({"must": [letters, phrase("content.sym", None)]});
  if scored {
    leaf["should"] = json!([phrase("content", Some(2.0))]);
  }
  json!({"bool": leaf})
}

/// Whether the only letter or digit of `text` (after NFKC and case folding) is one CJK character,
/// so its `gram` tokens are that character alone, which the bigram-only index does not hold.
fn single_cjk(text: &str) -> bool {
  let normalized = normalize(text);
  let mut letters = normalized.chars().filter(|c| c.is_alphanumeric());
  matches!((letters.next(), letters.next()), (Some(c), None) if is_cjk(c))
}

/// Whether `text` (after NFKC and case folding) has a CJK run of exactly one character: a
/// character `gram` keeps as a unigram. Combining marks (a separated voicing mark) do not break or
/// lengthen a run.
fn isolated_cjk(text: &str) -> bool {
  let mut run = 0;
  let mut isolated = false;
  for c in normalize(text).chars() {
    if is_cjk(c) {
      run += 1;
    } else if !unicode_normalization::char::is_combining_mark(c) {
      isolated |= run == 1;
      run = 0;
    }
  }
  isolated || run == 1
}

#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum TranslateError {
  /// A relative date out of range, an unresolved NIP-05 key, or a query with nothing left after
  /// removing ignored predicates. `span` is the offending leaf when known.
  #[error("invalid query")]
  Invalid { span: Option<Span> },
}

/// A translated query.
#[derive(Clone, Debug)]
pub struct Translation {
  /// The OpenSearch query (a `bool`).
  pub query: Value,
  /// Every word/quote leaf, for the empty-leaf check and the live percolator.
  pub leaves: Vec<TextLeaf>,
}

/// `query` and `filter` under `context`. `max_origin_seq` is P, the published position the
/// search is bounded to (`origin_seq <= P`); `None` for no bound.
pub fn translate(
  query: &ParsedQuery,
  filter: &Filter,
  context: &Context<'_>,
  max_origin_seq: Option<u64>,
) -> Result<Translation, TranslateError> {
  let mut leaves = Vec::new();
  let tree =
    node(&query.ast, context, &mut leaves)?.ok_or(TranslateError::Invalid { span: None })?;
  let mut filters = wire_filter(filter);
  if let Some(max) = max_origin_seq {
    filters.push(json!({"range": {"origin_seq": {"lte": long(max)}}}));
  }
  let mut root = Map::new();
  root.insert(
    if tree.scored { "must" } else { "filter" }.into(),
    json!([tree.query]),
  );
  if !filters.is_empty() {
    root
      .entry("filter")
      .or_insert_with(|| json!([]))
      .as_array_mut()
      .expect("filter is an array")
      .extend(filters);
  }
  root.insert(
    "must_not".into(),
    json!([{"range": {"expiration": {"lte": long(context.now)}}}]),
  );
  Ok(Translation {
    query: json!({"bool": root}),
    leaves,
  })
}

/// A translated subtree. `scored` when it contains a text leaf, so an AND puts it under `must`
/// (it adds to `_score`) and attribute filters under `filter`.
struct Node {
  query: Value,
  scored: bool,
}

fn node(
  expr: &Expr,
  context: &Context<'_>,
  leaves: &mut Vec<TextLeaf>,
) -> Result<Option<Node>, TranslateError> {
  Ok(Some(match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      let mut nodes = Vec::new();
      for child in children {
        nodes.extend(node(child, context, leaves)?);
      }
      if nodes.len() <= 1 {
        return Ok(nodes.pop());
      }
      let scored = nodes.iter().any(|node| node.scored);
      if matches!(expr.kind, ExprKind::And { .. }) {
        let (must, filter): (Vec<_>, Vec<_>) = nodes.into_iter().partition(|node| node.scored);
        let mut and = Map::new();
        for (key, part) in [("must", must), ("filter", filter)] {
          if !part.is_empty() {
            and.insert(
              key.into(),
              part.into_iter().map(|node| node.query).collect(),
            );
          }
        }
        Node {
          query: json!({"bool": and}),
          scored,
        }
      } else {
        let should: Vec<_> = nodes.into_iter().map(|node| node.query).collect();
        Node {
          query: json!({"bool": {"should": should, "minimum_should_match": 1}}),
          scored,
        }
      }
    }
    ExprKind::Not { child } => {
      let Some(child) = node(child, context, leaves)? else {
        return Ok(None);
      };
      Node {
        query: json!({"bool": {"must_not": [child.query]}}),
        scored: false,
      }
    }
    ExprKind::Predicate { predicate } => {
      if predicate.ignored() {
        return Ok(None);
      }
      let invalid = || TranslateError::Invalid {
        span: Some(expr.span),
      };
      let term = |field: &str, value: Value| json!({"term": {field: value}});
      let query = match predicate {
        Predicate::Word(text) | Predicate::Quote(text) => {
          leaves.push(TextLeaf {
            text: text.clone(),
            quote: matches!(predicate, Predicate::Quote(_)),
            span: expr.span,
          });
          return Ok(Some(Node {
            query: leaf_query(text, true),
            scored: true,
          }));
        }
        Predicate::From(author) => {
          let key = match author {
            Author::Pubkey(key) => key,
            Author::Nip05(id) => context.keys.get(id).ok_or_else(invalid)?,
          };
          term("pubkey", key.to_hex().into())
        }
        Predicate::Mention(reference) => term("mention", os_keyword(&reference.index_key()).into()),
        Predicate::Reply(reference) => term("reply_to", os_keyword(&reference.index_key()).into()),
        Predicate::Kind(kind) => term("kind", (*kind).into()),
        Predicate::Tag(value) => term("tag", tag_key('t', value).ok_or_else(invalid)?.into()),
        Predicate::Since(date) | Predicate::Until(date) => {
          let (start, end) = date.bounds(context.evaluated).ok_or_else(invalid)?;
          if matches!(predicate, Predicate::Since(_)) {
            json!({"range": {"created_at": {"gte": start.max(0)}}})
          } else if end < 0 {
            json!({"match_none": {}})
          } else {
            json!({"range": {"created_at": {"lte": end}}})
          }
        }
        Predicate::Has(media) => term("has", media.as_str().into()),
        Predicate::Site(host) => term("site", host.as_str().into()),
        // `ignored()` covers the rest.
        _ => return Ok(None),
      };
      Node {
        query,
        scored: false,
      }
    }
  }))
}

/// The NIP-01 filter as OpenSearch filters, pushed down whole. A present but empty list, or a tag
/// filter none of whose values can be a tag term, matches nothing (as in NIP-01).
fn wire_filter(filter: &Filter) -> Vec<Value> {
  let terms = |field: &str, values: Vec<Value>| {
    if values.is_empty() {
      json!({"match_none": {}})
    } else {
      json!({"terms": {field: values}})
    }
  };
  let mut out = Vec::new();
  if let Some(ids) = &filter.ids {
    out.push(terms(
      "id",
      ids.iter().map(|id| id.to_hex().into()).collect(),
    ));
  }
  if let Some(authors) = &filter.authors {
    out.push(terms(
      "pubkey",
      authors.iter().map(|key| key.to_hex().into()).collect(),
    ));
  }
  if let Some(kinds) = &filter.kinds {
    out.push(terms(
      "kind",
      kinds.iter().map(|&kind| kind.into()).collect(),
    ));
  }
  let mut range = Map::new();
  if let Some(since) = filter.since {
    range.insert("gte".into(), long(since).into());
  }
  if let Some(until) = filter.until {
    range.insert("lte".into(), long(until).into());
  }
  if !range.is_empty() {
    out.push(json!({"range": {"created_at": range}}));
  }
  for (name, values) in filter.tags() {
    let name = char::from(name.as_bytes()[0]);
    out.push(terms(
      "tag",
      values
        .iter()
        .filter_map(|value| tag_key(name, value))
        .map(Value::from)
        .collect(),
    ));
  }
  out
}

fn long(value: u64) -> i64 {
  i64::try_from(value).unwrap_or(i64::MAX)
}

/// Result order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Sort {
  /// `created_at` desc, `id` asc (the default).
  #[default]
  Newest,
  /// `_score` desc, `created_at` desc, `id` asc (`sort:relevance`). Page with a PIT.
  Relevance,
}

/// The sort values of a hit, used as `search_after` for the next page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SortKey {
  /// The `_score`; present for [`Sort::Relevance`] only.
  pub score: Option<f64>,
  pub created_at: u64,
  pub id: EventId,
}

impl SortKey {
  /// The key of a hit from its `sort` array under `sort`. None if malformed.
  pub fn from_sort_values(sort: Sort, values: &[Value]) -> Option<Self> {
    let (score, rest) = match sort {
      Sort::Newest => (None, values),
      Sort::Relevance => {
        let (score, rest) = values.split_first()?;
        (Some(score.as_f64()?), rest)
      }
    };
    let [created_at, id] = rest else {
      return None;
    };
    Some(Self {
      score,
      created_at: u64::try_from(created_at.as_i64()?).ok()?,
      id: id.as_str()?.parse().ok()?,
    })
  }

  /// The `search_after` array.
  pub fn search_after(&self) -> Value {
    let mut values = Vec::new();
    if let Some(score) = self.score {
      values.push(json!(score));
    }
    values.push(long(self.created_at).into());
    values.push(self.id.to_hex().into());
    Value::Array(values)
  }
}

/// A `_search` body: `size` hits after `after`, `track_total_hits: false`, no `_source`. With
/// `pit` the body carries `pit {id, keep_alive}` and must be sent to `/_search` without an index.
pub fn search_body(
  translation: &Translation,
  sort: Sort,
  size: usize,
  after: Option<&SortKey>,
  pit: Option<&crate::client::Pit>,
) -> Value {
  let newest = [
    json!({"created_at": {"order": "desc"}}),
    json!({"id": {"order": "asc"}}),
  ];
  let order: Vec<Value> = match sort {
    Sort::Newest => newest.into(),
    Sort::Relevance => std::iter::once(json!({"_score": {"order": "desc"}}))
      .chain(newest)
      .collect(),
  };
  let mut body = json!({
    "query": translation.query,
    "size": size,
    "sort": order,
    "track_total_hits": false,
    "_source": false,
  });
  if let Some(after) = after {
    body["search_after"] = after.search_after();
  }
  if let Some(pit) = pit {
    body["pit"] =
      json!({"id": pit.id, "keep_alive": format!("{}s", pit.keep_alive.as_secs().max(1))});
  }
  body
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use argus_index::INLINE_TAG_BYTES;
  use serde_json::json;

  use super::*;
  use crate::client::Pit;

  const NOW: u64 = 1_765_000_000;
  // 2026-01-15 12:00 JST.
  const EVALUATED: u64 = 1_768_446_000;

  fn keys() -> BTreeMap<Nip05, Pubkey> {
    BTreeMap::from([(
      Nip05 {
        name: "alice".into(),
        domain: "example.org".into(),
      },
      Pubkey::from_bytes([7; 32]),
    )])
  }

  fn run(query: &str, filter: &Filter, max: Option<u64>) -> Result<Translation, TranslateError> {
    let keys = keys();
    let context = Context {
      now: NOW,
      evaluated: EVALUATED,
      keys: &keys,
    };
    translate(&argus_query::parse(query).unwrap(), filter, &context, max)
  }

  /// The translated tree (the first clause of the root `must`/`filter`).
  fn tree(query: &str) -> Value {
    let translation = run(query, &Filter::default(), None).unwrap();
    let root = &translation.query["bool"];
    root.get("must").or_else(|| root.get("filter")).unwrap()[0].clone()
  }

  fn hex(byte: u8) -> String {
    hex::encode([byte; 32])
  }

  #[test]
  fn words_and_quotes_are_leaves_routed_as_kq2() {
    let translation = run("nostr \"京都 です\"", &Filter::default(), None).unwrap();
    assert_eq!(
      translation.leaves,
      vec![
        TextLeaf {
          text: "nostr".into(),
          quote: false,
          span: translation.leaves[0].span,
        },
        TextLeaf {
          text: "京都 です".into(),
          quote: true,
          span: translation.leaves[1].span,
        },
      ]
    );
    let phrase = |field: &str, text: &str| json!({"match_phrase": {field: {"query": text, "zero_terms_query": "all"}}});
    let scored = |text: &str| {
      json!({"bool": {
        "must": [phrase("content.gram", text), phrase("content.sym", text)],
        "should": [{"match_phrase": {"content": {"query": text, "zero_terms_query": "all", "boost": 2.0}}}]
      }})
    };
    assert_eq!(
      translation.query["bool"]["must"][0],
      json!({"bool": {"must": [scored("nostr"), scored("京都 です")]}})
    );
    assert_eq!(
      leaf_query("⚡", false),
      json!({"bool": {"must": [phrase("content.gram", "⚡"), phrase("content.sym", "⚡")]}})
    );
    // Leaf text is NFKC, as documents are (F1): `㍻` is the phrase `平成`.
    assert_eq!(leaf_query("㍻", true), scored("平成"));
    assert_eq!(
      leaf_query("㈱", false),
      json!({"bool": {"must": [
        {"match": {"content.uni": {"query": "(株)"}}},
        phrase("content.sym", "(株)")
      ]}})
    );
    assert_eq!(
      leaf_query("猫", false),
      json!({"bool": {"must": [
        {"match": {"content.uni": {"query": "猫"}}},
        phrase("content.sym", "猫")
      ]}})
    );
    for (text, single) in [
      ("猫", true),
      ("ノ", true),
      ("ﾉ", true),
      ("猫！", true),
      ("(猫)", true),
      ("猫猫", false),
      ("猫2", false),
      ("猫 nostr", false),
      ("a", false),
      ("⚡", false),
    ] {
      assert_eq!(single_cjk(text), single, "{text}");
    }
    // A CJK run of one character next to other tokens is a phrase on content.uni.
    for (text, isolated) in [
      ("2024年", true),
      ("3月", true),
      ("第3回", true),
      ("100円", true),
      ("Web版", true),
      ("Nostr用", true),
      ("iPhoneの", true),
      ("のiPhone", true),
      ("猫 犬", true),
      ("ｶﾞ", true),
      ("今日は", false),
      ("始めましたnostr", false),
      ("京都", false),
      ("今日は 寒い", false),
      ("nostr", false),
      ("⚡", false),
      ("2024", false),
    ] {
      assert_eq!(isolated_cjk(text), isolated, "{text}");
    }
    assert_eq!(
      leaf_query("2024年", false),
      json!({"bool": {"must": [phrase("content.uni", "2024年"), phrase("content.sym", "2024年")]}})
    );
    assert_eq!(leaf_id("nostr"), translation.leaves[0].id());
    assert_eq!(leaf_id("nostr").as_str().len(), 64);
    assert_ne!(leaf_id("nostr"), leaf_id("Nostr"));
  }

  #[test]
  fn or_not_and_groups() {
    assert_eq!(
      tree("a OR b"),
      json!({"bool": {"should": [leaf_query("a", true), leaf_query("b", true)], "minimum_should_match": 1}})
    );
    assert_eq!(
      tree("a -b"),
      json!({"bool": {
        "must": [leaf_query("a", true)],
        "filter": [{"bool": {"must_not": [leaf_query("b", true)]}}]
      }})
    );
    assert_eq!(
      tree("(a OR kind:1) c"),
      json!({"bool": {"must": [
        {"bool": {"should": [leaf_query("a", true), {"term": {"kind": 1}}], "minimum_should_match": 1}},
        leaf_query("c", true)
      ]}})
    );
    // A pure attribute query goes to the root filter: no scoring at all.
    let translation = run("kind:1 -kind:7", &Filter::default(), None).unwrap();
    assert_eq!(
      translation.query["bool"]["filter"][0],
      json!({"bool": {"filter": [
        {"term": {"kind": 1}},
        {"bool": {"must_not": [{"term": {"kind": 7}}]}}
      ]}})
    );
    assert!(translation.query["bool"].get("must").is_none());
    assert!(translation.leaves.is_empty());
  }

  #[test]
  fn from_resolves_hex_npub_and_nip05() {
    assert_eq!(
      tree(&format!("from:{}", hex(3))),
      json!({"term": {"pubkey": hex(3)}})
    );
    assert_eq!(
      tree("from:alice@example.org"),
      json!({"term": {"pubkey": hex(7)}})
    );
    let error = run("from:bob@example.org", &Filter::default(), None).unwrap_err();
    assert!(matches!(error, TranslateError::Invalid { span: Some(_) }));
  }

  #[test]
  fn mention_and_reply_use_the_derived_reference_terms() {
    let mention = json!({"term": {"mention": format!("p:{}", hex(4))}});
    assert_eq!(tree(&format!("to:{}", hex(4))), mention);
    assert_eq!(tree(&format!("mention:{}", hex(4))), mention);
    assert_eq!(
      tree(&format!("to:e:{}", hex(5))),
      json!({"term": {"mention": format!("e:{}", hex(5))}})
    );
    assert_eq!(
      tree("to:i:isbn:123"),
      json!({"term": {"mention": "i:isbn:123"}})
    );
    assert_eq!(
      tree(&format!("reply:{}", hex(5))),
      json!({"term": {"reply_to": format!("e:{}", hex(5))}})
    );
    assert_eq!(
      tree("reply:i:Example"),
      json!({"term": {"reply_to": "i:Example"}})
    );
    // Long external references are hashed exactly as the document does (90 kana are 270 bytes,
    // within the 256-scalar query limit).
    let long = "あ".repeat(90);
    assert!(long.len() > INLINE_TAG_BYTES);
    assert_eq!(
      tree(&format!("reply:i:{long}")),
      json!({"term": {"reply_to": tag_key('i', &long).unwrap()}})
    );
  }

  #[test]
  fn kind_tag_has_and_site() {
    assert_eq!(tree("kind:30023"), json!({"term": {"kind": 30023}}));
    // `t:` is the raw tag term: case-sensitive, no lowercase field.
    assert_eq!(tree("t:Nostr"), json!({"term": {"tag": "t:Nostr"}}));
    assert_eq!(tree("t:\"猫 写真\""), json!({"term": {"tag": "t:猫 写真"}}));
    assert_eq!(tree("has:image"), json!({"term": {"has": "image"}}));
    assert_eq!(tree("has:video"), json!({"term": {"has": "video"}}));
    assert_eq!(tree("has:url"), json!({"term": {"has": "url"}}));
    assert_eq!(tree("site:yabu.me"), json!({"term": {"site": "yabu.me"}}));
  }

  #[test]
  fn dates_use_the_evaluated_time_in_jst() {
    // 2026-01-01 00:00:00 JST = 2025-12-31T15:00:00Z.
    assert_eq!(
      tree("since:2026-01-01"),
      json!({"range": {"created_at": {"gte": 1_767_193_200}}})
    );
    assert_eq!(
      tree("until:2026-01-01"),
      json!({"range": {"created_at": {"lte": 1_767_193_200 + 86_399}}})
    );
    // 今日 is 2026-01-15 JST at EVALUATED, whatever `now` says.
    let today = 1_767_193_200 + 14 * 86_400;
    assert_eq!(
      tree("since:今日"),
      json!({"range": {"created_at": {"gte": today}}})
    );
    assert_eq!(
      tree("until:昨日"),
      json!({"range": {"created_at": {"lte": today - 1}}})
    );
    // Monday 2026-01-12 starts this week.
    assert_eq!(
      tree("since:今週"),
      json!({"range": {"created_at": {"gte": today - 3 * 86_400}}})
    );
    assert_eq!(tree("until:1969-12-31"), json!({"match_none": {}}));
  }

  #[test]
  fn ignored_predicates_drop_out() {
    assert_eq!(tree("猫 domain:example.org"), leaf_query("猫", true));
    assert_eq!(tree("猫 OR domain:example.org"), leaf_query("猫", true));
    assert_eq!(tree("猫 mode:keyword live:true"), leaf_query("猫", true));
    assert_eq!(tree("猫 -(language:ja)"), leaf_query("猫", true));
  }

  #[test]
  fn wire_filter_is_pushed_down_whole() {
    let mut filter = Filter::default();
    filter.ids = Some(vec![EventId::from_bytes([1; 32])]);
    filter.authors = Some(vec![Pubkey::from_bytes([2; 32])]);
    filter.kinds = Some(vec![1, 42]);
    filter.since = Some(10);
    filter.until = Some(20);
    assert!(filter.set_tag('t', vec!["Nostr".into(), "x".repeat(INLINE_TAG_BYTES + 1)]));
    assert!(filter.set_tag('e', vec![hex(5)]));
    let translation = run("猫", &filter, Some(99)).unwrap();
    assert_eq!(
      translation.query,
      json!({"bool": {
        "must": [leaf_query("猫", true)],
        "filter": [
          {"terms": {"id": [hex(1)]}},
          {"terms": {"pubkey": [hex(2)]}},
          {"terms": {"kind": [1, 42]}},
          {"range": {"created_at": {"gte": 10, "lte": 20}}},
          {"terms": {"tag": [format!("e:{}", hex(5))]}},
          {"terms": {"tag": ["t:Nostr", tag_key('t', &"x".repeat(INLINE_TAG_BYTES + 1)).unwrap()]}},
          {"range": {"origin_seq": {"lte": 99}}}
        ],
        "must_not": [{"range": {"expiration": {"lte": NOW}}}]
      }})
    );
    let mut empty = Filter::default();
    empty.ids = Some(vec![]);
    empty.authors = Some(vec![]);
    empty.kinds = Some(vec![]);
    let translation = run("猫", &empty, None).unwrap();
    assert_eq!(
      translation.query["bool"]["filter"],
      json!([{"match_none": {}}, {"match_none": {}}, {"match_none": {}}])
    );
    let mut empty_tag = Filter::default();
    assert!(empty_tag.set_tag('t', vec![]));
    let translation = run("猫", &empty_tag, None).unwrap();
    assert_eq!(
      translation.query["bool"]["filter"],
      json!([{"match_none": {}}])
    );
  }

  #[test]
  fn sort_bodies_and_keys() {
    let translation = run("猫", &Filter::default(), None).unwrap();
    let id = EventId::from_bytes([9; 32]);
    let newest = SortKey {
      score: None,
      created_at: 123,
      id,
    };
    let body = search_body(&translation, Sort::Newest, 40, Some(&newest), None);
    assert_eq!(
      body,
      json!({
        "query": translation.query,
        "size": 40,
        "sort": [{"created_at": {"order": "desc"}}, {"id": {"order": "asc"}}],
        "track_total_hits": false,
        "_source": false,
        "search_after": [123, hex(9)]
      })
    );
    assert_eq!(
      SortKey::from_sort_values(Sort::Newest, &[json!(123), json!(hex(9))]),
      Some(newest)
    );
    let relevant = SortKey {
      score: Some(1.5),
      ..newest
    };
    let pit = Pit {
      id: "abc".into(),
      keep_alive: Duration::from_secs(120),
    };
    let body = search_body(
      &translation,
      Sort::Relevance,
      20,
      Some(&relevant),
      Some(&pit),
    );
    assert_eq!(
      body["sort"],
      json!([
        {"_score": {"order": "desc"}},
        {"created_at": {"order": "desc"}},
        {"id": {"order": "asc"}}
      ])
    );
    assert_eq!(body["search_after"], json!([1.5, 123, hex(9)]));
    assert_eq!(body["pit"], json!({"id": "abc", "keep_alive": "120s"}));
    assert_eq!(
      SortKey::from_sort_values(Sort::Relevance, &[json!(1.5), json!(123), json!(hex(9))]),
      Some(relevant)
    );
    assert_eq!(
      SortKey::from_sort_values(Sort::Relevance, &[json!(123), json!(hex(9))]),
      None
    );
    assert_eq!(
      SortKey::from_sort_values(Sort::Newest, &[json!(-1), json!(hex(9))]),
      None
    );
    assert_eq!(
      SortKey::from_sort_values(Sort::Newest, &[json!(1), json!("zz")]),
      None
    );
  }
}
