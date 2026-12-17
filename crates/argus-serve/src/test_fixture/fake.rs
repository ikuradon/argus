//! The in-memory search index of the tests: OpenSearch's calls on a map of documents.
//!
//! Queries are evaluated with [`argus_os::eval::matches`] on the real documents
//! ([`argus_os::document`]); words and quotes match as a normalized substring of the content,
//! which is not OpenSearch's analysis. Tests on this fake assert the protocol, limits and live
//! machinery, never matching semantics (`os_container` does that against OpenSearch).

use std::{
  collections::{BTreeMap, HashMap, VecDeque},
  sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  time::Duration,
};

use argus_nostr::{Event, EventId};
use argus_os::{
  Error, FeedDoc, LeafId, LiveIndex, MirrorState, Percolation, Pit, SearchHit, SearchResponse,
  SortKey, SourceState, TextLeaf,
};
use serde_json::{Value, json};

/// The store id of every fixture publication.
pub(crate) const STORE: &str = "fixture";

#[derive(Clone)]
struct Doc {
  event: Event,
  origin_seq: u64,
  document: Value,
}

#[derive(Default)]
struct Inner {
  docs: BTreeMap<EventId, Doc>,
  state: Option<MirrorState>,
  source: Option<SourceState>,
  alias: Option<String>,
  mapping: Option<u32>,
  pits: HashMap<String, Vec<Doc>>,
  next_pit: u64,
  leaves: BTreeMap<LeafId, String>,
  sentinel: Option<String>,
  resets: u64,
  /// Origins whose `_source` cannot be decoded: a feed that reaches one fails (`Decode`).
  damaged: std::collections::BTreeSet<u64>,
  /// Errors the next calls of an operation return, oldest first.
  failures: HashMap<&'static str, VecDeque<fn() -> Error>>,
}

#[derive(Default)]
pub(crate) struct Fake {
  inner: Mutex<Inner>,
  /// Every call fails as unreachable while set.
  pub down: AtomicBool,
  /// Percolate requests the fake reports as running (abandoned ones, for the drain).
  pub running: AtomicUsize,
  /// Added to every call, to model a slow cluster.
  pub delay: Mutex<Option<Duration>>,
}

/// Normalized text the fake compares: NFKC, case folded, without whitespace.
fn folded(text: &str) -> String {
  argus_text::normalize(text)
    .chars()
    .filter(|c| !c.is_whitespace())
    .collect()
}

/// A `match`/`match_phrase` clause on `content`: its text is a substring of the content. A text
/// with nothing left after folding matches (`zero_terms_query: all`).
fn text_matches(clause: &Value, content: &str) -> bool {
  let Some(query) = clause
    .as_object()
    .and_then(|object| object.values().next())
    .and_then(Value::as_object)
    .and_then(|fields| fields.values().next())
    .and_then(|options| options.get("query").or(Some(options)))
    .and_then(Value::as_str)
  else {
    return false;
  };
  let query = folded(query);
  query.is_empty() || folded(content).contains(&query)
}

impl Doc {
  fn new(event: Event, origin_seq: u64) -> Self {
    let indexed = argus_rules::IndexedEvent {
      event: event.clone(),
      sources: [argus_nostr::Sensitive::new("test".into())].into(),
      judge_version: 1,
      annotations: Default::default(),
    };
    Self {
      document: argus_os::document(&indexed, origin_seq, origin_seq).unwrap(),
      event,
      origin_seq,
    }
  }

  fn matches(&self, query: &Value) -> (bool, f64) {
    let content = self.event.content.expose();
    let mut score = 0.0;
    let matched = argus_os::eval::matches(query, &self.document, &mut |clause| {
      let hit = text_matches(clause, content);
      if hit {
        score += 1.0;
      }
      hit
    });
    (matched, score)
  }
}

impl Fake {
  /// A fake with the mapping of this release and no state.
  pub fn new() -> Self {
    let fake = Self::default();
    {
      let mut inner = fake.inner.lock().unwrap();
      inner.alias = Some(argus_os::mapping::events_index_name(1));
      inner.mapping = Some(argus_os::mapping::MAPPING_VERSION);
    }
    fake
  }

