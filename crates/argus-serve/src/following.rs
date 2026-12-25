//! The people of `following:` and `in:`. `following:` (design §4.2) means the authors a pubkey
//! follows, from the newest follow list (kind 3) of that pubkey in the index; `in:` the members of
//! a list ([`argus_query::is_people_list`]). The index keeps only the newest version of a list (the
//! mirror deletes a replaced one), so the lookup is not bounded by P: a page after a replacement
//! reads the new list. The list's `p` tags that are 64-hex pubkeys, distinct, become a
//! [`PubkeySet`]; encrypted entries are not read.
//!
//! A pubkey without a follow list (or with an expired one) matches nothing (warning
//! [`FOLLOWING_UNKNOWN`] on HTTP). A list of `in:` that is not there or names nobody is an error:
//! `-in:` of it would otherwise match everybody.
//!
//! What a request reads and sends is bounded: at most [`FOLLOWING_LISTS_MAX`] follow lists and
//! [`LISTS_MAX`] other lists of [`KEYS_MAX`] keys together. Sets are cached by their event id, so
//! the pages of one cursor and the subscriptions of one list share a set; of a cached list of `in:`
//! only the id is read again. Neither the pubkeys, the
//! addresses nor the lists are logged.

use std::{
  collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
  sync::{Arc, Mutex},
  time::Instant,
};

use argus_nostr::{Address, Event, EventId, Pubkey};
use argus_os::{People, PubkeySet};
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate, Span};

use crate::{
  Failure, Result, Server,
  os::{OsBackend, within},
  search::Keys,
  view::UNSUPPORTED_OPERATOR,
};

/// The most authors a follow list may name. 1 MiB of kind 3 (`kind3_event_bytes`) holds about
/// 13,000 `p` tags, so this is above every list ingest admits.
pub(crate) const FOLLOWING_MAX: usize = 20_000;
/// A `following:` pubkey has no follow list in the index (no match).
pub(crate) const FOLLOWING_UNKNOWN: &str = "following_unknown";
/// The most distinct `following:` pubkeys one request resolves (an HTTP page, or a REQ or COUNT
/// over all its filters).
pub(crate) const FOLLOWING_LISTS_MAX: usize = 4;
/// The most distinct lists of `in:` one request resolves.
pub(crate) const LISTS_MAX: usize = 8;
/// The most keys of all the lists one request resolves, and the most that its `in:` send to
/// OpenSearch, where each use counts its whole list.
pub(crate) const KEYS_MAX: usize = 40_000;
pub(crate) const FOLLOWING_TOO_LARGE: Failure = Failure::new(
  400,
  "following_too_large",
  "invalid: the follow list is too large",
);
pub(crate) const FOLLOWING_TOO_MANY: Failure = Failure::new(
  400,
  "following_too_large",
  "invalid: too many follow lists in one request",
);
const LIST_NOT_FOUND: Failure = Failure::new(422, "list_not_found", "invalid: list not found");
const LIST_EMPTY: Failure = Failure::new(
  422,
  "list_empty",
  "invalid: the list names nobody in public",
);
const LIST_TOO_LARGE: Failure = Failure::new(
  422,
  "list_too_large",
  "invalid: too many lists (8) or people in them (40000) in one request",
);
/// Distinct lists kept, least recently used dropped first. A set of [`FOLLOWING_MAX`] keys takes
/// about 1.1 MB (hash buckets round up to a power of two), so the cache holds at most ~35 MB.
const CACHED_LISTS: usize = 32;

/// The resolved lists of a request.
pub(crate) type Following = BTreeMap<People, Arc<PubkeySet>>;

/// The lists `query` needs, with the place of the first use and the number of uses. Of NIP-05 ids
/// those resolved by `keys` (an unresolved one is left to the translation, which rejects it).
fn wanted(query: &ParsedQuery, keys: &Keys, out: &mut BTreeMap<People, (Span, usize)>) {
  fn walk(expr: &Expr, keys: &Keys, out: &mut BTreeMap<People, (Span, usize)>) {
    match &expr.kind {
      ExprKind::Predicate { predicate } => {
        let people = match predicate {
          Predicate::Following(argus_query::Author::Pubkey(key)) => Some(People::Follows(*key)),
          Predicate::Following(argus_query::Author::Nip05(id)) => {
            keys.get(id).copied().map(People::Follows)
          }
          Predicate::In(address) => Some(People::List(address.clone())),
          _ => None,
        };
        if let Some(people) = people {
          out.entry(people).or_insert((expr.span, 0)).1 += 1;
        }
      }
      ExprKind::Not { child } => walk(child, keys, out),
      ExprKind::And { children } | ExprKind::Or { children } => {
        for child in children {
          walk(child, keys, out);
        }
      }
    }
  }
  walk(&query.ast, keys, out);
}

