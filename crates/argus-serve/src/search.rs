use std::{
  cell::Cell,
  cmp::{Ordering, Reverse},
  collections::{BTreeMap, BinaryHeap},
  ops::{Bound, RangeBounds},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
  },
  time::{Duration, Instant},
};

use argus_index::Fields;
use argus_nostr::{Event, EventId, Filter, Pubkey};
use std::collections::HashSet;

use crate::os::LeafTruth;
use argus_query::{Author, Expr, ExprKind, Nip05, ParsedQuery, Predicate, RelativeDate, Span};
use argus_text::{
  CjkQueryTokenizer, JapaneseTokenizer, StandardTokenizer, contains_cjk, fold_quote, normalize,
  quote_matches, quote_terms,
};
use tantivy::{
  DocAddress, DocId, DocSet, Searcher, SegmentReader, TERMINATED, Term,
  query::{
    AllQuery, BooleanQuery, EmptyQuery, EnableScoring, Occur, PhraseQuery, Query, RangeQuery,
    Scorer, TermQuery, Weight,
  },
  schema::{Field, IndexRecordOption},
};
use tantivy_tokenizer_api::{TokenStream, Tokenizer};

use crate::{Failure, Result, metrics::Metrics};

pub(crate) const RANK_VERSION: u8 = 1;
pub(crate) const MAX_RANK: usize = 200;
const MAX_LEAVES: usize = 128;

pub(crate) type Keys = BTreeMap<Nip05, Pubkey>;
type IndexQuery = Box<dyn Query>;

pub(crate) struct QueryContext<'a> {
  pub now: u64,
  pub keys: &'a Keys,
}

#[derive(Clone, Copy, Default)]
struct QueryWork {
  compiled: u64,
  compile: Duration,
  dates: u64,
  date_candidates: Duration,
}

thread_local! {
    static QUERY_WORK: Cell<Option<QueryWork>> = const { Cell::new(None) };
}

pub(crate) enum QueryPath {
  Registration,
  Live,
}

/// Scope for one blocking job. Count each entry to the compiler on that
/// thread, including compilation in a cancelled job that has yet to exit.
pub(crate) struct QueryWorkScope<'a> {
  metrics: &'a Metrics,
  path: QueryPath,
  previous: Option<QueryWork>,
  _thread: std::marker::PhantomData<*const ()>,
}

impl<'a> QueryWorkScope<'a> {
  pub fn enter(metrics: &'a Metrics, path: QueryPath) -> Self {
    let previous = QUERY_WORK.replace(Some(QueryWork::default()));
    if matches!(path, QueryPath::Registration) {
      metrics.registration_in_flight.inc();
    }
    Self {
      metrics,
      path,
      previous,
      _thread: std::marker::PhantomData,
    }
  }
}

impl Drop for QueryWorkScope<'_> {
  fn drop(&mut self) {
    let work = QUERY_WORK
      .replace(self.previous)
      .expect("query work scope is active");
    let path = match self.path {
      QueryPath::Registration => {
        self.metrics.registration_in_flight.dec();
        "registration"
      }
      QueryPath::Live => {
        self
          .metrics
          .live_stages
          .with_label_values(&["compile"])
          .inc_by(work.compile.as_secs_f64());
        self
          .metrics
          .live_stages
          .with_label_values(&["date_candidates"])
          .inc_by(work.date_candidates.as_secs_f64());
        self.metrics.live_date_rebuilds.inc_by(work.dates);
        "live"
      }
    };
    self
      .metrics
      .query_compiler_calls
      .with_label_values(&[path])
      .inc_by(work.compiled);
  }
}

struct QueryTimer {
  start: Instant,
  date_candidates: bool,
}

impl QueryTimer {
  fn start(date_candidates: bool) -> Option<Self> {
    QUERY_WORK.get().map(|_| Self {
      start: Instant::now(),
      date_candidates,
    })
  }
}

impl Drop for QueryTimer {
  fn drop(&mut self) {
    let mut work = QUERY_WORK.get().expect("query work timer is scoped");
    if self.date_candidates {
      work.dates += 1;
      work.date_candidates += self.start.elapsed();
    } else {
      work.compiled += 1;
      work.compile += self.start.elapsed();
    }
    QUERY_WORK.set(Some(work));
  }
}

#[derive(Clone, Copy)]
pub(crate) struct Ranking {
  pub cjk: bool,
  pub freshness: f32,
}

impl Default for Ranking {
  fn default() -> Self {
    Self {
      cjk: true,
      freshness: 0.0,
    }
  }
}

pub(crate) struct Budget {
  pub deadline: Instant,
  pub candidates: usize,
  pub raw_bytes: usize,
  pub stored_reads: usize,
  max_candidates: usize,
  max_bytes: usize,
  pub cancelled: Option<Arc<AtomicBool>>,
  pub lease: Option<Arc<crate::generation::Snapshot>>,
}

impl Budget {
  pub fn new(deadline: Instant) -> Self {
    Self {
      deadline,
      candidates: 0,
      raw_bytes: 0,
      stored_reads: 0,
      max_candidates: 250_000,
      max_bytes: 256 * 1024 * 1024,
      cancelled: None,
      lease: None,
    }
  }

  pub fn subtask(
    &self,
    duration: std::time::Duration,
    max_candidates: usize,
    max_bytes: usize,
  ) -> Self {
    Self {
      deadline: self.deadline.min(Instant::now() + duration),
      candidates: 0,
      raw_bytes: 0,
      stored_reads: 0,
      max_candidates,
      max_bytes,
      cancelled: self.cancelled.clone(),
      lease: self.lease.clone(),
    }
  }

  pub fn check(&self) -> Result<()> {
    let now = Instant::now();
    if now >= self.deadline
      || self
        .lease
        .as_ref()
        .is_some_and(|lease| !lease.valid_until(now))
      || self.candidates > self.max_candidates
      || self.raw_bytes > self.max_bytes
      || self
        .cancelled
        .as_ref()
        .is_some_and(|flag| flag.load(AtomicOrdering::Acquire))
    {
      return Err(Failure::EXPENSIVE);
    }
    Ok(())
  }

  pub fn stored(&mut self, fields: &Fields, searcher: &Searcher, doc: DocAddress) -> Result<Event> {
    self.check()?;
    self.stored_reads += 1;
    let (event, size) = read(fields.stored_event_with_size(searcher, doc))?;
    self.raw_bytes = self.raw_bytes.saturating_add(size);
    self.check()?;
    Ok(event)
  }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq, Debug)]
pub(crate) struct Admission {
  pub id: EventId,
  pub origin: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Hit {
  pub admission: Admission,
  pub score: i64,
  pub address: DocAddress,
}

impl PartialEq for Hit {
  fn eq(&self, other: &Self) -> bool {
    self.score == other.score && self.admission == other.admission
  }
}

impl Eq for Hit {}

impl Ord for Hit {
  fn cmp(&self, other: &Self) -> Ordering {
    self
      .score
      .cmp(&other.score)
      .then_with(|| other.admission.id.cmp(&self.admission.id))
      .then_with(|| self.admission.origin.cmp(&other.admission.origin))
  }
}

impl PartialOrd for Hit {
  fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
    Some(self.cmp(other))
  }
}

enum Tree<L> {
  And(Vec<Self>),
  Or(Vec<Self>),
  Not(Box<Self>),
  Leaf(L),
}

enum Leaf {
  Index(IndexQuery),
  RelativeDate(DateConstraint),
  Word(Vec<(IndexQuery, f32)>),
  /// The quote's `fold_quote`, and a query every matching document
  /// matches. None when no index term is provably required.
  Quote(String, Option<IndexQuery>),
  Tag(String, IndexQuery),
  /// A word or quote leaf matched by the OpenSearch percolator: true for the step documents in
  /// the leaf's entry of the step's [`LeafTruth`].
  Text(argus_os::LeafId),
}

struct DateConstraint {
  date: RelativeDate,
  since: bool,
  field: Field,
  span: Span,
}