  async fn call(&self, op: &'static str) -> Result<(), Error> {
    let delay = *self.delay.lock().unwrap();
    if let Some(delay) = delay {
      tokio::time::sleep(delay).await;
    }
    if self.down.load(Ordering::Acquire) {
      return Err(Error::Unreachable);
    }
    let failure = self
      .inner
      .lock()
      .unwrap()
      .failures
      .get_mut(op)
      .and_then(VecDeque::pop_front);
    failure.map_or(Ok(()), |error| Err(error()))
  }

  /// The next call of `op` returns `error`.
  pub fn fail(&self, op: &'static str, error: fn() -> Error) {
    self
      .inner
      .lock()
      .unwrap()
      .failures
      .entry(op)
      .or_default()
      .push_back(error);
  }

  /// Make the document at `origin` unreadable for the live feed, until the next [`Self::publish`].
  pub fn damage(&self, origin: u64) {
    self.inner.lock().unwrap().damaged.insert(origin);
  }

  /// Drop the errors still queued for `op`.
  pub fn heal(&self, op: &'static str) {
    self.inner.lock().unwrap().failures.remove(op);
  }

  /// Make `events` (event, origin_seq) the whole index, mirrored as generation `batch`: the state
  /// and the source say the store is at the highest origin_seq.
  pub fn publish(&self, batch: u64, events: impl IntoIterator<Item = (Event, u64)>) {
    self.publish_store(STORE, batch, events);
  }

  /// [`Self::publish`] as store `store` (a rebuilt store has another id).
  pub fn publish_store(
    &self,
    store: &str,
    batch: u64,
    events: impl IntoIterator<Item = (Event, u64)>,
  ) {
    let mut inner = self.inner.lock().unwrap();
    inner.damaged.clear();
    inner.docs = events
      .into_iter()
      .map(|(event, origin)| (event.id, Doc::new(event, origin)))
      .collect();
    let max_seq = inner
      .docs
      .values()
      .map(|doc| doc.origin_seq)
      .max()
      .unwrap_or(0);
    inner.state = Some(MirrorState {
      store_id: store.into(),
      index_uuid: "fake".into(),
      generation: batch,
      max_seq,
      updated_at: crate::view::unix_now(),
    });
    inner.source = Some(SourceState {
      store_id: store.into(),
      source_max_seq: max_seq,
      updated_at: crate::view::unix_now(),
    });
  }

  /// Add `events` to the index without moving the state (the mirror indexed them; its state write
  /// is still to come).
  pub fn index(&self, events: impl IntoIterator<Item = (Event, u64)>) {
    let mut inner = self.inner.lock().unwrap();
    for (event, origin) in events {
      inner.docs.insert(event.id, Doc::new(event, origin));
    }
  }

  /// Remove `ids` from the index (a deletion the mirror applied).
  pub fn remove(&self, ids: &[EventId]) {
    let mut inner = self.inner.lock().unwrap();
    for id in ids {
      inner.docs.remove(id);
    }
  }

  pub fn set_source(&self, source: Option<SourceState>) {
    self.inner.lock().unwrap().source = source;
  }

  pub fn set_mapping(&self, version: Option<u32>) {
    self.inner.lock().unwrap().mapping = version;
  }

  /// PITs open.
  pub fn open_pits(&self) -> usize {
    self.inner.lock().unwrap().pits.len()
  }

  pub async fn get_state(&self) -> Result<Option<MirrorState>, Error> {
    self.call("state").await?;
    Ok(self.inner.lock().unwrap().state.clone())
  }

  pub async fn get_source(&self) -> Result<Option<SourceState>, Error> {
    self.call("source").await?;
    Ok(self.inner.lock().unwrap().source.clone())
  }

  pub async fn alias_target(&self) -> Result<Option<String>, Error> {
    self.call("alias").await?;
    Ok(self.inner.lock().unwrap().alias.clone())
  }

  pub async fn mapping_version(&self, _index: &str) -> Result<Option<u32>, Error> {
    self.call("mapping").await?;
    Ok(self.inner.lock().unwrap().mapping)
  }

