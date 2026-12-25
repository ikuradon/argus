//! Heavy-query monitoring: the shape of a search (counts and operator names only, never terms,
//! pubkeys or content), its duration by path, mode and operator class, its outcome, and a log line
//! for a search slower than [`SLOW_SEARCH`].

use std::{
  collections::BTreeMap,
  sync::{Arc, Mutex},
  time::Duration,
};

use argus_query::{Expr, ExprKind, Mode, ParsedQuery, Predicate};

/// A search at least this slow is logged (its shape only).
pub(crate) const SLOW_SEARCH: Duration = Duration::from_secs(1);

/// What a search asked for, without any of its values: the mode, the heaviest operator class, and
/// how many words, quotes, proximity quotes and operators of each key it has (over all filters of
/// a REQ or COUNT).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Shape {
  mode: Option<Mode>,
  filters: u16,
  words: u16,
  quotes: u16,
  near: u16,
  following: bool,
  /// A word or hashtag prefix (grammar 6): a term-dictionary walk.
  prefix: bool,
  operators: BTreeMap<&'static str, u16>,
}

/// Where the shape of a search is left once its queries are parsed (a worker parses them).
pub(crate) type ShapeSlot = Arc<Mutex<Shape>>;

impl Shape {
  pub fn add(&mut self, query: &ParsedQuery) {
    let mode = crate::semantic::mode(query);
    self.mode = Some(match (self.mode, mode) {
      (Some(Mode::Semantic), _) | (_, Mode::Semantic) => Mode::Semantic,
      (Some(Mode::Hybrid), _) | (_, Mode::Hybrid) => Mode::Hybrid,
      _ => Mode::Keyword,
    });
    self.filters = self.filters.saturating_add(1);
    self.walk(&query.ast);
  }

  fn walk(&mut self, expr: &Expr) {
    match &expr.kind {
      ExprKind::And { children } | ExprKind::Or { children } => {
        if matches!(expr.kind, ExprKind::Or { .. }) {
          self.count("OR");
        }
        for child in children {
          self.walk(child);
        }
      }
      ExprKind::Not { child } => {
        self.count("NOT");
        self.walk(child);
      }
      ExprKind::Predicate { predicate } => match predicate {
        Predicate::Word(_) => self.words = self.words.saturating_add(1),
        Predicate::Quote(_) => self.quotes = self.quotes.saturating_add(1),
        Predicate::Near(_) | Predicate::Proximity(_) => self.near = self.near.saturating_add(1),
        _ => {
          self.following |= matches!(predicate, Predicate::Following(_) | Predicate::In(_));
          self.prefix |= matches!(predicate, Predicate::Prefix(_) | Predicate::TagPrefix(_));
          self.count(key(predicate));
        }
      },
    }
  }

  fn count(&mut self, key: &'static str) {
    let count = self.operators.entry(key).or_default();
    *count = count.saturating_add(1);
  }

  /// `keyword`, `hybrid`, `semantic`, or `unparsed` (the query was refused before it was read).
  pub fn mode(&self) -> &'static str {
    self.mode.map_or("unparsed", Mode::as_str)
  }

  /// The heaviest operator class: `following` (a list of people), `prefix` (a word or hashtag
  /// prefix), `near` (a proximity quote or proximity),
  /// `text` (words or quotes), `attributes` (operators only), or `unparsed`.
  pub fn class(&self) -> &'static str {
    if self.mode.is_none() {
      "unparsed"
    } else if self.following {
      "following"
    } else if self.prefix {
      "prefix"
    } else if self.near > 0 {
      "near"
    } else if self.words > 0 || self.quotes > 0 {
      "text"
    } else {
      "attributes"
    }
  }

  /// `key:count` of each operator, comma separated (`from:1,kind:2,NOT:1`).
  pub fn operators(&self) -> String {
    self
      .operators
      .iter()
      .map(|(key, count)| format!("{key}:{count}"))
      .collect::<Vec<_>>()
      .join(",")
  }

  pub fn filters(&self) -> u16 {
    self.filters
  }

  pub fn words(&self) -> u16 {
    self.words
  }

  pub fn quotes(&self) -> u16 {
    self.quotes
  }

  pub fn near(&self) -> u16 {
    self.near
  }
}

