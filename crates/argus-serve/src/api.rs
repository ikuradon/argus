use std::{sync::Arc, time::Instant};

use argus_nostr::Filter;
use argus_query::{GRAMMAR_VERSION, ParsedQuery};
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;

use crate::metrics::SearchTiming;
use crate::{
  Failure, Result, Server,
  cursor::{CURSOR_EXPIRED, Cursor, INVALID_CURSOR},
  resources::deadline,
  search::Budget,
  view::Generation,
};

pub(crate) const MAX_OUTPUT: usize = 16 * 1024 * 1024;
pub(crate) const MAX_BODY: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParseRequest {
  q: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchRequest {
  q: String,
  #[serde(default = "default_limit")]
  limit: usize,
  #[serde(default, deserialize_with = "deserialize_cursor")]
  cursor: Option<String>,
  /// The result order; the same values as the `sort:` key, which it must not contradict.
  #[serde(default, deserialize_with = "deserialize_sort")]
  sort: Option<SortParam>,
  /// The NIP-01 conditions besides `search` and `limit` (`{filter}` requests; empty for `{q}`).
  #[serde(skip)]
  wire: Filter,
}

/// `{filter, cursor?}`: a NIP-01 filter with `search` (v3 §5). `search` is the query, `limit` the
/// page size; the other conditions narrow the results like in a REQ. Pages follow `next_cursor`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterRequest {
  filter: Filter,
  #[serde(default, deserialize_with = "deserialize_cursor")]
  cursor: Option<String>,
}

const SEARCH_REQUIRED: Failure =
  Failure::new(400, "search_required", "invalid: the filter needs search");

impl SearchRequest {
  /// Either body shape: `{q, limit?, cursor?, sort?}` or `{filter, cursor?}`.
  fn decode(bytes: &[u8]) -> Result<Self> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| Failure::INVALID)?;
    if value.get("filter").is_none() {
      return serde_json::from_value(value).map_err(|_| Failure::INVALID);
    }
    let FilterRequest { mut filter, cursor } =
      serde_json::from_value(value).map_err(|_| Failure::INVALID)?;
    let q = filter
      .search
      .take()
      .ok_or(SEARCH_REQUIRED)?
      .expose()
      .clone();
    let limit = filter.limit.take().unwrap_or_else(default_limit);
    if !crate::ws::wire_tags_valid(&filter)
      || crate::ws::wire_list_size(std::slice::from_ref(&filter)).is_none()
    {
      return Err(Failure::new(400, "filter_limit", "invalid: filter limit"));
    }
    Ok(Self {
      q,
      limit,
      cursor,
      sort: None,
      wire: filter,
    })
  }

  /// What a cursor is bound to: the canonical query, and the NIP-01 conditions when there are
  /// any (a `{q}` cursor stays bound to the query alone). Lists count as sets: their order and
  /// repeats do not matter.
  fn binding(&self, query: &ParsedQuery) -> String {
    let canonical = query.canonical().to_owned();
    if self.wire == Filter::default() {
      return canonical;
    }
    let wire = serde_json::to_string(&self.wire.normalized()).unwrap_or_default();
    format!("{canonical}\0{wire}")
  }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SortParam {
  Newest,
  Relevance,
  Top,
  Hot,
}

impl From<SortParam> for argus_query::Sort {
  fn from(param: SortParam) -> Self {
    match param {
      SortParam::Newest => Self::Newest,
      SortParam::Relevance => Self::Relevance,
      SortParam::Top => Self::Top,
      SortParam::Hot => Self::Hot,
    }
  }
}

fn deserialize_sort<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> std::result::Result<Option<SortParam>, D::Error> {
  SortParam::deserialize(de).map(Some)
}

const SORT_CONFLICT: Failure = Failure::new(400, "sort_conflict", "invalid: conflicting sort");

/// The order of the search: the `sort:` key and the body's `sort`, which must agree when both are
/// given. Newest first otherwise.
fn order(query: &ParsedQuery, param: Option<SortParam>) -> Result<argus_os::Sort> {
  let param = param.map(argus_query::Sort::from);
  if let (Some(key), Some(param)) = (query.sort, param)
    && key != param
  {
    return Err(SORT_CONFLICT);
  }
  crate::os::order(query, query.sort.or(param))
}

fn default_limit() -> usize {
  20
}

