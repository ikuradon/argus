//! Semantic search (design §7.2): the text a query's vector is made of, the filter of its `knn`
//! search, and the request body.
//!
//! - The text: the words and quotes that are not negated, joined by spaces (the query is not
//!   cleaned; §5.7 applies to documents). A query without such words cannot be ranked.
//! - The filter: every operator of the query and the NIP-01 wire filter, as the keyword search has
//!   them, with the ranking words left out and negated words kept as keyword exclusions; plus
//!   `origin_seq <= P`, the embedding version, no expired event, no follow list, and the kinds:
//!   posts by default, profiles (kind 0) only when the query or filter asks for kind 0 alone.
//!   Profile and post similarities are never mixed in one ranking.
//! - The request: `knn` on [`crate::mapping::EMB_FIELD`] with `k` = [`K`] and an explicit
//!   rescore of [`OVERSAMPLE_FACTOR`] (design §6.4, gate G2), sorted by the score, then newest.

use argus_nostr::Filter;
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate};
use serde_json::{Map, Value, json};

use crate::translate::{Context, HIDDEN_KINDS, Words, node, wire_filter};

/// Nearest neighbours a semantic search asks for: one page of at most this many hits.
pub const K: usize = 100;
/// The rescore oversampling serve sends with every `knn` request (design §6.4, G2: recall@100
/// 0.93 against 0.82 with the default).
pub const OVERSAMPLE_FACTOR: f64 = 3.0;
/// The text kinds that get a vector besides profiles.
pub const POST_KINDS: [u16; 5] = [1, 20, 42, 1111, 30023];
/// Profiles (kind 0): searched only on their own.
pub const PROFILE_KIND: u16 = 0;

#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum SemanticError {
  /// No word or quote that is not negated: nothing to rank by.
  #[error("semantic search needs words")]
  NoWords,
  /// Kind 0 together with another kind: profiles and posts are never ranked together.
  #[error("profiles cannot be searched together with posts")]
  MixedKinds,
  #[error(transparent)]
  Translate(#[from] crate::TranslateError),
}

/// A query for a `knn` search.
#[derive(Clone, Debug)]
pub struct SemanticQuery {
  /// What the query vector is made of.
  pub text: String,
  /// The `knn` filter.
  pub filter: Value,
  /// Profiles (kind 0) rather than posts.
  pub profiles: bool,
  /// The negated words and quotes, keyword exclusions in the filter: checked for tokens like any
  /// keyword leaf (a word that analyses to nothing would exclude nothing).
  pub leaves: Vec<crate::TextLeaf>,
}

/// The words and quotes of `expr` that are not negated, in order.
fn ranking_words<'a>(expr: &'a Expr, out: &mut Vec<&'a str>) {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        ranking_words(child, out);
      }
    }
    ExprKind::Not { .. } => {}
    ExprKind::Predicate { predicate } => match predicate {
      Predicate::Word(text) | Predicate::Quote(text) => out.push(text),
      Predicate::Near(near) => out.push(&near.text),
      Predicate::Proximity(proximity) => {
        out.extend(argus_query::Proximity::texts(&proximity.left));
        if !matches!(proximity.relation, argus_query::Relation::NotNear(_)) {
          out.extend(argus_query::Proximity::texts(&proximity.right));
        }
      }
      Predicate::Prefix(stem) => out.push(stem),
      _ => {}
    },
  }
}

/// The `kind:` values of `expr` that are not negated.
fn kinds(expr: &Expr, out: &mut Vec<u16>) {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        kinds(child, out);
      }
    }
    ExprKind::Not { .. } => {}
    ExprKind::Predicate { predicate } => {
      if let Predicate::Kind(kind) = predicate {
        out.push(*kind);
      }
    }
  }
}

/// Whether `query` with `wire` searches profiles: kind 0 asked for, and nothing else. Kind 0 with
/// another kind is [`SemanticError::MixedKinds`].
pub fn profiles(query: &ParsedQuery, wire: &Filter) -> Result<bool, SemanticError> {
  let mut asked = Vec::new();
  kinds(&query.ast, &mut asked);
  if let Some(wire) = &wire.kinds {
    asked.extend(wire.iter().copied());
  }
  if !asked.contains(&PROFILE_KIND) {
    return Ok(false);
  }
  if asked.iter().any(|&kind| kind != PROFILE_KIND) {
    return Err(SemanticError::MixedKinds);
  }
  Ok(true)
}

