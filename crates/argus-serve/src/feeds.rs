//! `feed:` (grammar 9): reads the named feeds (kind 31890) of a request from the index and puts
//! their searches into its queries ([`argus_query::ParsedQuery::expand`]). HTTP search, counts,
//! COUNT, a REQ and its live part all come through here, so they agree on what a feed means.
//!
//! Feeds are read for every request and never kept: a feed that was replaced, deleted or has
//! expired is so for the next request. A live REQ keeps the search it was registered with. Only the
//! index is asked, never another relay. Addresses, definitions and `me:` are never logged.

use std::time::Instant;

use argus_nostr::{Address, Event, EventId, Filter};
use argus_query::{
  Definition, Definitions, FeedError, MAX_FEEDS, MAX_NESTING, ParsedQuery, Predicate, QueryError,
};
use url::Url;

use crate::{Failure, Result, Server, os::within, view::UNSUPPORTED_OPERATOR};

/// The events asked for when the newest one with the `d` tag is at another address: an event may carry
/// more `d` tags than the one that counts.
const CANDIDATES: usize = 5;
/// The most `following:` in all queries with feeds of one request, once expanded: every use is a
/// `terms` query of the whole list (about 1.3 MB for 20,000 authors), and a feed of a few bytes can
/// repeat it 64 times.
const MAX_FOLLOWING: usize = 8;

/// Expand the feeds and `me` of `queries`, all of one request. `sort_given`: the request sets the
/// order beside the query. Returns the feed events that were read.
pub(crate) async fn expand(
  server: &Server,
  queries: impl IntoIterator<Item = &mut ParsedQuery>,
  sort_given: bool,
  end: Instant,
) -> Result<Vec<EventId>> {
  let mut queries: Vec<_> = queries.into_iter().collect();
  let mut wanted: Vec<Address> = Vec::new();
  for query in &queries {
    if !server.limits.config.feeds
      && let Some(span) = crate::view::missing(&query.ast, &|predicate| {
        matches!(predicate, Predicate::Feed(_))
      })
    {
      return Err(UNSUPPORTED_OPERATOR.at(span));
    }
    wanted.extend(query.feeds());
  }
  let count = |result: &str| server.metrics.feeds.with_label_values(&[result]).inc();
  let own = server
    .limits
    .config
    .public_origin
    .as_deref()
    .and_then(|origin| crate::web::ws_origin(origin).ok());
  let own_relay = |relay: &str| own.as_deref().is_some_and(|own| same_relay(relay, own));
  let mut definitions = Definitions::new();
  let mut events = Vec::new();
  for _ in 0..MAX_NESTING {
    wanted.sort_unstable();
    wanted.dedup();
    wanted.retain(|address| !definitions.contains_key(address));
    let room = MAX_FEEDS - definitions.len().min(MAX_FEEDS);
    for address in wanted.split_off(room.min(wanted.len())) {
      definitions.insert(address, Err(FeedError::TooLarge));
    }
    if wanted.is_empty() {
      break;
    }
    let now = server.views.now();
    let read = futures_util::future::try_join_all(
      wanted
        .iter()
        .map(|address| newest(server, address, now, end)),
    )
    .await?;
    let mut next = Vec::new();
    for (address, event) in std::mem::take(&mut wanted).into_iter().zip(read) {
      let definition = match event {
        Some(event) => {
          events.push(event.id);
          // clients that describe a feed in tags of their own have no `feed` tag
          event
            .tag_values("feed")
            .next()
            .ok_or(FeedError::Unsupported)
            .and_then(|value| Definition::compile(value, &own_relay))
        }
        None => Err(FeedError::NotFound),
      };
      count(match &definition {
        Ok(_) => "ok",
        Err(error) => error.code(),
      });
      next.extend(definition.iter().flat_map(Definition::feeds));
      definitions.insert(address, definition);
    }
    wanted = next;
  }
  let mut lists = 0;
  for query in &mut queries {
    let feeds = !query.feeds().is_empty();
    query
      .expand(&definitions, sort_given)
      .inspect_err(|error| {
        // of one definition: counted above
        if matches!(error.code, "feed_cycle" | "feed_too_deep") {
          count(error.code);
        }
      })?;
    if feeds {
      lists += crate::following::uses(query);
      if lists > MAX_FOLLOWING {
        let error = QueryError {
          code: FeedError::TooLarge.code(),
          span: query.ast.span,
        };
        return Err(error.into());
      }
    }
  }
  events.sort_unstable();
  Ok(events)
}

