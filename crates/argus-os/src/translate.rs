//! Query translation.
//!
//! A word or quote leaf is matched as a phrase on `content.gram` AND a phrase on `content.sym`
//! (`zero_terms_query: all`, so a side with no tokens does not constrain), with a phrase on
//! `content` as a scoring `should` (requirements-v2 §7.8, `jk2/kq2.py`). A leaf with no tokens on
//! both sides is rejected before searching ([`crate::Client::find_empty_leaf`]).
//!
//! Attribute keys become term/range filters on the keyword fields derived as
//! [`crate::terms`] does. The NIP-01
//! wire filter is pushed down whole (an empty list matches nothing); `origin_seq <= P` bounds an
//! initial search to what the mirror has published; expired events (`expiration <= now`) and
//! lists of people ([`HIDDEN_KINDS`]) are excluded, and named feeds unless they are asked for.

use std::{
  collections::{BTreeMap, HashSet},
  sync::{Arc, LazyLock, RwLock},
};

use argus_nostr::{Address, EventId, Filter, Pubkey};
use argus_query::{
  Author, Expr, ExprKind, FEED_KIND, Is, Nip05, ParsedQuery, Predicate, Proximity, Reference,
  Relation, Span,
};
use argus_text::{is_cjk, normalize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
  document::{nfkc, os_keyword},
  terms::tag_key,
};

/// Follow lists, read for `following:`.
pub const FOLLOW_KIND: u16 = 3;
/// Lists of people are stored and indexed for `following:` and `in:`, but never a search result:
/// follow lists and [`argus_query::LIST_KINDS`].
pub const HIDDEN_KINDS: [u16; 3] = [
  FOLLOW_KIND,
  argus_query::LIST_KINDS[0],
  argus_query::LIST_KINDS[1],
];

/// Whether a search shows named feeds ([`FEED_KIND`]): the query as typed asks for the kind, or the
/// NIP-01 filter names it or the events.
pub(crate) fn shows_feeds(query: &ParsedQuery, wire: &Filter) -> bool {
  query.names_feeds
    || wire.ids.is_some()
    || wire
      .kinds
      .as_ref()
      .is_some_and(|kinds| kinds.contains(&FEED_KIND))
}

/// The clause of the kinds a search never returns.
fn hidden_kinds(query: &ParsedQuery, wire: &Filter) -> Value {
  let mut kinds = HIDDEN_KINDS.to_vec();
  if !shows_feeds(query, wire) {
    kinds.push(FEED_KIND);
  }
  json!({"terms": {"kind": kinds}})
}

/// What a query is evaluated against.
pub struct Context<'a> {
  /// Unix seconds; events with `expiration <= now` are excluded.
  pub now: u64,
  /// Resolved NIP-05 identifiers of `from:` and `following:`. A missing key is
  /// [`TranslateError::Invalid`].
  pub keys: &'a BTreeMap<Nip05, Pubkey>,
  /// The resolved lists of `following:` and `in:`. A missing key is [`TranslateError::Invalid`],
  /// so a pubkey without a known follow list must be given an empty set (no match);
  /// [`NO_FOLLOWING`] when the query has neither.
  pub following: &'a BTreeMap<People, Arc<PubkeySet>>,
  /// The authors flagged as bots (`is:bot`), kept current by serve; [`NO_BOTS`] where unused.
  pub bots: &'a Bots,
  /// The post of a `similar:` query (grammar 6), read by the caller: without it a `similar:` is
  /// [`TranslateError::Invalid`].
  pub similar: Option<&'a SimilarPost>,
}

/// The post a `similar:` query is like: its id (left out of the results) and its text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimilarPost {
  pub id: EventId,
  pub text: String,
}

/// Whose posts an operator means, before the list is read.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize)]
pub enum People {
  /// `following:`: those on the follow list of a pubkey.
  Follows(Pubkey),
  /// `in:`: the members of a list ([`argus_query::is_people_list`]).
  List(Address),
}

/// No resolved lists.
pub static NO_FOLLOWING: BTreeMap<People, Arc<PubkeySet>> = BTreeMap::new();

/// An empty bot list, for contexts without `is:bot`.
pub static NO_BOTS: LazyLock<Bots> = LazyLock::new(Bots::default);

/// The authors whose newest profile (kind 0) says `"bot": true` (NIP-24): `is:bot`. One shared
/// list that serve replaces as profiles change, so a live subscription reads the list of the
/// moment it matches a document, and a search the list of the moment it is translated. Empty
/// until serve has loaded it (serve refuses `is:bot` until then).
#[derive(Clone, Default)]
pub struct Bots(Arc<RwLock<Arc<BotsNow>>>);

/// The bot list of one moment and its `terms` query, built once per list (not per search).
struct BotsNow {
  set: Arc<PubkeySet>,
  query: Value,
}

impl Default for BotsNow {
  fn default() -> Self {
    let set = PubkeySet::default();
    Self {
      query: set.query(),
      set: Arc::new(set),
    }
  }
}

impl std::fmt::Debug for Bots {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Bots({})", self.current().len())
  }
}

impl Bots {
  pub fn new(set: PubkeySet) -> Self {
    let bots = Self::default();
    bots.replace(set);
    bots
  }

  /// The list now.
  pub fn current(&self) -> Arc<PubkeySet> {
    Arc::clone(&self.0.read().unwrap().set)
  }

  /// The `terms` query of the list now (`match_none` when empty).
  pub fn query(&self) -> Value {
    self.0.read().unwrap().query.clone()
  }

  /// Replace the list (every holder of this handle sees the new one).
  pub fn replace(&self, set: PubkeySet) {
    let now = BotsNow {
      query: set.query(),
      set: Arc::new(set),
    };
    *self.0.write().unwrap() = Arc::new(now);
  }
}

/// The authors a `following:` or `in:` leaf matches: the distinct `p` pubkeys of a list. A hash set,
/// so live evaluation of a document is one lookup however long the list is; the search side gets
/// a `terms` query of the same keys. `Debug` shows the size only: the keys of a follow list are
/// never logged.
#[derive(Clone, Eq, PartialEq)]
pub struct PubkeySet {
  keys: HashSet<Pubkey>,
  /// SHA-256 of the sorted keys, computed once when the set is made.
  digest: [u8; 32],
}

impl Default for PubkeySet {
  fn default() -> Self {
    Self::new([])
  }
}

