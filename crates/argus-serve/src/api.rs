use std::{sync::Arc, time::Instant};

use argus_nostr::Filter;
use argus_query::{GRAMMAR_VERSION, ParsedQuery};
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;

use crate::metrics::SearchTiming;
use crate::{
  Failure, Result, Server,
  cursor::{CURSOR_EXPIRED, GENERATION_UNAVAILABLE, INVALID_CURSOR, OsCursor, PageCursor, Ranked},
  generation::{Generation, Snapshot},
  resources::deadline,
  search::{Budget, CompiledQuery, Hit, MAX_RANK, QueryContext, RANK_VERSION},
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
}

fn deserialize_sort<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> std::result::Result<Option<SortParam>, D::Error> {
  SortParam::deserialize(de).map(Some)
}

const SORT_CONFLICT: Failure = Failure::new(400, "sort_conflict", "invalid: conflicting sort");

/// Whether the search is ordered by relevance: the `sort:` key and the body's `sort`, which must
/// agree when both are given. Newest first otherwise.
fn relevance(query: &ParsedQuery, param: Option<SortParam>) -> Result<bool> {
  let key = query.sort.map(|sort| sort == argus_query::Sort::Relevance);
  let param = param.map(|sort| sort == SortParam::Relevance);
  match (key, param) {
    (Some(key), Some(param)) if key != param => Err(SORT_CONFLICT),
    (key, param) => Ok(key.or(param).unwrap_or(false)),
  }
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
  let parsed = argus_query::parse(&request.q)?;
  let result = serde_json::json!({
      "grammar_version": GRAMMAR_VERSION,
      "ast": parsed.ast,
      "canonical": parsed.canonical(),
      "warnings": parsed.warnings,
  });
  serde_json::to_vec(&result).map_err(|_| Failure::INVALID)
}

pub(crate) struct SearchResponse {
  timing: SearchTiming,
  permit: OwnedSemaphorePermit,
  cursor_slot: Option<OwnedSemaphorePermit>,
  output_bytes: OwnedSemaphorePermit,
  prepared: Prepared,
  page: PageKind,
  retries: usize,
  candidates: usize,
  raw_bytes: usize,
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
  pub async fn handoff<T>(
    self,
    server: &Arc<Server>,
    send: impl FnOnce(Vec<u8>, [Option<OwnedSemaphorePermit>; 3], SearchTiming) -> T,
  ) -> Result<T> {
    let mut response = self;
    let mut send = Some(send);
    loop {
      let ready = Arc::clone(&response.prepared.ready);
      let mut pending = Some(response);
      let confirmed = server.generations.handoff(Some(&ready), |mono, wall| {
        let response = pending.as_mut().expect("response has not been handed off");
        response.page.check_cursor(server, mono)?;
        if response
          .prepared
          .expiration
          .is_some_and(|expires| expires <= wall)
        {
          return Ok(None);
        }
        let Self {
          mut timing,
          permit,
          cursor_slot,
          output_bytes,
          mut prepared,
          page,
          ..
        } = pending.take().expect("response has not been handed off");
        if let Some(token) = &mut prepared.footer.next {
          token.set_expires(
            page
              .cursor_expiration()
              .unwrap_or_else(|| server.cursor.expires(mono)),
          );
        }
        prepared
          .bytes
          .extend_from_slice(&prepared.footer.encode(server)?);
        if prepared.bytes.len() != prepared.size {
          return Err(Failure::UNAVAILABLE);
        }
        page.finish(server, prepared.footer.next);
        timing.prepare += timing.write_started.elapsed();
        timing.write_started = Instant::now();
        let send = send.take().expect("response is only handed off once");
        Ok(Some(send(
          prepared.bytes,
          [Some(permit), Some(output_bytes), cursor_slot],
          timing,
        )))
      });
      if let Some(sent) = confirmed.transpose()?.flatten() {
        return Ok(sent);
      }
      let Self {
        mut timing,
        permit,
        cursor_slot,
        output_bytes,
        prepared,
        page,
        retries,
        candidates,
        raw_bytes,
        end,
      } = pending.expect("unconfirmed response can be rebuilt");
      let now = Instant::now();
      page.check_cursor(server, now)?;
      if retries == 0 || now >= end {
        return Err(Failure::UNAVAILABLE);
      }
      timing.prepare += timing.write_started.elapsed();
      drop((output_bytes, prepared));
      let server = Arc::clone(server);
      let limits = Arc::clone(&server.limits);
      let page_kind = SearchPageKind::from_cursor_slot(&cursor_slot);
      let workers = page_kind.workers(&limits);
      response = workers
        .run(end, move |budget| {
          let started = Instant::now();
          timing.cpu_wait += started - now;
          budget.candidates = candidates;
          budget.raw_bytes = raw_bytes;
          let mut retries = retries - 1;
          let prepared = page.prepare(&server, budget, &mut retries)?;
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
            retries,
            candidates: budget.candidates,
            raw_bytes: budget.raw_bytes,
            end,
          })
        })
        .await?;
    }
  }
}