impl DateConstraint {
  fn query(&self, now: u64) -> Result<IndexQuery> {
    let (start, end) = self
      .date
      .bounds(now)
      .ok_or(Failure::INVALID.at(self.span))?;
    Ok(if self.since {
      date_range(self.field, Some(start.max(0) as u64), None)
    } else if let Ok(end) = u64::try_from(end) {
      date_range(self.field, None, Some(end))
    } else {
      Box::new(EmptyQuery)
    })
  }
}

enum CandidateQuery {
  Fixed(IndexQuery),
  RelativeDate(IndexQuery),
}

#[derive(Default)]
struct CompileFootprint {
  nodes: usize,
  leaves: usize,
  literals: usize,
  /// Candidate terms kept for all quotes; see `MAX_QUERY_QUOTE_TERMS`.
  quote_terms: usize,
  has_relative_date: bool,
}

enum Weighted<'a> {
  Index(Box<dyn Weight>),
  Word(Vec<(Box<dyn Weight>, f32)>),
  Quote(&'a str),
  Tag(&'a str),
  Text(Option<&'a HashSet<EventId>>),
}

enum Matcher<'a> {
  Index(Box<dyn Scorer>),
  Word(Vec<(Box<dyn Scorer>, f32)>),
  Quote(&'a str),
  Tag(&'a str),
  Text(Option<&'a HashSet<EventId>>),
}

pub(crate) struct CompiledQuery {
  tree: Tree<Leaf>,
  upper: CandidateQuery,
  retained_bytes: usize,
  filter: Filter,
  needs_raw: bool,
  /// The tree has percolated text leaves, so a live match evaluates it per document.
  percolated: bool,
  shared_scorers: bool,
  ranking: Ranking,
  /// Skip the stored read of a candidate whose best possible score cannot
  /// enter the result. Tests turn it off to compare with every read.
  skip_hopeless: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct SearchOptions<'a> {
  pub limit: usize,
  pub ranked: bool,
  pub allowed: Option<&'a [Vec<DocId>]>,
}

impl CompiledQuery {
  pub fn new(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
  ) -> Result<Self> {
    Self::with_ranking(fields, query, filter, context, Ranking::default())
  }

  pub fn with_ranking(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
    ranking: Ranking,
  ) -> Result<Self> {
    Self::build(fields, query, filter, context, ranking, false, true)
  }

  pub fn subscription(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
  ) -> Result<Self> {
    Self::build(
      fields,
      query,
      filter,
      context,
      Ranking::default(),
      true,
      true,
    )
  }

  /// A live subscription of the OpenSearch backend: word and quote leaves take their truth from
  /// the percolator ([`LeafTruth`]); the rest of the tree is evaluated here as for
  /// [`Self::subscription`].
  pub fn percolated_subscription(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
  ) -> Result<Self> {
    Self::build_with(
      fields,
      query,
      filter,
      context,
      CompileOptions {
        ranking: Ranking::default(),
        keep_relative_dates: true,
        quote_candidates: true,
        text_leaves: true,
      },
      true,
    )
  }

  /// The path before quote candidates: every document is a candidate of a
  /// quote and every candidate is read. Kept as the oracle for tests.
  #[cfg(test)]
  pub fn all_candidates(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
    ranking: Ranking,
    subscription: bool,
  ) -> Result<Self> {
    let mut compiled = Self::build(fields, query, filter, context, ranking, subscription, false)?;
    compiled.skip_hopeless = false;
    Ok(compiled)
  }

  fn build(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
    ranking: Ranking,
    subscription: bool,
    quote_candidates: bool,
  ) -> Result<Self> {
    let options = CompileOptions {
      ranking,
      keep_relative_dates: subscription,
      quote_candidates,
      text_leaves: false,
    };
    Self::build_with(fields, query, filter, context, options, subscription)
  }

  fn build_with(
    fields: &Fields,
    query: &ParsedQuery,
    filter: Filter,
    context: &QueryContext<'_>,
    options: CompileOptions,
    subscription: bool,
  ) -> Result<Self> {
    let _timer = QueryTimer::start(false);
    let mut size = CompileFootprint::default();
    let ranking = options.ranking;
    let tree = compile(fields, &query.ast, context, &mut size, options)?.ok_or(Failure::INVALID)?;
    let needs_raw = tree.needs_raw() || filter.tags().next().is_some();
    let percolated = tree.has_text();
    let shared_scorers =
      !subscription && !needs_raw && tree.is_positive() && filter == Filter::default();
    let wire = filter_candidates(fields, &filter);
    let upper = if size.has_relative_date {
      CandidateQuery::RelativeDate(wire)
    } else {
      CandidateQuery::Fixed(intersection(vec![
        tree.bound(true, true, context.now)?,
        wire,
      ]))
    };
    // The tree and candidate query can each retain a copy of the terms.
    // Include boxed nodes, vector backing and space for allocator rounding.
    // Quote candidate terms are not leaves, so they are charged apart.
    let retained_bytes = 512
      + size.nodes * 256
      + size.leaves * 256
      + size.literals * 4
      + size.quote_terms * 2 * QUOTE_TERM_BYTES;
    Ok(Self {
      tree,
      upper,
      retained_bytes,
      filter,
      needs_raw,
      percolated,
      shared_scorers,
      ranking,
      skip_hopeless: true,
    })
  }

  pub fn retained_bytes(&self) -> usize {
    self.retained_bytes
  }

  fn candidate_weight(&self, searcher: &Searcher, now: u64) -> Result<Box<dyn Weight>> {
    let mode = EnableScoring::disabled_from_searcher(searcher);
    match &self.upper {
      CandidateQuery::Fixed(query) => read(query.weight(mode)),
      CandidateQuery::RelativeDate(wire) => {
        let candidate = {
          let _timer = QueryTimer::start(true);
          intersection(vec![self.tree.bound(true, true, now)?, wire.box_clone()])
        };
        read(candidate.weight(mode))
      }
    }
  }

  pub fn search(
    &self,
    fields: &Fields,
    searcher: &Searcher,
    context: &QueryContext<'_>,
    limit: usize,
    ranked: bool,
    budget: &mut Budget,
  ) -> Result<Vec<Hit>> {
    self.search_with_options(
      fields,
      searcher,
      context,
      SearchOptions {
        limit,
        ranked,
        allowed: None,
      },
      budget,
    )
  }

  pub fn search_with_options(
    &self,
    fields: &Fields,
    searcher: &Searcher,
    context: &QueryContext<'_>,
    options: SearchOptions<'_>,
    budget: &mut Budget,
  ) -> Result<Vec<Hit>> {
    let SearchOptions {
      limit,
      ranked,
      allowed,
    } = options;
    if limit == 0 {
      return Ok(Vec::new());
    }
    budget.check()?;
    let mut best = BinaryHeap::<Reverse<Hit>>::new();
    let shared = self.shared_scorers && allowed.is_none();
    let weight = (!shared)
      .then(|| self.candidate_weight(searcher, context.now))
      .transpose()?;
    let weighted = self.tree.weights(searcher, ranked, context.now, None)?;
    for (ord, segment) in searcher.segment_readers().iter().enumerate() {
      budget.check()?;
      let restricted = allowed.map(|segments| segments[ord].as_slice());
      if restricted == Some(&[]) {
        continue;
      }
      let mut candidate = weight
        .as_ref()
        .map(|weight| read(weight.scorer(segment, 1.0)))
        .transpose()?;
      let mut tree = weighted.for_segment(segment)?;
      let mut target = 0;
      let fast = segment.fast_fields();
      let keys = read(fast.bytes("id"))?.ok_or(Failure::UNAVAILABLE)?;
      let origins = read(fast.u64("origin_seq"))?;
      let kinds = read(fast.u64("kind"))?;
      let expiry = read(fast.u64("expiration"))?;
      let created = if ranked && self.ranking.freshness != 0.0 {
        Some(read(fast.u64("created_at"))?)
      } else {
        None
      };
      let mut key = Vec::new();
      let mut tie_cutoff = None;
      let mut selected = restricted.unwrap_or_default().iter().copied();
      loop {
        let doc = match &mut candidate {
          None => tree.seek(target),
          Some(candidate) if restricted.is_some() => selected
            .by_ref()
            .find(|doc| matches_doc(candidate.as_mut(), *doc))
            .unwrap_or(TERMINATED),
          Some(candidate) => {
            let doc = candidate.doc();
            if doc != TERMINATED {
              candidate.advance();
            }
            doc
          }
        };
        if doc == TERMINATED {
          break;
        }
        target = doc + 1;
        budget.candidates += 1;
        if budget.candidates > budget.max_candidates || budget.candidates.is_multiple_of(64) {
          budget.check()?;
        }
        if segment.is_deleted(doc)
          || !public_kind(kinds.first(doc).and_then(|k| u16::try_from(k).ok()))
          || expiry
            .first(doc)
            .is_some_and(|t| t <= context.now && t != u64::MAX)
        {
          continue;
        }
        let fresh = |score: f32| -> Result<f32> {
          Ok(match &created {
            Some(created) => {
              let created_at = created.first(doc).ok_or(Failure::UNAVAILABLE)?;
              let age = context.now.saturating_sub(created_at) as f32;
              score + self.ranking.freshness * (-age / (30.0 * 86_400.0)).exp2()
            }
            None => score,
          })
        };
        let fixed = |score: f32| (f64::from(score) * 1_000_000.0).round() as i64;
        let worst = best.peek().filter(|_| best.len() == limit).map(|hit| hit.0);
        let key_ord = || keys.term_ords(doc).next().ok_or(Failure::UNAVAILABLE);
        // Whether a hit with this score would be dropped at the heap
        // minimum. Ties go to the lower ID, as in `Hit::cmp`.
        let mut below = |score: i64| -> Result<bool> {
          let Some(worst) = worst else {
            return Ok(false);
          };
          if score != worst.score {
            return Ok(score < worst.score);
          }
          // The dictionary orders IDs lexically. Convert the tie breaker
          // to its segment ordinal once per change of the heap minimum.
          if tie_cutoff
            .as_ref()
            .is_none_or(|(id, _)| *id != worst.admission.id)
          {
            let bounds = read(keys.dictionary().term_bounds_to_ord(
              Bound::Unbounded,
              Bound::Included(worst.admission.id.as_bytes()),
            ))?;
            tie_cutoff = Some((worst.admission.id, bounds));
          }
          let key_ord = key_ord()?;
          Ok(
            tie_cutoff
              .as_ref()
              .is_some_and(|(_, bounds)| !bounds.contains(&key_ord)),
          )
        };
        let event = if self.needs_raw {
          if self.skip_hopeless && worst.is_some() {
            // Once the heap is full, read the stored event only when the
            // document could still enter the result. Raw leaves take their
            // best case; the bound is at least the score `score` gives
            // after the read, and rounding to the fixed scale keeps that
            // order.
            let Some(bound) = tree.score_bound(doc, true) else {
              continue;
            };
            let bound = fresh(bound)?;
            if bound.is_finite() && below(fixed(bound))? {
              continue;
            }
          }
          let event = budget.stored(fields, searcher, DocAddress::new(ord as u32, doc))?;
          if !self.filter.matches(&event) || !visible(&event, context.now) {
            continue;
          }
          Some(event)
        } else {
          None
        };
        let Some(score) = tree.score(doc, event.as_ref(), true) else {
          continue;
        };
        let score = fresh(score)?;
        if !score.is_finite() {
          return Err(Failure::UNAVAILABLE);
        }
        let score = fixed(score);
        if below(score)? {
          continue;
        }
        if !read(keys.ord_to_bytes(key_ord()?, &mut key))? {
          return Err(Failure::UNAVAILABLE);
        }
        let id = EventId::from_bytes(
          key
            .as_slice()
            .try_into()
            .map_err(|_| Failure::UNAVAILABLE)?,
        );
        let origin = origins.first(doc).ok_or(Failure::UNAVAILABLE)?;
        let hit = Hit {
          admission: Admission { id, origin },
          score,
          address: DocAddress::new(ord as u32, doc),
        };
        if best.len() < limit {
          best.push(Reverse(hit));
        } else if best.peek().is_some_and(|lowest| hit > lowest.0) {
          *best.peek_mut().expect("queue has a lowest hit") = Reverse(hit);
        }
      }
    }
    budget.check()?;
    Ok(
      best
        .into_sorted_vec()
        .into_iter()
        .map(|hit| hit.0)
        .collect(),
    )
  }
}

impl CompiledQuery {
  /// The live range already decoded and validated each document once. The
  /// candidate query is exact when there are no raw predicates or tags.
  pub fn live_matches(
    &self,
    searcher: &Searcher,
    docs: &[Vec<Option<Admission>>],
    events: &crate::live::LiveEvents,
    now: u64,
    texts: Option<&LeafTruth>,
    budget: &mut Budget,
  ) -> Result<Vec<Admission>> {
    let weight = self.candidate_weight(searcher, now)?;
    let weighted = (self.needs_raw || self.percolated)
      .then(|| self.tree.weights(searcher, false, now, texts))
      .transpose()?;
    let mut matched = Vec::new();
    let tag_checks = self.live_tag_checks();
    for (segment, entries) in searcher.segment_readers().iter().zip(docs) {
      budget.check()?;
      let mut candidate = read(weight.scorer(segment, 1.0))?;
      let mut matcher = weighted
        .as_ref()
        .filter(|_| candidate.doc() != TERMINATED)
        .map(|tree| tree.for_segment(segment))
        .transpose()?;
      while candidate.doc() != TERMINATED {
        let doc = candidate.doc();
        candidate.advance();
        budget.candidates += 1;
        if budget.candidates.is_multiple_of(64) {
          budget.check()?;
        }
        let Some(admission) = entries[doc as usize] else {
          continue;
        };
        if let Some(tree) = &mut matcher {
          let (event, size) = events.get(&admission.origin).ok_or(Failure::UNAVAILABLE)?;
          if !self.live_raw_matches(tree, doc, event, *size, tag_checks, budget)? {
            continue;
          }
        }
        matched.push(admission);
      }
    }
    budget.check()?;
    matched.sort_unstable_by_key(|admission| (admission.origin, admission.id));
    Ok(matched)
  }

  /// Match one prepared document using the publication's own postings.
  #[allow(clippy::too_many_arguments)]
  pub fn live_match_at(
    &self,
    searcher: &Searcher,
    address: DocAddress,
    event: &Event,
    size: usize,
    now: u64,
    texts: Option<&LeafTruth>,
    budget: &mut Budget,
  ) -> Result<bool> {
    budget.check()?;
    let segment = searcher.segment_reader(address.segment_ord);
    let weight = self.candidate_weight(searcher, now)?;
    let mut candidate = read(weight.scorer(segment, 1.0))?;
    if !matches_doc(candidate.as_mut(), address.doc_id) {
      return Ok(false);
    }
    budget.candidates += 1;
    budget.check()?;
    if !self.needs_raw && !self.percolated {
      return Ok(true);
    }
    let mut tree = self
      .tree
      .weights(searcher, false, now, texts)?
      .for_segment(segment)?;
    self.live_raw_matches(
      &mut tree,
      address.doc_id,
      event,
      size,
      self.live_tag_checks(),
      budget,
    )
  }

  fn live_tag_checks(&self) -> usize {
    self
      .filter
      .tags()
      .map(|(_, values)| values.len())
      .sum::<usize>()
      .max(1)
  }

  fn live_raw_matches(
    &self,
    tree: &mut Tree<Matcher<'_>>,
    doc: DocId,
    event: &Event,
    size: usize,
    tag_checks: usize,
    budget: &mut Budget,
  ) -> Result<bool> {
    // Account for both raw literals and the linear wire tag comparisons. Percolated text leaves
    // read no raw content.
    if self.needs_raw {
      budget.raw_bytes = budget
        .raw_bytes
        .saturating_add(size.saturating_mul(tag_checks));
    }
    budget.check()?;
    Ok(self.filter.matches(event) && tree.score(doc, Some(event), true).is_some())
  }
}

pub(crate) fn visible(event: &Event, now: u64) -> bool {
  public_kind(Some(event.kind)) && argus_rules::expiration(event).is_none_or(|at| at > now)
}

fn public_kind(kind: Option<u16>) -> bool {
  if kind.is_some_and(argus_rules::is_indexed_kind) {
    return true;
  }
  tracing::warn!(
    reason = "forbidden_kind",
    "Rejected kind found in the public index"
  );
  false
}

pub(crate) fn read<T, E>(result: std::result::Result<T, E>) -> Result<T> {
  result.map_err(|_| Failure::UNAVAILABLE)
}

impl Tree<Leaf> {
  fn needs_raw(&self) -> bool {
    match self {
      Self::And(nodes) | Self::Or(nodes) => nodes.iter().any(Self::needs_raw),
      Self::Not(child) => child.needs_raw(),
      Self::Leaf(leaf) => matches!(leaf, Leaf::Quote(..) | Leaf::Tag(..)),
    }
  }

  fn has_text(&self) -> bool {
    match self {
      Self::And(nodes) | Self::Or(nodes) => nodes.iter().any(Self::has_text),
      Self::Not(child) => child.has_text(),
      Self::Leaf(leaf) => matches!(leaf, Leaf::Text(_)),
    }
  }

  /// A query every matching document matches (`upper`) or that only
  /// matching documents match (`!upper`). `narrow` is false below a NOT:
  /// there a quote keeps the plain AllQuery bound, so every exclusion set
  /// is the one the path before quote candidates built. Narrowed term
  /// intersections inside Tantivy's Exclude trip a debug assertion in
  /// RangeDocSet::seek_danger next to a date range.
  fn bound(&self, upper: bool, narrow: bool, now: u64) -> Result<IndexQuery> {
    let bounds = |children: &[Self]| {
      children
        .iter()
        .map(|child| child.bound(upper, narrow, now))
        .collect::<Result<Vec<_>>>()
    };
    Ok(match self {
      Self::And(children) => intersection(bounds(children)?),
      Self::Or(children) => union(bounds(children)?),
      Self::Not(child) => Box::new(BooleanQuery::new(vec![
        (Occur::Must, Box::new(AllQuery)),
        (Occur::MustNot, child.bound(!upper, false, now)?),
      ])),
      Self::Leaf(Leaf::Word(terms)) => {
        union(terms.iter().map(|(query, _)| query.box_clone()).collect())
      }
      Self::Leaf(Leaf::Index(query)) => query.box_clone(),
      Self::Leaf(Leaf::RelativeDate(date)) => date.query(now)?,
      Self::Leaf(Leaf::Quote(_, candidates)) if upper => match candidates {
        Some(query) if narrow => query.box_clone(),
        _ => Box::new(AllQuery),
      },
      Self::Leaf(Leaf::Tag(_, query)) if upper => query.box_clone(),
      Self::Leaf(Leaf::Text(_)) if upper => Box::new(AllQuery),
      Self::Leaf(_) => Box::new(EmptyQuery),
    })
  }

  fn is_positive(&self) -> bool {
    match self {
      Self::And(children) | Self::Or(children) => children.iter().all(Self::is_positive),
      Self::Not(_) => false,
      Self::Leaf(_) => true,
    }
  }

  fn weights<'a>(
    &'a self,
    searcher: &Searcher,
    ranked: bool,
    now: u64,
    texts: Option<&'a LeafTruth>,
  ) -> Result<Tree<Weighted<'a>>> {
    let weight = |query: &dyn Query, score| {
      let mode = if score {
        EnableScoring::enabled_from_searcher(searcher)
      } else {
        EnableScoring::disabled_from_searcher(searcher)
      };
      read(query.weight(mode))
    };
    let children = |nodes: &'a [Self]| -> Result<Vec<_>> {
      nodes
        .iter()
        .map(|child| child.weights(searcher, ranked, now, texts))
        .collect()
    };
    Ok(match self {
      Self::And(nodes) => Tree::And(children(nodes)?),
      Self::Or(nodes) => Tree::Or(children(nodes)?),
      Self::Not(child) => Tree::Not(Box::new(child.weights(searcher, ranked, now, texts)?)),
      Self::Leaf(leaf) => Tree::Leaf(match leaf {
        Leaf::Index(query) => Weighted::Index(weight(query.as_ref(), false)?),
        Leaf::RelativeDate(date) => Weighted::Index(weight(date.query(now)?.as_ref(), false)?),
        Leaf::Word(terms) => Weighted::Word(
          terms
            .iter()
            .map(|(query, boost)| Ok((weight(query.as_ref(), ranked)?, *boost)))
            .collect::<Result<Vec<_>>>()?,
        ),
        Leaf::Quote(value, _) => Weighted::Quote(value),
        Leaf::Tag(value, _) => Weighted::Tag(value),
        Leaf::Text(id) => Weighted::Text(texts.and_then(|texts| texts.get(id))),
      }),
    })
  }
}

impl<'a> Tree<Weighted<'a>> {
  fn for_segment(&self, segment: &SegmentReader) -> Result<Tree<Matcher<'a>>> {
    let children = |nodes: &[Self]| -> Result<Vec<_>> {
      nodes
        .iter()
        .map(|child| child.for_segment(segment))
        .collect()
    };
    let scorer = |weight: &dyn Weight| read(weight.scorer(segment, 1.0));
    Ok(match self {
      Self::And(nodes) => Tree::And(children(nodes)?),
      Self::Or(nodes) => Tree::Or(children(nodes)?),
      Self::Not(child) => Tree::Not(Box::new(child.for_segment(segment)?)),
      Self::Leaf(leaf) => Tree::Leaf(match leaf {
        Weighted::Index(weight) => Matcher::Index(scorer(weight.as_ref())?),
        Weighted::Word(weights) => Matcher::Word(
          weights
            .iter()
            .map(|(weight, boost)| Ok((scorer(weight.as_ref())?, *boost)))
            .collect::<Result<Vec<_>>>()?,
        ),
        Weighted::Quote(value) => Matcher::Quote(value),
        Weighted::Tag(value) => Matcher::Tag(value),
        Weighted::Text(matched) => Matcher::Text(*matched),
      }),
    })
  }
}