impl std::fmt::Debug for PubkeySet {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("PubkeySet")
      .field("len", &self.keys.len())
      .finish()
  }
}

impl PubkeySet {
  pub fn new(keys: impl IntoIterator<Item = Pubkey>) -> Self {
    let keys: HashSet<Pubkey> = keys.into_iter().collect();
    let mut sorted: Vec<_> = keys.iter().collect();
    sorted.sort_unstable();
    let mut hash = Sha256::new();
    for key in sorted {
      hash.update(key.as_bytes());
    }
    Self {
      keys,
      digest: hash.finalize().into(),
    }
  }

  pub fn contains(&self, key: &Pubkey) -> bool {
    self.keys.contains(key)
  }

  pub fn len(&self) -> usize {
    self.keys.len()
  }

  /// A digest of the keys (sorted), equal for equal sets: a live match-cache key part. Computed
  /// once, when the set is made.
  pub fn digest(&self) -> [u8; 32] {
    self.digest
  }

  pub fn is_empty(&self) -> bool {
    self.keys.is_empty()
  }

  /// The `terms pubkey` query of the set, or `match_none` when it is empty. The keys are sorted,
  /// so one set always gives the same body.
  pub fn query(&self) -> Value {
    if self.keys.is_empty() {
      return json!({"match_none": {}});
    }
    let mut keys: Vec<_> = self.keys.iter().map(Pubkey::to_hex).collect();
    keys.sort_unstable();
    json!({"terms": {"pubkey": keys}})
  }
}

/// What a text leaf matches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeafKind {
  /// A word or a quote: a phrase ([`leaf_query`]).
  Phrase,
  /// `"A B"~N` or `A AROUND N B` ([`near_query`]).
  Near(u8),
  /// A proximity of two sides (grammar 6, [`proximity_query`]): the texts of each side's
  /// alternatives.
  Proximity {
    left: Vec<String>,
    right: Vec<String>,
    relation: Relation,
  },
  /// `nost*` (grammar 6, [`prefix_query`]): the text is the normalized stem.
  Prefix,
  /// `title:` (grammar 7, [`title_query`]): a phrase in the title.
  Title,
}

/// A text leaf of the query, in source order: answered by the percolator on the live path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextLeaf {
  /// The word, quote or proximity quote; the stem of a prefix; the canonical text of a
  /// proximity.
  pub text: String,
  pub quote: bool,
  pub kind: LeafKind,
  pub span: Span,
}

impl TextLeaf {
  pub fn phrase(text: &str, quote: bool, span: Span) -> Self {
    Self {
      text: text.to_owned(),
      quote,
      kind: LeafKind::Phrase,
      span,
    }
  }

  pub fn id(&self) -> LeafId {
    match &self.kind {
      LeafKind::Phrase => leaf_id(&self.text),
      LeafKind::Near(slop) => leaf_id_near(&self.text, Some(*slop)),
      // a text holds no NUL, so these never meet a phrase's id
      LeafKind::Proximity { .. } => leaf_id(&format!("{}\0proximity", self.text)),
      LeafKind::Prefix => leaf_id(&format!("{}\0*", self.text)),
      LeafKind::Title => leaf_id(&format!("{}\0title", self.text)),
    }
  }

  /// The stored (percolator) query of the leaf: its search query without scoring.
  pub fn stored_query(&self) -> Value {
    self.query(false)
  }

  /// The query of the leaf; `scored` adds the scoring clauses of the search path.
  pub fn query(&self, scored: bool) -> Value {
    match &self.kind {
      LeafKind::Phrase => leaf_query(&self.text, scored),
      LeafKind::Near(slop) => near_query(&self.text, *slop, scored),
      LeafKind::Proximity {
        left,
        right,
        relation,
      } => proximity_query(left, right, *relation, scored),
      LeafKind::Prefix => prefix_query(&self.text),
      LeafKind::Title => title_query(&self.text, scored),
    }
  }

  /// The texts the empty-word check analyses: none for a prefix (its stem is letters).
  pub fn analysed(&self) -> Vec<&str> {
    match &self.kind {
      LeafKind::Phrase | LeafKind::Near(_) | LeafKind::Title => vec![&self.text],
      LeafKind::Proximity { left, right, .. } => {
        left.iter().chain(right).map(String::as_str).collect()
      }
      LeafKind::Prefix => Vec::new(),
    }
  }
}