/// The lists `query` needs ([`wanted`]).
pub(crate) fn people(query: &ParsedQuery, keys: &Keys) -> BTreeSet<People> {
  let mut out = BTreeMap::new();
  wanted(query, keys, &mut out);
  out.into_keys().collect()
}

/// How many `following:` `query` has (also under a negation or an OR).
pub(crate) fn uses(query: &ParsedQuery) -> usize {
  fn walk(expr: &Expr) -> usize {
    match &expr.kind {
      ExprKind::Predicate { predicate } => {
        usize::from(matches!(predicate, Predicate::Following(_)))
      }
      ExprKind::Not { child } => walk(child),
      ExprKind::And { children } | ExprKind::Or { children } => children.iter().map(walk).sum(),
    }
  }
  walk(&query.ast)
}

/// The people of a list: its `p` tags that are 64-hex pubkeys, distinct.
pub(crate) fn followed(list: &Event) -> Result<PubkeySet> {
  let mut keys = std::collections::HashSet::new();
  for tag in &list.tags {
    if let [name, value, ..] = tag.as_slice()
      && name == "p"
      && value.len() == 64
      && value
        .bytes()
        .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
      && let Ok(key) = value.parse::<Pubkey>()
    {
      keys.insert(key);
      if keys.len() > FOLLOWING_MAX {
        return Err(FOLLOWING_TOO_LARGE);
      }
    }
  }
  Ok(PubkeySet::new(keys))
}

#[derive(Default)]
pub(crate) struct FollowLists {
  cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
  sets: HashMap<EventId, Cached>,
  order: VecDeque<EventId>,
}

/// The people of one event, with what decides whether the event still counts.
#[derive(Clone)]
struct Cached {
  set: Arc<PubkeySet>,
  address: Option<Address>,
  expiration: Option<u64>,
}

/// The newest version of a list, or its people when that version is cached.
enum Read {
  Event(Event),
  Known(Arc<PubkeySet>),
}

pub(crate) struct Resolved {
  pub following: Following,
  /// A pubkey had no follow list.
  pub unknown: bool,
}

