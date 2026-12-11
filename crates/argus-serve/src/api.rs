use std::{sync::Arc, time::Instant};

use argus_nostr::Filter;
use argus_query::{GRAMMAR_VERSION, ParsedQuery};
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;

use crate::metrics::SearchTiming;
use crate::{
  Failure, Result, Server,
  cursor::{CURSOR_EXPIRED, GENERATION_UNAVAILABLE, INVALID_CURSOR, PageCursor, Ranked},
  generation::{Generation, Snapshot, unix_now},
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
  page: Page,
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
          token.expires_ms = page
            .cursor_expiration
            .unwrap_or_else(|| server.cursor.expires(mono));
        }
        prepared
          .bytes
          .extend_from_slice(&prepared.footer.encode(server)?);
        if prepared.bytes.len() != prepared.size {
          return Err(Failure::UNAVAILABLE);
        }
        if page.cursor_expiration.is_none()
          && let Some(token) = prepared.footer.next
        {
          server
            .cursor
            .remember(token.rank_id, token.expires_ms, page.ranked);
        }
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
}

pub(crate) async fn search(server: &Arc<Server>, bytes: &[u8]) -> Result<SearchResponse> {
  let request: SearchRequest = serde_json::from_slice(bytes).map_err(|_| Failure::INVALID)?;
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
  let page = request
    .cursor
    .as_deref()
    .map(|token| server.cursor.decode(token, query.canonical(), started))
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
      let evaluated = page.as_ref().map_or_else(unix_now, |page| page.evaluated);
      let context = QueryContext {
        now: evaluated,
        keys: &keys,
      };
      let query_hash = PageCursor::query_hash(query.canonical());
      let ranked = if let Some(cached) = page.as_ref().and_then(|page| this.cursor.ranked(page)) {
        cached
      } else {
        let hits = rank(&this, &query, &first, &context, page.is_some(), budget);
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
      let output = Page {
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
      };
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
  snapshot: &Snapshot,
  context: &QueryContext<'_>,
  past: bool,
  budget: &mut Budget,
) -> Result<Vec<Hit>> {
  let compiled = CompiledQuery::new(
    &server.generations.fields,
    query,
    Filter::default(),
    context,
  )?;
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
  next: Option<PageCursor>,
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
      let now = unix_now();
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
        && min_expiry.is_none_or(|expiry| expiry > unix_now())
      {
        return Ok(Prepared {
          bytes,
          ready: current,
          expiration: min_expiry,
          footer,
          size,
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
      Some(PageCursor {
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
      })
    } else {
      None
    };
    Ok(Footer {
      next,
      generation: self.generation.clone(),
    })
  }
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
}
