//! A query evaluated in Rust on one document: live subscriptions decide each new document here
//! (serve), and the in-memory fake of the tests answers searches with it.
//!
//! [`matches`] covers the query forms [`crate::translate`] produces: `bool` (`must`, `filter`,
//! `should` with `minimum_should_match`, `must_not`), `term`, `terms`, `range`, `match_none` and
//! `match_all` on the fields of [`crate::document`]. Text queries (`match`, `match_phrase`) are
//! answered by the caller: the analysis is OpenSearch's, so serve takes the percolator's answer per
//! word or quote leaf ([`live_matches`]).

use argus_nostr::Filter;
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate};
use serde_json::Value;

use crate::translate::{Context, LeafId, TranslateError, leaf_id, predicate_query, wire_filter};

/// Whether `document` matches `query`. `text` answers a `match` or `match_phrase` clause (the
/// whole clause object, e.g. `{"match_phrase": {...}}`).
pub fn matches(query: &Value, document: &Value, text: &mut dyn FnMut(&Value) -> bool) -> bool {
  let Some((kind, body)) = query.as_object().and_then(|object| object.iter().next()) else {
    return false;
  };
  match kind.as_str() {
    "bool" => boolean(body, document, text),
    "term" => single(body).is_some_and(|(field, value)| {
      let value = value.get("value").unwrap_or(value);
      values(document, field).any(|held| equal(held, value))
    }),
    "terms" => single(body).is_some_and(|(field, wanted)| {
      wanted.as_array().is_some_and(|wanted| {
        values(document, field).any(|held| wanted.iter().any(|value| equal(held, value)))
      })
    }),
    "range" => single(body)
      .is_some_and(|(field, bounds)| values(document, field).any(|held| in_range(held, bounds))),
    "match_all" => true,
    "match_none" => false,
    "match" | "match_phrase" => text(query),
    _ => false,
  }
}

fn boolean(body: &Value, document: &Value, text: &mut dyn FnMut(&Value) -> bool) -> bool {
  let clauses = |key: &str| {
    body
      .get(key)
      .map(|clauses| match clauses {
        Value::Array(list) => list.iter().collect::<Vec<_>>(),
        one => vec![one],
      })
      .unwrap_or_default()
  };
  for clause in clauses("must").into_iter().chain(clauses("filter")) {
    if !matches(clause, document, text) {
      return false;
    }
  }
  for clause in clauses("must_not") {
    if matches(clause, document, text) {
      return false;
    }
  }
  let should = clauses("should");
  let required = body
    .get("minimum_should_match")
    .and_then(Value::as_u64)
    .map_or_else(
      // OpenSearch: one `should` is required only when there is no `must` or `filter`.
      || {
        usize::from(
          body.get("must").is_none() && body.get("filter").is_none() && !should.is_empty(),
        )
      },
      |n| n as usize,
    );
  if required == 0 {
    // Optional clauses only score; they are still evaluated so a text callback sees them.
    for clause in &should {
      matches(clause, document, text);
    }
    return true;
  }
  should
    .iter()
    .filter(|clause| matches(clause, document, text))
    .count()
    >= required
}

/// The only `field: value` entry of a term-level query body.
fn single(body: &Value) -> Option<(&str, &Value)> {
  let object = body.as_object()?;
  let mut entries = object
    .iter()
    .filter(|(key, _)| !key.starts_with('_') && *key != "boost");
  let (field, value) = entries.next()?;
  entries.next().is_none().then_some((field.as_str(), value))
}

/// The values a document holds in `field`: one, the elements of an array, or none.
fn values<'a>(document: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
  let held = document.get(field);
  let list: Box<dyn Iterator<Item = &Value>> = match held {
    Some(Value::Array(list)) => Box::new(list.iter()),
    Some(Value::Null) | None => Box::new(std::iter::empty()),
    Some(one) => Box::new(std::iter::once(one)),
  };
  list
}

fn number(value: &Value) -> Option<i128> {
  value
    .as_i64()
    .map(i128::from)
    .or_else(|| value.as_u64().map(i128::from))
}

fn equal(held: &Value, value: &Value) -> bool {
  match (number(held), number(value)) {
    (Some(a), Some(b)) => a == b,
    _ => held.as_str().is_some() && held.as_str() == value.as_str(),
  }
}

fn in_range(held: &Value, bounds: &Value) -> bool {
  let Some(held) = number(held) else {
    return false;
  };
  let bound = |key: &str| bounds.get(key).and_then(number);
  bound("gte").is_none_or(|b| held >= b)
    && bound("gt").is_none_or(|b| held > b)
    && bound("lte").is_none_or(|b| held <= b)
    && bound("lt").is_none_or(|b| held < b)
}