/// [`leaf_id`] of a leaf, or of a proximity quote: its text and slop (a text cannot hold the
/// NUL that separates them).
pub fn leaf_id_near(text: &str, slop: Option<u8>) -> LeafId {
  match slop {
    None => leaf_id(text),
    Some(slop) => leaf_id(&format!("{text}\0~{slop}")),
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
  phrase_query("content", text, scored)
}

/// [`leaf_query`] on the title (`title:`, grammar 7).
pub fn title_query(text: &str, scored: bool) -> Value {
  phrase_query("title", text, scored)
}

fn phrase_query(field: &str, text: &str, scored: bool) -> Value {
  let text = nfkc(text);
  let text = text.as_ref();
  let [gram, sym, uni] = ["gram", "sym", "uni"].map(|part| format!("{field}.{part}"));
  let letters = if single_cjk(text) {
    json!({"match": {uni: {"query": text}}})
  } else if isolated_cjk(text) {
    phrase(&uni, text, None)
  } else {
    phrase(&gram, text, None)
  };
  let mut leaf = json!({"must": [letters, phrase(&sym, text, None)]});
  if scored {
    leaf["should"] = json!([phrase(field, text, Some(2.0))]);
  }
  json!({"bool": leaf})
}

/// A `match_phrase` of `text` on `field` that matches everything when `text` has no tokens there.
fn phrase(field: &str, text: &str, boost: Option<f64>) -> Value {
  let mut options = json!({"query": text, "zero_terms_query": "all"});
  if let Some(boost) = boost {
    options["boost"] = json!(boost);
  }
  json!({"match_phrase": {field: options}})
}

/// The field proximity is counted on: positions are one per CJK character and one per word of
/// other scripts.
const PROXIMITY_FIELD: &str = "content.uni";

/// Whether `text` has a letter or a digit: a token on [`PROXIMITY_FIELD`]. A part of symbols
/// only has none there (it is matched on `content.sym`).
fn has_letters(text: &str) -> bool {
  // after NFKC, as documents are analysed: `㈱` and `㍻` hold letters only then
  nfkc(text).chars().any(char::is_alphanumeric)
}

/// The intervals rule of one phrase: its tokens next to each other, in order.
fn interval_phrase(text: &str) -> Value {
  json!({"match": {"query": nfkc(text), "max_gaps": 0, "ordered": true}})
}

/// The intervals rule of one side: a phrase, or any of several.
fn interval_side(texts: &[&str]) -> Value {
  match texts {
    [one] => interval_phrase(one),
    texts => {
      json!({"any_of": {"intervals": texts.iter().map(|text| interval_phrase(text)).collect::<Vec<_>>()}})
    }
  }
}

fn intervals(rule: Value) -> Value {
  json!({"intervals": {PROXIMITY_FIELD: rule}})
}

/// The query of a proximity quote `"text"~slop` (grammar 5; counted on intervals since grammar
/// 6). The quote's parts (split at whitespace) are phrases on `content.uni`, in any order, with at
/// most `slop` tokens (a CJK character, or a word of other scripts) between them in total; a quote
/// of one part is its tokens in order with at most `slop` others among them. Parts of symbols
/// only are not counted; every part's symbols are a phrase on `content.sym` (no constraint when
/// it has none). `scored` adds the sloppy `content` phrase as a `should`.
pub fn near_query(text: &str, slop: u8, scored: bool) -> Value {
  let parts: Vec<&str> = text.split_whitespace().collect();
  let letters: Vec<&str> = parts
    .iter()
    .copied()
    .filter(|part| has_letters(part))
    .collect();
  let mut must = Vec::new();
  match letters.as_slice() {
    [] => {}
    [one] if parts.len() == 1 => must.push(intervals(
      json!({"match": {"query": nfkc(one), "max_gaps": slop, "ordered": true}}),
    )),
    [one] => must.push(intervals(interval_phrase(one))),
    many => must.push(intervals(json!({"all_of": {
      "intervals": many.iter().map(|part| interval_phrase(part)).collect::<Vec<_>>(),
      "max_gaps": slop,
      "ordered": false
    }}))),
  }
  for part in &parts {
    if !part.chars().all(char::is_alphanumeric) {
      must.push(phrase("content.sym", &nfkc(part), None));
    }
  }
  let mut leaf = json!({"must": must});
  if scored {
    let text = nfkc(text);
    leaf["should"] = json!([{"match_phrase": {"content": {
      "query": text, "slop": slop, "zero_terms_query": "all", "boost": 2.0
    }}}]);
  }
  json!({"bool": leaf})
}

/// The query of a proximity (grammar 6) on `content.uni`: each side is a phrase or any of
/// several (alternatives without letters or digits are left out; a side of none matches nothing).
/// - `Around(n)`: both sides in either order, at most n tokens between them;
/// - `Before(n)`: the left side, then the right side, at most n tokens between them if given;
/// - `NotNear(n)`: an occurrence of the left side not within n tokens of the right side.
///
/// `scored` adds a `content` match of the positive sides' texts as a `should`.
pub fn proximity_query(
  left: &[String],
  right: &[String],
  relation: Relation,
  scored: bool,
) -> Value {
  fn side(texts: &[String]) -> Vec<&str> {
    texts
      .iter()
      .map(String::as_str)
      .filter(|text| has_letters(text))
      .collect()
  }
  let (left, right) = (side(left), side(right));
  if left.is_empty() || right.is_empty() {
    return json!({"match_none": {}});
  }
  let pair = |max_gaps: i64, ordered: bool| {
    json!({"all_of": {
      "intervals": [interval_side(&left), interval_side(&right)],
      "max_gaps": max_gaps,
      "ordered": ordered
    }})
  };
  let rule = match relation {
    Relation::Around(n) => pair(n.into(), false),
    Relation::Before(n) => pair(n.map_or(-1, i64::from), true),
    Relation::NotNear(n) => {
      let mut rule = interval_side(&left);
      let (_, body) = rule
        .as_object_mut()
        .and_then(|object| object.iter_mut().next())
        .expect("a rule has one key");
      body["filter"] = json!({"not_contained_by": pair(n.into(), false)});
      rule
    }
  };
  let mut leaf = json!({"must": [intervals(rule)]});
  if scored {
    let positive = match relation {
      Relation::NotNear(_) => left.join(" "),
      _ => left
        .iter()
        .chain(&right)
        .copied()
        .collect::<Vec<_>>()
        .join(" "),
    };
    leaf["should"] = json!([{"match": {"content": {"query": nfkc(&positive), "boost": 2.0}}}]);
  }
  json!({"bool": leaf})
}

/// The query of a word prefix (grammar 6): a `content.gram` term starting with the stem (Latin
/// letters and digits, normalized as `gram` is).
pub fn prefix_query(stem: &str) -> Value {
  json!({"prefix": {"content.gram": {"value": normalize(stem)}}})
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
  /// Every text leaf, for the empty-leaf check and the live percolator.
  pub leaves: Vec<TextLeaf>,
  /// The evaluation time ([`Context::now`]): the origin of the freshness of `sort:relevance`.
  pub now: u64,
  /// `sort:relevance` multiplies by freshness ([`fresh_query`]). Not for `similar:`: its
  /// `more_like_this` matches most of the index, and a `function_score` over it scores every match
  /// (no top-k skipping), about 6 times slower on 1M documents; what is like the post matters there.
  pub fresh: bool,
}

/// The half-life of the freshness factor of `sort:relevance` (add-ons D): a post this much older
/// than the search has its freshness bonus halved.
pub const FRESHNESS_HALF_LIFE: u64 = 3 * 86_400;
/// The freshness origin is the search time rounded down to this: pages asked within the same hour
/// rank alike (a cursor keeps its first page's time anyway).
pub const FRESHNESS_STEP: u64 = 3_600;

/// The constant beside the decay: the relevance is multiplied by `FRESHNESS_WEIGHT + d`, so a
/// fresh post counts at most 1.5 times an old one of the same relevance. Tuned on 1M synthetic
/// posts over 30 days: with x2 the top 20 of common words were 2.6–3.5 of the 20 without
/// freshness (median age 0.9 days), with x1.5 6.2 (1.5 days), with x1.25 11.7 (3.1 days).
pub const FRESHNESS_WEIGHT: u64 = 2;

/// The scored query of `sort:relevance` (add-ons D): the relevance times
/// `FRESHNESS_WEIGHT + d`, where `d` falls from 1 (now) by half every [`FRESHNESS_HALF_LIFE`] of
/// age (`exp` decay on `created_at`).
pub fn fresh_query(query: &Value, now: u64) -> Value {
  let origin = now - now % FRESHNESS_STEP;
  json!({"function_score": {
    "query": query,
    "functions": [
      {"exp": {"created_at": {"origin": long(origin), "scale": FRESHNESS_HALF_LIFE, "decay": 0.5}}},
      {"weight": FRESHNESS_WEIGHT}
    ],
    "score_mode": "sum",
    "boost_mode": "multiply"
  }})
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
  let tree = node(&query.ast, context, &mut leaves, Words::Match)?
    .ok_or(TranslateError::Invalid { span: None })?;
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
    json!([
      {"range": {"expiration": {"lte": long(context.now)}}},
      hidden_kinds(query, filter)
    ]),
  );
  Ok(Translation {
    query: json!({"bool": root}),
    leaves,
    now: context.now,
    fresh: query.similar.is_none(),
  })
}