fn deserialize_cursor<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> std::result::Result<Option<String>, D::Error> {
  String::deserialize(de).map(Some)
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<u8>> {
  let request: ParseRequest = serde_json::from_slice(bytes).map_err(|_| Failure::INVALID)?;
  let mut parsed = argus_query::parse(&request.q)?;
  // The tree as it was written; the synonyms are named beside it.
  let ast = serde_json::json!(parsed.ast);
  parsed.expand_synonyms();
  let result = serde_json::json!({
      "grammar_version": GRAMMAR_VERSION,
      "ast": ast,
      "canonical": parsed.canonical(),
      "warnings": parsed.warnings,
      "unknown_operators": parsed.unknown_operators,
      "synonyms": parsed.synonyms,
  });
  serde_json::to_vec(&result).map_err(|_| Failure::INVALID)
}

/// `/api/aggregate`: `{q, bucket?, since?, until?}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AggregateRequest {
  q: String,
  /// `hour` or `day` (a JST day); by default hours for a range of up to 3 days, days beyond.
  #[serde(default, deserialize_with = "deserialize_bucket")]
  bucket: Option<BucketParam>,
  /// Unix seconds, inclusive; by default `until` minus 7 days plus one second.
  #[serde(default, deserialize_with = "deserialize_seconds")]
  since: Option<i64>,
  /// Unix seconds, inclusive; by default (and at most) now.
  #[serde(default, deserialize_with = "deserialize_seconds")]
  until: Option<i64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BucketParam {
  Hour,
  Day,
}

fn deserialize_bucket<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> std::result::Result<Option<BucketParam>, D::Error> {
  BucketParam::deserialize(de).map(Some)
}

fn deserialize_seconds<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> std::result::Result<Option<i64>, D::Error> {
  i64::deserialize(de).map(Some)
}

const AGGREGATE_RANGE: Failure = Failure::new(
  400,
  "aggregate_range",
  "invalid: the range is empty or longer than the bucket allows (14 days of hours, 400 days of days)",
);
/// `per_author:` thins the posts of an answer; counts are of every post.
const IGNORED_PER_AUTHOR: &str = "ignored_per_author";
const AGGREGATE_BUSY: Failure = Failure::new(503, "aggregate_busy", "error: counts busy");
/// The OpenSearch `timeout` of one aggregation; a timed-out one fails (never partial counts).
const AGGREGATE_TIMEOUT_MS: u64 = 2_000;
/// The default range: 7 days.
const AGGREGATE_DEFAULT_SPAN: i64 = 7 * 86_400;
/// Up to this range the default bucket is an hour.
const AGGREGATE_HOURS_UPTO: i64 = 3 * 86_400;

/// The checked range and bucket of a counts request at `now`.
fn aggregate_range(
  since: Option<i64>,
  until: Option<i64>,
  bucket: Option<BucketParam>,
  now: i64,
) -> Result<(i64, i64, argus_os::aggregate::Bucket)> {
  use argus_os::aggregate::Bucket;
  let until = until.unwrap_or(now).min(now);
  if until < 0 {
    return Err(AGGREGATE_RANGE);
  }
  let since = since.unwrap_or(until - AGGREGATE_DEFAULT_SPAN + 1);
  if since < 0 || since > until {
    return Err(AGGREGATE_RANGE);
  }
  let span = until - since + 1;
  let bucket = match bucket {
    Some(BucketParam::Hour) => Bucket::Hour,
    Some(BucketParam::Day) => Bucket::Day,
    None if span <= AGGREGATE_HOURS_UPTO => Bucket::Hour,
    None => Bucket::Day,
  };
  if span > bucket.max_span() {
    return Err(AGGREGATE_RANGE);
  }
  Ok((since, until, bucket))
}

/// `/api/aggregate`: post counts of a query over time and by kind (keyword mode only), under hard
/// limits: a bounded range and bucket count, at most [`crate::resources::AGGREGATES`] at once (one
/// per client address), an OpenSearch timeout and serve's deadline. Bounded to P, expired posts and
/// follow lists left out, like a search.
pub(crate) async fn aggregate(
  server: &Arc<Server>,
  bytes: &[u8],
  shape: &mut crate::heavy::Shape,
  ip: std::net::IpAddr,
) -> Result<Vec<u8>> {
  use argus_query::Mode;

  let request: AggregateRequest = serde_json::from_slice(bytes).map_err(|_| Failure::INVALID)?;
  let end = deadline();
  let mut query = argus_query::parse(&request.q)?;
  shape.add(&query);
  let keyword = |query: &ParsedQuery| {
    if crate::semantic::mode(query) != Mode::Keyword {
      return Err(crate::semantic::UNSUPPORTED_MODE);
    }
    Ok(())
  };
  keyword(&query)?;
  if query.similar.is_some() {
    return Err(crate::semantic::SIMILAR_UNSUPPORTED);
  }
  let _slot = server.limits.aggregate(ip).ok_or(AGGREGATE_BUSY)?;
  crate::feeds::expand(server, [&mut query], false, end).await?;
  keyword(&query)?;
  query.expand_synonyms();
  let keys: crate::search::Keys = tokio::time::timeout_at(
    end.into(),
    server.resolver.keys(query.nip05.iter().cloned()),
  )
  .await
  .map_err(|_| Failure::EXPENSIVE)??;
  let view = server.views.selected()?;
  let (now, bound) = (server.views.now(), view.max_seq);
  drop(view);
  let (since, until, bucket) = aggregate_range(
    request.since,
    request.until,
    request.bucket,
    i64::try_from(now).unwrap_or(i64::MAX),
  )?;
  server.views.require_operators([&query])?;
  server.bots.require([&query])?;
  let follows = server
    .follows
    .resolve(server, [&query], &keys, now, end)
    .await?;

  let context = argus_os::Context {
    now,
    keys: &keys,
    following: &follows.following,
    bots: &server.bots.bots,
    similar: None,
  };
  let translation = argus_os::translate(&query, &Filter::default(), &context, Some(bound))
    .map_err(|argus_os::TranslateError::Invalid { span }| match span {
      Some(span) => Failure::INVALID.at(span),
      None => Failure::INVALID,
    })?;
  crate::os::within(end, server.os.check_leaves(&translation.leaves)).await??;
  let body =
    argus_os::aggregate::aggregate_body(&translation, since, until, bucket, AGGREGATE_TIMEOUT_MS);
  // out of time is too expensive, as a timed-out aggregation is
  let counts = tokio::time::timeout_at(end.into(), server.os.aggregate(&body))
    .await
    .map_err(|_| Failure::EXPENSIVE)??;
  let mut warnings: Vec<&str> = query.warnings.clone();
  if query.per_author.is_some() {
    warnings.push(IGNORED_PER_AUTHOR);
  }
  if follows.unknown {
    warnings.push(crate::following::FOLLOWING_UNKNOWN);
  }
  serde_json::to_vec(&serde_json::json!({
    "grammar_version": GRAMMAR_VERSION,
    "bucket": bucket.as_str(),
    "since": since,
    "until": until,
    "times": counts.times,
    "kinds": counts.kinds,
    "other_kinds": counts.other_kinds,
    "warnings": warnings,
    "unknown_operators": query.unknown_operators,
    "synonyms": query.synonyms,
  }))
  .map_err(|_| Failure::UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TopicsRequest {
  /// `1h`, `6h`, `24h` (the default) or `7d`.
  #[serde(default)]
  range: Option<String>,
  /// Words answered: 1 to [`argus_os::topics::MAX_TOPICS`] (10 by default).
  #[serde(default)]
  size: Option<usize>,
}

/// The ranges of recent topics and their seconds.
const TOPIC_RANGES: [(&str, u64); 4] = [
  ("1h", 3_600),
  ("6h", 6 * 3_600),
  ("24h", 86_400),
  ("7d", 7 * 86_400),
];

/// `/api/topics` (add-ons D): the words that stand out in a random sample of the range
/// ([`argus_os::topics`]). Light by construction: a fixed range, a sample of 200 posts, at most
/// 20 words, an OpenSearch timeout and serve's deadline, the counts' concurrency slots
/// ([`crate::resources::AGGREGATES`], one per address), and one answer per range reused for a
/// minute.
pub(crate) async fn topics(
  server: &Arc<Server>,
  bytes: &[u8],
  ip: std::net::IpAddr,
) -> Result<Vec<u8>> {
  let request: TopicsRequest = serde_json::from_slice(bytes).map_err(|_| Failure::INVALID)?;
  let range = request.range.as_deref().unwrap_or("24h");
  let (range, seconds) = TOPIC_RANGES
    .iter()
    .find(|(name, _)| *name == range)
    .copied()
    .ok_or(TOPICS_RANGE)?;
  let size = request.size.unwrap_or(10);
  if !(1..=argus_os::topics::MAX_TOPICS).contains(&size) {
    return Err(TOPICS_RANGE);
  }
  let end = deadline();
  // a cached answer needs no slot: only a refresh asks OpenSearch
  let topics = match server.os.cached_topics(range) {
    Some(topics) => topics,
    None => {
      let _slot = server.limits.aggregate(ip).ok_or(AGGREGATE_BUSY)?;
      let view = server.views.selected()?;
      let (now, bound) = (server.views.now(), view.max_seq);
      drop(view);
      // the posts of bot authors are left out (before the list is loaded: unavailable)
      let bots = server.bots.current()?;
      tokio::time::timeout_at(
        end.into(),
        server.os.topics(range, now, || {
          argus_os::topics::topics_body(
            now,
            now.saturating_sub(seconds),
            bound,
            AGGREGATE_TIMEOUT_MS,
            &bots,
          )
        }),
      )
      .await
      .map_err(|_| Failure::EXPENSIVE)??
    }
  };
  serde_json::to_vec(&serde_json::json!({
    "range": range,
    "at": topics.at,
    "sampled": topics.sampled,
    "topics": &topics.topics[..size.min(topics.topics.len())],
  }))
  .map_err(|_| Failure::UNAVAILABLE)
}

const TOPICS_RANGE: Failure = Failure::new(
  400,
  "topics_range",
  "invalid: range is 1h, 6h, 24h or 7d and size 1 to 20",
);

pub(crate) struct SearchResponse {
  timing: SearchTiming,
  permit: OwnedSemaphorePermit,
  cursor_slot: Option<OwnedSemaphorePermit>,
  output_bytes: OwnedSemaphorePermit,
  prepared: Prepared,
  page: OsPage,
  end: Instant,
}

#[derive(Clone, Copy)]
enum SearchPageKind {
  First,
  Continuation,
}

impl SearchPageKind {
  fn from_cursor_slot(slot: &Option<OwnedSemaphorePermit>) -> Self {
    if slot.is_some() {
      Self::Continuation
    } else {
      Self::First
    }
  }

  fn workers(self, limits: &crate::resources::Limits) -> &crate::resources::Workers {
    match self {
      Self::First => &limits.queries,
      Self::Continuation => &limits.background_queries,
    }
  }

  fn reserve(self, server: &Server, prepared: &Prepared) -> Result<OwnedSemaphorePermit> {
    let limits = &server.limits;
    let bytes = match self {
      Self::First => &limits.http_first_output,
      Self::Continuation => &limits.http_cursor_output,
    };
    Arc::clone(bytes)
      .try_acquire_many_owned(prepared.size as u32)
      .map_err(|_| Failure::BUSY)
  }
}

impl SearchResponse {
  /// Send the page: its cursor must still be valid and none of its events expired. A page with an
  /// event that expired since it was prepared is prepared once more (without that event).
  pub async fn handoff<T>(
    self,
    server: &Arc<Server>,
    send: impl FnOnce(Vec<u8>, [Option<OwnedSemaphorePermit>; 3], SearchTiming) -> T,
  ) -> Result<T> {
    let mut response = self;
    let mut retries = 1;
    loop {
      let now = Instant::now();
      response.page.check_cursor(server, now)?;
      if response
        .prepared
        .expiration
        .is_none_or(|expires| expires > server.views.now())
      {
        let Self {
          mut timing,
          permit,
          cursor_slot,
          output_bytes,
          mut prepared,
          page,
          ..
        } = response;
        if let Some(token) = &mut prepared.footer.next {
          token.expires_ms = page
            .cursor_expiration
            .unwrap_or_else(|| server.cursor.expires(now));
        }
        prepared
          .bytes
          .extend_from_slice(&prepared.footer.encode(server)?);
        if prepared.bytes.len() != prepared.size {
          return Err(Failure::UNAVAILABLE);
        }
        page.finish(
          server,
          prepared
            .footer
            .next
            .as_ref()
            .is_some_and(|next| next.pit.is_some()),
        );
        timing.prepare += timing.write_started.elapsed();
        timing.write_started = Instant::now();
        return Ok(send(
          prepared.bytes,
          [Some(permit), Some(output_bytes), cursor_slot],
          timing,
        ));
      }
      let Self {
        mut timing,
        permit,
        cursor_slot,
        output_bytes,
        prepared,
        page,
        end,
      } = response;
      if retries == 0 || now >= end {
        return Err(Failure::UNAVAILABLE);
      }
      retries -= 1;
      timing.prepare += timing.write_started.elapsed();
      drop((output_bytes, prepared));
      let server = Arc::clone(server);
      let limits = Arc::clone(&server.limits);
      let page_kind = SearchPageKind::from_cursor_slot(&cursor_slot);
      response = page_kind
        .workers(&limits)
        .run(end, move |budget| {
          let started = Instant::now();
          timing.cpu_wait += started - now;
          let prepared = page.prepare(&server, budget)?;
          timing.prepare += started.elapsed();
          timing.write_started = Instant::now();
          let output_bytes = page_kind.reserve(&server, &prepared)?;
          Ok(Self {
            timing,
            permit,
            cursor_slot,
            output_bytes,
            prepared,
            page,
            end,
          })
        })
        .await?;
    }
  }
}

struct Prepared {
  bytes: Vec<u8>,
  /// The least expiry of the page's events.
  expiration: Option<u64>,
  footer: Footer,
  size: usize,
  /// The fetched hits ran out before the page was decided, and OpenSearch may have more.
  short: bool,
  /// Hits dropped (expired, or outside the NIP-01 conditions).
  dropped: usize,
}

pub(crate) async fn search(
  server: &Arc<Server>,
  bytes: &[u8],
  shape: &mut crate::heavy::Shape,
) -> Result<SearchResponse> {
  let request = SearchRequest::decode(bytes)?;
  if !(1..=100).contains(&request.limit) {
    return Err(Failure::INVALID);
  }
  let started = Instant::now();
  let end = deadline();
  let mut query = argus_query::parse(&request.q)?;
  shape.add(&query);
  if query.live.is_some() {
    return Err(Failure::new(
      422,
      "live_requires_websocket",
      "invalid: live requires WebSocket",
    ));
  }
  if query.offset.is_some() {
    // pages of the HTTP search follow `next_cursor`; `offset:` is for REQ (NIP-01 limit) pages
    return Err(Failure::new(
      422,
      "offset_requires_websocket",
      "unsupported: offset: over HTTP; page with next_cursor",
    ));
  }
  let feeds = {
    // the feeds are read within the capacity for searches
    let _permit = if query.feeds().is_empty() {
      None
    } else {
      Some(response_permit(server, end).await?)
    };
    crate::feeds::expand(server, [&mut query], request.sort.is_some(), end).await?
  };
  query.expand_synonyms();
  let sort = order(&query, request.sort)?;
  let newest = explicit_newest(&query, request.sort);
  os_search(server, request, query, &feeds, (sort, newest), started, end).await
}

/// A place among the searches that run at once.
async fn response_permit(server: &Server, end: Instant) -> Result<OwnedSemaphorePermit> {
  tokio::time::timeout_at(
    end.into(),
    Arc::clone(&server.limits.responses).acquire_owned(),
  )
  .await
  .map_err(|_| Failure::BUSY)?
  .map_err(|_| Failure::BUSY)
}

/// `sort:newest` (or the body's `sort: newest`) given explicitly: a semantic page is then ordered
/// by time instead of similarity (design §7.2).
fn explicit_newest(query: &ParsedQuery, param: Option<SortParam>) -> bool {
  query.sort == Some(argus_query::Sort::Newest) || param == Some(SortParam::Newest)
}

fn query_class(expr: &argus_query::Expr) -> &'static str {
  use argus_query::{ExprKind, Predicate};
  match &expr.kind {
    ExprKind::Predicate {
      predicate: Predicate::Word(word),
    } if argus_text::contains_cjk(word) => "cjk",
    ExprKind::Predicate {
      predicate: Predicate::Word(_),
    } => "plain",
    ExprKind::Predicate {
      predicate: Predicate::Quote(_),
    } => "literal",
    // a word with its synonyms
    ExprKind::Or { children } if children[0].span == expr.span => query_class(&children[0]),
    _ => "operator",
  }
}

struct Footer {
  next: Option<Cursor>,
  generation: Generation,
  warnings: Vec<&'static str>,
  unknown_operators: Vec<argus_query::UnknownOperator>,
  synonyms: Vec<argus_query::Synonyms>,
}

impl Footer {
  fn encode(&self, server: &Server) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct WireFooter<'a> {
      next_cursor: Option<String>,
      generation: &'a Generation,
      #[serde(skip_serializing_if = "<[_]>::is_empty")]
      warnings: &'a [&'static str],
      #[serde(skip_serializing_if = "<[_]>::is_empty")]
      unknown_operators: &'a [argus_query::UnknownOperator],
      #[serde(skip_serializing_if = "<[_]>::is_empty")]
      synonyms: &'a [argus_query::Synonyms],
    }
    let mut bytes = Vec::from(b"],".as_slice());
    let footer = serde_json::to_vec(&WireFooter {
      next_cursor: self
        .next
        .as_ref()
        .map(|page| server.cursor.encode(page))
        .transpose()?,
      generation: &self.generation,
      warnings: &self.warnings,
      unknown_operators: &self.unknown_operators,
      synonyms: &self.synonyms,
    })
    .map_err(|_| Failure::UNAVAILABLE)?;
    bytes.extend_from_slice(&footer[1..]);
    Ok(bytes)
  }
}