struct Prepared {
  bytes: Vec<u8>,
  ready: Arc<Snapshot>,
  expiration: Option<u64>,
  footer: Footer,
  size: usize,
  /// OpenSearch only: the fetched hits ran out before the page was decided, and OpenSearch may
  /// have more.
  short: bool,
  /// OpenSearch only: hits the recheck dropped.
  dropped: usize,
}

pub(crate) async fn search(server: &Arc<Server>, bytes: &[u8]) -> Result<SearchResponse> {
  let request = SearchRequest::decode(bytes)?;
  if !(1..=100).contains(&request.limit) {
    return Err(Failure::INVALID);
  }
  let started = Instant::now();
  let end = deadline();
  let query = argus_query::parse(&request.q)?;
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
  let relevance = relevance(&query, request.sort)?;
  let binding = request.binding(&query);
  if let Some(os) = &server.os {
    return os_search(server, os, request, query, relevance, started, end).await;
  }
  let page = request
    .cursor
    .as_deref()
    .map(|token| server.cursor.decode(token, &binding, started))
    .transpose()?;
  let cursor_slot = page
    .as_ref()
    .map(|_| {
      Arc::clone(&server.limits.cursor_requests)
        .try_acquire_owned()
        .map_err(|_| Failure::BUSY)
    })
    .transpose()?;
  let keys = match &page {
    Some(page) => page.keys.iter().cloned().collect(),
    None => tokio::time::timeout_at(
      end.into(),
      server.resolver.keys(query.nip05.iter().cloned()),
    )
    .await
    .map_err(|_| Failure::EXPENSIVE)??,
  };
  let permit = tokio::time::timeout_at(
    end.into(),
    Arc::clone(&server.limits.responses).acquire_owned(),
  )
  .await
  .map_err(|_| Failure::BUSY)?
  .map_err(|_| Failure::BUSY)?;
  let chosen = server.generations.selected(end)?;
  let batch = chosen.generation.batch;
  let class = query_class(&query.ast);
  let admitted = Instant::now();
  let this = Arc::clone(server);
  let page_kind = SearchPageKind::from_cursor_slot(&cursor_slot);
  let workers = page_kind.workers(&server.limits);
  workers
    .run(end, move |budget| {
      let cpu_started = Instant::now();
      let first = match &page {
        Some(page) => this
          .generations
          .open_past(&page.generation, end)
          .map_err(|_| GENERATION_UNAVAILABLE)?,
        None => chosen,
      };
      let evaluated = page
        .as_ref()
        .map_or_else(|| this.generations.now(), |page| page.evaluated);
      let context = QueryContext {
        now: evaluated,
        keys: &keys,
      };
      let query_hash = PageCursor::query_hash(&binding);
      let ranked = if let Some(cached) = page.as_ref().and_then(|page| this.cursor.ranked(page)) {
        cached
      } else {
        let hits = rank(
          &this,
          &query,
          &request.wire,
          &first,
          &context,
          page.is_some(),
          budget,
        );
        this.metrics.candidate.observe(budget.candidates as f64);
        this.metrics.raw_bytes.observe(budget.raw_bytes as f64);
        Arc::new(Ranked {
          opened: first.opened,
          hits: hits?,
        })
      };
      let rank_end = Instant::now();
      let start = page.as_ref().map_or(0, |page| page.depth);
      if let Some(page) = &page
        && ranked
          .hits
          .get(start - 1)
          .is_none_or(|hit| hit.score != page.last_score || hit.admission.id != page.last_id)
      {
        return Err(GENERATION_UNAVAILABLE);
      }
      let output = PageKind::Ranked(Page {
        ranked,
        generation: first.generation.clone(),
        rank_id: page
          .as_ref()
          .map_or_else(|| this.cursor.rank_id(), |page| page.rank_id),
        start,
        limit: request.limit,
        evaluated,
        keys: keys.into_iter().collect(),
        query_hash,
        cursor_expiration: page.as_ref().map(|page| page.expires_ms),
      });
      let mut retries = 1;
      let prepared = output.prepare(&this, budget, &mut retries)?;
      let timing = SearchTiming {
        class,
        batch,
        admission: admitted - started,
        cpu_wait: cpu_started - admitted,
        rank: rank_end - cpu_started,
        prepare: rank_end.elapsed(),
        write_started: Instant::now(),
      };
      let output_bytes = page_kind.reserve(&this, &prepared)?;
      Ok(SearchResponse {
        timing,
        permit,
        cursor_slot,
        output_bytes,
        prepared,
        page: output,
        retries,
        candidates: budget.candidates,
        raw_bytes: budget.raw_bytes,
        end,
      })
    })
    .await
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
    _ => "operator",
  }
}