/// A translated subtree. `scored` when it contains a text leaf, so an AND puts it under `must`
/// (it adds to `_score`) and attribute filters under `filter`.
pub(crate) struct Node {
  pub query: Value,
  pub scored: bool,
}

/// What a word or quote leaf becomes.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Words {
  /// A keyword match (every leaf).
  Match,
  /// Semantic mode (design §7.2): a leaf that is not negated is the text the vector ranks by, so
  /// it is no filter; a negated one stays a keyword exclusion.
  Rank,
}

/// Whether `expr` holds a word or quote that is not negated (a ranking word in semantic mode).
fn ranks(expr: &Expr) -> bool {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => children.iter().any(ranks),
    ExprKind::Not { .. } => false,
    ExprKind::Predicate { predicate } => text_predicate(predicate),
  }
}

/// A text predicate: a word, a quote, a proximity quote, a proximity or a word prefix.
fn text_predicate(predicate: &Predicate) -> bool {
  matches!(
    predicate,
    Predicate::Word(_)
      | Predicate::Quote(_)
      | Predicate::Near(_)
      | Predicate::Proximity(_)
      | Predicate::Prefix(_)
  )
}

/// The text leaf of a text predicate.
pub fn text_leaf(predicate: &Predicate, span: Span) -> Option<TextLeaf> {
  Some(match predicate {
    Predicate::Word(text) => TextLeaf::phrase(text, false, span),
    Predicate::Quote(text) => TextLeaf::phrase(text, true, span),
    Predicate::Near(near) => TextLeaf {
      text: near.text.clone(),
      quote: true,
      kind: LeafKind::Near(near.slop),
      span,
    },
    Predicate::Proximity(proximity) => {
      let texts = |side: &[Predicate]| Proximity::texts(side).map(str::to_owned).collect();
      TextLeaf {
        text: proximity_text(proximity),
        quote: false,
        kind: LeafKind::Proximity {
          left: texts(&proximity.left),
          right: texts(&proximity.right),
          relation: proximity.relation,
        },
        span,
      }
    }
    Predicate::Prefix(stem) => TextLeaf {
      text: stem.clone(),
      quote: false,
      kind: LeafKind::Prefix,
      span,
    },
    // a condition, not a text that semantic search ranks by ([`text_predicate`])
    Predicate::Title(text) => TextLeaf {
      text: text.clone(),
      quote: true,
      kind: LeafKind::Title,
      span,
    },
    _ => return None,
  })
}

/// The canonical text of a proximity (its leaf id): the query of it alone.
fn proximity_text(proximity: &Proximity) -> String {
  let expr = Expr {
    span: Span { start: 0, end: 0 },
    kind: ExprKind::Predicate {
      predicate: Predicate::Proximity(proximity.clone()),
    },
  };
  argus_query::render(&expr)
}