/// Whether a live subscription matches `document` (the [`crate::match_document`] of a new event):
/// the query tree as [`crate::translate`] builds it, its word and quote leaves answered by
/// `leaf` (the percolator), and every NIP-01 condition of `wire`. Expiry is the caller's (it
/// knows the delivery time). [`LiveQuery`] compiles this once for many documents.
pub fn live_matches(
  query: &ParsedQuery,
  wire: &Filter,
  context: &Context<'_>,
  document: &Value,
  leaf: &dyn Fn(&LeafId) -> bool,
) -> Result<bool, TranslateError> {
  Ok(LiveQuery::new(query, wire, context)?.matches(document, leaf))
}

/// A live subscription compiled for [`live_matches`]: the wire clauses and the query DSL of each
/// predicate are built, and each leaf id hashed, once rather than per document.
#[derive(Clone, Debug)]
pub struct LiveQuery {
  wire: Vec<Value>,
  root: Node,
}

#[derive(Clone, Debug)]
enum Node {
  And(Vec<Node>),
  Or(Vec<Node>),
  Not(Box<Node>),
  Leaf(LeafId),
  Query(Value),
}

impl LiveQuery {
  /// `context` is fixed for the subscription (its evaluation time and resolved keys).
  pub fn new(
    query: &ParsedQuery,
    wire: &Filter,
    context: &Context<'_>,
  ) -> Result<Self, TranslateError> {
    Ok(Self {
      wire: wire_filter(wire),
      root: compile(&query.ast, context)?.ok_or(TranslateError::Invalid { span: None })?,
    })
  }

  /// Whether `document` matches, its text leaves answered by `leaf`.
  pub fn matches(&self, document: &Value, leaf: &dyn Fn(&LeafId) -> bool) -> bool {
    let mut never = |_: &Value| false;
    self
      .wire
      .iter()
      .all(|clause| matches(clause, document, &mut never))
      && self.root.matches(document, leaf)
  }
}

impl Node {
  fn matches(&self, document: &Value, leaf: &dyn Fn(&LeafId) -> bool) -> bool {
    match self {
      Self::And(children) => children.iter().all(|child| child.matches(document, leaf)),
      Self::Or(children) => children.iter().any(|child| child.matches(document, leaf)),
      Self::Not(child) => !child.matches(document, leaf),
      Self::Leaf(id) => leaf(id),
      Self::Query(query) => matches(query, document, &mut |_: &Value| false),
    }
  }
}

/// The node of `expr`, None where the search ignores it (as [`crate::translate`] drops it).
fn compile(expr: &Expr, context: &Context<'_>) -> Result<Option<Node>, TranslateError> {
  Ok(match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      let mut nodes = Vec::with_capacity(children.len());
      for child in children {
        nodes.extend(compile(child, context)?);
      }
      // Leaves first: the percolator's answer is a lookup, cheaper than a document walk.
      nodes.sort_by_key(|node| !matches!(node, Node::Leaf(_)));
      match nodes.len() {
        0 => None,
        1 => nodes.pop(),
        _ if matches!(expr.kind, ExprKind::And { .. }) => Some(Node::And(nodes)),
        _ => Some(Node::Or(nodes)),
      }
    }
    ExprKind::Not { child } => compile(child, context)?.map(|node| Node::Not(Box::new(node))),
    ExprKind::Predicate { predicate } => match predicate {
      _ if predicate.ignored() => None,
      Predicate::Word(text) | Predicate::Quote(text) => Some(Node::Leaf(leaf_id(text))),
      _ => predicate_query(predicate, expr.span, context)?.map(Node::Query),
    },
  })
}

#[cfg(test)]
mod tests {
  use std::collections::{BTreeMap, BTreeSet};

  use argus_nostr::{Event, Pubkey};
  use serde_json::json;

  use super::*;
  use crate::translate::translate;

  #[test]
  fn term_level_queries_on_scalars_and_arrays() {
    let doc = json!({"kind": 1, "tag": ["t:a", "t:b"], "created_at": 100, "pubkey": "ab"});
    let none = &mut |_: &Value| false;
    assert!(matches(&json!({"term": {"kind": 1}}), &doc, none));
    assert!(!matches(&json!({"term": {"kind": 2}}), &doc, none));
    assert!(matches(&json!({"term": {"tag": "t:b"}}), &doc, none));
    assert!(matches(
      &json!({"terms": {"tag": ["x", "t:a"]}}),
      &doc,
      none
    ));
    assert!(!matches(&json!({"terms": {"tag": []}}), &doc, none));
    assert!(matches(
      &json!({"range": {"created_at": {"gte": 100, "lte": 100}}}),
      &doc,
      none
    ));
    assert!(!matches(
      &json!({"range": {"created_at": {"gt": 100}}}),
      &doc,
      none
    ));
    assert!(!matches(
      &json!({"range": {"expiration": {"lte": 5}}}),
      &doc,
      none
    ));
    assert!(!matches(&json!({"match_none": {}}), &doc, none));
    assert!(matches(
      &json!({"bool": {"must_not": [{"term": {"kind": 2}}]}}),
      &doc,
      none
    ));
    assert!(!matches(
      &json!({"bool": {"should": [{"term": {"kind": 2}}], "minimum_should_match": 1}}),
      &doc,
      none
    ));
    // `should` beside `must` is optional.
    assert!(matches(
      &json!({"bool": {"must": [{"term": {"kind": 1}}], "should": [{"term": {"kind": 2}}]}}),
      &doc,
      none
    ));
  }