fn rank(
  server: &Server,
  query: &ParsedQuery,
  wire: &Filter,
  snapshot: &Snapshot,
  context: &QueryContext<'_>,
  past: bool,
  budget: &mut Budget,
) -> Result<Vec<Hit>> {
  let compiled = CompiledQuery::new(&server.generations.fields, query, wire.clone(), context)?;
  compiled
    .search(
      &server.generations.fields,
      &snapshot.searcher,
      context,
      MAX_RANK,
      true,
      budget,
    )
    .map_err(|error| {
      if past && error.code == Failure::UNAVAILABLE.code {
        GENERATION_UNAVAILABLE
      } else {
        error
      }
    })
}

struct Page {
  ranked: Arc<Ranked>,
  generation: Generation,
  rank_id: u64,
  start: usize,
  limit: usize,
  evaluated: u64,
  keys: Vec<(argus_query::Nip05, argus_nostr::Pubkey)>,
  query_hash: [u8; 32],
  cursor_expiration: Option<u64>,
}

struct Footer {
  next: Option<NextCursor>,
  generation: Generation,
}

enum NextCursor {
  Ranked(PageCursor),
  Os(OsCursor),
}

impl NextCursor {
  fn set_expires(&mut self, expires_ms: u64) {
    match self {
      Self::Ranked(page) => page.expires_ms = expires_ms,
      Self::Os(page) => page.expires_ms = expires_ms,
    }
  }

  fn encode(&self, server: &Server) -> Result<String> {
    match self {
      Self::Ranked(page) => server.cursor.encode(page),
      Self::Os(page) => server.cursor.encode_os(page),
    }
  }
}

/// The page source of a search response: a fixed tantivy rank, or OpenSearch hits.
enum PageKind {
  Ranked(Page),
  Os(OsPage),
}

impl PageKind {
  fn cursor_expiration(&self) -> Option<u64> {
    match self {
      Self::Ranked(page) => page.cursor_expiration,
      Self::Os(page) => page.cursor_expiration,
    }
  }

  fn check_cursor(&self, server: &Server, now: Instant) -> Result<()> {
    if self
      .cursor_expiration()
      .is_some_and(|expires| !server.cursor.valid(expires, now))
    {
      return Err(CURSOR_EXPIRED);
    }
    Ok(())
  }

  fn prepare(&self, server: &Server, budget: &mut Budget, retries: &mut usize) -> Result<Prepared> {
    match self {
      Self::Ranked(page) => page.prepare(server, budget, retries),
      Self::Os(page) => page.prepare(server, budget, retries),
    }
  }

  /// After the response is confirmed: keep a first rank for its cursor, or close a PIT that no
  /// cursor refers to.
  fn finish(self, server: &Server, next: Option<NextCursor>) {
    match (self, next) {
      (Self::Ranked(page), Some(NextCursor::Ranked(token))) if page.cursor_expiration.is_none() => {
        server
          .cursor
          .remember(token.rank_id, token.expires_ms, page.ranked);
      }
      (Self::Os(page), next) => page.finish(server, next.is_some()),
      _ => {}
    }
  }
}