impl Tree<Matcher<'_>> {
  // Only positive, non-raw trees can drive iteration with the same
  // posting cursors used for scoring.
  fn seek(&mut self, target: DocId) -> DocId {
    match self {
      Self::And(children) => {
        let mut target = target;
        'intersection: loop {
          for child in children.iter_mut() {
            let next = child.seek(target);
            if next == TERMINATED {
              return TERMINATED;
            }
            if next > target {
              target = next;
              continue 'intersection;
            }
          }
          return target;
        }
      }
      Self::Or(children) => children
        .iter_mut()
        .map(|child| child.seek(target))
        .min()
        .unwrap_or(TERMINATED),
      Self::Leaf(Matcher::Word(variants)) => variants
        .iter_mut()
        .map(|(scorer, _)| seek(scorer.as_mut(), target))
        .min()
        .unwrap_or(TERMINATED),
      Self::Leaf(Matcher::Index(scorer)) => seek(scorer.as_mut(), target),
      _ => unreachable!("raw and negated trees require a separate candidate query"),
    }
  }

  /// An upper bound of `score` for any stored event: a raw leaf counts as
  /// matching when that helps the node, and as not matching under NOT.
  /// Every score is non-negative, and rounded addition is monotone, so
  /// adding a raw leaf's best case or an extra OR branch cannot lower the
  /// sum. The bound is exact for trees without raw leaves.
  fn score_bound(&mut self, doc: DocId, positive: bool) -> Option<f32> {
    let is_and = matches!(self, Self::And(_));
    match self {
      Self::Not(child) => child.score_bound(doc, !positive),
      Self::And(children) | Self::Or(children) => {
        if is_and == positive {
          children.iter_mut().try_fold(0.0, |sum, child| {
            Some(sum + child.score_bound(doc, positive)?)
          })
        } else {
          children
            .iter_mut()
            .filter_map(|child| child.score_bound(doc, positive))
            .reduce(|a, b| a + b)
        }
      }
      Self::Leaf(Matcher::Quote(_)) => Some(if positive { 1.0 } else { 0.0 }),
      Self::Leaf(Matcher::Tag(_)) => Some(0.0),
      Self::Leaf(Matcher::Text(_)) => Some(if positive { 1.0 } else { 0.0 }),
      Self::Leaf(_) => self.score(doc, None, positive),
    }
  }

  fn score(&mut self, doc: DocId, event: Option<&Event>, positive: bool) -> Option<f32> {
    let is_and = matches!(self, Self::And(_));
    match self {
      Self::Not(child) => child.score(doc, event, !positive),
      Self::And(children) | Self::Or(children) => {
        if is_and == positive {
          children.iter_mut().try_fold(0.0, |sum, child| {
            Some(sum + child.score(doc, event, positive)?)
          })
        } else {
          children
            .iter_mut()
            .filter_map(|child| child.score(doc, event, positive))
            .reduce(|a, b| a + b)
        }
      }
      Self::Leaf(leaf) => {
        let score = match leaf {
          Matcher::Index(scorer) => matches_doc(scorer.as_mut(), doc).then_some(0.0),
          Matcher::Word(variants) => variants
            .iter_mut()
            .filter_map(|(scorer, boost)| {
              matches_doc(scorer.as_mut(), doc).then(|| scorer.score() * *boost)
            })
            .reduce(f32::max),
          Matcher::Quote(folded) => event
            .is_some_and(|e| quote_matches(e.content.expose(), folded))
            .then_some(1.0),
          Matcher::Tag(value) => event
            .is_some_and(|e| e.tag_values("t").any(|tag| tag == *value))
            .then_some(0.0),
          Matcher::Text(matched) => event
            .is_some_and(|e| matched.is_some_and(|ids| ids.contains(&e.id)))
            .then_some(0.0),
        };
        if positive {
          score
        } else {
          score.is_none().then_some(0.0)
        }
      }
    }
  }
}