  pub async fn search(&self, _index: Option<&str>, body: &Value) -> Result<SearchResponse, Error> {
    self.call("search").await?;
    let inner = self.inner.lock().unwrap();
    let pit = body.pointer("/pit/id").and_then(Value::as_str);
    let docs: Vec<Doc> = match pit {
      Some(id) => inner.pits.get(id).cloned().ok_or_else(|| Error::Status {
        status: 404,
        kind: Some("search_context_missing_exception".into()),
        reason: None,
      })?,
      None => inner.docs.values().cloned().collect(),
    };
    drop(inner);
    let relevance = body
      .get("sort")
      .and_then(Value::as_array)
      .and_then(|sort| sort.first())
      .is_some_and(|first| first.get("_score").is_some());
    let mut hits: Vec<(SortKey, &Doc)> = docs
      .iter()
      .filter_map(|doc| {
        let (matched, score) = doc.matches(&body["query"]);
        matched.then(|| {
          (
            SortKey {
              score: relevance.then_some(score),
              created_at: doc.event.created_at,
              id: doc.event.id,
            },
            doc,
          )
        })
      })
      .collect();
    let order = |a: &SortKey, b: &SortKey| {
      b.score
        .unwrap_or(0.0)
        .total_cmp(&a.score.unwrap_or(0.0))
        .then(b.created_at.cmp(&a.created_at))
        .then(a.id.cmp(&b.id))
    };
    hits.sort_by(|a, b| order(&a.0, &b.0));
    if let Some(after) = body.get("search_after").and_then(Value::as_array) {
      let mode = if relevance {
        argus_os::Sort::Relevance
      } else {
        argus_os::Sort::Newest
      };
      let after = SortKey::from_sort_values(mode, after).ok_or(Error::Decode)?;
      hits.retain(|(key, _)| order(key, &after).is_gt());
    }
    let from = body.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
    let size = body.get("size").and_then(Value::as_u64).unwrap_or(10) as usize;
    let source = body.get("_source") != Some(&Value::Bool(false));
    Ok(SearchResponse {
      hits: hits
        .into_iter()
        .skip(from)
        .take(size)
        .map(|(key, doc)| SearchHit {
          id: doc.event.id,
          key,
          event: source.then(|| doc.event.clone()),
          origin_seq: source.then_some(doc.origin_seq),
        })
        .collect(),
      pit_id: pit.map(str::to_owned),
      took_ms: 0,
    })
  }

  pub async fn count(&self, _index: &str, query: &Value) -> Result<u64, Error> {
    self.call("count").await?;
    let inner = self.inner.lock().unwrap();
    Ok(
      inner
        .docs
        .values()
        .filter(|doc| doc.matches(query).0)
        .count() as u64,
    )
  }

  pub async fn feed(&self, after: u64, upto: u64, size: usize) -> Result<Vec<FeedDoc>, Error> {
    self.call("feed").await?;
    let inner = self.inner.lock().unwrap();
    let mut docs: Vec<_> = inner
      .docs
      .values()
      .filter(|doc| doc.origin_seq > after && doc.origin_seq <= upto)
      .map(|doc| FeedDoc {
        origin_seq: doc.origin_seq,
        event: doc.event.clone(),
      })
      .collect();
    docs.sort_by_key(|doc| doc.origin_seq);
    docs.truncate(size);
    if docs
      .iter()
      .any(|doc| inner.damaged.contains(&doc.origin_seq))
    {
      return Err(Error::Decode);
    }
    Ok(docs)
  }

  pub async fn open_pit(&self, _index: &str, keep_alive: Duration) -> Result<Pit, Error> {
    self.call("open_pit").await?;
    let mut inner = self.inner.lock().unwrap();
    inner.next_pit += 1;
    let id = format!("pit-{}", inner.next_pit);
    let docs = inner.docs.values().cloned().collect();
    inner.pits.insert(id.clone(), docs);
    Ok(Pit { id, keep_alive })
  }

  pub async fn close_pit(&self, pit: &Pit) -> Result<(), Error> {
    self.call("close_pit").await?;
    self.inner.lock().unwrap().pits.remove(&pit.id);
    Ok(())
  }