/// Whether the relay URL `relay` is `own` (`wss://host`), in any spelling.
fn same_relay(relay: &str, own: &str) -> bool {
  let parsed = |url: &str| {
    let url = Url::parse(url).ok()?;
    let host = url.host_str()?.to_owned();
    let bare = url.path() == "/" && url.query().is_none();
    bare.then_some((url.scheme().to_owned(), host, url.port_or_known_default()))
  };
  parsed(own).is_some_and(|own| parsed(relay) == Some(own))
}

/// The newest event at `address` (a feed or a list), unless it has expired.
pub(crate) async fn newest(
  server: &Server,
  address: &Address,
  now: u64,
  end: Instant,
) -> Result<Option<Event>> {
  for size in [1, CANDIDATES] {
    let hits = read(server, address, size, true, end).await?;
    let found = hits.len();
    let event = hits
      .into_iter()
      .filter_map(|hit| hit.event)
      .find(|event| event.address().as_ref() == Some(address));
    if event.is_some() || found < size {
      return Ok(event.filter(|event| argus_rules::expiration(event).is_none_or(|at| at > now)));
    }
  }
  Ok(None)
}

/// The id of the newest document at `address`, without reading the document (a list of 2,000 people
/// is 150 KB). It names the event only for who has seen that event at this address: another address
/// can share the index key of a long `d`, and the event may have expired.
pub(crate) async fn newest_id(
  server: &Server,
  address: &Address,
  end: Instant,
) -> Result<Option<EventId>> {
  let hits = read(server, address, 1, false, end).await?;
  Ok(hits.first().map(|hit| hit.id))
}

async fn read(
  server: &Server,
  address: &Address,
  size: usize,
  event: bool,
  end: Instant,
) -> Result<Vec<argus_os::SearchHit>> {
  let mut filter = Filter::default();
  filter.authors = Some(vec![address.pubkey()]);
  filter.kinds = Some(vec![address.kind()]);
  filter.set_tag('d', vec![address.identifier().to_owned()]);
  let source = if event {
    serde_json::json!(["event"])
  } else {
    false.into()
  };
  let body = serde_json::json!({
    "query": {"bool": {"filter": argus_os::wire_filter(&filter)}},
    "size": size,
    "sort": [{"created_at": {"order": "desc"}}, {"id": {"order": "asc"}}],
    "track_total_hits": false,
    "_source": source,
  });
  let os = &server.os;
  let response = within(end, async {
    os.index
      .search(Some(argus_os::mapping::EVENTS_ALIAS), &body)
      .await
      .map_err(|error| os.os_failure(&error))
  })
  .await??;
  Ok(response.hits)
}

/// What a page of a query with feeds is bound to besides its text: the feeds as they were. With
/// another one the pages would not be of one search.
pub(crate) fn binding(events: &[EventId]) -> String {
  events
    .iter()
    .map(|id| format!("\0feed:{}", id.to_hex()))
    .collect()
}

/// The answer to a cursor that does not fit: a feed was changed since the page before.
pub(crate) fn changed(events: &[EventId], failure: Failure) -> Failure {
  if events.is_empty() {
    failure
  } else {
    crate::cursor::CURSOR_EXPIRED
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_relay_is_this_one_in_any_spelling() {
    let own = "wss://search.example.com";
    for relay in [
      own,
      "wss://search.example.com/",
      "WSS://Search.Example.com:443",
    ] {
      assert!(same_relay(relay, own), "{relay}");
    }
    for relay in [
      "ws://search.example.com",
      "wss://search.example.com:444",
      "wss://search.example.com/x",
      "wss://search.example.com/?x",
      "wss://example.com",
      "search.example.com",
      "",
    ] {
      assert!(!same_relay(relay, own), "{relay}");
    }
  }
}