impl FollowLists {
  /// The newest lists of `queries` (all of one request), visible at `now`. A pubkey without a
  /// follow list gets an empty set. Requests over the limits are refused before the lists are read
  /// where their number says so, and before anything is searched with them otherwise.
  pub async fn resolve<'a>(
    &self,
    server: &Server,
    queries: impl IntoIterator<Item = &'a ParsedQuery>,
    keys: &Keys,
    now: u64,
    end: Instant,
  ) -> Result<Resolved> {
    let mut wants = BTreeMap::new();
    for query in queries {
      wanted(query, keys, &mut wants);
    }
    let count_follows = |result: &str| {
      let counter = &server.metrics.following_lists;
      counter.with_label_values(&[result]).inc();
    };
    let count_list = |result: &str| {
      let counter = &server.metrics.lists;
      counter.with_label_values(&[result]).inc();
    };
    let lists: Vec<Span> = wants
      .iter()
      .filter(|(people, _)| matches!(people, People::List(_)))
      .map(|(_, (span, _))| *span)
      .collect();
    if let Some(span) = lists.first().filter(|_| !server.limits.config.lists) {
      return Err(UNSUPPORTED_OPERATOR.at(*span));
    }
    if wants.len() - lists.len() > FOLLOWING_LISTS_MAX {
      count_follows("too_large");
      return Err(FOLLOWING_TOO_MANY);
    }
    if let Some(span) = lists.get(LISTS_MAX) {
      count_list("too_large");
      return Err(LIST_TOO_LARGE.at(*span));
    }
    let read = futures_util::future::try_join_all(wants.keys().map(|people| async move {
      match people {
        People::Follows(author) => {
          let list = self.newest(&server.os, author, now, end).await?;
          Ok(list.map(Read::Event))
        }
        People::List(address) => self.list(server, address, now, end).await,
      }
    }))
    .await?;
    let mut following = Following::new();
    let mut unknown = false;
    let (mut distinct, mut sent) = (0, 0);
    for ((people, (span, uses)), event) in wants.into_iter().zip(read) {
      let list = matches!(people, People::List(_));
      let count = |result: &str| {
        if list {
          count_list(result);
        } else {
          count_follows(result);
        }
      };
      let set = match event {
        Some(read) => {
          let (set, cached) = match read {
            Read::Event(event) => self.set_of(&event),
            Read::Known(set) => Ok((set, true)),
          }
          .map_err(|failure| {
            count("too_large");
            if list {
              LIST_TOO_LARGE.at(span)
            } else {
              failure
            }
          })?;
          if list && set.is_empty() {
            count("empty");
            return Err(LIST_EMPTY.at(span));
          }
          count(if cached { "hit" } else { "miss" });
          set
        }
        None if list => {
          count("not_found");
          return Err(LIST_NOT_FOUND.at(span));
        }
        None => {
          count("unknown");
          unknown = true;
          Arc::new(PubkeySet::default())
        }
      };
      distinct += set.len();
      if list {
        sent += set.len() * uses;
      }
      if distinct > KEYS_MAX || sent > KEYS_MAX {
        count("too_large");
        return Err(if list {
          LIST_TOO_LARGE.at(span)
        } else {
          FOLLOWING_TOO_MANY
        });
      }
      following.insert(people, set);
    }
    Ok(Resolved { following, unknown })
  }

  /// The newest version of the list at `address`, unless it expired: its people when it is cached.
  async fn list(
    &self,
    server: &Server,
    address: &Address,
    now: u64,
    end: Instant,
  ) -> Result<Option<Read>> {
    if self.cache.lock().unwrap().has(address) {
      let Some(id) = crate::feeds::newest_id(server, address, end).await? else {
        return Ok(None);
      };
      if let Some(cached) = self.cache.lock().unwrap().get(&id)
        && cached.address.as_ref() == Some(address)
      {
        let live = cached.expiration.is_none_or(|at| at > now);
        return Ok(live.then_some(Read::Known(cached.set)));
      }
    }
    let event = crate::feeds::newest(server, address, now, end).await?;
    Ok(event.map(Read::Event))
  }

  /// The newest follow list of `author` in the index, unless it expired.
  async fn newest(
    &self,
    os: &OsBackend,
    author: &Pubkey,
    now: u64,
    end: Instant,
  ) -> Result<Option<Event>> {
    let body = serde_json::json!({
      "query": {"bool": {"filter": [
        {"term": {"pubkey": author.to_hex()}},
        {"term": {"kind": argus_os::FOLLOW_KIND}},
      ]}},
      "size": 1,
      "sort": [{"created_at": {"order": "desc"}}, {"id": {"order": "asc"}}],
      "track_total_hits": false,
      "_source": ["event"],
    });
    let response = within(end, async {
      os.index
        .search(Some(argus_os::mapping::EVENTS_ALIAS), &body)
        .await
        .map_err(|error| os.os_failure(&error))
    })
    .await??;
    Ok(
      response
        .hits
        .into_iter()
        .next()
        .and_then(|hit| hit.event)
        .filter(|list| {
          list.kind == argus_os::FOLLOW_KIND
            && list.pubkey == *author
            && argus_rules::expiration(list).is_none_or(|at| at > now)
        }),
    )
  }

  /// The set of `list` and whether it came from the cache.
  fn set_of(&self, list: &Event) -> Result<(Arc<PubkeySet>, bool)> {
    if let Some(cached) = self.cache.lock().unwrap().get(&list.id) {
      return Ok((cached.set, true));
    }
    let set = Arc::new(followed(list)?);
    let cached = Cached {
      set: Arc::clone(&set),
      address: list.address(),
      expiration: argus_rules::expiration(list),
    };
    self.cache.lock().unwrap().put(list.id, cached);
    Ok((set, false))
  }
}

impl Cache {
  /// Whether some version of the list at `address` is cached.
  fn has(&self, address: &Address) -> bool {
    let mut cached = self.sets.values();
    cached.any(|cached| cached.address.as_ref() == Some(address))
  }