  fn event(content: &str, kind: u16, tags: &[&[&str]]) -> Event {
    serde_json::from_value(json!({
      "id": "0".repeat(63) + "1",
      "pubkey": "a".repeat(64),
      "created_at": 1_765_000_000,
      "kind": kind,
      "tags": tags,
      "content": content,
      "sig": "b".repeat(128),
    }))
    .unwrap()
  }

  fn document(event: &Event) -> Value {
    crate::document(
      &argus_rules::IndexedEvent {
        event: event.clone(),
        sources: BTreeSet::new(),
        judge_version: 0,
        annotations: BTreeMap::new(),
      },
      1,
      1,
    )
    .unwrap()
  }

  /// The live evaluation agrees with the translated query evaluated whole, with text leaves
  /// answered the same way.
  #[test]
  fn live_matches_agree_with_the_translated_query() {
    let keys = BTreeMap::new();
    let context = Context {
      now: 1_765_000_000,
      keys: &keys,
    };
    let doc = document(&event("猫が好き", 1, &[&["t", "cats"]]));
    let leaves = |truth: &'static [&'static str]| {
      move |id: &LeafId| truth.iter().any(|text| leaf_id(text) == *id)
    };
    for (query, truth, expected) in [
      ("猫", &["猫"][..], true),
      ("猫", &[][..], false),
      ("猫 -犬", &["猫"][..], true),
      ("猫 -犬", &["猫", "犬"][..], false),
      ("猫 OR 犬", &["犬"][..], true),
      ("猫 t:cats", &["猫"][..], true),
      ("猫 t:dogs", &["猫"][..], false),
      ("猫 kind:1", &["猫"][..], true),
      ("猫 kind:7", &["猫"][..], false),
      ("猫 -kind:7", &["猫"][..], true),
      ("猫 since:2025-01-01", &["猫"][..], true),
      ("猫 until:2020-01-01", &["猫"][..], false),
    ] {
      let parsed = argus_query::parse(query).unwrap();
      let live = live_matches(&parsed, &Filter::default(), &context, &doc, &leaves(truth)).unwrap();
      assert_eq!(live, expected, "{query} {truth:?}");
      let translation = translate(&parsed, &Filter::default(), &context, None).unwrap();
      let mut text = |clause: &Value| {
        // A leaf's clauses all carry its (NFKC) text; answer them from the same truth.
        let text = clause
          .as_object()
          .and_then(|o| o.values().next())
          .and_then(|v| v.as_object())
          .and_then(|o| o.values().next())
          .and_then(|v| v.get("query").or(Some(v)))
          .and_then(Value::as_str)
          .unwrap_or_default()
          .to_owned();
        truth.iter().any(|t| *t == text)
      };
      assert_eq!(
        matches(&translation.query, &doc, &mut text),
        expected,
        "{query} {truth:?}"
      );
    }
  }

  #[test]
  fn live_matches_apply_the_wire_filter() {
    let keys = BTreeMap::new();
    let context = Context {
      now: 1_765_000_000,
      keys: &keys,
    };
    let doc = document(&event("猫", 1, &[&["t", "cats"]]));
    let parsed = argus_query::parse("猫").unwrap();
    let yes = |_: &LeafId| true;
    let mut wire = Filter::default();
    wire.kinds = Some(vec![7]);
    assert!(!live_matches(&parsed, &wire, &context, &doc, &yes).unwrap());
    wire.kinds = Some(vec![1]);
    assert!(live_matches(&parsed, &wire, &context, &doc, &yes).unwrap());
    wire.authors = Some(vec![Pubkey::from_bytes([1; 32])]);
    assert!(!live_matches(&parsed, &wire, &context, &doc, &yes).unwrap());
    let mut tags = Filter::default();
    assert!(tags.set_tag('t', vec!["cats".into()]));
    assert!(live_matches(&parsed, &tags, &context, &doc, &yes).unwrap());
    assert!(tags.set_tag('t', vec!["dogs".into()]));
    assert!(!live_matches(&parsed, &tags, &context, &doc, &yes).unwrap());
  }
}