/// The semantic form of `query` under `wire` and `context`, bounded to `max_origin_seq` (P) and to
/// documents embedded with `version`.
pub fn semantic_query(
  query: &ParsedQuery,
  wire: &Filter,
  context: &Context<'_>,
  max_origin_seq: Option<u64>,
  version: &str,
) -> Result<SemanticQuery, SemanticError> {
  let mut words = Vec::new();
  // `similar:` (grammar 6) ranks by the post's text first
  if let Some(post) = context.similar {
    words.push(post.text.as_str());
  }
  ranking_words(&query.ast, &mut words);
  let text = words.join(" ");
  if text.trim().is_empty() {
    return Err(SemanticError::NoWords);
  }
  let profiles = profiles(query, wire)?;
  let mut leaves = Vec::new();
  let mut filters: Vec<Value> = node(&query.ast, context, &mut leaves, Words::Rank)?
    .map(|tree| tree.query)
    .into_iter()
    .collect();
  filters.extend(wire_filter(wire));
  if let Some(max) = max_origin_seq {
    filters.push(json!({"range": {"origin_seq": {"lte": i64::try_from(max).unwrap_or(i64::MAX)}}}));
  }
  filters.push(if profiles {
    json!({"term": {"kind": PROFILE_KIND}})
  } else {
    json!({"terms": {"kind": POST_KINDS}})
  });
  filters.push(json!({"term": {"emb_v": version}}));
  let mut root = Map::new();
  root.insert("filter".into(), filters.into());
  root.insert(
    "must_not".into(),
    json!([
      {"range": {"expiration": {"lte": i64::try_from(context.now).unwrap_or(i64::MAX)}}},
      {"terms": {"kind": HIDDEN_KINDS}}
    ]),
  );
  Ok(SemanticQuery {
    text,
    filter: json!({"bool": root}),
    profiles,
    leaves,
  })
}