  fn get(&mut self, id: &EventId) -> Option<Cached> {
    let cached = self.sets.get(id)?.clone();
    if let Some(at) = self.order.iter().position(|cached| cached == id) {
      self.order.remove(at);
    }
    self.order.push_back(*id);
    Some(cached)
  }

  fn put(&mut self, id: EventId, cached: Cached) {
    if self.sets.insert(id, cached).is_none() {
      self.order.push_back(id);
      while self.order.len() > CACHED_LISTS {
        if let Some(old) = self.order.pop_front() {
          self.sets.remove(&old);
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use argus_nostr::{Sensitive, Signature};

  use super::*;

  fn list(tags: Vec<Vec<String>>) -> Event {
    Event {
      id: EventId::from_bytes([1; 32]),
      pubkey: Pubkey::from_bytes([2; 32]),
      created_at: 1,
      kind: 3,
      tags,
      content: Sensitive::new(String::new()),
      sig: Signature::from_bytes([0; 64]),
    }
  }

  fn p(value: &str) -> Vec<String> {
    vec!["p".into(), value.into()]
  }

  #[test]
  fn a_list_names_its_distinct_hex_p_tags() {
    let a = "ab".repeat(32);
    let b = "cd".repeat(32);
    let set = followed(&list(vec![
      p(&a),
      p(&a),
      vec!["p".into(), b.clone(), "wss://relay".into(), "pet".into()],
      p(&"AB".repeat(32)),
      p("npub1xyz"),
      p(&"ab".repeat(31)),
      vec!["e".into(), "ef".repeat(32)],
      vec!["p".into()],
    ]))
    .unwrap();
    assert_eq!(set.len(), 2);
    assert!(set.contains(&a.parse().unwrap()) && set.contains(&b.parse().unwrap()));
  }

  #[test]
  fn a_list_above_the_cap_is_refused() {
    let tags: Vec<_> = (0..=FOLLOWING_MAX)
      .map(|n| p(&format!("{n:064x}")))
      .collect();
    assert_eq!(
      followed(&list(tags[..FOLLOWING_MAX].to_vec()))
        .unwrap()
        .len(),
      FOLLOWING_MAX
    );
    assert_eq!(
      followed(&list(tags)).unwrap_err().code,
      FOLLOWING_TOO_LARGE.code
    );
  }

  #[test]
  fn following_terms_name_their_authors() {
    let key: Pubkey = "ab".repeat(32).parse().unwrap();
    let other: Pubkey = "cd".repeat(32).parse().unwrap();
    let id = argus_query::Nip05 {
      name: "a".into(),
      domain: "x.org".into(),
    };
    let keys: Keys = [(id, other)].into_iter().collect();
    let query = argus_query::parse(&format!(
      "猫 following:{} -following:a@x.org following:b@x.org",
      "ab".repeat(32)
    ))
    .unwrap();
    assert_eq!(
      people(&query, &keys),
      BTreeSet::from([key, other].map(People::Follows)),
      "an unresolved id is left out"
    );
  }

  #[test]
  fn every_use_of_a_list_counts() {
    let list = format!("in:a:30000:{}:x", "ab".repeat(32));
    let mut wants = BTreeMap::new();
    for q in [format!("猫 {list}"), format!("犬 -({list} OR {list})")] {
      wanted(&argus_query::parse(&q).unwrap(), &Keys::new(), &mut wants);
    }
    let (span, uses) = wants.into_values().next().unwrap();
    assert_eq!((span.start, uses), ("猫 ".len(), 3));
  }

  #[test]
  fn the_cache_drops_the_least_recently_used_list() {
    let mut cache = Cache::default();
    let id = |n: u8| EventId::from_bytes([n; 32]);
    let cached = || Cached {
      set: Arc::new(PubkeySet::default()),
      address: None,
      expiration: None,
    };
    for n in 0..CACHED_LISTS as u8 {
      cache.put(id(n), cached());
    }
    assert!(cache.get(&id(0)).is_some(), "used again");
    cache.put(id(200), cached());
    assert!(cache.get(&id(0)).is_some());
    assert!(cache.get(&id(1)).is_none(), "the least recently used");
    assert_eq!(cache.sets.len(), CACHED_LISTS);
    assert_eq!(cache.order.len(), CACHED_LISTS);
  }
}