impl Footer {
  fn encode(&self, server: &Server) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct WireFooter<'a> {
      next_cursor: Option<String>,
      generation: &'a Generation,
    }
    let mut bytes = Vec::from(b"],".as_slice());
    let footer = serde_json::to_vec(&WireFooter {
      next_cursor: self
        .next
        .as_ref()
        .map(|page| page.encode(server))
        .transpose()?,
      generation: &self.generation,
    })
    .map_err(|_| Failure::UNAVAILABLE)?;
    bytes.extend_from_slice(&footer[1..]);
    Ok(bytes)
  }
}

impl Page {
  fn check_cursor(&self, server: &Server, now: Instant) -> Result<()> {
    if self
      .cursor_expiration
      .is_some_and(|expires| !server.cursor.valid(expires, now))
    {
      return Err(CURSOR_EXPIRED);
    }
    Ok(())
  }

  fn prepare(&self, server: &Server, budget: &mut Budget, retries: &mut usize) -> Result<Prepared> {
    loop {
      let current = server.generations.selected(budget.deadline)?;
      if self.generation.store_id != current.generation.store_id {
        return Err(GENERATION_UNAVAILABLE);
      }
      let now = server.generations.now();
      let mut depth = self.start;
      let mut min_expiry = None;
      let mut bytes = Vec::from(b"{\"hits\":[".as_slice());
      let mut accepted = Vec::with_capacity(self.limit);
      let mut more = false;
      let bare_footer = self.footer(false, depth)?.encode(server)?;
      let candidates = &self.ranked.hits[self.start..];
      let from_original_reader =
        current.generation == self.generation && current.opened == self.ranked.opened;
      let map_read_error = |error: Failure| {
        if self.cursor_expiration.is_some()
          && current.generation == self.generation
          && error.code == Failure::UNAVAILABLE.code
        {
          GENERATION_UNAVAILABLE
        } else {
          error
        }
      };
      let addresses = if from_original_reader {
        candidates.iter().map(|hit| Some(hit.address)).collect()
      } else {
        current
          .resolve_page(&server.generations.fields, candidates, budget)
          .map_err(map_read_error)?
      };
      for (hit, address) in candidates.iter().zip(addresses) {
        let event = address
          .map(|address| {
            current.event_at(
              &server.generations.fields,
              hit.admission,
              address,
              now,
              budget,
            )
          })
          .transpose()
          .map_err(map_read_error)?
          .flatten();
        let Some(event) = event else {
          depth += 1;
          continue;
        };
        if accepted.len() == self.limit {
          more = true;
          break;
        }
        #[derive(Serialize)]
        struct PublicHit {
          event: argus_nostr::Event,
          score: i64,
        }
        let expiry = argus_rules::expiration(&event);
        let hit_json = serde_json::to_vec(&PublicHit {
          event,
          score: hit.score,
        })
        .map_err(|_| Failure::UNAVAILABLE)?;
        if hit_json.len() + bare_footer.len() + 9 > MAX_OUTPUT {
          return Err(Failure::LARGE);
        }
        let comma = usize::from(!accepted.is_empty());
        if bytes.len() + comma + hit_json.len() + bare_footer.len() > MAX_OUTPUT {
          more = true;
          break;
        }
        accepted.push((bytes.len(), depth, min_expiry));
        if comma != 0 {
          bytes.push(b',');
        }
        bytes.extend_from_slice(&hit_json);
        if let Some(expiry) = expiry {
          min_expiry = Some(min_expiry.map_or(expiry, |least: u64| least.min(expiry)));
        }
        depth += 1;
      }
      if more && accepted.is_empty() {
        return Err(Failure::LARGE);
      }
      let (footer, size) = loop {
        let footer = self.footer(more, depth)?;
        let estimated = footer.encode(server)?.len();
        let size = bytes.len() + estimated;
        if size <= MAX_OUTPUT {
          bytes.reserve(estimated);
          break (footer, size);
        }
        let (prefix, previous_depth, previous_expiry) = accepted.pop().ok_or(Failure::LARGE)?;
        if accepted.is_empty() {
          return Err(Failure::LARGE);
        }
        bytes.truncate(prefix);
        depth = previous_depth;
        min_expiry = previous_expiry;
        more = true;
      };
      #[cfg(test)]
      if let Some(gate) = server.before_page_confirm.lock().unwrap().take() {
        gate.stop();
      }
      self.check_cursor(server, Instant::now())?;
      if server.generations.is_selected(&current)
        && min_expiry.is_none_or(|expiry| expiry > server.generations.now())
      {
        return Ok(Prepared {
          bytes,
          ready: current,
          expiration: min_expiry,
          footer,
          size,
          short: false,
          dropped: 0,
        });
      }
      if *retries == 0 {
        return Err(Failure::UNAVAILABLE);
      }
      *retries -= 1;
    }
  }

