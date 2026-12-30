//! A query evaluated in Rust on one document: live subscriptions decide each new document here
//! (serve), and the in-memory fake of the tests answers searches with it.
//!
//! [`matches`] covers the query forms [`crate::translate`] produces: `bool` (`must`, `filter`,
//! `should` with `minimum_should_match`, `must_not`), `term` (also `case_insensitive`), `terms`,
//! `prefix` (also `case_insensitive`), `range`, `match_none` and `match_all` on the fields of
//! [`crate::document`]. Text queries (`match`, `match_phrase`, `intervals`, and `prefix` on a
//! `content` field; `title:` too) are answered by the caller: the analysis is OpenSearch's, so serve takes the
//! percolator's answer per text leaf ([`live_matches`]).

use std::sync::Arc;

use argus_nostr::{Filter, Pubkey};
use argus_query::{Expr, ExprKind, FEED_KIND, ParsedQuery, Predicate, Time};
use serde_json::Value;

use crate::translate::{
  Context, HIDDEN_KINDS, LeafId, People, PubkeySet, TranslateError, predicate_query, resolve,
  shows_feeds, text_leaf, wire_filter,
};

/// Whether `document` matches `query`. `text` answers a `match` or `match_phrase` clause (the
/// whole clause object, e.g. `{"match_phrase": {...}}`).
pub fn matches(query: &Value, document: &Value, text: &mut dyn FnMut(&Value) -> bool) -> bool {
  let Some((kind, body)) = query.as_object().and_then(|object| object.iter().next()) else {
    return false;
  };
  match kind.as_str() {
    "bool" => boolean(body, document, text),
    "term" => single(body).is_some_and(|(field, value)| {
      let any_case = case_insensitive(value);
      let value = value.get("value").unwrap_or(value);
      values(document, field).any(|held| {
        if any_case {
          held
            .as_str()
            .zip(value.as_str())
            .is_some_and(|(held, value)| same_letters(held, value, false))
        } else {
          equal(held, value)
        }
      })
    }),
    "prefix" if single(body).is_some_and(|(field, _)| field.starts_with("content")) => text(query),
    "prefix" => single(body).is_some_and(|(field, value)| {
      let any_case = case_insensitive(value);
      let Some(stem) = value.get("value").unwrap_or(value).as_str() else {
        return false;
      };
      values(document, field).any(|held| {
        held.as_str().is_some_and(|held| {
          if any_case {
            same_letters(held, stem, true)
          } else {
            held.starts_with(stem)
          }
        })
      })
    }),
    "terms" => single(body).is_some_and(|(field, wanted)| {
      wanted.as_array().is_some_and(|wanted| {
        values(document, field).any(|held| wanted.iter().any(|value| equal(held, value)))
      })
    }),
    "range" => single(body)
      .is_some_and(|(field, bounds)| values(document, field).any(|held| in_range(held, bounds))),
    "exists" => body
      .get("field")
      .and_then(Value::as_str)
      .is_some_and(|field| values(document, field).next().is_some()),
    // the freshness of `sort:relevance` scores only
    "function_score" => matches(&body["query"], document, text),
    "match_all" => true,
    "match_none" => false,
    "match" | "match_phrase" | "intervals" | "more_like_this" => text(query),
    _ => false,
  }
}

/// The `_name`s of the `bool` clauses in `query` that match `document`, in query order (what
/// OpenSearch lists as a hit's `matched_queries`).
pub fn matched_names(
  query: &Value,
  document: &Value,
  text: &mut dyn FnMut(&Value) -> bool,
) -> Vec<String> {
  let mut names = Vec::new();
  named(query, document, text, &mut names);
  names
}

