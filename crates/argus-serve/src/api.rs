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
        page.finish(server, prepared.footer.next.is_some());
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
  os_search(server, request, query, relevance, started, end).await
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

struct Footer {
  next: Option<Cursor>,
  generation: Generation,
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
        .map(|page| server.cursor.encode(page))
        .transpose()?,
      generation: &self.generation,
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
  /// The PIT of a relevance search and its reference in the cursor.
  pit: Option<(u64, argus_os::Pit)>,
  /// The first page's PIT until a next cursor keeps it.
  lease: Option<crate::os::PitLease>,
  cursor_expiration: Option<u64>,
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
    let bare_footer = self.footer(false, None, &generation)?.encode(server)?;
    for (i, hit) in self.hits.iter().enumerate() {
      budget.check()?;
      let Some(admission) = crate::os::admit(hit, &self.wire, now)? else {
        dropped += 1;
        consumed = Some(i);
        continue;
      };
      if accepted.len() == self.limit {
        more = Some(true);
        break;
      }
      let delivery = &admission.event;
      budget.charge(delivery.json.len())?;
      let score = hit
        .key
        .score
        .filter(|_| self.relevance)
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
    let next = if more {
      let key = consumed
        .and_then(|i| self.hits.get(i))
        .map(|hit| hit.key)
        .or(self.after)
        .ok_or(INVALID_CURSOR)?;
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
        pit: self.pit.as_ref().map(|(reference, _)| *reference),
      })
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
  relevance: bool,
  started: Instant,
  end: Instant,
) -> Result<SearchResponse> {
  use crate::os::{MAX_EXTRA_PAGES, page_size};

  let os = &server.os;
  let binding = request.binding(&query);
  let cursor = request
    .cursor
    .as_deref()
    .map(|token| server.cursor.decode(token, &binding, relevance, started))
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
  let view = server.views.selected()?;
  let batch = view.batch;
  let class = query_class(&query.ast);
  let admitted = Instant::now();
  let (evaluated, bound) = match &cursor {
    Some(cursor) => (cursor.evaluated, cursor.bound),
    None => (server.views.now(), view.max_seq),
  };
  drop(view);
  let translation = argus_os::translate(
    &query,
    &request.wire,
    &argus_os::Context {
      now: evaluated,
      keys: &keys,
    },
    Some(bound),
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
    query_hash: Cursor::query_hash(&binding, relevance),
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
}