fn seek(scorer: &mut dyn Scorer, doc: DocId) -> DocId {
  let current = scorer.doc();
  if current >= doc {
    current
  } else if current + 1 == doc {
    scorer.advance()
  } else {
    scorer.seek(doc)
  }
}

fn matches_doc(scorer: &mut dyn Scorer, doc: DocId) -> bool {
  seek(scorer, doc) == doc
}

#[derive(Clone, Copy)]
struct CompileOptions {
  ranking: Ranking,
  keep_relative_dates: bool,
  quote_candidates: bool,
  /// Compile word and quote leaves to percolated [`Leaf::Text`].
  text_leaves: bool,
}

fn compile(
  fields: &Fields,
  expr: &Expr,
  context: &QueryContext<'_>,
  size: &mut CompileFootprint,
  options: CompileOptions,
) -> Result<Option<Tree<Leaf>>> {
  let CompileOptions {
    ranking,
    keep_relative_dates,
    quote_candidates: narrow_quotes,
    text_leaves,
  } = options;
  size.nodes += 1;
  Ok(Some(match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      let mut nodes = Vec::new();
      for child in children {
        nodes.extend(compile(fields, child, context, size, options)?);
      }
      match nodes.len() {
        0 => return Ok(None),
        1 => return Ok(nodes.pop()),
        _ if matches!(expr.kind, ExprKind::And { .. }) => Tree::And(nodes),
        _ => Tree::Or(nodes),
      }
    }
    ExprKind::Not { child } => {
      // `Tree::bound` never narrows below a NOT, so quotes there derive no
      // terms: they would only take the query's quote-term budget and
      // retained bytes from positive quotes.
      let options = CompileOptions {
        quote_candidates: false,
        ..options
      };
      let Some(node) = compile(fields, child, context, size, options)? else {
        return Ok(None);
      };
      Tree::Not(Box::new(node))
    }
    ExprKind::Predicate { predicate } => {
      if predicate.ignored() {
        return Ok(None);
      }
      let mut leaves = 1;
      let indexed = |term| Leaf::Index(term_query(term, false));
      let node = match predicate {
        Predicate::Word(value) | Predicate::Quote(value) if text_leaves => {
          size.literals += value.len();
          Leaf::Text(argus_os::leaf_id(value))
        }
        Predicate::Word(value) => {
          let (terms, count, bytes) = word(fields, value, expr.span, ranking)?;
          leaves = count;
          size.literals += bytes;
          Leaf::Word(terms)
        }
        Predicate::Quote(value) => {
          let folded = fold_quote(value);
          size.literals += folded.len();
          let candidates = narrow_quotes
            .then(|| quote_candidates(fields, value, size))
            .flatten();
          Leaf::Quote(folded, candidates)
        }
        Predicate::From(author) => {
          let key = match author {
            Author::Pubkey(key) => key,
            Author::Nip05(id) => context.keys.get(id).ok_or(Failure::INVALID)?,
          };
          indexed(Term::from_field_bytes(fields.pubkey, key.as_bytes()))
        }
        Predicate::Mention(reference) => indexed(Term::from_field_text(
          fields.mention,
          &reference.index_key(),
        )),
        Predicate::Reply(reference) => indexed(Term::from_field_text(
          fields.reply_to,
          &reference.index_key(),
        )),
        Predicate::Kind(kind) => indexed(Term::from_field_u64(fields.kind, u64::from(*kind))),
        Predicate::Tag(value) => {
          leaves = 2;
          size.literals += value.len();
          Leaf::Tag(
            value.clone(),
            term_query(fields.tag_term('t', value).ok_or(Failure::INVALID)?, false),
          )
        }
        Predicate::Since(date) | Predicate::Until(date) => {
          let constraint = DateConstraint {
            date: *date,
            since: matches!(predicate, Predicate::Since(_)),
            field: fields.created_at,
            span: expr.span,
          };
          let fixed = constraint.query(context.now)?;
          if keep_relative_dates && !matches!(date, RelativeDate::Iso { .. }) {
            size.has_relative_date = true;
            Leaf::RelativeDate(constraint)
          } else {
            Leaf::Index(fixed)
          }
        }
        Predicate::Has(media) => indexed(Term::from_field_text(fields.has, media.as_str())),
        Predicate::Site(host) => indexed(Term::from_field_text(fields.site, host)),
        _ => unreachable!("ignored predicates were removed"),
      };
      size.leaves += leaves;
      if size.leaves > MAX_LEAVES {
        return Err(
          Failure::new(
            422,
            "too_many_compiled_terms",
            "invalid: compiled term limit",
          )
          .at(expr.span),
        );
      }
      Tree::Leaf(node)
    }
  }))
}