fn named(
  query: &Value,
  document: &Value,
  text: &mut dyn FnMut(&Value) -> bool,
  names: &mut Vec<String>,
) {
  match query {
    Value::Object(object) => {
      if let Some(name) = object
        .get("bool")
        .and_then(|body| body.get("_name"))
        .and_then(Value::as_str)
        && matches(query, document, text)
      {
        names.push(name.to_owned());
      }
      for value in object.values() {
        named(value, document, text, names);
      }
    }
    Value::Array(list) => {
      for value in list {
        named(value, document, text, names);
      }
    }
    _ => {}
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

/// A term-level option object with `case_insensitive: true`.
fn case_insensitive(options: &Value) -> bool {
  options.get("case_insensitive").and_then(Value::as_bool) == Some(true)
}

/// The other case of a character as OpenSearch's `case_insensitive` takes it (Lucene
/// `AutomatonQueries.toCaseInsensitiveChar`): upper case for a lower-case letter, lower case
/// otherwise, where that is one character.
fn other_case(c: char) -> char {
  let other: String = if c.is_lowercase() {
    c.to_uppercase().collect()
  } else {
    c.to_lowercase().collect()
  };
  let mut chars = other.chars();
  match (chars.next(), chars.next()) {
    (Some(one), None) => one,
    _ => c,
  }
}

/// Whether `held` is `wanted` (or starts with it, `prefix`), each character as written or in its
/// other case ([`other_case`]).
fn same_letters(held: &str, wanted: &str, prefix: bool) -> bool {
  let mut held = held.chars();
  for c in wanted.chars() {
    match held.next() {
      Some(h) if h == c || h == other_case(c) => {}
      _ => return false,
    }
  }
  prefix || held.next().is_none()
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
/// `leaf` (the percolator), and every NIP-01 condition of `wire`. A list of people
/// ([`HIDDEN_KINDS`]) never matches, a named feed only when asked for. Expiry is the caller's (it
/// knows the delivery time). [`LiveQuery`] compiles this once for many documents.
pub fn live_matches(
  query: &ParsedQuery,
  wire: &Filter,
  context: &Context<'_>,
  document: &Value,
  leaf: &dyn Fn(&LeafId) -> bool,
) -> Result<bool, TranslateError> {
  Ok(LiveQuery::new(query, wire, context)?.matches(document, context.now, leaf))
}

/// A live subscription compiled for [`live_matches`]: the wire clauses and the query DSL of each
/// predicate are built, and each leaf id hashed, once rather than per document.
#[derive(Clone, Debug)]
pub struct LiveQuery {
  wire: Vec<Value>,
  /// Named feeds are delivered ([`shows_feeds`]).
  feeds: bool,
  root: Node,
}

#[derive(Clone, Debug)]
enum Node {
  And(Vec<Node>),
  Or(Vec<Node>),
  Not(Box<Node>),
  Leaf(LeafId),
  /// `following:` and `in:`: the document's author is in the set (one hash lookup).
  Authors(Arc<PubkeySet>),
  /// `is:bot`: the author is on the bot list of the moment (one hash lookup).
  Bots(crate::Bots),
  /// `since:-7d` and `until:-7d`: at most, at least this many seconds before the moment asked for.
  Since(u64),
  Until(u64),
  Query(Value),
}

impl LiveQuery {
  /// `context` is fixed for the subscription (its resolved keys and lists), but for its time: a
  /// relative `since:`/`until:` counts from the `now` of each [`Self::matches`].
  pub fn new(
    query: &ParsedQuery,
    wire: &Filter,
    context: &Context<'_>,
  ) -> Result<Self, TranslateError> {
    Ok(Self {
      wire: wire_filter(wire),
      feeds: shows_feeds(query, wire),
      root: compile(&query.ast, context)?.ok_or(TranslateError::Invalid { span: None })?,
    })
  }

  /// Whether `document` matches at `now`, its text leaves answered by `leaf`.
  pub fn matches(&self, document: &Value, now: u64, leaf: &dyn Fn(&LeafId) -> bool) -> bool {
    let mut never = |_: &Value| false;
    let kind = document.get("kind").and_then(Value::as_u64);
    !HIDDEN_KINDS
      .iter()
      .any(|hidden| kind == Some((*hidden).into()))
      && (self.feeds || kind != Some(FEED_KIND.into()))
      && self
        .wire
        .iter()
        .all(|clause| matches(clause, document, &mut never))
      && self.root.matches(document, now, leaf)
  }
}

impl Node {
  fn matches(&self, document: &Value, now: u64, leaf: &dyn Fn(&LeafId) -> bool) -> bool {
    let holds = |child: &Self| child.matches(document, now, leaf);
    let created_at = || document.get("created_at").and_then(Value::as_u64);
    match self {
      Self::And(children) => children.iter().all(holds),
      Self::Or(children) => children.iter().any(holds),
      Self::Not(child) => !holds(child),
      Self::Since(ago) => created_at().is_some_and(|at| at.saturating_add(*ago) >= now),
      Self::Until(ago) => created_at().is_some_and(|at| at.saturating_add(*ago) <= now),
      Self::Leaf(id) => leaf(id),
      Self::Authors(set) => author(document).is_some_and(|key| set.contains(&key)),
      Self::Bots(bots) => author(document).is_some_and(|key| bots.current().contains(&key)),
      Self::Query(query) => matches(query, document, &mut |_: &Value| false),
    }
  }
}

/// The author of an indexed document.
fn author(document: &Value) -> Option<Pubkey> {
  document.get("pubkey")?.as_str()?.parse().ok()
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
      // words, quotes, proximity, word prefixes and titles: the percolator's answer
      _ if let Some(leaf) = text_leaf(predicate, expr.span) => Some(Node::Leaf(leaf.id())),
      Predicate::Following(_) | Predicate::In(_) => {
        let people = match predicate {
          Predicate::In(address) => People::List(address.clone()),
          Predicate::Following(author) => People::Follows(*resolve(author, context, expr.span)?),
          _ => unreachable!(),
        };
        let set = context.following.get(&people);
        Some(Node::Authors(Arc::clone(set.ok_or(
          TranslateError::Invalid {
            span: Some(expr.span),
          },
        )?)))
      }
      Predicate::Is(argus_query::Is::Bot) => Some(Node::Bots(context.bots.clone())),
      Predicate::Since(Time::Ago(ago)) => Some(Node::Since(ago.seconds())),
      Predicate::Until(Time::Ago(ago)) => Some(Node::Until(ago.seconds())),
      _ => predicate_query(predicate, expr.span, context)?.map(Node::Query),
    },
  })
}