/// A page of OpenSearch hits in order, checked (expiry, NIP-01 conditions) when the response is
/// prepared.
struct OsPage {
  hits: Vec<argus_os::SearchHit>,
  /// OpenSearch has no hits after the last fetched one.
  exhausted: bool,
  limit: usize,
  relevance: bool,
  /// The key the request continued after (the cursor's), if any.
  after: Option<argus_os::SortKey>,
  query_hash: [u8; 32],
  /// The NIP-01 conditions every hit is checked against (empty for `{q}`).
  wire: Arc<Filter>,
  evaluated: u64,
  keys: Vec<(argus_query::Nip05, argus_nostr::Pubkey)>,
  /// P: `origin_seq <= bound`.
  bound: u64,
  /// A `following:` pubkey had no follow list (a warning in the footer).
  following_unknown: bool,
  /// A feed's `sort:` or the like was not followed (a warning in the footer).
  feed_modifiers_ignored: bool,
  /// Words that look like operators of unknown keys (warning `unknown_operator` in the footer).
  unknown_operators: Vec<argus_query::UnknownOperator>,
  /// Words that also found others.
  synonyms: Vec<argus_query::Synonyms>,
  /// The PIT of a relevance search and its reference in the cursor.
  pit: Option<(u64, argus_os::Pit)>,
  /// The first page's PIT until a next cursor keeps it.
  lease: Option<crate::os::PitLease>,
  cursor_expiration: Option<u64>,
  /// `per_author:`: the most posts of one author on the page.
  per_author: Option<u8>,
  /// The `knn` hits in `hits`, from this index on (semantic and hybrid, design §7.2).
  semantic: Option<SemanticPart>,
}