/// The key of an operator predicate, as written (canonical names).
fn key(predicate: &Predicate) -> &'static str {
  match predicate {
    Predicate::Word(_) | Predicate::Quote(_) | Predicate::Near(_) | Predicate::Proximity(_) => {
      "text"
    }
    Predicate::Prefix(_) => "prefix",
    Predicate::TagPrefix(_) => "t",
    Predicate::Similar(_) => "similar",
    Predicate::From(_) => "from",
    Predicate::Mention(_) => "to",
    Predicate::Reply(_) => "reply",
    Predicate::Kind(_) => "kind",
    Predicate::Tag(_) => "t",
    Predicate::Since(_) => "since",
    Predicate::Until(_) => "until",
    Predicate::Has(_) => "has",
    Predicate::Site(_) => "site",
    Predicate::Include(_) => "include",
    Predicate::Language(_) => "language",
    Predicate::Following(_) => "following",
    Predicate::In(_) => "in",
    Predicate::Nsfw(_) => "nsfw",
    Predicate::Sentiment(_) => "sentiment",
    Predicate::Domain(_) => "domain",
    Predicate::Mode(_) => "mode",
    Predicate::Sort(_) => "sort",
    Predicate::Offset(_) => "offset",
    Predicate::Live(_) => "live",
    Predicate::Is(_) => "is",
    Predicate::Thread(_) => "thread",
    Predicate::Len(_) => "len",
    Predicate::Pow(_) => "pow",
    Predicate::Images(_) => "images",
    Predicate::Title(_) => "title",
    Predicate::Quoting(_) => "quote",
    Predicate::Emoji(_) => "emoji",
    Predicate::Client(_) => "client",
    Predicate::Via(_) => "via",
    Predicate::Label(_) => "label",
    Predicate::Geo(_) => "geo",
    Predicate::Url(_) => "url",
    Predicate::Reactions(reactions) => reactions.count.as_str(),
    Predicate::PerAuthor(_) => "per_author",
    Predicate::Feed(_) => "feed",
    Predicate::Me(_) => "me",
  }
}

/// The outcome class of a failed search (`code` and HTTP `status`; None when it succeeded):
/// `ok`, `timeout` (out of time), `rejected` (refused for load or limits), `error` (the service or
/// an upstream it needs failed: any 5xx not listed as rejected), or `invalid` (the request).
pub(crate) fn outcome(failure: Option<(u16, &str)>) -> &'static str {
  let Some((status, code)) = failure else {
    return "ok";
  };
  match code {
    "query_too_expensive" | "request_timeout" | "initial_wait_exceeded" => "timeout",
    "busy"
    | "rate_limited"
    | "semantic_busy"
    | "nip05_busy"
    | "initial_request_capacity"
    | "ip_rate_table_full"
    | "subscription_limit_global"
    | "subscription_limit_ip"
    | "subscription_limit_connection"
    | "subscription_memory"
    | "following_too_large"
    | "following_too_many"
    | "list_too_large"
    | "result_too_large"
    | "aggregate_busy"
    | "aggregate_range" => "rejected",
    _ if status >= 500 => "error",
    _ => "invalid",
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn shapes_hold_counts_and_keys_only() {
    let mut shape = Shape::default();
    assert_eq!((shape.mode(), shape.class()), ("unparsed", "unparsed"));
    shape.add(&argus_query::parse("kind:1 -kind:7 since:-1h").unwrap());
    assert_eq!((shape.mode(), shape.class()), ("keyword", "attributes"));
    shape.add(&argus_query::parse("猫 OR \"犬 猫\" from:alice@example.org").unwrap());
    assert_eq!(shape.class(), "text");
    assert_eq!(shape.operators(), "NOT:1,OR:1,from:1,kind:2,since:1");
    assert_eq!((shape.filters(), shape.words(), shape.quotes()), (2, 1, 1));
    shape.add(&argus_query::parse("\"a b\"~2 mode:hybrid").unwrap());
    assert_eq!(
      (shape.mode(), shape.class(), shape.near()),
      ("hybrid", "near", 1)
    );
    shape.add(&argus_query::parse(&format!("following:{}", "ab".repeat(32))).unwrap());
    assert_eq!(shape.class(), "following");
    // nothing of the values: no word, no identifier
    let text = format!("{shape:?}{}", shape.operators());
    assert!(!text.contains("alice") && !text.contains("猫") && !text.contains("abab"));
    assert_eq!(outcome(None), "ok");
    assert_eq!(outcome(Some((422, "query_too_expensive"))), "timeout");
    assert_eq!(outcome(Some((503, "busy"))), "rejected");
    assert_eq!(outcome(Some((503, "nip05_busy"))), "rejected");
    assert_eq!(outcome(Some((400, "invalid_request"))), "invalid");
    assert_eq!(outcome(Some((503, "search_unavailable"))), "error");
    assert_eq!(outcome(Some((502, "anything_new"))), "error");
  }

  #[test]
  fn finished_searches_are_metrics() {
    let metrics = crate::metrics::Metrics::new().unwrap();
    let mut shape = Shape::default();
    shape.add(&argus_query::parse("猫 kind:1").unwrap());
    metrics.finish_search("http", &shape, Duration::from_millis(30), None);
    metrics.finish_search(
      "req",
      &shape,
      Duration::from_secs(2),
      Some((422, "query_too_expensive")),
    );
    metrics.finish_search(
      "count",
      &Shape::default(),
      Duration::ZERO,
      Some((400, "invalid_request")),
    );
    let text = String::from_utf8(metrics.encode()).unwrap();
    for line in [
      r#"argus_serve_search_seconds_count{class="text",mode="keyword",path="http"} 1"#,
      r#"argus_serve_search_seconds_bucket{class="text",mode="keyword",path="req",le="1"} 0"#,
      r#"argus_serve_search_outcomes_total{mode="keyword",outcome="timeout",path="req"} 1"#,
      r#"argus_serve_search_outcomes_total{mode="unparsed",outcome="invalid",path="count"} 1"#,
      r#"argus_serve_search_outcomes_total{mode="keyword",outcome="ok",path="aggregate"} 0"#,
    ] {
      assert!(text.contains(line), "{line}");
    }
  }
}