  pub async fn find_empty_leaf<'a>(
    &self,
    leaves: &'a [TextLeaf],
  ) -> Result<Option<&'a TextLeaf>, Error> {
    self.call("analyze").await?;
    Ok(leaves.iter().find(|leaf| folded(&leaf.text).is_empty()))
  }

  pub async fn reset_live(&self) -> Result<LiveIndex, Error> {
    self.call("reset_live").await?;
    let mut inner = self.inner.lock().unwrap();
    inner.resets += 1;
    let sentinel = format!("sentinel-fake-{}", inner.resets);
    inner.leaves.clear();
    inner.sentinel = Some(sentinel.clone());
    Ok(LiveIndex {
      uuid: "fake-live".into(),
      sentinel,
    })
  }

  pub async fn put_leaves(&self, leaves: &[(LeafId, String)]) -> Result<(), Error> {
    self.call("put_leaves").await?;
    let mut inner = self.inner.lock().unwrap();
    if inner.sentinel.is_none() {
      return Err(Error::Status {
        status: 404,
        kind: Some("index_not_found_exception".into()),
        reason: None,
      });
    }
    for (id, text) in leaves {
      inner.leaves.insert(id.clone(), text.clone());
    }
    Ok(())
  }

  pub async fn delete_leaves(&self, ids: &[LeafId]) -> Result<(), Error> {
    self.call("delete_leaves").await?;
    let mut inner = self.inner.lock().unwrap();
    for id in ids {
      inner.leaves.remove(id);
    }
    Ok(())
  }

  pub async fn percolate(
    &self,
    documents: &[Value],
    _registered: usize,
    sentinel: &str,
  ) -> Result<Percolation, Error> {
    self.call("percolate").await?;
    let inner = self.inner.lock().unwrap();
    if inner.sentinel.as_deref() != Some(sentinel) {
      return Err(Error::SentinelMissing);
    }
    let mut result = Percolation::default();
    for (id, text) in &inner.leaves {
      let query = argus_os::leaf_query(text, false);
      let slots: Vec<usize> = documents
        .iter()
        .enumerate()
        .filter(|(_, document)| {
          let content = document["content"].as_str().unwrap_or_default();
          argus_os::eval::matches(&query, document, &mut |clause| {
            text_matches(clause, content)
          })
        })
        .map(|(slot, _)| slot)
        .collect();
      if !slots.is_empty() {
        result.matches.insert(id.clone(), slots);
      }
    }
    Ok(result)
  }

  pub async fn percolates_running(&self) -> Result<usize, Error> {
    self.call("tasks").await?;
    Ok(self.running.load(Ordering::Acquire))
  }
}

#[test]
fn the_fake_searches_pages_and_percolates() {
  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();
  rt.block_on(async {
    use crate::test_fixture::event;
    let fake = Fake::new();
    let cat = event("猫が好き", 1, 200, &[]);
    let dog = event("犬が好き", 1, 100, &[]);
    fake.publish(3, [(cat.clone(), 1), (dog.clone(), 2)]);
    let keys = BTreeMap::new();
    let context = argus_os::Context {
      now: 1,
      keys: &keys,
    };
    let parsed = argus_query::parse("好き").unwrap();
    let translation =
      argus_os::translate(&parsed, &argus_nostr::Filter::default(), &context, Some(2)).unwrap();
    let body = argus_os::search_body(&translation, argus_os::Sort::Newest, 1, None, None);
    let first = fake.search(None, &body).await.unwrap();
    assert_eq!(first.hits[0].event.as_ref().unwrap().id, cat.id);
    let body = argus_os::search_body(
      &translation,
      argus_os::Sort::Newest,
      5,
      Some(&first.hits[0].key),
      None,
    );
    let next = fake.search(None, &body).await.unwrap();
    assert_eq!(next.hits.len(), 1);
    assert_eq!(next.hits[0].id, dog.id);
    assert_eq!(fake.count("a", &translation.query).await.unwrap(), 2);
    assert_eq!(
      fake
        .feed(1, 2, 10)
        .await
        .unwrap()
        .iter()
        .map(|doc| doc.event.id)
        .collect::<Vec<_>>(),
      [dog.id]
    );
    let live = fake.reset_live().await.unwrap();
    let leaf = argus_os::leaf_id("猫");
    fake
      .put_leaves(&[(leaf.clone(), "猫".into())])
      .await
      .unwrap();
    let docs = [
      argus_os::percolate_document(&dog),
      argus_os::percolate_document(&cat),
    ];
    let percolation = fake.percolate(&docs, 1, &live.sentinel).await.unwrap();
    assert_eq!(percolation.matches[&leaf], [1]);
    let _ = json!({});
  });
}