/// Where the `knn` hits of a page are.
#[derive(Clone, Copy)]
struct SemanticPart {
  /// The index in [`OsPage::hits`] of the first `knn` hit.
  from: usize,
  /// `knn` hits returned on earlier pages (skipped).
  before: usize,
  /// `mode:semantic` over HTTP: one page, no cursor.
  single: bool,
}

impl OsPage {
  fn prepare(&self, server: &Server, budget: &mut Budget) -> Result<Prepared> {
    let generation = server.views.selected()?.generation();
    let now = server.views.now();
    let mut bytes = Vec::from(b"{\"hits\":[".as_slice());
    // (prefix length, consumed before, least expiry before) of each accepted hit.
    let mut accepted: Vec<(usize, Option<usize>, Option<u64>)> = Vec::with_capacity(self.limit);
    let mut consumed = None;
    let mut min_expiry = None;
    let mut dropped = 0;
    let mut more = None;
    let mut authors = crate::search::PerAuthor::new(self.per_author);
    let bare_footer = self.footer(false, None, &generation)?.encode(server)?;
    for (i, hit) in self.hits.iter().enumerate() {
      budget.check()?;
      let Some(admission) = crate::os::admit(hit, &self.wire, now)? else {
        dropped += 1;
        consumed = Some(i);
        continue;
      };
      if !authors.admit(admission.author) {
        consumed = Some(i);
        continue;
      }
      if accepted.len() == self.limit {
        more = Some(true);
        break;
      }
      let delivery = &admission.event;
      budget.charge(delivery.json.len())?;
      let ranked = self.relevance || self.semantic.is_some_and(|part| i >= part.from);
      let score = hit
        .key
        .score
        .filter(|_| ranked)
        .map(|score| (score * 1_000_000.0).round() as i64);
      // `{"event":…,"score":…}`, the event serialized once.
      let mut hit_json = Vec::with_capacity(delivery.json.len() + 40);
      hit_json.extend_from_slice(b"{\"event\":");
      hit_json.extend_from_slice(delivery.json.as_bytes());
      hit_json.extend_from_slice(b",\"score\":");
      hit_json.extend_from_slice(
        score
          .map_or_else(|| "null".to_owned(), |score| score.to_string())
          .as_bytes(),
      );
      // the query spans of the text leaves it matched (add-ons D highlighting), when it has any
      if !hit.matched.is_empty() {
        hit_json.extend_from_slice(b",\"matched\":");
        hit_json
          .extend_from_slice(&serde_json::to_vec(&hit.matched).map_err(|_| Failure::UNAVAILABLE)?);
      }
      hit_json.push(b'}');
      if hit_json.len() + bare_footer.len() + 9 > MAX_OUTPUT {
        return Err(Failure::LARGE);
      }
      let comma = usize::from(!accepted.is_empty());
      if bytes.len() + comma + hit_json.len() + bare_footer.len() > MAX_OUTPUT {
        more = Some(true);
        break;
      }
      accepted.push((bytes.len(), consumed, min_expiry));
      if comma != 0 {
        bytes.push(b',');
      }
      bytes.extend_from_slice(&hit_json);
      if let Some(expiry) = delivery.expiration {
        min_expiry = Some(min_expiry.map_or(expiry, |least: u64| least.min(expiry)));
      }
      consumed = Some(i);
    }
    let short = more.is_none() && !self.exhausted;
    let mut more = more.unwrap_or(!self.exhausted);
    if more && accepted.is_empty() && consumed.is_none() {
      return Err(Failure::LARGE);
    }
    let (footer, size) = loop {
      let footer = self.footer(more, consumed, &generation)?;
      let estimated = footer.encode(server)?.len();
      let size = bytes.len() + estimated;
      if size <= MAX_OUTPUT {
        bytes.reserve(estimated);
        break (footer, size);
      }
      let (prefix, previous, previous_expiry) = accepted.pop().ok_or(Failure::LARGE)?;
      if accepted.is_empty() {
        return Err(Failure::LARGE);
      }
      bytes.truncate(prefix);
      consumed = previous;
      min_expiry = previous_expiry;
      more = true;
    };
    #[cfg(test)]
    if let Some(gate) = server.before_page_confirm.lock().unwrap().take() {
      gate.stop();
    }
    self.check_cursor(server, Instant::now())?;
    Ok(Prepared {
      bytes,
      expiration: min_expiry,
      footer,
      size,
      short,
      dropped,
    })
  }