type Variants = Vec<(IndexQuery, f32)>;

/// The most terms one quote adds to the candidate query, and the most all
/// quotes of a query add together. Any subset of the required terms is
/// still a sound bound, so a quote keeps its most selective terms and a
/// quote past the query cap keeps fewer or none. These terms are not
/// leaves: MAX_LEAVES counts what a query asks for, and these are derived.
const MAX_QUOTE_TERMS: usize = 16;
const MAX_QUERY_QUOTE_TERMS: usize = 64;

/// Retained bytes per copy of a quote candidate term, beyond its text
/// (charged as a literal). A copy is a boxed TermQuery (a Term's Vec and
/// its heap block, the record option, the Box allocation) plus its
/// (Occur, Box<dyn Query>) slot in the intersection, with allocator size
/// classes and Vec growth: about 100 bytes, rounded up. The leaf and the
/// candidate query each hold a copy.
const QUOTE_TERM_BYTES: usize = 128;

/// A query every document that the quote `value` matches also matches.
/// See `argus_text::quote_terms` for why each term is required. text_cjk
/// is only filled for content with a CJK character after normalization; a
/// required CJK gram is itself such a character in that content, so the
/// field is filled wherever the gram is required.
///
/// The grams of a CJK run have consecutive positions, but the query ANDs
/// them instead of using a phrase, so it ignores their order and spacing:
/// Tantivy's phrase scorer asserts that it is never asked for an earlier
/// document, which an exclusion set does. A document with all the bigrams
/// of a quote apart or out of order is rare, and verification drops it.
///
/// The index gives no document frequencies at compile time, so terms are
/// ranked by a fixed heuristic: words and grams with a kanji, hangul or
/// other non-kana character first, then kana-only grams (kana are few
/// and common); within each, longer first, by characters.
fn quote_candidates(
  fields: &Fields,
  value: &str,
  size: &mut CompileFootprint,
) -> Option<IndexQuery> {
  let terms = quote_terms(value);
  let kana_only = |text: &str| {
    text
      .chars()
      .all(|c| matches!(c, '\u{3041}'..='\u{309f}' | '\u{30fc}'))
  };
  let mut chosen: Vec<(Field, String)> = terms
    .cjk
    .into_iter()
    .flatten()
    .map(|text| (fields.text_cjk, text))
    .chain(terms.words.into_iter().map(|text| (fields.text_std, text)))
    .collect();
  if chosen.is_empty() {
    // Symbols are frequent; use them only when nothing else is required.
    chosen = terms
      .symbols
      .into_iter()
      .map(|text| (fields.text_std, text))
      .collect();
  }
  // Tantivy drops longer tokens at indexing time.
  chosen.retain(|(_, text)| text.len() <= tantivy::tokenizer::MAX_TOKEN_LEN);
  chosen.sort_unstable_by_key(|(field, text)| {
    (
      kana_only(text),
      std::cmp::Reverse(text.chars().count()),
      text.clone(),
      *field == fields.text_std,
    )
  });
  chosen.dedup();
  let room = MAX_QUERY_QUOTE_TERMS - size.quote_terms;
  chosen.truncate(MAX_QUOTE_TERMS.min(room));
  size.quote_terms += chosen.len();
  // The leaf and the candidate query each keep the terms.
  size.literals += 2 * chosen.iter().map(|(_, text)| text.len()).sum::<usize>();
  (!chosen.is_empty()).then(|| {
    intersection(
      chosen
        .into_iter()
        .map(|(field, text)| term_query(Term::from_field_text(field, &text), false))
        .collect(),
    )
  })
}