#[cfg(test)]
mod tests {
  use std::collections::{BTreeMap, BTreeSet};

  use argus_nostr::Event;
  use serde_json::json;

  use super::*;
  use crate::translate::{leaf_id, translate};

  /// Grammar 6: `t:` in any case and `t:nos*`, as OpenSearch's `case_insensitive` takes them; a
  /// `prefix` on `content` is a text clause.
  #[test]
  fn case_insensitive_terms_and_prefixes() {
    let doc = json!({"tag": ["t:Nostr", "t:ÄÖ", "T:upper"]});
    let none = &mut |_: &Value| false;
    let term = |value: &str| json!({"term": {"tag": {"value": value, "case_insensitive": true}}});
    let prefix =
      |value: &str| json!({"prefix": {"tag": {"value": value, "case_insensitive": true}}});
    assert!(matches(&term("t:nostr"), &doc, none));
    assert!(matches(&term("t:NOSTR"), &doc, none));
    assert!(!matches(&term("t:nost"), &doc, none));
    assert!(matches(&term("t:äö"), &doc, none));
    // the letter of the tag name is a character like the others
    assert!(matches(&term("t:upper"), &doc, none));
    assert!(!matches(
      &json!({"term": {"tag": {"value": "t:nostr"}}}),
      &doc,
      none
    ));
    assert!(matches(&prefix("t:NOS"), &doc, none));
    assert!(matches(&prefix("t:nostr"), &doc, none));
    assert!(!matches(&prefix("t:nostrich"), &doc, none));
    assert!(!matches(&json!({"prefix": {"tag": "t:nos"}}), &doc, none));
    assert!(matches(&json!({"prefix": {"tag": "t:Nos"}}), &doc, none));
    let mut asked = Vec::new();
    let text = &mut |clause: &Value| {
      asked.push(clause.clone());
      true
    };
    let clause = json!({"prefix": {"content.gram": {"value": "nost"}}});
    assert!(matches(&clause, &doc, text));
    let interval = json!({"intervals": {"content.uni": {"match": {"query": "a"}}}});
    assert!(matches(&interval, &doc, text));
    assert_eq!(asked, [clause, interval]);
  }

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
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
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
      ("language:ja", &[][..], true),
      ("lang:ja kind:1", &[][..], true),
      ("language:en", &[][..], false),
      ("猫 -language:ja", &["猫"][..], false),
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
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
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