  fn check_cursor(&self, server: &Server, now: Instant) -> Result<()> {
    if self
      .cursor_expiration
      .is_some_and(|expires| !server.cursor.valid(expires, now))
    {
      return Err(CURSOR_EXPIRED);
    }
    Ok(())
  }

  fn footer(&self, more: bool, consumed: Option<usize>, generation: &Generation) -> Result<Footer> {
    let generation = generation.clone();
    let single = self.semantic.is_some_and(|part| part.single);
    let next = if more && !single {
      let key = consumed
        .and_then(|i| self.hits.get(i))
        .map(|hit| hit.key)
        .or(self.after)
        .ok_or(INVALID_CURSOR)?;
      // In the semantic phase the cursor counts the `knn` hits returned so far.
      let semantic = match (self.semantic, consumed) {
        (Some(part), Some(i)) if i >= part.from => Some(part.before + i - part.from + 1),
        (Some(part), None) if part.from == 0 => Some(part.before),
        _ => None,
      }
      .map(|count| u16::try_from(count).unwrap_or(u16::MAX));
      Some(Cursor {
        query: self.query_hash,
        relevance: self.relevance,
        evaluated: self.evaluated,
        keys: self.keys.clone(),
        expires_ms: 0,
        bound: self.bound,
        score: key.score,
        created_at: key.created_at,
        id: key.id,
        pit: self
          .pit
          .as_ref()
          .filter(|_| semantic.is_none())
          .map(|(reference, _)| *reference),
        semantic,
      })
    } else {
      None
    };
    let mut warnings = Vec::new();
    if self.following_unknown {
      warnings.push(crate::following::FOLLOWING_UNKNOWN);
    }
    if self.feed_modifiers_ignored {
      warnings.push(argus_query::IGNORED_FEED_MODIFIERS);
    }
    if !self.unknown_operators.is_empty() {
      warnings.push(argus_query::UNKNOWN_OPERATOR);
    }
    Ok(Footer {
      next,
      generation,
      warnings,
      unknown_operators: self.unknown_operators.clone(),
      synonyms: self.synonyms.clone(),
    })
  }