fn word(
  fields: &Fields,
  value: &str,
  span: Span,
  ranking: Ranking,
) -> Result<(Variants, usize, usize)> {
  let normalized = normalize(value);
  if matches!(normalized.as_str(), "nip50" | "nip-50") {
    let term = |text| Term::from_field_text(fields.text_std, text);
    return Ok((
      vec![
        (term_query(term("nip50"), true), 1.0),
        (
          Box::new(PhraseQuery::new(vec![term("nip"), term("-"), term("50")])),
          1.0,
        ),
        (
          Box::new(PhraseQuery::new(vec![term("nip"), term("50")])),
          1.0,
        ),
      ],
      6,
      18,
    ));
  }
  let mut variants = Vec::new();
  let mut count = 0;
  let mut bytes = 0;
  if contains_cjk(&normalized) {
    let mut ja = JapaneseTokenizer::new().map_err(|_| Failure::UNAVAILABLE)?;
    let primary = tokens(ja.token_stream(value), fields.text_ja);
    let cjk = if ranking.cjk {
      tokens(CjkQueryTokenizer.token_stream(value), fields.text_cjk)
    } else {
      Vec::new()
    };
    count += primary.len() + cjk.len();
    bytes += primary
      .iter()
      .chain(&cjk)
      .map(|(_, term)| term.serialized_value_bytes().len())
      .sum::<usize>();
    if !primary.is_empty() {
      variants.push((
        intersection(
          primary
            .into_iter()
            .map(|(_, term)| term_query(term, true))
            .collect(),
        ),
        1.0,
      ));
    }
    if !cjk.is_empty() {
      let query = if cjk.len() == 1 {
        term_query(cjk[0].1.clone(), true)
      } else {
        Box::new(PhraseQuery::new_with_offset(cjk))
      };
      variants.push((query, 0.25));
    }
  } else {
    let ordinary = tokens(StandardTokenizer.token_stream(value), fields.text_std);
    count += ordinary.len();
    bytes += ordinary
      .iter()
      .map(|(_, term)| term.serialized_value_bytes().len())
      .sum::<usize>();
    if !ordinary.is_empty() {
      variants.push((
        intersection(
          ordinary
            .into_iter()
            .map(|(_, term)| term_query(term, true))
            .collect(),
        ),
        1.0,
      ));
    }
  }
  if variants.is_empty() {
    return Err(Failure::new(400, "empty_analysis", "invalid: query term has no tokens").at(span));
  }
  Ok((variants, count, bytes))
}

fn tokens(mut stream: impl TokenStream, field: Field) -> Vec<(usize, Term)> {
  let mut output = Vec::new();
  while stream.advance() {
    let token = stream.token();
    output.push((token.position, Term::from_field_text(field, &token.text)));
  }
  output
}

pub(crate) fn term_query(term: Term, scored: bool) -> IndexQuery {
  let option = if scored {
    IndexRecordOption::WithFreqs
  } else {
    IndexRecordOption::Basic
  };
  Box::new(TermQuery::new(term, option))
}

fn intersection(mut queries: Vec<IndexQuery>) -> IndexQuery {
  if queries.len() == 1 {
    return queries.pop().unwrap();
  }
  Box::new(BooleanQuery::intersection(queries))
}

fn union(mut queries: Vec<IndexQuery>) -> IndexQuery {
  match queries.len() {
    0 => Box::new(EmptyQuery),
    1 => queries.pop().unwrap(),
    _ => Box::new(BooleanQuery::union(queries)),
  }
}

pub(crate) fn date_range(field: Field, since: Option<u64>, until: Option<u64>) -> IndexQuery {
  match (since, until) {
    (None, None) => Box::new(AllQuery),
    (Some(start), Some(end)) if start > end => Box::new(EmptyQuery),
    _ => {
      let edge = |value: Option<u64>| {
        value.map_or(Bound::Unbounded, |t| {
          Bound::Included(Term::from_field_u64(field, t))
        })
      };
      Box::new(RangeQuery::new(edge(since), edge(until)))
    }
  }
}