pub(crate) fn node(
  expr: &Expr,
  context: &Context<'_>,
  leaves: &mut Vec<TextLeaf>,
  words: Words,
) -> Result<Option<Node>, TranslateError> {
  Ok(Some(match &expr.kind {
    // A ranking word beside other branches of an OR cannot filter (it ranks): keeping only the
    // other branches would narrow "word or X" to "X". The whole OR ranks instead.
    ExprKind::Or { children } if words == Words::Rank && children.iter().any(ranks) => {
      return Ok(None);
    }
    ExprKind::And { children } | ExprKind::Or { children } => {
      let mut nodes = Vec::new();
      for child in children {
        nodes.extend(node(child, context, leaves, words)?);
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
      let Some(child) = node(child, context, leaves, Words::Match)? else {
        return Ok(None);
      };
      // a hit never "matched" a leaf it must not have: `matched` lists positive leaves only
      Node {
        query: json!({"bool": {"must_not": [unnamed(child.query)]}}),
        scored: false,
      }
    }
    ExprKind::Predicate { predicate } => {
      if words == Words::Rank && text_predicate(predicate) {
        return Ok(None);
      }
      // semantic mode ranks by the post's text ([`crate::semantic::semantic_query`]); the post
      // itself is left out
      if let (Words::Rank, Predicate::Similar(id)) = (words, predicate) {
        return Ok(Some(Node {
          query: json!({"bool": {"must_not": [{"term": {"id": id.to_hex()}}]}}),
          scored: false,
        }));
      }
      if let Some(leaf) = text_leaf(predicate, expr.span) {
        // the synonyms of a word stand at its span: names must differ, or one hides the others
        let same = leaves.iter().filter(|other| other.span == expr.span);
        let query = named(leaf.query(true), expr.span, same.count());
        leaves.push(leaf);
        return Ok(Some(Node {
          query,
          scored: true,
        }));
      }
      let Some(query) = predicate_query(predicate, expr.span, context)? else {
        return Ok(None);
      };
      Node {
        scored: matches!(predicate, Predicate::Similar(_)),
        query,
      }
    }
  }))
}

/// `query` named by the query span of its leaf (`s<start>-<end>`, UTF-8 bytes): a hit lists the
/// leaves it matched in `matched_queries` (add-ons D highlighting). The single `must` scores as
/// `query` does. `nth` tells the leaves of one span apart (`s0-6`, `s0-6.1`).
pub fn named(query: Value, span: Span, nth: usize) -> Value {
  let mut name = format!("s{}-{}", span.start, span.end);
  if nth > 0 {
    name = format!("{name}.{nth}");
  }
  json!({"bool": {"must": [query], "_name": name}})
}

/// `query` without the [`named`] wrappers of its leaves.
pub(crate) fn unnamed(query: Value) -> Value {
  match query {
    Value::Object(object) => {
      if let Some(body) = object.get("bool")
        && body.get("_name").is_some()
      {
        return unnamed(body["must"][0].clone());
      }
      Value::Object(
        object
          .into_iter()
          .map(|(key, value)| (key, unnamed(value)))
          .collect(),
      )
    }
    Value::Array(list) => Value::Array(list.into_iter().map(unnamed).collect()),
    other => other,
  }
}

/// The spans of the leaves a hit matched, from its `matched_queries` (see [`named`]); other names
/// are skipped.
pub fn matched_spans<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<Span> {
  let mut spans: Vec<Span> = names
    .into_iter()
    .filter_map(|name| {
      let (start, end) = name.strip_prefix('s')?.split_once('-')?;
      let end = end.split_once('.').map_or(end, |(end, _)| end);
      let (start, end) = (start.parse().ok()?, end.parse().ok()?);
      (start <= end).then_some(Span { start, end })
    })
    .collect();
  spans.sort_by_key(|span| (span.start, span.end));
  spans.dedup();
  spans
}

/// The query of one predicate: [`leaf_query`] (scored) for a word or quote, a term or range filter
/// for an attribute. None for a predicate the search ignores.
pub fn predicate_query(
  predicate: &Predicate,
  span: Span,
  context: &Context<'_>,
) -> Result<Option<Value>, TranslateError> {
  if predicate.ignored() {
    return Ok(None);
  }
  let invalid = || TranslateError::Invalid { span: Some(span) };
  let term = |field: &str, value: Value| json!({"term": {field: value}});
  let any_case =
    |field: &str, value: &str| json!({"term": {field: {"value": value, "case_insensitive": true}}});
  let any = |queries: [Value; 2]| json!({"bool": {"should": queries, "minimum_should_match": 1}});
  let range = |field: &str, range: &argus_query::Range| {
    let mut bounds = Map::new();
    bounds.extend(range.min.map(|min| ("gte".into(), min.into())));
    bounds.extend(range.max.map(|max| ("lte".into(), max.into())));
    json!({"range": {field: bounds}})
  };
  Ok(Some(match predicate {
    Predicate::Word(_)
    | Predicate::Quote(_)
    | Predicate::Near(_)
    | Predicate::Proximity(_)
    | Predicate::Prefix(_)
    | Predicate::Title(_) => text_leaf(predicate, span)
      .expect("a text predicate")
      .query(true),
    Predicate::From(author) => term("pubkey", resolve(author, context, span)?.to_hex().into()),
    Predicate::Following(author) => context
      .following
      .get(&People::Follows(*resolve(author, context, span)?))
      .ok_or_else(invalid)?
      .query(),
    Predicate::In(address) => context
      .following
      .get(&People::List(address.clone()))
      .ok_or_else(invalid)?
      .query(),
    Predicate::Mention(Reference::Nip05(id)) => term(
      "mention",
      format!(
        "p:{}",
        resolve(&Author::Nip05(id.clone()), context, span)?.to_hex()
      )
      .into(),
    ),
    Predicate::Mention(reference) => term(
      "mention",
      os_keyword(&reference.index_key().ok_or_else(invalid)?).into(),
    ),
    Predicate::Reply(reference) => term(
      "reply_to",
      os_keyword(&reference.index_key().ok_or_else(invalid)?).into(),
    ),
    Predicate::Kind(kind) => term("kind", (*kind).into()),
    // grammar 6: any case (a value hashed for its length only as written); grammar 7: also the
    // tags written in the text, in any width (an index before mapping 7 has none)
    Predicate::Tag(value) => {
      let key = tag_key('t', value).ok_or_else(invalid)?;
      let tag = if key.starts_with('#') {
        term("tag", key.into())
      } else {
        any_case("tag", &key)
      };
      match argus_text::fold_key(value) {
        Some(folded) => any([tag, term("hashtag", folded.into())]),
        None => tag,
      }
    }
    // grammar 6: the post's words (`content` is not in `_source`, so the text is passed, not the
    // id), the post itself left out
    Predicate::Similar(id) => {
      let post = context
        .similar
        .filter(|post| post.id == *id)
        .ok_or_else(invalid)?;
      json!({"bool": {
        "must": [{"more_like_this": {
          "fields": ["content"],
          "like": nfkc(&post.text),
          "min_term_freq": 1,
          "min_doc_freq": 2,
          "max_query_terms": 25
        }}],
        "must_not": [{"term": {"id": id.to_hex()}}]
      }})
    }
    Predicate::TagPrefix(stem) => {
      let tag =
        json!({"prefix": {"tag": {"value": format!("t:{stem}"), "case_insensitive": true}}});
      match argus_text::fold_key(stem) {
        Some(folded) => any([tag, json!({"prefix": {"hashtag": {"value": folded}}})]),
        None => tag,
      }
    }
    Predicate::Since(time) | Predicate::Until(time) => {
      // a relative time older than the epoch is out of range
      let (start, end) = time.bounds(context.now).ok_or_else(invalid)?;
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
    Predicate::Language(code) => term("lang", code.as_str().into()),
    // a reply has a `reply_to` reference (kind 1 and 42 by NIP-10, kind 1111 by NIP-22)
    Predicate::Is(Is::Reply) => json!({"exists": {"field": "reply_to"}}),
    // the author is on the bot list (an empty list matches nothing)
    Predicate::Is(Is::Bot) => context.bots.query(),
    Predicate::Is(Is::Quote) => json!({"exists": {"field": "quote"}}),
    Predicate::Is(Is::Bridged) => json!({"exists": {"field": "via"}}),
    Predicate::Quoting(reference) => term(
      "quote",
      os_keyword(&reference.index_key().ok_or_else(invalid)?).into(),
    ),
    Predicate::Len(bounds) => range("len", bounds),
    Predicate::Pow(bounds) => range("pow", bounds),
    Predicate::Images(bounds) => range("images", bounds),
    // A post without the field has no such reaction: `<` must find it too.
    Predicate::Reactions(reactions) => {
      let reached = json!({"range": {reactions.count.as_str(): {"gte": reactions.step}}});
      if reactions.at_least {
        reached
      } else {
        json!({"bool": {"must_not": [reached]}})
      }
    }
    Predicate::Emoji(name) => any_case("emoji", name),
    Predicate::Label(label) => any_case("label", label),
    Predicate::Client(name) => term("client", name.as_str().into()),
    Predicate::Via(protocol) => term("via", protocol.as_str().into()),
    Predicate::Geo(geo) => json!({"terms": {"geohash": geo.cells()}}),
    // a host alone, or the start of a URL
    Predicate::Url(url) if url.contains('/') => {
      json!({"prefix": {"url": {"value": argus_text::stored_url(url)}}})
    }
    Predicate::Url(host) => term("host", host.as_str().into()),
    // the root post itself, and every post with it as `root` (`e`, or `E` of a NIP-22 comment)
    Predicate::Thread(id) => json!({"bool": {"should": [
      {"term": {"id": id.to_hex()}},
      {"term": {"root": os_keyword(&format!("e:{}", id.to_hex()))}}
    ], "minimum_should_match": 1}}),
    // searching without it would answer another question ([`ParsedQuery::expand`])
    Predicate::Feed(_) => return Err(invalid()),
    // `ignored()` covers the rest.
    _ => return Ok(None),
  }))
}

/// The pubkey of `author`, a NIP-05 identifier resolved through `context`.
pub fn resolve<'a>(
  author: &'a Author,
  context: &'a Context<'_>,
  span: Span,
) -> Result<&'a Pubkey, TranslateError> {
  match author {
    Author::Pubkey(key) => Ok(key),
    Author::Nip05(id) => context
      .keys
      .get(id)
      .ok_or(TranslateError::Invalid { span: Some(span) }),
    Author::Me => Err(TranslateError::Invalid { span: Some(span) }),
  }
}