  /// Keep the PIT for the next cursor, or close it when the next cursor does not hold it (none, or
  /// one of the semantic phase).
  fn finish(self, server: &Server, more: bool) {
    match (self.lease, more) {
      (Some(lease), true) => lease.keep(),
      // Dropping the lease closes the PIT.
      (Some(_), false) => {}
      (None, true) => {}
      (None, false) => {
        if let Some((reference, _)) = self.pit {
          server.os.forget_pit(reference);
        }
      }
    }
  }
}

/// `/api/search`.
async fn os_search(
  server: &Arc<Server>,
  request: SearchRequest,
  query: ParsedQuery,
  // the events of its feeds
  feeds: &[argus_nostr::EventId],
  // `newest`: `sort:newest` was given explicitly
  (sort, newest): (argus_os::Sort, bool),
  started: Instant,
  end: Instant,
) -> Result<SearchResponse> {
  use crate::os::{MAX_EXTRA_PAGES, page_size};
  use argus_query::Mode;

  let os = &server.os;
  let mode = crate::semantic::mode_for(server, &query);
  let semantic = match mode {
    Mode::Keyword => None,
    Mode::Semantic | Mode::Hybrid => Some(crate::semantic::ready(server)?),
  };
  // Ranked: paged by score, in a PIT.
  let relevance = sort != argus_os::Sort::Newest;
  let mut binding = request.binding(&query);
  binding.push_str(&crate::feeds::binding(feeds));
  // `sort: top` in the body is not in the canonical query; the cursor tells it from `hot`.
  if let argus_os::Sort::Top | argus_os::Sort::Hot = sort {
    binding.push_str(if sort == argus_os::Sort::Top {
      "\0top"
    } else {
      "\0hot"
    });
  }
  let cursor = request
    .cursor
    .as_deref()
    .map(|token| server.cursor.decode(token, &binding, relevance, started))
    .transpose()
    .map_err(|failure| crate::feeds::changed(feeds, failure))?;
  let cursor_slot = cursor
    .as_ref()
    .map(|_| {
      Arc::clone(&server.limits.cursor_requests)
        .try_acquire_owned()
        .map_err(|_| Failure::BUSY)
    })
    .transpose()?;
  let keys: crate::search::Keys = match &cursor {
    Some(cursor) => cursor.keys.iter().cloned().collect(),
    None => tokio::time::timeout_at(
      end.into(),
      server.resolver.keys(query.nip05.iter().cloned()),
    )
    .await
    .map_err(|_| Failure::EXPENSIVE)??,
  };
  let permit = response_permit(server, end).await?;
  let view = server.views.selected()?;
  let batch = view.batch;
  let class = query_class(&query.ast);
  let admitted = Instant::now();
  let (evaluated, bound) = match &cursor {
    Some(cursor) => (cursor.evaluated, cursor.bound),
    None => (server.views.now(), view.max_seq),
  };
  drop(view);
  // `following:` and `in:`: each page resolves the newest lists again (cached by list id); a list replaced
  // between two pages moves the later pages to the new list.
  server.views.require_operators([&query])?;
  server.views.require_order(sort)?;
  server.bots.require([&query])?;
  let follows = server
    .follows
    .resolve(server, [&query], &keys, evaluated, end)
    .await?;
  // `similar:`: the post's text, read for every page (the same text gives the same ranking)
  let similar = crate::semantic::similar_post(server, &query, end).await?;

  let context = argus_os::Context {
    now: evaluated,
    keys: &keys,
    following: &follows.following,
    bots: &server.bots.bots,
    similar: similar.as_ref(),
  };
  let translation = argus_os::translate(&query, &request.wire, &context, Some(bound)).map_err(
    |argus_os::TranslateError::Invalid { span }| match span {
      Some(span) => Failure::INVALID.at(span),
      None => Failure::INVALID,
    },
  )?;
  let semantic = match semantic {
    Some(semantic) => Some((
      semantic,
      argus_os::semantic::semantic_query(
        &query,
        &request.wire,
        &context,
        Some(bound),
        &semantic.version,
      )
      .map_err(crate::semantic::failure)?,
    )),
    None => None,
  };
  // Semantic words are not keyword leaves: a semantic search checks only its negated words (keyword
  // exclusions), hybrid's keyword phase all of them.
  if cursor.is_none() {
    let leaves = match (&semantic, mode) {
      (Some((_, semantic_query)), Mode::Semantic) => &semantic_query.leaves,
      _ => &translation.leaves,
    };
    crate::os::within(end, os.check_leaves(leaves)).await??;
  }
  let semantic_phase = cursor.as_ref().and_then(|cursor| cursor.semantic);
  let continued = cursor.is_some();
  let (mut pit, lease) = match &cursor {
    Some(cursor) => (
      cursor
        .pit
        .map(|reference| {
          let pit = os.kept_pit(reference).ok_or(CURSOR_EXPIRED)?;
          Ok::<_, Failure>((reference, pit))
        })
        .transpose()?,
      None,
    ),
    // A semantic page never pages through OpenSearch: no PIT.
    None if relevance && mode != Mode::Semantic => {
      let (lease, pit) = os.open_pit(end).await?;
      (Some((lease.reference(), pit)), Some(lease))
    }
    None => (None, None),
  };
  let after = cursor.as_ref().map(|cursor| argus_os::SortKey {
    score: cursor.score,
    created_at: cursor.created_at,
    id: cursor.id,
  });
  let mut page = OsPage {
    hits: Vec::new(),
    exhausted: false,
    limit: request.limit,
    relevance,
    after,
    query_hash: Cursor::query_hash(&binding, relevance),
    wire: Arc::new(request.wire.clone()),
    evaluated,
    keys: keys.into_iter().collect(),
    bound,
    following_unknown: follows.unknown,
    feed_modifiers_ignored: query
      .warnings
      .contains(&argus_query::IGNORED_FEED_MODIFIERS),
    unknown_operators: query.unknown_operators.clone(),
    synonyms: query.synonyms.clone(),
    pit: None,
    lease,
    cursor_expiration: cursor.as_ref().map(|cursor| cursor.expires_ms),
    per_author: query.per_author,
    semantic: None,
  };
  let size = page_size(request.limit, query.per_author);
  let page_kind = SearchPageKind::from_cursor_slot(&cursor_slot);
  let mut extra = 0;
  let mut cpu_wait = std::time::Duration::ZERO;
  let mut prepare_time = std::time::Duration::ZERO;
  // Hybrid excludes the keyword hits from its semantic part.
  let exclude = (mode == Mode::Hybrid).then_some(&translation.query);
  let result = async {
    if let Some((semantic, semantic_query)) = semantic
      .as_ref()
      .filter(|_| mode == Mode::Semantic || semantic_phase.is_some())
    {
      // A semantic page, or a later page of hybrid's semantic phase: the `knn` hits after those
      // returned.
      let before = usize::from(semantic_phase.unwrap_or(0));
      let mut hits =
        crate::semantic::hits(server, semantic, semantic_query, exclude, newest, end).await?;
      hits.drain(..before.min(hits.len()));
      page.hits = hits;
      page.exhausted = true;
      page.semantic = Some(SemanticPart {
        from: 0,
        before,
        single: mode == Mode::Semantic,
      });
      let this = Arc::clone(server);
      let queued = Instant::now();
      let (returned, prepared) = page_kind
        .workers(&server.limits)
        .run(end, move |budget| {
          let started = Instant::now();
          let prepared = page.prepare(&this, budget);
          Ok((page, prepared, started))
        })
        .await
        .map_err(crate::os::unavailable_when_spent)
        .map(|(page, prepared, started)| {
          cpu_wait += started - queued;
          prepare_time += started.elapsed();
          (page, prepared)
        })?;
      let prepared = prepared?;
      os.dropped(prepared.dropped);
      return Ok::<_, Failure>((returned, prepared));
    }
    loop {
      let key = page.hits.last().map(|hit| hit.key).or(page.after);
      let fetched = crate::os::within(end, async {
        os.page(
          &translation,
          sort,
          size,
          key.as_ref(),
          pit.as_ref().map(|(_, pit)| pit),
          0,
        )
        .await
        .map_err(|error| {
          if continued && error.is_pit_missing() {
            CURSOR_EXPIRED
          } else {
            os.os_failure(&error)
          }
        })
      })
      .await??;
      if let (Some((reference, pit)), Some(id)) = (&mut pit, fetched.pit_id)
        && pit.id != id
      {
        os.renew_pit(*reference, id.clone());
        pit.id = id;
      }
      page.pit = pit.clone();
      page.hits.extend(fetched.hits);
      page.exhausted = fetched.exhausted;
      let this = Arc::clone(server);
      let queued = Instant::now();
      let (returned, prepared) = page_kind
        .workers(&server.limits)
        .run(end, move |budget| {
          let started = Instant::now();
          let prepared = page.prepare(&this, budget);
          Ok((page, prepared, started))
        })
        .await
        .map_err(crate::os::unavailable_when_spent)
        .map(|(page, prepared, started)| {
          cpu_wait += started - queued;
          prepare_time += started.elapsed();
          (page, prepared)
        })?;
      page = returned;
      let prepared = prepared?;
      if !prepared.short || page.exhausted || extra == MAX_EXTRA_PAGES {
        os.dropped(prepared.dropped);
        // Also when the last keyword page is exactly full: the semantic hits after it make
        // `more`, and the next page (a keyword cursor that finds nothing more) fills with them.
        let keywords_done = page.exhausted && prepared.footer.next.is_none();
        let Some((semantic, semantic_query)) = semantic.as_ref().filter(|_| keywords_done) else {
          return Ok::<_, Failure>((page, prepared));
        };
        // Hybrid: the keyword hits ran out on this page; semantic hits fill the rest of it (if
        // any) and the pages after it.
        let hits =
          crate::semantic::hits(server, semantic, semantic_query, exclude, newest, end).await?;
        page.semantic = Some(SemanticPart {
          from: page.hits.len(),
          before: 0,
          single: false,
        });
        page.hits.extend(hits);
        let this = Arc::clone(server);
        let (returned, prepared) = page_kind
          .workers(&server.limits)
          .run(end, move |budget| {
            let started = Instant::now();
            let prepared = page.prepare(&this, budget);
            Ok((page, prepared, started))
          })
          .await
          .map_err(crate::os::unavailable_when_spent)
          .map(|(page, prepared, started)| {
            prepare_time += started.elapsed();
            (page, prepared)
          })?;
        return Ok((returned, prepared?));
      }
      extra += 1;
      os.overfetched();
    }
  }
  .await;
  // On failure the page, and with it a first page's PIT lease, is dropped: the PIT closes.
  let (page, prepared) = result?;
  let output_bytes = page_kind.reserve(server, &prepared)?;
  let os_time = admitted.elapsed().saturating_sub(cpu_wait + prepare_time);
  Ok(SearchResponse {
    timing: SearchTiming {
      class,
      batch,
      admission: admitted - started,
      cpu_wait,
      rank: os_time,
      prepare: prepare_time,
      write_started: Instant::now(),
    },
    permit,
    cursor_slot,
    output_bytes,
    prepared,
    page,
    end,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::input::preflight;

  /// The RUSTSEC-2026-0649 and RUSTSEC-2026-0650 input shapes against the HTTP
  /// request bodies, at the body limit, on a worker-sized stack.
  #[test]
  fn request_bodies_reject_raw_value_keys() {
    const KEY: &str = "$serde_json::private::RawValue";
    let mut nested = "1".to_string();
    loop {
      let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
        .replace('\\', "\\u005c")
        .replace('"', "\\u0022");
      let next = format!(r#"{{"{KEY}":"{text}"}}"#);
      if next.len() + 64 > MAX_BODY {
        break;
      }
      nested = next;
    }
    let injected = format!(r#"{{"{KEY}":"1,\"role\":\"admin\""}}"#);
    std::thread::Builder::new()
      .stack_size(2 * 1024 * 1024)
      .spawn(move || {
        for value in [nested, injected] {
          for body in [
            value.clone(),
            format!(r#"{{"q":{value}}}"#),
            format!(r#"{{"q":"a","limit":{value}}}"#),
            format!(r#"{{"q":"a","cursor":{value}}}"#),
            format!(r#"{{"q":"a","x":{value}}}"#),
          ] {
            assert!(body.len() <= MAX_BODY);
            // The server runs this first. It sees the payload as one string.
            let _ = preflight(body.as_bytes());
            assert!(parse(body.as_bytes()).is_err());
            assert!(serde_json::from_slice::<SearchRequest>(body.as_bytes()).is_err());
          }
        }
      })
      .unwrap()
      .join()
      .unwrap();
  }

  #[test]
  fn sort_key_and_body_must_agree() {
    let query = |q| argus_query::parse(q).unwrap();
    assert!(order(&query("猫"), None).unwrap() == argus_os::Sort::Newest);
    assert!(order(&query("猫 sort:relevance"), None).unwrap() == argus_os::Sort::Relevance);
    assert!(order(&query("猫"), Some(SortParam::Relevance)).unwrap() == argus_os::Sort::Relevance);
    assert!(
      order(&query("猫 sort:relevance"), Some(SortParam::Relevance)).unwrap()
        == argus_os::Sort::Relevance
    );
    assert!(
      order(&query("猫 sort:newest"), Some(SortParam::Newest)).unwrap() == argus_os::Sort::Newest
    );
    assert_eq!(
      order(&query("猫 sort:newest"), Some(SortParam::Relevance))
        .err()
        .unwrap()
        .code,
      SORT_CONFLICT.code
    );
    let request: SearchRequest =
      serde_json::from_slice(br#"{"q":"a","sort":"relevance"}"#).unwrap();
    assert!(request.sort == Some(SortParam::Relevance));
    for body in [
      &br#"{"q":"a","sort":"best"}"#[..],
      br#"{"q":"a","sort":null}"#,
    ] {
      assert!(serde_json::from_slice::<SearchRequest>(body).is_err());
    }
  }
}