/// The `_search` body of a `knn` search with `vector` under `filter`, excluding what `exclude`
/// matches (hybrid: the keyword query, so no keyword hit comes again). At most [`K`] hits, by
/// score, then newest; the event and its `origin_seq` from `_source`.
pub fn knn_body(vector: &[f32], filter: &Value, exclude: Option<&Value>) -> Value {
  let mut filter = filter.clone();
  if let Some(exclude) = exclude {
    let root = filter["bool"]
      .as_object_mut()
      .expect("a semantic filter is a bool query");
    root
      .entry("must_not")
      .or_insert_with(|| json!([]))
      .as_array_mut()
      .expect("must_not is an array")
      .push(exclude.clone());
  }
  json!({
    "size": K,
    "query": {"knn": {crate::mapping::EMB_FIELD: {
      "vector": vector,
      "k": K,
      "filter": filter,
      "rescore": {"oversample_factor": OVERSAMPLE_FACTOR},
    }}},
    "sort": [
      {"_score": {"order": "desc"}},
      {"created_at": {"order": "desc"}},
      {"id": {"order": "asc"}},
    ],
    "track_total_hits": false,
    "_source": ["event", "origin_seq"],
  })
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeMap, sync::Arc};

  use argus_nostr::Pubkey;

  use super::*;
  use crate::{People, PubkeySet};

  const NOW: u64 = 1_765_000_000;

  fn run(query: &str, wire: &Filter) -> Result<SemanticQuery, SemanticError> {
    run_with(query, wire, &crate::NO_FOLLOWING)
  }

  fn run_with(
    query: &str,
    wire: &Filter,
    lists: &BTreeMap<People, Arc<PubkeySet>>,
  ) -> Result<SemanticQuery, SemanticError> {
    let keys = BTreeMap::new();
    let context = Context {
      now: NOW,
      keys: &keys,
      following: lists,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    semantic_query(
      &argus_query::parse(query).unwrap(),
      wire,
      &context,
      Some(42),
      "ruri-x",
    )
  }

  fn filters(query: &SemanticQuery) -> &Vec<Value> {
    query.filter["bool"]["filter"].as_array().unwrap()
  }

  #[test]
  fn the_words_rank_and_the_operators_filter() {
    let query = run(
      "猫 \"かわいい 動画\" -犬 has:image mode:semantic",
      &Filter::default(),
    )
    .unwrap();
    assert_eq!(query.text, "猫 かわいい 動画");
    assert!(!query.profiles);
    let bounds = filters(&query);
    // The tree: has:image and the negated word as a keyword exclusion, no positive word.
    let tree = bounds[0].to_string();
    assert!(tree.contains("\"has\"") && tree.contains("犬"), "{tree}");
    assert!(!tree.contains("猫") && !tree.contains("かわいい"), "{tree}");
    assert!(bounds.contains(&json!({"range": {"origin_seq": {"lte": 42}}})));
    assert!(bounds.contains(&json!({"terms": {"kind": POST_KINDS}})));
    assert!(bounds.contains(&json!({"term": {"emb_v": "ruri-x"}})));
    assert_eq!(
      query.filter["bool"]["must_not"],
      json!([
        {"range": {"expiration": {"lte": NOW}}},
        {"terms": {"kind": HIDDEN_KINDS}}
      ])
    );
    // Words alone: no tree, only the bounds.
    let words = run("猫 mode:semantic", &Filter::default()).unwrap();
    assert_eq!(filters(&words).len(), 3);
    // The negated word is the one keyword leaf (checked for tokens).
    assert_eq!(
      query
        .leaves
        .iter()
        .map(|leaf| leaf.text.as_str())
        .collect::<Vec<_>>(),
      ["犬"]
    );
    // A word beside an attribute under OR ranks the whole OR: "猫 or video" is not narrowed to
    // video posts.
    let either = run("猫 OR has:video mode:semantic", &Filter::default()).unwrap();
    assert_eq!(filters(&either).len(), 3, "{:?}", filters(&either));
    let both = run(
      "猫 (has:video OR has:image) mode:semantic",
      &Filter::default(),
    )
    .unwrap();
    assert_eq!(filters(&both).len(), 4);
  }

  /// `in:` is an operator like `from:`: it filters beside the words, and under OR with a word it
  /// neither narrows nor ranks.
  #[test]
  fn a_list_filters_beside_the_words_and_not_under_or() {
    let owner = Pubkey::from_bytes([7; 32]);
    let member = Pubkey::from_bytes([9; 32]);
    let list = format!("in:a:30000:{}:x", owner.to_hex());
    let parsed = argus_query::parse(&list).unwrap();
    let ExprKind::Predicate {
      predicate: Predicate::In(address),
    } = &parsed.ast.kind
    else {
      panic!("{parsed:?}");
    };
    let lists = BTreeMap::from([(
      People::List(address.clone()),
      Arc::new(PubkeySet::new([member])),
    )]);
    let of = |q: String| run_with(&q, &Filter::default(), &lists).unwrap();
    let beside = of(format!("猫 {list} mode:semantic"));
    assert_eq!(beside.text, "猫");
    assert_eq!(filters(&beside).len(), 4);
    assert!(filters(&beside)[0].to_string().contains(&member.to_hex()));
    let without = of(format!("猫 -{list} mode:semantic"));
    assert!(filters(&without)[0].to_string().contains("must_not"));
    let either = of(format!("猫 OR {list} mode:semantic"));
    assert_eq!(filters(&either).len(), 3, "{:?}", filters(&either));
  }

  #[test]
  fn without_words_or_with_profiles_and_posts_together_it_is_invalid() {
    assert_eq!(
      run("-猫 has:image mode:semantic", &Filter::default()).unwrap_err(),
      SemanticError::NoWords
    );
    assert_eq!(
      run("猫 kind:0 kind:1 mode:semantic", &Filter::default()).unwrap_err(),
      SemanticError::MixedKinds
    );
    let mut wire = Filter::default();
    wire.kinds = Some(vec![1]);
    assert_eq!(
      run("猫 kind:0 mode:semantic", &wire).unwrap_err(),
      SemanticError::MixedKinds
    );
    let profiles = run("エンジニア kind:0 mode:semantic", &Filter::default()).unwrap();
    assert!(profiles.profiles);
    assert!(filters(&profiles).contains(&json!({"term": {"kind": 0}})));
    let mut wire = Filter::default();
    wire.kinds = Some(vec![0]);
    assert!(run("エンジニア mode:semantic", &wire).unwrap().profiles);
    // A negated kind:0 asks for no profile.
    assert!(
      !run("猫 -kind:0 mode:semantic", &Filter::default())
        .unwrap()
        .profiles
    );
  }

  #[test]
  fn the_body_pins_k_and_the_rescore_and_excludes_keyword_hits() {
    let query = run("猫 mode:hybrid", &Filter::default()).unwrap();
    let exclude = json!({"match": {"content": "猫"}});
    let body = knn_body(&[0.5, -0.5], &query.filter, Some(&exclude));
    let knn = &body["query"]["knn"]["emb"];
    assert_eq!(knn["k"], K);
    assert_eq!(body["size"], K);
    assert_eq!(knn["rescore"], json!({"oversample_factor": 3.0}));
    assert_eq!(knn["vector"], json!([0.5, -0.5]));
    assert_eq!(knn["filter"]["bool"]["must_not"][2], exclude);
    assert_eq!(body["sort"][0], json!({"_score": {"order": "desc"}}));
    assert!(knn.get("method_parameters").is_none(), "default ef_search");
    let plain = knn_body(&[1.0], &query.filter, None);
    assert_eq!(plain["query"]["knn"]["emb"]["filter"], query.filter);
  }
}