  /// A list of people matches neither the translated query nor a live subscription, also when its
  /// kind, its address or its id is asked for.
  #[test]
  fn lists_of_people_never_match() {
    let keys = BTreeMap::new();
    let context = Context {
      now: 1_765_000_000,
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    let post = json!({"kind": 1, "pubkey": "a".repeat(64), "created_at": 1});
    let yes = |_: &LeafId| true;
    let any = Filter::default();
    for kind in HIDDEN_KINDS {
      let list = event("猫", kind, &[&["d", "x"], &["title", "猫"], &["p", "b"]]);
      let doc = document(&list);
      let found = |query: &str, wire: &Filter| {
        let parsed = argus_query::parse(query).unwrap();
        let translation = translate(&parsed, wire, &context, None).unwrap();
        live_matches(&parsed, wire, &context, &doc, &yes).unwrap()
          || matches(&translation.query, &doc, &mut |_| true)
      };
      for query in [
        "猫",
        &format!("kind:{kind}"),
        &format!("kind:1 OR kind:{kind}"),
        "since:2000-01-01 -kind:1",
      ] {
        assert!(!found(query, &any), "{query}");
      }
      let mut wire = Filter::default();
      wire.kinds = Some(vec![kind]);
      assert!(!found("since:2000-01-01", &wire));
      wire.authors = Some(vec![list.pubkey]);
      assert!(wire.set_tag('d', vec!["x".into()]));
      assert!(!found("since:2000-01-01", &wire));
      let mut wire = Filter::default();
      wire.ids = Some(vec![list.id]);
      assert!(!found("since:2000-01-01", &wire));
    }
    let parsed = argus_query::parse("kind:1").unwrap();
    assert!(live_matches(&parsed, &any, &context, &post, &yes).unwrap());
  }

  /// A named feed is a text by a stranger: only a query or a filter that asks for the kind (or
  /// for the event) finds it, the same in a search and live.
  #[test]
  fn named_feeds_match_only_when_asked_for() {
    let keys = BTreeMap::new();
    let context = Context {
      now: 1_765_000_000,
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    let feed = event("猫", 31890, &[&["d", "x"], &["title", "猫"]]);
    let doc = document(&feed);
    let yes = |_: &LeafId| true;
    let found = |query: &str, wire: &Filter| {
      let parsed = argus_query::parse(query).unwrap();
      let live = live_matches(&parsed, wire, &context, &doc, &yes).unwrap();
      let translation = translate(&parsed, wire, &context, None).unwrap();
      assert_eq!(
        matches(&translation.query, &doc, &mut |_| true),
        live,
        "{query}"
      );
      live
    };
    let any = Filter::default();
    for query in ["猫", "title:猫", "猫 -kind:1", "猫 -(-kind:1 -kind:42)"] {
      assert!(!found(query, &any), "{query}");
    }
    for query in [
      "kind:31890",
      "猫 (kind:1 OR kind:31890)",
      "猫 -(-kind:31890)",
    ] {
      assert!(found(query, &any), "{query}");
    }
    let mut wire = Filter::default();
    wire.kinds = Some(vec![1]);
    assert!(!found("猫", &wire));
    wire.kinds = Some(vec![1, 31890]);
    assert!(found("猫", &wire));
    let mut wire = Filter::default();
    wire.ids = Some(vec![feed.id]);
    assert!(found("猫", &wire));
  }

  /// The `following:` node is one set lookup on the author, and the search side gets the same
  /// keys as a `terms` query (or `match_none` for an empty list).
  #[test]
  fn author_sets_match_by_lookup_and_translate_to_terms() {
    let a = Pubkey::from_bytes([1; 32]);
    let b = Pubkey::from_bytes([2; 32]);
    let set = Arc::new(PubkeySet::new([b, a, b]));
    assert_eq!(set.len(), 2);
    let node = Node::Authors(Arc::clone(&set));
    let no = |_: &LeafId| false;
    assert!(node.matches(&json!({"pubkey": a.to_hex()}), 1_000, &no));
    assert!(!node.matches(&json!({"pubkey": "0".repeat(64)}), 1_000, &no));
    assert!(!node.matches(&json!({"pubkey": "not hex"}), 1_000, &no));
    assert!(!node.matches(&json!({}), 1_000, &no));
    let query = set.query();
    assert_eq!(
      query,
      json!({"terms": {"pubkey": [a.to_hex(), b.to_hex()]}})
    );
    let mut never = |_: &Value| false;
    assert!(matches(&query, &json!({"pubkey": b.to_hex()}), &mut never));
    assert_eq!(PubkeySet::default().query(), json!({"match_none": {}}));
  }

  /// `is:bot`: live reads the bot list of the moment, so a profile that gains or drops the flag
  /// changes what a subscription registered before matches; the search side is the `terms` query
  /// of the list at translation, and `-is:bot` its negation.
  #[test]
  fn bots_are_read_when_matching() {
    let bot = Pubkey::from_bytes([1; 32]);
    let person = Pubkey::from_bytes([2; 32]);
    let bots = crate::Bots::default();
    let context = Context {
      now: 1_000,
      keys: &BTreeMap::new(),
      following: &crate::NO_FOLLOWING,
      bots: &bots,
      similar: None,
    };
    let only = LiveQuery::new(
      &argus_query::parse("is:bot").unwrap(),
      &Filter::default(),
      &context,
    )
    .unwrap();
    let not = LiveQuery::new(
      &argus_query::parse("kind:1 -is:bot").unwrap(),
      &Filter::default(),
      &context,
    )
    .unwrap();
    let doc = |key: Pubkey| json!({"kind": 1, "pubkey": key.to_hex(), "created_at": 900});
    let no = |_: &LeafId| false;
    // not loaded yet: nobody is a bot
    assert!(!only.matches(&doc(bot), 1_000, &no) && not.matches(&doc(bot), 1_000, &no));
    bots.replace(PubkeySet::new([bot]));
    assert!(only.matches(&doc(bot), 1_000, &no) && !only.matches(&doc(person), 1_000, &no));
    assert!(!not.matches(&doc(bot), 1_000, &no) && not.matches(&doc(person), 1_000, &no));
    // the author dropped the flag
    bots.replace(PubkeySet::new([]));
    assert!(!only.matches(&doc(bot), 1_000, &no) && not.matches(&doc(bot), 1_000, &no));
    bots.replace(PubkeySet::new([bot]));
    let translation = crate::translate(
      &argus_query::parse("kind:1 -is:bot").unwrap(),
      &Filter::default(),
      &context,
      None,
    )
    .unwrap();
    let mut never = |_: &Value| false;
    assert!(!matches(&translation.query, &doc(bot), &mut never));
    assert!(matches(&translation.query, &doc(person), &mut never));
    assert!(
      translation.query.to_string().contains(&format!(
        "{{\"terms\":{{\"pubkey\":[\"{}\"]}}}}",
        bot.to_hex()
      )),
      "{}",
      translation.query
    );
  }

  /// A relative bound counts from the moment asked for, exactly as a search translated at that
  /// moment: at the bound, a second before it and after it.
  #[test]
  fn relative_bounds_move_as_a_search_of_that_moment() {
    let no = |_: &LeafId| false;
    let doc = json!({"kind": 1, "created_at": 100_000});
    for (text, first, last) in [
      ("until:-1h", 103_600, u64::MAX),
      ("since:-1h", 0, 103_600),
      ("since:-2h until:-1h", 103_600, 107_200),
      ("kind:1 -until:-1h", 0, 103_599),
      ("kind:1 -since:-1h", 103_601, u64::MAX),
      ("since:-10m OR until:-1h", 0, 100_600),
    ] {
      let query = argus_query::parse(text).unwrap();
      let keys = BTreeMap::new();
      let at = |now: u64| Context {
        now,
        keys: &keys,
        following: &crate::NO_FOLLOWING,
        bots: &crate::NO_BOTS,
        similar: None,
      };
      let wire = Filter::default();
      let live = LiveQuery::new(&query, &wire, &at(50_000)).unwrap();
      for now in [
        90_000, 100_000, 100_600, 100_601, 103_599, 103_600, 103_601, 107_200, 107_201, 500_000,
      ] {
        let search = translate(&query, &wire, &at(now), None).unwrap().query;
        let expected = matches(&search, &doc, &mut |_| false);
        assert_eq!(live.matches(&doc, now, &no), expected, "{text} at {now}");
        if !text.contains("OR") {
          assert_eq!(expected, (first..=last).contains(&now), "{text} at {now}");
        }
      }
    }
  }
}