/// The NIP-01 filter as OpenSearch filters, pushed down whole. A present but empty list, or a tag
/// filter none of whose values can be a tag term, matches nothing (as in NIP-01).
pub fn wire_filter(filter: &Filter) -> Vec<Value> {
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
  /// Like [`Sort::Relevance`] with the reactions as the score (`sort:top`).
  Top,
  /// Like [`Sort::Top`], newer posts higher (`sort:hot`).
  Hot,
}

/// [`Sort::Hot`]: a post this much newer ranks like one with e times the reactions. The time enters
/// the score, a 32-bit float, as `created_at` over this: exact to about 3 minutes.
const HOT_SECONDS: f64 = 21_600.0;

/// The matches of `query` scored by their reactions alone: the sum of `ln(1 + step)` over likes,
/// reposts, zaps and replies, and for [`Sort::Hot`] the time.
fn reaction_query(query: &Value, hot: bool) -> Value {
  let mut functions: Vec<Value> = ["likes", "reposts", "zaps", "replies"]
    .map(|field| json!({"field_value_factor": {"field": field, "modifier": "ln1p", "missing": 0}}))
    .into();
  if hot {
    functions.push(json!({
      "field_value_factor": {"field": "created_at", "factor": 1.0 / HOT_SECONDS, "missing": 0}
    }));
  }
  json!({"function_score": {
    "query": {"bool": {"filter": [query]}},
    "functions": functions,
    "score_mode": "sum",
    "boost_mode": "replace",
  }})
}

/// The sort values of a hit, used as `search_after` for the next page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SortKey {
  /// The `_score`; none for [`Sort::Newest`] only.
  pub score: Option<f64>,
  pub created_at: u64,
  pub id: EventId,
}