fn filter_candidates(fields: &Fields, filter: &Filter) -> IndexQuery {
  let mut parts = vec![date_range(fields.created_at, filter.since, filter.until)];
  let alternatives = |terms: Vec<Term>| {
    if terms.is_empty() {
      Box::new(EmptyQuery) as IndexQuery
    } else {
      Box::new(BooleanQuery::new_multiterms_query(terms))
    }
  };
  if let Some(ids) = &filter.ids {
    parts.push(alternatives(
      ids
        .iter()
        .map(|id| Term::from_field_bytes(fields.id, id.as_bytes()))
        .collect(),
    ));
  }
  if let Some(authors) = &filter.authors {
    parts.push(alternatives(
      authors
        .iter()
        .map(|key| Term::from_field_bytes(fields.pubkey, key.as_bytes()))
        .collect(),
    ));
  }
  if let Some(kinds) = &filter.kinds {
    parts.push(alternatives(
      kinds
        .iter()
        .map(|kind| Term::from_field_u64(fields.kind, u64::from(*kind)))
        .collect(),
    ));
  }
  for (name, values) in filter.tags() {
    let name = char::from(name.as_bytes()[0]);
    parts.push(alternatives(
      values
        .iter()
        .filter_map(|value| fields.tag_term(name, value))
        .collect(),
    ));
  }
  intersection(parts)
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeSet, time::Duration};

  use super::*;
  use crate::test_fixture::{event, searcher};

  #[test]
  fn limits_compiler_meter_detects_live_entry() {
    let metrics = Metrics::new().unwrap();
    let fields = Fields::default();
    let keys = Keys::new();
    let context = QueryContext {
      now: 0,
      keys: &keys,
    };
    {
      let _work = QueryWorkScope::enter(&metrics, QueryPath::Live);
      CompiledQuery::new(
        &fields,
        &argus_query::parse("sample").unwrap(),
        Filter::default(),
        &context,
      )
      .unwrap();
    }
    assert_eq!(
      metrics
        .query_compiler_calls
        .with_label_values(&["live"])
        .get(),
      1
    );
    assert_eq!(
      metrics
        .query_compiler_calls
        .with_label_values(&["registration"])
        .get(),
      0
    );
    assert!(metrics.live_stages.with_label_values(&["compile"]).get() > 0.0);
  }

  #[test]
  fn subscription_relative_dates_follow_the_match_clock() {
    let fields = Fields::default();
    let day = RelativeDate::Iso {
      year: 2026,
      month: 12,
      day: 5,
    };
    let (start, end) = day.bounds(0).unwrap();
    let event = event("sample raw", 1, start as u64, &[]);
    let searcher = searcher(&fields, std::slice::from_ref(&event));
    let keys = Keys::new();
    let context = QueryContext {
      now: end as u64,
      keys: &keys,
    };
    for text in ["sample since:今日", "\"sample raw\" -until:昨日"] {
      let query = argus_query::parse(text).unwrap();
      let compiled =
        CompiledQuery::subscription(&fields, &query, Filter::default(), &context).unwrap();
      for (now, expected) in [(end as u64, true), (end as u64 + 1, false)] {
        let mut budget = Budget::new(Instant::now() + Duration::from_secs(5));
        assert_eq!(
          compiled
            .live_match_at(
              &searcher,
              DocAddress::new(0, 0),
              &event,
              10,
              now,
              None,
              &mut budget
            )
            .unwrap(),
          expected,
          "{text}, {now}"
        );
      }
    }
  }

  /// Word and quote leaves of a percolated subscription take their truth from the percolator;
  /// NOT, OR, attributes, dates and the wire filter are evaluated as in the tantivy path.
  #[test]
  fn percolated_leaves_feed_the_tree() {
    let fields = Fields::default();
    let cat = event("猫 だけ", 1, 100, &[&["t", "x"]]);
    let both = event("猫 と 犬", 1, 100, &[]);
    let other_kind = event("猫 kind 42", 42, 100, &[]);
    let events = [cat.clone(), both.clone(), other_kind.clone()];
    let searcher = searcher(&fields, &events);
    let keys = Keys::new();
    let context = QueryContext {
      now: 200,
      keys: &keys,
    };
    // The percolator says: 猫 matches all three, "犬" matches `both`, "missing" nothing.
    let truth: LeafTruth = [
      (
        argus_os::leaf_id("猫"),
        HashSet::from([cat.id, both.id, other_kind.id]),
      ),
      (argus_os::leaf_id("犬"), HashSet::from([both.id])),
    ]
    .into_iter()
    .collect();
    let matches = |query: &str, wire: Filter, texts: Option<&LeafTruth>| {
      let query = argus_query::parse(query).unwrap();
      let compiled =
        CompiledQuery::percolated_subscription(&fields, &query, wire, &context).unwrap();
      assert!(compiled.percolated);
      (0..events.len())
        .filter(|&doc| {
          let mut budget = Budget::new(Instant::now() + Duration::from_secs(5));
          let matched = compiled
            .live_match_at(
              &searcher,
              DocAddress::new(0, doc as u32),
              &events[doc],
              1 << 30,
              200,
              texts,
              &mut budget,
            )
            .unwrap();
          // Percolated text reads no raw content.
          assert_eq!(budget.raw_bytes, 0);
          matched
        })
        .map(|doc| events[doc].id)
        .collect::<BTreeSet<_>>()
    };
    let ids = |events: &[&Event]| events.iter().map(|e| e.id).collect::<BTreeSet<_>>();
    let all = Filter::default();
    assert_eq!(
      matches("猫", all.clone(), Some(&truth)),
      ids(&[&cat, &both, &other_kind])
    );
    assert_eq!(
      matches("猫 -犬 kind:1", all.clone(), Some(&truth)),
      ids(&[&cat])
    );
    assert_eq!(
      matches("\"犬\" OR kind:42", all.clone(), Some(&truth)),
      ids(&[&both, &other_kind])
    );
    assert_eq!(
      matches("missing OR 犬", all.clone(), Some(&truth)),
      ids(&[&both])
    );
    assert_eq!(
      matches("猫 since:2026-12-05", all.clone(), Some(&truth)),
      ids(&[])
    );
    let mut kinds = Filter::default();
    kinds.kinds = Some(vec![42]);
    assert_eq!(matches("猫", kinds, Some(&truth)), ids(&[&other_kind]));
    // Without the percolate result nothing matches (the step fails instead, see live.rs).
    assert_eq!(matches("猫", all, None), ids(&[]));
  }

  fn result(
    searcher: &Searcher,
    query: &str,
    filter: Filter,
    now: u64,
    limit: usize,
  ) -> Result<Vec<Hit>> {
    let fields = Fields::default();
    let query = argus_query::parse(query)?;
    let context = QueryContext {
      now,
      keys: &Keys::new(),
    };
    CompiledQuery::new(&fields, &query, filter, &context)?.search(
      &fields,
      searcher,
      &context,
      limit,
      true,
      &mut Budget::new(Instant::now() + Duration::from_secs(5)),
    )
  }

  fn assert_ids(searcher: &Searcher, query: &str, expected: &[&Event]) {
    let hits = result(searcher, query, Filter::default(), 100, 200).unwrap();
    assert_eq!(
      hits
        .into_iter()
        .map(|hit| hit.admission.id)
        .collect::<BTreeSet<_>>(),
      expected.iter().map(|event| event.id).collect(),
      "{query}"
    );
  }

  #[test]
  fn shared_postings_preserve_scores_and_ties() {
    let fields = Fields::default();
    let variants = [
      "東京 成田",
      "東京",
      "NIP-50",
      "NIP 50",
      "NIP foo",
      "東 京",
      "nIp50",
    ];
    let events: Vec<_> = (0..600)
      .map(|i| event(variants[i % variants.len()], 1, 100 + i as u64, &[]))
      .collect();
    let root = tempfile::tempdir().unwrap();
    let snapshot =
      crate::test_fixture::published(&fields, root.path(), 1, events.into_iter().zip(1..));
    let context = QueryContext {
      now: 100,
      keys: &Keys::new(),
    };
    for query in [
      "東京",
      "kind:1",
      "kind:1 東京",
      "NIP-50 OR 東京",
      "NIP NIP",
      "NIP 成田 OR 東京",
    ] {
      let parsed = argus_query::parse(query).unwrap();
      let mut compiled = CompiledQuery::new(&fields, &parsed, Filter::default(), &context).unwrap();
      assert!(compiled.shared_scorers);
      let run = |compiled: &CompiledQuery| {
        compiled
          .search(
            &fields,
            &snapshot.searcher,
            &context,
            20,
            true,
            &mut Budget::new(Instant::now() + Duration::from_secs(5)),
          )
          .unwrap()
      };
      let shared = run(&compiled);
      compiled.shared_scorers = false;
      assert_eq!(shared, run(&compiled), "{query}");
      if query == "kind:1" {
        let mut ids: Vec<_> = (0..600)
          .map(|i| event(variants[i % variants.len()], 1, 100 + i as u64, &[]).id)
          .collect();
        ids.sort_unstable();
        assert_eq!(
          shared
            .iter()
            .map(|hit| hit.admission.id)
            .collect::<Vec<_>>(),
          ids[..20]
        );
      }
    }
  }

  #[test]
  fn alias_exact_sets_and_independent_token_conjunction() {
    let fields = Fields::default();
    let events: Vec<_> = ["nip50", "NIP-50", "NIP 50", "NIP foo 50", "nip500"]
      .into_iter()
      .map(|text| event(text, 1, 100, &[]))
      .collect();
    let searcher = searcher(&fields, &events);
    let [a, b, c, d, _] = events.as_slice() else {
      unreachable!()
    };
    assert_ids(&searcher, "nip50", &[a, b, c]);
    assert_ids(&searcher, "NIP-50", &[a, b, c]);
    assert_ids(&searcher, "NIP 50", &[b, c, d]);
    assert_ids(&searcher, "\"NIP-50\"", &[b]);
  }

  #[test]
  fn unicode_analysis_and_cjk_boundaries_use_existing_tokenizers() {
    let fields = Fields::default();
    let events: Vec<_> = [
      "ＲＵＳＴ 勉強 ⚡ 🍣",
      "rust ベンキョウ 🤷🏾‍♀️",
      "Rust 勉 と 強",
      "(´・ω・`)",
      "サーバー",
      "色 🐈‍⬛",
    ]
    .into_iter()
    .map(|text| event(text, 1, 100, &[]))
    .collect();
    let searcher = searcher(&fields, &events);
    let [study, person, _, face, server, cat] = events.as_slice() else {
      unreachable!()
    };
    assert_ids(&searcher, "Rust 勉強", &[study]);
    assert_ids(&searcher, "⚡ 🍣", &[study]);
    assert_ids(&searcher, "🤷🏾‍♀️", &[person]);
    assert_ids(&searcher, "🐈‍⬛", &[cat]);
    assert_ids(&searcher, "(´・ω・`)", &[face]);
    assert_ids(&searcher, "ｻｰﾊﾞｰ", &[server]);
    assert_ids(&searcher, "強", &[study, &events[2]]);
  }

  #[test]
  fn raw_or_negation_and_limit_apply_to_verified_candidates() {
    let fields = Fields::default();
    let events: Vec<_> = [
      "雪が降った Rust",
      "雪が降る rust",
      "雪ガ降った",
      "Rustacean",
      "Rust other",
    ]
    .into_iter()
    .map(|text| event(text, 1, 100, &[]))
    .collect();
    let searcher = searcher(&fields, &events);
    for (input, literal) in [("\"雪が降\"", "雪が降"), ("\"Rust\"", "Rust")] {
      let oracle: Vec<_> = events
        .iter()
        .filter(|e| argus_text::quote_matches(e.content.expose(), &argus_text::fold_quote(literal)))
        .collect();
      assert_ids(&searcher, input, &oracle);
    }
    assert_ids(
      &searcher,
      "rust -\"雪が降\" OR \"Rustacean\"",
      &[&events[3], &events[4]],
    );
    let context = QueryContext {
      now: 100,
      keys: &Keys::new(),
    };
    let query = argus_query::parse("\"missing\"").unwrap();
    let compiled = CompiledQuery::new(&fields, &query, Filter::default(), &context).unwrap();
    let mut budget = Budget::new(Instant::now() + Duration::from_secs(5));
    budget.max_candidates = 4;
    assert_eq!(
      compiled
        .search(&fields, &searcher, &context, 1, true, &mut budget)
        .err()
        .unwrap()
        .code,
      Failure::EXPENSIVE.code
    );
  }

  #[test]
  fn indexed_attributes_wire_ands_and_ignored_extensions() {
    let fields = Fields::default();
    let a = event(
      "猫 https://img.example.org/a.jpg",
      1,
      90,
      &[&["t", "猫 写真"], &["-"]],
    );
    let b = event(
      "猫 https://fakeexample.org/a",
      1,
      100,
      &[&["t", "猫 写真", "別"]],
    );
    let c = event(
      "犬",
      1111,
      100,
      &[
        &["T", "猫 写真"],
        &["t", "別", "猫 写真"],
        &["imeta", "url https://video.example.net/blob", "m video/mp4"],
      ],
    );
    let index = searcher(&fields, &[a.clone(), b.clone(), c.clone()]);
    for (q, expected) in [
      ("猫 OR domain:example.org", vec![&a, &b]),
      ("kind:1 site:EXAMPLE.ORG.", vec![&a]),
      ("kind:1 -site:example.org", vec![&b]),
      ("has:image OR has:video", vec![&a, &c]),
      ("has:url", vec![&a, &b, &c]),
      ("t:\"猫 写真\"", vec![&a, &b]),
      ("kind:1111 -t:\"猫 写真\"", vec![&c]),
    ] {
      assert_ids(&index, q, &expected);
    }
    assert_ids(
      &index,
      &format!("from:{}", a.pubkey.to_hex()),
      &[&a, &b, &c],
    );
    let mut filter = Filter::default();
    filter.since = Some(90);
    filter.until = Some(90);
    assert!(filter.set_tag('t', vec!["猫 写真".into()]));
    assert_eq!(
      result(&index, "kind:1", filter.clone(), 100, 20).unwrap()[0]
        .admission
        .id,
      a.id
    );
    filter.ids = Some(Vec::new());
    assert!(
      result(&index, "kind:1", filter, 100, 20)
        .unwrap()
        .is_empty()
    );
  }

  #[test]
  fn raw_tag_boundaries_and_liveness_precede_the_rank_limit() {
    let fields = Fields::default();
    for size in [255, 256, 257, 65_530, 65_531] {
      let value = "a".repeat(size);
      let live = event("rust", 1, 100, &[&["t", &value], &["expiration", "101"]]);
      let expired = event(
        "rust rust rust",
        1,
        100,
        &[&["t", &value], &["expiration", "100"]],
      );
      let wrong = event(
        "rust rust",
        1,
        100,
        &[&["T", &value], &["t", "other", &value]],
      );
      let index = searcher(&fields, &[live.clone(), expired, wrong]);
      let mut filter = Filter::default();
      assert!(filter.set_tag('t', vec![value]));
      let hits = result(&index, "rust", filter, 100, 1).unwrap();
      assert_eq!(hits.len(), 1);
      assert_eq!(hits[0].admission.id, live.id);
    }
  }

  #[test]
  fn reply_and_mentions_use_typed_thread_keys() {
    let fields = Fields::default();
    let id = EventId::from_bytes([9; 32]).to_hex();
    let alternate = EventId::from_bytes([8; 32]).to_hex();
    let a = event("root only", 1, 100, &[&["e", &id, "", "root"]]);
    let b = event("mention", 1, 100, &[&["e", &id, "", "mention"]]);
    let c = event(
      "nip22",
      1111,
      100,
      &[&["E", &id], &["e", &alternate], &["i", "Case:Sensitive"]],
    );
    let d = event(
      "channel",
      42,
      100,
      &[&["e", &id, "", "root"], &["e", &alternate, "", "reply"]],
    );
    let e = event(&id, 1, 100, &[]);
    let index = searcher(&fields, &[a.clone(), b.clone(), c.clone(), d.clone(), e]);
    assert_ids(&index, &format!("reply:{id}"), &[&a]);
    assert_ids(&index, &format!("to:e:{id}"), &[&b]);
    assert_ids(&index, &format!("reply:{alternate}"), &[&c, &d]);
    assert_ids(&index, "reply:i:Case:Sensitive", &[&c]);
    assert_ids(&index, "reply:i:case:sensitive", &[]);
  }

  #[test]
  fn scoring_ties_use_id_and_compiled_limit_counts_alias_expansion() {
    let fields = Fields::default();
    let a = event("x", 1, 1, &[]);
    let b = event("y", 1, 2, &[]);
    let index = searcher(&fields, &[a.clone(), b.clone()]);
    let hits = result(&index, "kind:1", Filter::default(), 100, 200).unwrap();
    assert_eq!(
      hits.iter().map(|hit| hit.admission.id).collect::<Vec<_>>(),
      {
        let mut expected = vec![a.id, b.id];
        expected.sort_unstable();
        expected
      }
    );
    assert!(
      result(
        &index,
        "nip50 ".repeat(21).trim(),
        Filter::default(),
        100,
        1
      )
      .is_ok()
    );
    assert_eq!(
      result(
        &index,
        "nip50 ".repeat(22).trim(),
        Filter::default(),
        100,
        1
      )
      .err()
      .unwrap()
      .code,
      "too_many_compiled_terms"
    );
  }
}