  fn footer(&self, more: bool, depth: usize) -> Result<Footer> {
    let next = if more {
      let last = depth
        .checked_sub(1)
        .and_then(|i| self.ranked.hits.get(i))
        .ok_or(INVALID_CURSOR)?;
      Some(NextCursor::Ranked(PageCursor {
        generation: self.generation.clone(),
        evaluated: self.evaluated,
        keys: self.keys.clone(),
        last_score: last.score,
        last_id: last.admission.id,
        depth,
        expires_ms: 0,
        rank_id: self.rank_id,
        rank: RANK_VERSION,
        query: self.query_hash,
      }))
    } else {
      None
    };
    Ok(Footer {
      next,
      generation: self.generation.clone(),
    })
  }
}

/// An OpenSearch page: the fetched hits in order, rechecked when the response is prepared.
struct OsPage {
  hits: Vec<argus_os::SearchHit>,
  /// OpenSearch has no hits after the last fetched one.
  exhausted: bool,
  limit: usize,
  relevance: bool,
  /// The key the request continued after (the cursor's), if any.
  after: Option<argus_os::SortKey>,
  query_hash: [u8; 32],
  /// The NIP-01 conditions every hit is rechecked against (empty for `{q}`).
  wire: Arc<Filter>,
  evaluated: u64,
  keys: Vec<(argus_query::Nip05, argus_nostr::Pubkey)>,
  bound: Option<u64>,
  /// The PIT of a relevance search and its reference in the cursor.
  pit: Option<(u64, argus_os::Pit)>,
  /// The first page's PIT until a next cursor keeps it.
  lease: Option<crate::os::PitLease>,
  cursor_expiration: Option<u64>,
}