impl SortKey {
  /// The key of a hit from its `sort` array under `sort`. None if malformed.
  pub fn from_sort_values(sort: Sort, values: &[Value]) -> Option<Self> {
    let (score, rest) = match sort {
      Sort::Newest => (None, values),
      Sort::Relevance | Sort::Top | Sort::Hot => {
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

/// A `_search` body: `size` hits after `after`, `track_total_hits: false`, with the event and its
/// `origin_seq` from `_source`. With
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
    Sort::Relevance | Sort::Top | Sort::Hot => {
      std::iter::once(json!({"_score": {"order": "desc"}}))
        .chain(newest)
        .collect()
    }
  };
  let query = match sort {
    Sort::Newest => translation.query.clone(),
    Sort::Relevance if translation.fresh => fresh_query(&translation.query, translation.now),
    Sort::Relevance => translation.query.clone(),
    Sort::Top => reaction_query(&translation.query, false),
    Sort::Hot => reaction_query(&translation.query, true),
  };
  let mut body = json!({
    "query": query,
    "size": size,
    "sort": order,
    "track_total_hits": false,
    "_source": ["event", "origin_seq"],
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

  use serde_json::json;

  use super::*;
  use crate::{client::Pit, terms::INLINE_TAG_BYTES};

  const NOW: u64 = 1_765_000_000;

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
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    translate(&argus_query::parse(query).unwrap(), filter, &context, max).map(|mut translation| {
      translation.query = unnamed(translation.query);
      translation
    })
  }

  /// Each text leaf of the search path is named by its query span; a hit's `matched_queries`
  /// give the spans back, sorted, other names skipped.
  #[test]
  fn leaves_are_named() {
    let keys = keys();
    let context = Context {
      now: NOW,
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    let parsed = argus_query::parse("猫 OR (nost* -犬) kind:1").unwrap();
    let query = translate(&parsed, &Filter::default(), &context, None)
      .unwrap()
      .query;
    let text = query.to_string();
    for name in ["\"s0-3\"", "\"s8-13\""] {
      assert!(
        text.contains(&format!("\"_name\":{name}")),
        "{name} in {text}"
      );
    }
    // 犬 is negated: never listed as matched
    assert_eq!(text.matches("_name").count(), 2, "{text}");
    assert!(!text.contains("\"s15-18\""), "{text}");
    assert_eq!(
      named(leaf_query("猫", true), Span { start: 0, end: 3 }, 0),
      json!({"bool": {"must": [leaf_query("猫", true)], "_name": "s0-3"}})
    );
    assert_eq!(
      matched_spans(["s8-13", "x", "s0-3", "s0-3", "s9-2", "s1-"]),
      vec![Span { start: 0, end: 3 }, Span { start: 8, end: 13 }]
    );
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
          kind: LeafKind::Phrase,
          span: translation.leaves[0].span,
        },
        TextLeaf {
          text: "京都 です".into(),
          quote: true,
          kind: LeafKind::Phrase,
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
    // `t:` is the tag term in any case (grammar 6) or the folded hashtag, which also holds the
    // tags written in the text (grammar 7); a long value is hashed as written.
    let either = |tag: Value, hashtag: Value| json!({"bool": {"should": [tag, hashtag], "minimum_should_match": 1}});
    let any_case = |tag: &str, hashtag: &str| {
      either(
        json!({"term": {"tag": {"value": tag, "case_insensitive": true}}}),
        json!({"term": {"hashtag": hashtag}}),
      )
    };
    assert_eq!(tree("t:Nostr"), any_case("t:Nostr", "nostr"));
    assert_eq!(tree("t:\"猫 写真\""), any_case("t:猫 写真", "猫 写真"));
    let long = "あ".repeat(90);
    assert!(long.len() > INLINE_TAG_BYTES);
    assert_eq!(
      tree(&format!("t:{long}")),
      json!({"term": {"tag": tag_key('t', &long).unwrap()}})
    );
    assert_eq!(
      tree("t:Nos*"),
      either(
        json!({"prefix": {"tag": {"value": "t:Nos", "case_insensitive": true}}}),
        json!({"prefix": {"hashtag": {"value": "nos"}}}),
      )
    );
    assert_eq!(tree("has:image"), json!({"term": {"has": "image"}}));
    assert_eq!(tree("has:video"), json!({"term": {"has": "video"}}));
    assert_eq!(tree("has:url"), json!({"term": {"has": "url"}}));
    assert_eq!(tree("site:yabu.me"), json!({"term": {"site": "yabu.me"}}));
    assert_eq!(tree("language:ja"), json!({"term": {"lang": "ja"}}));
    assert_eq!(tree("lang:en"), json!({"term": {"lang": "en"}}));
    assert_eq!(
      tree("-language:ja since:2025-01-01")["bool"]["filter"][0],
      json!({"bool": {"must_not": [{"term": {"lang": "ja"}}]}})
    );
  }

  #[test]
  fn dates_are_jst_days() {
    // 2026-01-01 00:00:00 JST = 2025-12-31T15:00:00Z.
    assert_eq!(
      tree("since:2026-01-01"),
      json!({"range": {"created_at": {"gte": 1_767_193_200}}})
    );
    assert_eq!(
      tree("until:2026-01-01"),
      json!({"range": {"created_at": {"lte": 1_767_193_200 + 86_399}}})
    );
    assert_eq!(tree("until:1969-12-31"), json!({"match_none": {}}));
  }

  #[test]
  fn grammar_5_predicates() {
    // NIP-05: a bare domain is `_@domain`, capitals are folded, `to:` resolves like `from:`
    let keys = BTreeMap::from([
      (
        Nip05 {
          name: "_".into(),
          domain: "example.org".into(),
        },
        Pubkey::from_bytes([6; 32]),
      ),
      (
        Nip05 {
          name: "alice".into(),
          domain: "example.org".into(),
        },
        Pubkey::from_bytes([7; 32]),
      ),
    ]);
    let context = Context {
      now: NOW,
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar: None,
    };
    let tree = |query: &str| {
      let translation = translate(
        &argus_query::parse(query).unwrap(),
        &Filter::default(),
        &context,
        None,
      )
      .unwrap();
      let root = &translation.query["bool"];
      root.get("must").or_else(|| root.get("filter")).unwrap()[0].clone()
    };
    assert_eq!(
      tree("from:Example.ORG"),
      json!({"term": {"pubkey": hex(6)}})
    );
    assert_eq!(
      tree("from:Alice@example.org"),
      json!({"term": {"pubkey": hex(7)}})
    );
    assert_eq!(
      tree("to:alice@example.org"),
      json!({"term": {"mention": format!("p:{}", hex(7))}})
    );
    assert_eq!(
      tree("mention:example.org"),
      json!({"term": {"mention": format!("p:{}", hex(6))}})
    );
    assert!(matches!(
      run("to:bob@example.org", &Filter::default(), None),
      Err(TranslateError::Invalid { span: Some(_) })
    ));
    assert_eq!(tree("is:reply"), json!({"exists": {"field": "reply_to"}}));
    assert_eq!(
      tree(&format!("thread:{}", hex(5))),
      json!({"bool": {"should": [
        {"term": {"id": hex(5)}},
        {"term": {"root": format!("e:{}", hex(5))}}
      ], "minimum_should_match": 1}})
    );
    // relative times count back from the evaluation time; instants are exact seconds
    assert_eq!(
      tree("since:-7d"),
      json!({"range": {"created_at": {"gte": NOW - 7 * 86_400}}})
    );
    assert_eq!(
      tree("until:-30m"),
      json!({"range": {"created_at": {"lte": NOW - 1_800}}})
    );
    assert_eq!(
      tree("since:2026-01-01T09:00+09:00"),
      json!({"range": {"created_at": {"gte": 1_767_225_600}}})
    );
    assert_eq!(
      tree("until:2026-01-01T00:00:00Z"),
      json!({"range": {"created_at": {"lte": 1_767_225_600}}})
    );
    // a proximity quote is intervals on content.uni (grammar 6: its parts in any order) and its
    // own leaf
    let translation = run("\"東京 タワー\"~3", &Filter::default(), None).unwrap();
    assert_eq!(
      translation.query["bool"]["must"][0],
      near_query("東京 タワー", 3, true)
    );
    let part = |text: &str| json!({"match": {"query": text, "max_gaps": 0, "ordered": true}});
    assert_eq!(
      near_query("東京 タワー", 3, false),
      json!({"bool": {"must": [{"intervals": {"content.uni": {"all_of": {
        "intervals": [part("東京"), part("タワー")], "max_gaps": 3, "ordered": false
      }}}}]}})
    );
    // one part: its tokens in order with gaps; symbols are a phrase on content.sym; a part of
    // symbols only is not counted
    assert_eq!(
      near_query("東京タワー", 2, false),
      json!({"bool": {"must": [{"intervals": {"content.uni": {"match": {
        "query": "東京タワー", "max_gaps": 2, "ordered": true
      }}}}]}})
    );
    assert_eq!(
      near_query("⚡ nostr!", 2, false),
      json!({"bool": {"must": [
        {"intervals": {"content.uni": part("nostr!")}},
        {"match_phrase": {"content.sym": {"query": "⚡", "zero_terms_query": "all"}}},
        {"match_phrase": {"content.sym": {"query": "nostr!", "zero_terms_query": "all"}}}
      ]}})
    );
    let leaf = &translation.leaves[0];
    assert_eq!(leaf.kind, LeafKind::Near(3));
    assert_ne!(leaf.id(), leaf_id("東京 タワー"));
    assert_ne!(leaf.id(), leaf_id_near("東京 タワー", Some(2)));
    assert_eq!(leaf.stored_query(), near_query("東京 タワー", 3, false));
  }

  /// Letters are looked for after NFKC: `㈱` is `(株)` there, a proximity side.
  #[test]
  fn proximity_sides_are_read_after_nfkc() {
    let leaf = |q: &str| {
      let parsed = argus_query::parse(q).unwrap();
      let ExprKind::Predicate { predicate } = &parsed.ast.kind else {
        panic!("{q}")
      };
      text_leaf(predicate, parsed.ast.span)
        .unwrap()
        .query(false)
        .to_string()
    };
    assert!(!leaf("㈱ BEFORE 日本").contains("match_none"));
    assert!(leaf("⚡ BEFORE 日本").contains("match_none"));
    assert!(leaf("\"㈱ 日本\"~2").contains("\"max_gaps\":2"));
  }

  #[test]
  fn grammar_6_text_leaves() {
    let part = |text: &str| json!({"match": {"query": text, "max_gaps": 0, "ordered": true}});
    let rule = |q: &str| {
      let translation = run(q, &Filter::default(), None).unwrap();
      assert_eq!(translation.leaves.len(), 1, "{q}");
      translation.leaves[0].stored_query()["bool"]["must"][0]["intervals"]["content.uni"].clone()
    };
    assert_eq!(
      rule("a BEFORE b"),
      json!({"all_of": {"intervals": [part("a"), part("b")], "max_gaps": -1, "ordered": true}})
    );
    assert_eq!(
      rule("a BEFORE 2 b"),
      json!({"all_of": {"intervals": [part("a"), part("b")], "max_gaps": 2, "ordered": true}})
    );
    assert_eq!(
      rule("(東京 OR \"大 阪\") AROUND 3 タワー"),
      json!({"all_of": {
        "intervals": [{"any_of": {"intervals": [part("東京"), part("大 阪")]}}, part("タワー")],
        "max_gaps": 3, "ordered": false
      }})
    );
    assert_eq!(
      rule("a -AROUND 4 (b OR c)"),
      json!({"match": {"query": "a", "max_gaps": 0, "ordered": true, "filter": {"not_contained_by": {"all_of": {
        "intervals": [part("a"), {"any_of": {"intervals": [part("b"), part("c")]}}],
        "max_gaps": 4, "ordered": false
      }}}}})
    );
    // a side without letters matches nothing
    assert_eq!(
      proximity_query(&["⚡".into()], &["a".into()], Relation::Before(None), false),
      json!({"match_none": {}})
    );
    // ids: each kind its own
    let translation = run("a BEFORE b nost* \"a b\"~2 a", &Filter::default(), None).unwrap();
    let ids: std::collections::BTreeSet<_> = translation.leaves.iter().map(TextLeaf::id).collect();
    assert_eq!(ids.len(), 4);
    let prefix = &translation.leaves[1];
    assert_eq!(prefix.kind, LeafKind::Prefix);
    assert_eq!(
      prefix.stored_query(),
      json!({"prefix": {"content.gram": {"value": "nost"}}})
    );
    assert!(prefix.analysed().is_empty());
    assert_eq!(translation.leaves[0].analysed(), ["a", "b"]);
    assert_eq!(translation.leaves[0].text, "a BEFORE b");
    // scored: the positive texts on `content`
    let scored = translation.leaves[0].query(true);
    assert_eq!(
      scored["bool"]["should"],
      json!([{"match": {"content": {"query": "a b", "boost": 2.0}}}])
    );
  }

  #[test]
  fn similar_is_the_posts_words_without_the_post() {
    let id = EventId::from_bytes([5; 32]);
    let post = SimilarPost {
      id,
      text: "猫と犬".into(),
    };
    let keys = keys();
    let query = argus_query::parse(&format!("similar:{} kind:1", id.to_hex())).unwrap();
    let context = |similar| Context {
      now: NOW,
      keys: &keys,
      following: &crate::NO_FOLLOWING,
      bots: &crate::NO_BOTS,
      similar,
    };
    let translation = translate(&query, &Filter::default(), &context(Some(&post)), None).unwrap();
    assert_eq!(
      translation.query["bool"]["must"][0],
      json!({"bool": {
        "must": [{"bool": {
          "must": [{"more_like_this": {
            "fields": ["content"], "like": "猫と犬", "min_term_freq": 1, "min_doc_freq": 2,
            "max_query_terms": 25
          }}],
          "must_not": [{"term": {"id": hex(5)}}]
        }}],
        "filter": [{"term": {"kind": 1}}]
      }})
    );
    assert!(translation.leaves.is_empty());
    // no freshness for similar: (more_like_this matches most posts; a function_score scores them all)
    assert!(!translation.fresh);
    let body = search_body(&translation, Sort::Relevance, 20, None, None);
    assert!(body["query"].get("function_score").is_none(), "{body}");
    // the post must be given
    assert!(translate(&query, &Filter::default(), &context(None), None).is_err());
  }

  #[test]
  fn ignored_predicates_drop_out() {
    assert_eq!(tree("猫 domain:example.org"), leaf_query("猫", true));
    assert_eq!(tree("猫 OR domain:example.org"), leaf_query("猫", true));
    assert_eq!(tree("猫 mode:keyword live:true"), leaf_query("猫", true));
    assert_eq!(tree("猫 -(include:bots)"), leaf_query("猫", true));
    assert_eq!(tree("猫 nsfw:true include:spam"), leaf_query("猫", true));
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
        "must_not": [{"range": {"expiration": {"lte": NOW}}}, {"terms": {"kind": [3, 30000, 39089]}}]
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
        "_source": ["event", "origin_seq"],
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
      body["query"],
      json!({"function_score": {
        "query": translation.query,
        "functions": [
          {"exp": {"created_at": {"origin": NOW - NOW % 3_600, "scale": 259_200, "decay": 0.5}}},
          {"weight": 2}
        ],
        "score_mode": "sum",
        "boost_mode": "multiply"
      }})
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