impl OsPage {
  fn prepare(&self, server: &Server, budget: &mut Budget, retries: &mut usize) -> Result<Prepared> {
    #[derive(Serialize)]
    struct PublicHit {
      event: argus_nostr::Event,
      score: Option<i64>,
    }
    let fields = &server.generations.fields;
    let ids: Vec<_> = self.hits.iter().map(|hit| hit.id).collect();
    loop {
      let current = server.generations.selected(budget.deadline)?;
      let now = server.generations.now();
      let found = crate::os::resolve(fields, &current, &ids, budget)?;
      let wire: &Filter = &self.wire;
      let mut bytes = Vec::from(b"{\"hits\":[".as_slice());
      // (prefix length, consumed before, least expiry before) of each accepted hit.
      let mut accepted: Vec<(usize, Option<usize>, Option<u64>)> = Vec::with_capacity(self.limit);
      let mut consumed = None;
      let mut min_expiry = None;
      let mut dropped = 0;
      let mut more = None;
      let generation = &current.generation;
      let bare_footer = self.footer(false, None, generation)?.encode(server)?;
      for (i, hit) in self.hits.iter().enumerate() {
        let Some((_, event)) =
          crate::os::recheck(fields, &current, hit.id, found[i], wire, now, budget)?
        else {
          dropped += 1;
          consumed = Some(i);
          continue;
        };
        if accepted.len() == self.limit {
          more = Some(true);
          break;
        }
        let expiry = argus_rules::expiration(&event);
        let score = hit
          .key
          .score
          .filter(|_| self.relevance)
          .map(|score| (score * 1_000_000.0).round() as i64);
        let hit_json =
          serde_json::to_vec(&PublicHit { event, score }).map_err(|_| Failure::UNAVAILABLE)?;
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
        if let Some(expiry) = expiry {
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
        let footer = self.footer(more, consumed, generation)?;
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
      self.check_cursor(server, Instant::now())?;
      if server.generations.is_selected(&current)
        && min_expiry.is_none_or(|expiry| expiry > server.generations.now())
      {
        return Ok(Prepared {
          bytes,
          ready: current,
          expiration: min_expiry,
          footer,
          size,
          short,
          dropped,
        });
      }
      if *retries == 0 {
        return Err(Failure::UNAVAILABLE);
      }
      *retries -= 1;
    }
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
    let next = if more {
      let key = consumed
        .and_then(|i| self.hits.get(i))
        .map(|hit| hit.key)
        .or(self.after)
        .ok_or(INVALID_CURSOR)?;
      Some(NextCursor::Os(OsCursor {
        query: self.query_hash,
        relevance: self.relevance,
        evaluated: self.evaluated,
        keys: self.keys.clone(),
        expires_ms: 0,
        bound: self.bound,
        score: key.score,
        created_at: key.created_at,
        id: key.id,
        pit: self.pit.as_ref().map(|(reference, _)| *reference),
      }))
    } else {
      None
    };
    Ok(Footer { next, generation })
  }

  /// Keep the PIT for the next cursor, or close it when there is none.
  fn finish(self, server: &Server, more: bool) {
    match (self.lease, more) {
      (Some(lease), true) => lease.keep(),
      // Dropping the lease closes the PIT.
      (Some(_), false) => {}
      (None, true) => {}
      (None, false) => {
        if let (Some((reference, _)), Some(os)) = (self.pit, &server.os) {
          os.forget_pit(reference);
        }
      }
    }
  }
}

/// `/api/search` on OpenSearch.
async fn os_search(
  server: &Arc<Server>,
  os: &Arc<crate::os::OsBackend>,
  request: SearchRequest,
  query: ParsedQuery,
  relevance: bool,
  started: Instant,
  end: Instant,
) -> Result<SearchResponse> {
  use crate::os::{MAX_EXTRA_PAGES, page_size};

  let cursor = request
    .cursor
    .as_deref()
    .map(|token| {
      server
        .cursor
        .decode_os(token, &request.binding(&query), relevance, started)
    })
    .transpose()?;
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
  let permit = tokio::time::timeout_at(
    end.into(),
    Arc::clone(&server.limits.responses).acquire_owned(),
  )
  .await
  .map_err(|_| Failure::BUSY)?
  .map_err(|_| Failure::BUSY)?;
  let chosen = server.generations.selected(end)?;
  let batch = chosen.generation.batch;
  let class = query_class(&query.ast);
  let admitted = Instant::now();
  let (evaluated, bound) = match &cursor {
    Some(cursor) => (cursor.evaluated, cursor.bound),
    None => {
      let now = server.generations.now();
      (now, os.bound(&chosen, now).p)
    }
  };
  drop(chosen);
  let translation = argus_os::translate(
    &query,
    &request.wire,
    &argus_os::Context {
      now: server.generations.now(),
      keys: &keys,
    },
    bound,
  )
  .map_err(|argus_os::TranslateError::Invalid { span }| match span {
    Some(span) => Failure::INVALID.at(span),
    None => Failure::INVALID,
  })?;
  if cursor.is_none() {
    crate::os::within(end, os.check_leaves(&translation.leaves)).await??;
  }
  let sort = if relevance {
    argus_os::Sort::Relevance
  } else {
    argus_os::Sort::Newest
  };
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
    None if relevance => {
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
    query_hash: OsCursor::query_hash(&request.binding(&query), relevance),
    wire: Arc::new(request.wire.clone()),
    evaluated,
    keys: keys.into_iter().collect(),
    bound,
    pit: None,
    lease,
    cursor_expiration: cursor.as_ref().map(|cursor| cursor.expires_ms),
  };
  let size = page_size(request.limit);
  let page_kind = SearchPageKind::from_cursor_slot(&cursor_slot);
  let mut extra = 0;
  let mut cpu_wait = std::time::Duration::ZERO;
  let mut prepare_time = std::time::Duration::ZERO;
  let result = async {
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
          let mut retries = 1;
          let prepared = page.prepare(&this, budget, &mut retries);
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
        return Ok::<_, Failure>((page, prepared));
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
    page: PageKind::Os(page),
    retries: 1,
    candidates: 0,
    raw_bytes: 0,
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
    assert!(!relevance(&query("猫"), None).unwrap());
    assert!(relevance(&query("猫 sort:relevance"), None).unwrap());
    assert!(relevance(&query("猫"), Some(SortParam::Relevance)).unwrap());
    assert!(relevance(&query("猫 sort:relevance"), Some(SortParam::Relevance)).unwrap());
    assert!(!relevance(&query("猫 sort:newest"), Some(SortParam::Newest)).unwrap());
    assert_eq!(
      relevance(&query("猫 sort:newest"), Some(SortParam::Relevance))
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

  /// The recheck drops hits that are gone or expired, consumes them, finds one accepted hit
  /// ahead and reports when the fetched hits ran out (fetch another page).
  #[tokio::test]
  async fn os_page_rechecks_consumes_drops_and_places_the_cursor() {
    use crate::{
      generation::HintSocket,
      test_fixture::{event, published, select, test_server, wait_for_batch},
    };

    let root = tempfile::tempdir().unwrap();
    let server = test_server(root.path());
    let now = crate::generation::unix_now();
    let kept: Vec<_> = (0..3)
      .map(|i| event(&format!("kept {i}"), 1, now - i, &[]))
      .collect();
    let expired = event("expired", 1, now, &[&["expiration", "1"]]);
    let missing = event("missing", 1, now, &[]);
    published(
      &server.generations.fields,
      root.path(),
      1,
      kept.iter().cloned().chain([expired.clone()]).zip(1..),
    );
    select(root.path(), 1);
    let manager = Arc::clone(&server.generations);
    let run = tokio::spawn(async move { manager.run(None::<HintSocket>).await });
    wait_for_batch(&server.generations, 1).await;
    let hit = |event: &argus_nostr::Event| argus_os::SearchHit {
      id: event.id,
      key: argus_os::SortKey {
        score: Some(2.5),
        created_at: event.created_at,
        id: event.id,
      },
    };
    let hits = vec![
      hit(&missing),
      hit(&kept[0]),
      hit(&expired),
      hit(&kept[1]),
      hit(&kept[2]),
    ];
    let page = |hits: Vec<_>, limit, exhausted| OsPage {
      hits,
      exhausted,
      limit,
      relevance: true,
      after: None,
      query_hash: [0; 32],
      wire: Arc::default(),
      evaluated: now,
      keys: Vec::new(),
      bound: Some(4),
      pit: None,
      lease: None,
      cursor_expiration: None,
    };
    let prepare = |page: OsPage| {
      let server = Arc::clone(&server);
      tokio::task::spawn_blocking(move || {
        let mut budget = Budget::new(Instant::now() + std::time::Duration::from_secs(5));
        let prepared = page.prepare(&server, &mut budget, &mut 1).unwrap();
        let ids: Vec<_> =
          serde_json::from_slice::<serde_json::Value>(&[&prepared.bytes[..], b"]}"].concat())
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
              assert_eq!(hit["score"], 2_500_000);
              hit["event"]["id"].as_str().unwrap().to_owned()
            })
            .collect();
        let next = match prepared.footer.next {
          Some(NextCursor::Os(cursor)) => Some((cursor.id, cursor.bound)),
          None => None,
          Some(NextCursor::Ranked(_)) => unreachable!(),
        };
        (ids, prepared.dropped, prepared.short, next)
      })
    };
    let hex = |events: &[&argus_nostr::Event]| -> Vec<String> {
      events.iter().map(|event| event.id.to_hex()).collect()
    };
    // Two wanted: kept 0 and kept 1, kept 2 is the lookahead (not consumed).
    let (ids, dropped, short, next) = prepare(page(hits.clone(), 2, false)).await.unwrap();
    assert_eq!(ids, hex(&[&kept[0], &kept[1]]));
    assert_eq!((dropped, short), (2, false));
    assert_eq!(next, Some((kept[1].id, Some(4))));
    // Three wanted: the fetched hits run out, OpenSearch may have more.
    let (ids, _, short, next) = prepare(page(hits.clone(), 3, false)).await.unwrap();
    assert_eq!(ids.len(), 3);
    assert!(short);
    assert_eq!(next, Some((kept[2].id, Some(4))));
    // OpenSearch has no more: the last page has no cursor.
    let (ids, _, short, next) = prepare(page(hits.clone(), 3, true)).await.unwrap();
    assert_eq!((ids.len(), short, next), (3, false, None));
    // Every hit dropped: an empty page whose cursor moves past the drops, never an error.
    let (ids, dropped, short, next) = prepare(page(vec![hit(&missing), hit(&expired)], 2, false))
      .await
      .unwrap();
    assert_eq!((ids.len(), dropped, short), (0, 2, true));
    assert_eq!(next, Some((expired.id, Some(4))));
    run.abort();
  }
}
