//! A thin async OpenSearch client over hyper (HTTP/1.1, keep-alive pool).
//!
//! Only `http://` URLs are accepted: OpenSearch runs on an internal network of its own clients. With
//! its security plugin on, every request carries the account of [`Config::credentials`]; without the
//! plugin OpenSearch ignores the header. TLS would hook in at [`Client::new`].

use std::{path::Path, time::Duration};

use argus_nostr::{Event, EventId};
use base64::Engine as _;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, body::Bytes, header};
use hyper_util::{
  client::legacy::{Client as HttpClient, connect::HttpConnector},
  rt::TokioExecutor,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
  document::nfkc,
  mapping::{
    EVENTS_ALIAS, GRAM_QUERY_ANALYZER, LIVE_INDEX, SENTINEL, SOURCE_DOC, STATE_DOC, STATE_INDEX,
    SYMBOL_ANALYZER, UNI_ANALYZER, events_index_body, live_index_body, state_index_body,
  },
  translate::{LeafId, Sort, SortKey, TextLeaf},
};

/// Client settings.
#[derive(Clone, Debug)]
pub struct Config {
  /// Base URL, e.g. `http://opensearch:9200`. `https` is rejected (see the module docs).
  pub url: String,
  /// Whole-request timeout (connect, send, read the body).
  pub timeout: Duration,
  /// TCP connect timeout.
  pub connect_timeout: Duration,
  /// The account; None sends no `authorization` header.
  pub credentials: Option<Credentials>,
}

/// An account of OpenSearch's security plugin (HTTP basic). Its `Debug` hides it.
#[derive(Clone, Debug)]
pub struct Credentials(header::HeaderValue);

impl Credentials {
  /// Read the file's one line, `user:password`. The error never holds what the file says.
  pub fn read(path: &Path) -> std::io::Result<Self> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not one user:password");
    let text = std::fs::read_to_string(path)?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let filled = |(user, password): (&str, &str)| !user.is_empty() && !password.is_empty();
    if line.contains(char::is_whitespace) || !line.split_once(':').is_some_and(filled) {
      return Err(invalid());
    }
    let value = format!("Basic {}", base64::prelude::BASE64_STANDARD.encode(line));
    let mut value = header::HeaderValue::from_str(&value).map_err(|_| invalid())?;
    value.set_sensitive(true);
    Ok(Self(value))
  }
}

impl Default for Config {
  fn default() -> Self {
    Self {
      url: "http://127.0.0.1:9200".into(),
      timeout: Duration::from_secs(2),
      connect_timeout: Duration::from_millis(500),
      credentials: None,
    }
  }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
  /// The configured URL is not an `http://` base URL.
  #[error("invalid OpenSearch URL")]
  Url,
  /// Connect or I/O failure.
  #[error("OpenSearch unreachable")]
  Unreachable,
  /// The request did not finish within the timeout.
  #[error("OpenSearch timed out")]
  Timeout,
  /// A non-success status. `kind` is the first `error.root_cause[].type`, else `error.type`.
  #[error("OpenSearch status {status}")]
  Status {
    status: u16,
    kind: Option<String>,
    reason: Option<String>,
  },
  /// A response that does not have the expected shape.
  #[error("invalid OpenSearch response")]
  Decode,
  /// A search that timed out or lost shards (`allow_partial_search_results=false` should make
  /// OpenSearch fail instead, this catches the rest).
  #[error("incomplete OpenSearch result")]
  Incomplete,
  /// A percolate response without the sentinel: the stored leaves are gone.
  #[error("percolator sentinel missing")]
  SentinelMissing,
}

impl Error {
  /// Worth retrying with backoff: unreachable, timeout, 429 and 5xx.
  pub fn is_retryable(&self) -> bool {
    match self {
      Self::Unreachable | Self::Timeout | Self::Incomplete => true,
      Self::Status { status, .. } => *status == 429 || *status >= 500,
      Self::Url | Self::Decode | Self::SentinelMissing => false,
    }
  }

  /// The percolator index is gone, replaced or not ours: our sentinel is missing, the index does
  /// not exist, or it has no percolator `query` field. Re-create it and register the leaves again.
  pub fn is_live_index_lost(&self) -> bool {
    match self {
      Self::SentinelMissing => true,
      Self::Status {
        kind: Some(kind),
        reason,
        ..
      } => {
        kind == "index_not_found_exception"
          || (kind == "query_shard_exception"
            && reason
              .as_deref()
              .is_some_and(|reason| reason.contains("field [query]")))
      }
      _ => false,
    }
  }

  /// OpenSearch could not build the percolate query from the request's documents: a 400 that a
  /// document causes (e.g. its analysis produced backwards offsets), not the index.
  pub fn is_document_rejected(&self) -> bool {
    !self.is_live_index_lost()
      && matches!(self, Self::Status { status: 400, reason: Some(reason), .. }
        if reason.starts_with("failed to create query"))
  }

  /// The PIT of a relevance cursor expired or was closed (map to 409 `cursor_expired`).
  pub fn is_pit_missing(&self) -> bool {
    matches!(self, Self::Status { kind: Some(kind), .. } if kind == "search_context_missing_exception")
  }
}

/// One bulk action on the event index. `_id` is the hex event id.
#[derive(Clone, Debug)]
pub enum BulkOp {
  /// Index `document` with external version `version` (the doc's `seq`). An existing equal or
  /// newer version answers 409, reported as [`BulkOutcome::VersionConflict`].
  Index {
    id: EventId,
    version: u64,
    document: Value,
  },
  /// Delete with `version_type=external_gte` at `version`: removes a doc whose version is at most
  /// `version`, so a pure-deletion generation (same `max_seq`) still deletes.
  Delete { id: EventId, version: u64 },
}

/// The per-item result of a bulk request, in request order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BulkItem {
  /// `_id` of the item.
  pub id: String,
  pub status: u16,
  pub outcome: BulkOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BulkOutcome {
  /// 200/201.
  Done,
  /// 409: an equal or newer version is already there (success for the mirror).
  VersionConflict,
  /// 404 on delete: already gone (success for the mirror).
  NotFound,
  /// 429/5xx: retry with backoff.
  Retry,
  /// Other 4xx: permanent; count and skip. Carries `error.type: error.reason`.
  Rejected(String),
}

/// The percolator index after a reset: its uuid and the id of its sentinel, unique per reset, so
/// a reset by anyone else is seen as a missing sentinel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveIndex {
  pub uuid: String,
  pub sentinel: String,
}

/// A sentinel id no other reset produces: `sentinel-` and 24 hex digits of a hash of the time,
/// the process id and a per-process random key.
fn new_sentinel() -> String {
  use std::hash::{BuildHasher, Hasher};

  use sha2::Digest;

  let mut random = std::collections::hash_map::RandomState::new().build_hasher();
  random.write_u32(std::process::id());
  let nanos = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap_or_default()
    .as_nanos();
  let mut hash = sha2::Sha256::new();
  hash.update(nanos.to_le_bytes());
  hash.update(random.finish().to_le_bytes());
  hash.update(std::process::id().to_le_bytes());
  format!("{SENTINEL}-{}", hex::encode(&hash.finalize()[..12]))
}

/// A point in time for relevance paging.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pit {
  pub id: String,
  pub keep_alive: Duration,
}

/// One hit: the event id, its sort key and, from `_source`, the event and its `origin_seq`
/// (absent when the body asked for no `_source`, or the index has none).
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
  pub id: EventId,
  pub key: SortKey,
  pub event: Option<Event>,
  pub origin_seq: Option<u64>,
  /// The query spans of the text leaves it matched (`matched_queries`, see
  /// [`crate::translate::named`]).
  pub matched: Vec<argus_query::Span>,
}

/// One hit of [`Client::select`].
#[derive(Clone, Debug, PartialEq)]
pub struct SelectHit {
  pub event: Event,
  pub origin_seq: u64,
  /// The Laya version of its scores; None before it is scored.
  pub ml: Option<String>,
  /// The ruri version of its embedding; None before it is embedded (mapping 6).
  pub emb_v: Option<String>,
  /// The hit's sort values (`search_after` of the next page).
  pub sort: Vec<Value>,
}

/// One document of the change feed: an event and its `origin_seq`.
#[derive(Clone, Debug, PartialEq)]
pub struct FeedDoc {
  pub origin_seq: u64,
  pub event: Event,
}

/// A profile (kind 0) as [`Client::profiles`] reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
  pub origin_seq: u64,
  pub pubkey: argus_nostr::Pubkey,
  pub created_at: u64,
  pub content: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchResponse {
  pub hits: Vec<SearchHit>,
  /// The PIT id to use for the next page (OpenSearch may renew it).
  pub pit_id: Option<String>,
  pub took_ms: u64,
}

/// The percolate result: for each matching leaf, the slots (indexes into the sent documents) it
/// matches. The sentinel is checked and removed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Percolation {
  pub matches: std::collections::BTreeMap<LeafId, Vec<usize>>,
}

/// The mirror state document (`argus-mirror-state/_doc/state`), written by the mirror only after
/// a bulk succeeded and `_refresh` returned.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MirrorState {
  /// The Argus store identity (`CommitPayload::store_id`) the mirror read from.
  pub store_id: String,
  /// The uuid of the concrete event index the alias pointed at.
  pub index_uuid: String,
  /// The last fully mirrored generation.
  pub generation: u64,
  /// Its `max_seq`. Serve bounds initial searches with `origin_seq <= min(this, own max_seq)`.
  pub max_seq: u64,
  /// When the mirror wrote this state (Unix seconds), on every write. 0 when absent (a state
  /// written before the field existed), which serve treats as behind.
  #[serde(default)]
  pub updated_at: u64,
}

/// The source document (`argus-mirror-state/_doc/source`): how far the store the mirror reads from
/// is. Written by one writer as a whole document, never by the writer of [`MirrorState`], so
/// neither can overwrite the other's fields. Serve compares it with the mirror state to tell how
/// far the index is behind; one of another store says nothing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceState {
  /// The Argus store identity (`CommitPayload::store_id`).
  pub store_id: String,
  /// The highest `seq` the store has published.
  pub source_max_seq: u64,
  /// When this was written (Unix seconds).
  pub updated_at: u64,
}

/// The client. Cheap to clone; clones share the connection pool.
#[derive(Clone)]
pub struct Client {
  http: HttpClient<HttpConnector, Full<Bytes>>,
  /// The base URL without a trailing slash.
  base: String,
  timeout: Duration,
  credentials: Option<Credentials>,
}

impl std::fmt::Debug for Client {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Client")
  }
}

impl Client {
  pub fn new(config: Config) -> Result<Self, Error> {
    let url = url::Url::parse(&config.url).map_err(|_| Error::Url)?;
    if url.scheme() != "http"
      || url.host_str().is_none()
      || !url.username().is_empty()
      || url.password().is_some()
      || url.query().is_some()
      || url.fragment().is_some()
    {
      return Err(Error::Url);
    }
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(config.connect_timeout));
    connector.set_nodelay(true);
    let http = HttpClient::builder(TokioExecutor::new())
      .pool_idle_timeout(Duration::from_secs(30))
      .build(connector);
    Ok(Self {
      http,
      base: url.as_str().trim_end_matches('/').to_owned(),
      timeout: config.timeout,
      credentials: config.credentials,
    })
  }

  /// Create `name` with [`crate::mapping::events_index_body`] unless it exists. Returns its uuid.
  pub async fn ensure_events_index(&self, name: &str) -> Result<String, Error> {
    self.create_index(name, events_index_body()).await?;
    self.index_uuid(name).await?.ok_or(Error::Decode)
  }

  /// Create [`STATE_INDEX`] unless it exists (production runs with `auto_create_index=false`),
  /// and add any field it lacks (the mapping is strict and only ever gains fields).
  pub async fn ensure_state_index(&self) -> Result<(), Error> {
    let body = state_index_body();
    self.create_index(STATE_INDEX, body.clone()).await?;
    self
      .send(
        Method::PUT,
        &format!("/{STATE_INDEX}/_mapping"),
        Some(Body::Json(body["mappings"].clone())),
      )
      .await
      .map(drop)
  }

  /// `PUT /{name}` with `body`; an existing index is success (its settings are not compared).
  pub async fn create_index(&self, name: &str, body: Value) -> Result<(), Error> {
    match self
      .send(Method::PUT, &format!("/{name}"), Some(Body::Json(body)))
      .await
    {
      Err(Error::Status {
        status: 400,
        kind: Some(kind),
        ..
      }) if kind == "resource_already_exists_exception" => Ok(()),
      other => other.map(drop),
    }
  }

  /// The concrete index [`crate::mapping::EVENTS_ALIAS`] points at, if any.
  pub async fn alias_target(&self) -> Result<Option<String>, Error> {
    let response = match self
      .send(Method::GET, &format!("/_alias/{EVENTS_ALIAS}"), None)
      .await
    {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    let indexes = response.as_object().ok_or(Error::Decode)?;
    match indexes.len() {
      0 => Ok(None),
      1 => Ok(indexes.keys().next().cloned()),
      _ => Err(Error::Decode),
    }
  }

  /// Point the alias at `index` atomically (removing it from every other index).
  pub async fn swap_alias(&self, index: &str) -> Result<(), Error> {
    let mut actions = Vec::new();
    if let Some(current) = self.alias_target().await? {
      actions.push(json!({"remove": {"index": current, "alias": EVENTS_ALIAS}}));
    }
    actions.push(json!({"add": {"index": index, "alias": EVENTS_ALIAS}}));
    self
      .send(
        Method::POST,
        "/_aliases",
        Some(Body::Json(json!({ "actions": actions }))),
      )
      .await
      .map(drop)
  }

  /// The uuid of an index or alias target; None if it does not exist.
  pub async fn index_uuid(&self, index: &str) -> Result<Option<String>, Error> {
    let response = match self
      .send(Method::GET, &format!("/{index}/_settings/index.uuid"), None)
      .await
    {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    let indexes = response.as_object().ok_or(Error::Decode)?;
    if indexes.len() != 1 {
      return Err(Error::Decode);
    }
    indexes
      .values()
      .next()
      .and_then(|settings| settings.pointer("/settings/index/uuid"))
      .and_then(Value::as_str)
      .map(|uuid| Some(uuid.to_owned()))
      .ok_or(Error::Decode)
  }

  /// The [`crate::mapping::MAPPING_VERSION`] an event index (or the one index behind an alias)
  /// was created with; None for an index without it (made before versioning, or not an event
  /// index). A missing index is an error (`index_not_found_exception`).
  pub async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error> {
    let response = self
      .send(Method::GET, &format!("/{index}/_mapping"), None)
      .await?;
    let indexes = response.as_object().ok_or(Error::Decode)?;
    let [mapping] = indexes.values().collect::<Vec<_>>()[..] else {
      return Err(Error::Decode);
    };
    match mapping.pointer(&format!(
      "/mappings/_meta/{}",
      crate::mapping::MAPPING_VERSION_KEY
    )) {
      None => Ok(None),
      Some(version) => version
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
        .map(Some)
        .ok_or(Error::Decode),
    }
  }

  /// Delete an index; absent is success.
  pub async fn delete_index(&self, index: &str) -> Result<(), Error> {
    match self.send(Method::DELETE, &format!("/{index}"), None).await {
      Err(Error::Status { status: 404, .. }) => Ok(()),
      other => other.map(drop),
    }
  }

  /// Set `index.refresh_interval` of `index` (`"-1"` turns refresh off, e.g. during a backfill;
  /// `"1s"` is the event index default).
  pub async fn set_refresh_interval(&self, index: &str, interval: &str) -> Result<(), Error> {
    self
      .send(
        Method::PUT,
        &format!("/{index}/_settings"),
        Some(Body::Json(json!({"index": {"refresh_interval": interval}}))),
      )
      .await
      .map(drop)
  }

  /// `POST /{index}/_refresh`.
  pub async fn refresh(&self, index: &str) -> Result<(), Error> {
    self
      .send(Method::POST, &format!("/{index}/_refresh"), None)
      .await
      .map(drop)
  }

  /// One `_bulk` request on `index` (the alias for the mirror). Per-item results in order;
  /// `Err` only when the request as a whole failed.
  pub async fn bulk(&self, index: &str, ops: &[BulkOp]) -> Result<Vec<BulkItem>, Error> {
    if ops.is_empty() {
      return Ok(Vec::new());
    }
    let mut body = Vec::new();
    for op in ops {
      let (action, document) = match op {
        BulkOp::Index {
          id,
          version,
          document,
        } => (
          serde_json::json!({"index": {
            "_id": id.to_hex(), "version": version, "version_type": "external"
          }}),
          Some(document),
        ),
        BulkOp::Delete { id, version } => (
          serde_json::json!({"delete": {
            "_id": id.to_hex(), "version": version, "version_type": "external_gte"
          }}),
          None,
        ),
      };
      serde_json::to_writer(&mut body, &action).map_err(|_| Error::Decode)?;
      body.push(b'\n');
      if let Some(document) = document {
        serde_json::to_writer(&mut body, document).map_err(|_| Error::Decode)?;
        body.push(b'\n');
      }
    }
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_bulk"),
        Some(Body::NdJson(body)),
      )
      .await?;
    let items = response
      .get("items")
      .and_then(Value::as_array)
      .ok_or(Error::Decode)?;
    if items.len() != ops.len() {
      return Err(Error::Decode);
    }
    items.iter().map(bulk_item).collect()
  }

  /// `_count` of the documents `query` matches in `index`. Failed shards are [`Error::Incomplete`].
  pub async fn count(&self, index: &str, query: &Value) -> Result<u64, Error> {
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_count"),
        Some(Body::Json(serde_json::json!({ "query": query }))),
      )
      .await?;
    // `_count` has no `timed_out`; a failed shard would undercount
    if response
      .pointer("/_shards/failed")
      .and_then(Value::as_u64)
      .unwrap_or(0)
      > 0
    {
      return Err(Error::Incomplete);
    }
    response
      .get("count")
      .and_then(Value::as_u64)
      .ok_or(Error::Decode)
  }

  /// `_search` with `allow_partial_search_results=false`. `index` is None for a PIT body.
  /// `timed_out` or failed shards are [`Error::Incomplete`].
  pub async fn search(&self, index: Option<&str>, body: &Value) -> Result<SearchResponse, Error> {
    let path = match index {
      Some(index) => format!("/{index}/_search?allow_partial_search_results=false"),
      None => "/_search?allow_partial_search_results=false".to_owned(),
    };
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body.clone())))
      .await?;
    complete(&response)?;
    let hits = hits(&response)?
      .iter()
      .map(|hit| {
        let id = hit
          .get("_id")
          .and_then(Value::as_str)
          .and_then(|id| id.parse().ok())
          .ok_or(Error::Decode)?;
        let sort = hit
          .get("sort")
          .and_then(Value::as_array)
          .ok_or(Error::Decode)?;
        let mode = if sort.len() == 3 {
          Sort::Relevance
        } else {
          Sort::Newest
        };
        let key = SortKey::from_sort_values(mode, sort).ok_or(Error::Decode)?;
        let (event, origin_seq) = source_of(hit)?;
        if event.as_ref().is_some_and(|event: &Event| event.id != id) {
          return Err(Error::Decode);
        }
        let matched = crate::translate::matched_spans(
          hit
            .get("matched_queries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
        );
        Ok(SearchHit {
          id,
          key,
          event,
          origin_seq,
          matched,
        })
      })
      .collect::<Result<_, Error>>()?;
    Ok(SearchResponse {
      hits,
      pit_id: response
        .get("pit_id")
        .and_then(Value::as_str)
        .map(str::to_owned),
      took_ms: response.get("took").and_then(Value::as_u64).unwrap_or(0),
    })
  }

  /// The counts of an [`crate::aggregate::aggregate_body`] in `index`. `timed_out` or failed
  /// shards are [`Error::Incomplete`]: never partial counts.
  pub async fn aggregate(
    &self,
    index: &str,
    body: &Value,
  ) -> Result<crate::aggregate::Aggregation, Error> {
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_search?allow_partial_search_results=false"),
        Some(Body::Json(body.clone())),
      )
      .await?;
    complete(&response)?;
    crate::aggregate::decode(&response).ok_or(Error::Decode)
  }

  /// The recent topics of a [`crate::topics::topics_body`] and the posts sampled; a timed-out
  /// answer is [`Error::Incomplete`].
  pub async fn topics(
    &self,
    index: &str,
    body: &Value,
  ) -> Result<(Vec<crate::topics::Topic>, u64), Error> {
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_search?allow_partial_search_results=false"),
        Some(Body::Json(body.clone())),
      )
      .await?;
    complete(&response)?;
    crate::topics::decode(&response).ok_or(Error::Decode)
  }

  /// The public statistics of `period` at `now` from a [`crate::stats::stats_body`]. `timed_out`
  /// or failed shards are [`Error::Incomplete`]: never partial counts. OpenSearch cancels the
  /// search by itself, so an abandoned one does not run on.
  pub async fn stats(
    &self,
    index: &str,
    body: &Value,
    period: crate::stats::Period,
    now: u64,
  ) -> Result<crate::stats::Count, Error> {
    let path = format!(
      "/{index}/_search?allow_partial_search_results=false&request_cache=false\
       &cancel_after_time_interval={}",
      crate::stats::CANCEL_AFTER
    );
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body.clone())))
      .await?;
    complete(&response)?;
    crate::stats::decode(&response, period, now).ok_or(Error::Decode)
  }

  /// Up to `size` profiles (kind 0) of the event alias with `origin_seq` in `(after, upto]`, not
  /// expired at `now`, in ascending `origin_seq` order: serve's bot list (`is:bot`). Only the
  /// author, time and content are read. `bot_word` keeps only profiles whose text has the word
  /// `bot` (the full load: a profile with `"bot": true` has it; few profiles do). The
  /// index keeps only the newest profile of an author, so a changed profile comes again with a
  /// higher `origin_seq`.
  pub async fn profiles(
    &self,
    after: u64,
    upto: u64,
    now: u64,
    size: usize,
    bot_word: bool,
  ) -> Result<Vec<Profile>, Error> {
    if upto <= after || size == 0 {
      return Ok(Vec::new());
    }
    let mut filter = vec![
      json!({"range": {"origin_seq": {"gt": long(after), "lte": long(upto)}}}),
      json!({"term": {"kind": 0}}),
    ];
    if bot_word {
      filter.push(json!({"match": {"content": "bot"}}));
    }
    let body = json!({
      "query": {"bool": {
        "filter": filter,
        "must_not": [{"range": {"expiration": {"lte": long(now)}}}]
      }},
      "sort": [{"origin_seq": {"order": "asc"}}],
      "size": size,
      "track_total_hits": false,
      "_source": ["event.pubkey", "event.created_at", "event.content", "origin_seq"],
    });
    let path = format!("/{EVENTS_ALIAS}/_search?allow_partial_search_results=false");
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body)))
      .await?;
    complete(&response)?;
    hits(&response)?
      .iter()
      .map(|hit| {
        let source = hit.get("_source").ok_or(Error::Decode)?;
        let profile = || -> Option<Profile> {
          Some(Profile {
            origin_seq: source.get("origin_seq")?.as_u64()?,
            pubkey: source.pointer("/event/pubkey")?.as_str()?.parse().ok()?,
            created_at: source.pointer("/event/created_at")?.as_u64()?,
            content: source.pointer("/event/content")?.as_str()?.to_owned(),
          })
        };
        profile().ok_or(Error::Decode)
      })
      .collect()
  }

  /// Up to `size` documents of the event alias with `origin_seq` in `(after, upto]`, in
  /// ascending `origin_seq` order, with their events (the live feed). Fewer than `size` means
  /// there are no more in the range now. Lists of people ([`crate::HIDDEN_KINDS`]) are left out: they
  /// are never delivered, and at up to 1 MiB each a page of them would not fit a response.
  pub async fn feed(&self, after: u64, upto: u64, size: usize) -> Result<Vec<FeedDoc>, Error> {
    if upto <= after || size == 0 {
      return Ok(Vec::new());
    }
    let body = json!({
      "query": {"bool": {
        "filter": [{"range": {"origin_seq": {"gt": long(after), "lte": long(upto)}}}],
        "must_not": [{"terms": {"kind": crate::HIDDEN_KINDS}}],
      }},
      "sort": [{"origin_seq": {"order": "asc"}}],
      "size": size,
      "track_total_hits": false,
      "_source": ["event", "origin_seq"],
    });
    let path = format!("/{EVENTS_ALIAS}/_search?allow_partial_search_results=false");
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body)))
      .await?;
    feed_documents(&response)
  }

  /// Up to `size` documents of the event alias written in one of `ranges` (`created_at` in
  /// `(after, upto]`) with `origin_seq <= max_seq`, oldest first (`created_at`, then id), after
  /// the document `after`: what comes of age for a live search. Lists of people are left out as in
  /// [`Self::feed`].
  pub async fn aged(
    &self,
    ranges: &[(u64, u64)],
    max_seq: u64,
    after: Option<&(u64, EventId)>,
    size: usize,
  ) -> Result<Vec<FeedDoc>, Error> {
    if ranges.is_empty() || size == 0 {
      return Ok(Vec::new());
    }
    let ranges: Vec<_> = ranges
      .iter()
      .map(
        |&(after, upto)| json!({"range": {"created_at": {"gt": long(after), "lte": long(upto)}}}),
      )
      .collect();
    let mut body = json!({
      "query": {"bool": {
        "filter": [
          {"bool": {"should": ranges, "minimum_should_match": 1}},
          {"range": {"origin_seq": {"lte": long(max_seq)}}},
        ],
        "must_not": [{"terms": {"kind": crate::HIDDEN_KINDS}}],
      }},
      "sort": [{"created_at": {"order": "asc"}}, {"id": {"order": "asc"}}],
      "size": size,
      "track_total_hits": false,
      "_source": ["event", "origin_seq"],
    });
    if let Some((created_at, id)) = after {
      body["search_after"] = json!([long(*created_at), id.to_hex()]);
    }
    let path = format!("/{EVENTS_ALIAS}/_search?allow_partial_search_results=false");
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body)))
      .await?;
    feed_documents(&response)
  }

  /// The scorer's selection (design §5.2): a `_search` of the event alias with `body` (its own
  /// query, sort and size; `_source` must name `event`, `origin_seq`, `ml` and `emb_v`). Each hit
  /// with its event, `origin_seq`, `ml` and `emb_v` versions (None before scoring) and raw sort
  /// values.
  pub async fn select(&self, body: &Value) -> Result<Vec<SelectHit>, Error> {
    let path = format!("/{EVENTS_ALIAS}/_search?allow_partial_search_results=false");
    let response = self
      .send(Method::POST, &path, Some(Body::Json(body.clone())))
      .await?;
    complete(&response)?;
    hits(&response)?
      .iter()
      .map(|hit| {
        let (event, origin_seq) = source_of(hit)?;
        let (Some(event), Some(origin_seq)) = (event, origin_seq) else {
          return Err(Error::Decode);
        };
        let id_matches = hit.get("_id").and_then(Value::as_str) == Some(event.id.to_hex().as_str());
        if !id_matches {
          return Err(Error::Decode);
        }
        let version = |field: &str| match hit.pointer(&format!("/_source/{field}")) {
          None | Some(Value::Null) => Ok(None),
          Some(Value::String(version)) => Ok(Some(version.clone())),
          Some(_) => Err(Error::Decode),
        };
        let ml = version("ml")?;
        let emb_v = version("emb_v")?;
        let sort = hit
          .get("sort")
          .and_then(Value::as_array)
          .cloned()
          .unwrap_or_default();
        Ok(SelectHit {
          event,
          origin_seq,
          ml,
          emb_v,
          sort,
        })
      })
      .collect()
  }

  /// Up to `size` ids of `index` in ascending id order after `after` (the mirror's id
  /// reconcile scan). Pass the last id of a page to get the next; an empty page is the end.
  pub async fn scan_ids(
    &self,
    index: &str,
    after: Option<&EventId>,
    size: usize,
  ) -> Result<Vec<EventId>, Error> {
    let mut body = json!({
      "query": {"match_all": {}},
      "size": size,
      "sort": [{"id": {"order": "asc"}}],
      "track_total_hits": false,
      "_source": false,
      // The id comes from the sort value: loading no stored fields is ~10x faster per page.
      "stored_fields": "_none_",
    });
    if let Some(after) = after {
      body["search_after"] = json!([after.to_hex()]);
    }
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_search?allow_partial_search_results=false"),
        Some(Body::Json(body)),
      )
      .await?;
    complete(&response)?;
    hits(&response)?
      .iter()
      .map(|hit| {
        hit
          .pointer("/sort/0")
          .and_then(Value::as_str)
          .and_then(|id| id.parse().ok())
          .ok_or(Error::Decode)
      })
      .collect()
  }

  /// Open a PIT on `index`.
  pub async fn open_pit(&self, index: &str, keep_alive: Duration) -> Result<Pit, Error> {
    let response = self
      .send(
        Method::POST,
        &format!(
          "/{index}/_search/point_in_time?keep_alive={}s",
          keep_alive.as_secs().max(1)
        ),
        None,
      )
      .await?;
    Ok(Pit {
      id: response
        .get("pit_id")
        .and_then(Value::as_str)
        .ok_or(Error::Decode)?
        .to_owned(),
      keep_alive,
    })
  }

  /// Close a PIT; an unknown PIT is success.
  pub async fn close_pit(&self, pit: &Pit) -> Result<(), Error> {
    match self
      .send(
        Method::DELETE,
        "/_search/point_in_time",
        Some(Body::Json(json!({"pit_id": [pit.id]}))),
      )
      .await
    {
      Err(Error::Status { status: 404, .. }) => Ok(()),
      other => other.map(drop),
    }
  }

  /// `_analyze` `text` with `analyzer` of `index`; the token strings.
  pub async fn analyze(
    &self,
    index: &str,
    analyzer: &str,
    text: &str,
  ) -> Result<Vec<String>, Error> {
    let response = self
      .send(
        Method::POST,
        &format!("/{index}/_analyze"),
        Some(Body::Json(
          serde_json::json!({"analyzer": analyzer, "text": text}),
        )),
      )
      .await?;
    response
      .get("tokens")
      .and_then(Value::as_array)
      .ok_or(Error::Decode)?
      .iter()
      .map(|token| {
        token
          .get("token")
          .and_then(Value::as_str)
          .map(str::to_owned)
          .ok_or(Error::Decode)
      })
      .collect()
  }

  /// The first leaf with no tokens under `gram`, `sym` and `uni` (the empty-word error), if any,
  /// analysed by the event index behind the alias.
  pub async fn find_empty_leaf<'a>(
    &self,
    leaves: &'a [TextLeaf],
  ) -> Result<Option<&'a TextLeaf>, Error> {
    self.find_empty_leaf_in(EVENTS_ALIAS, leaves).await
  }

  /// [`Self::find_empty_leaf`] with the analyzers of `index`.
  pub async fn find_empty_leaf_in<'a>(
    &self,
    index: &str,
    leaves: &'a [TextLeaf],
  ) -> Result<Option<&'a TextLeaf>, Error> {
    for leaf in leaves {
      for text in leaf.analysed() {
        let mut empty = true;
        for analyzer in [GRAM_QUERY_ANALYZER, SYMBOL_ANALYZER, UNI_ANALYZER] {
          if !self.analyze(index, analyzer, &nfkc(text)).await?.is_empty() {
            empty = false;
            break;
          }
        }
        if empty {
          return Ok(Some(leaf));
        }
      }
    }
    Ok(None)
  }

  /// Delete and recreate [`crate::mapping::LIVE_INDEX`] with a new sentinel registered (serve
  /// start, or after the index was lost). Pass the returned sentinel to [`Self::percolate`].
  pub async fn reset_live(&self) -> Result<LiveIndex, Error> {
    self.delete_index(LIVE_INDEX).await?;
    self.create_index(LIVE_INDEX, live_index_body()).await?;
    let sentinel = new_sentinel();
    // `leaf` is the paging sort key; the sentinel's own id keeps it unique.
    self
      .send(
        Method::PUT,
        &format!("/{LIVE_INDEX}/_doc/{sentinel}?refresh=true"),
        Some(Body::Json(
          json!({"leaf": sentinel, "query": {"match_all": {}}}),
        )),
      )
      .await?;
    Ok(LiveIndex {
      uuid: self.index_uuid(LIVE_INDEX).await?.ok_or(Error::Decode)?,
      sentinel,
    })
  }

  /// Register leaves (id, stored query: [`TextLeaf::stored_query`]) with `refresh=true`: visible
  /// to the next percolate on return.
  pub async fn put_leaves(&self, leaves: &[(LeafId, Value)]) -> Result<(), Error> {
    let mut body = Vec::new();
    for (id, query) in leaves {
      ndjson(&mut body, &json!({"index": {"_id": id.as_str()}}))?;
      ndjson(&mut body, &json!({"leaf": id.as_str(), "query": query}))?;
    }
    self.live_bulk(body, leaves.len()).await
  }

  /// Remove leaves (`refresh=true`). Absent ids are success.
  pub async fn delete_leaves(&self, ids: &[LeafId]) -> Result<(), Error> {
    let mut body = Vec::new();
    for id in ids {
      ndjson(&mut body, &json!({"delete": {"_id": id.as_str()}}))?;
    }
    self.live_bulk(body, ids.len()).await
  }

  /// A `refresh=true` bulk on [`LIVE_INDEX`]; any failed item fails the call.
  async fn live_bulk(&self, body: Vec<u8>, count: usize) -> Result<(), Error> {
    if count == 0 {
      return Ok(());
    }
    let response = self
      .send(
        Method::POST,
        &format!("/{LIVE_INDEX}/_bulk?refresh=true"),
        Some(Body::NdJson(body)),
      )
      .await?;
    let items = response
      .get("items")
      .and_then(Value::as_array)
      .ok_or(Error::Decode)?;
    if items.len() != count {
      return Err(Error::Decode);
    }
    for item in items {
      let item = bulk_item(item)?;
      match item.outcome {
        BulkOutcome::Done | BulkOutcome::NotFound => (),
        outcome => {
          // `Rejected` carries "type: reason"; keep the type as the kind (a lost index is
          // `index_not_found_exception`).
          let (kind, reason) = match outcome {
            BulkOutcome::Rejected(text) => match text.split_once(": ") {
              Some((kind, reason)) => (Some(kind.to_owned()), Some(reason.to_owned())),
              None => (None, Some(text)),
            },
            _ => (None, None),
          };
          return Err(Error::Status {
            status: item.status,
            kind,
            reason,
          });
        }
      }
    }
    Ok(())
  }

  /// Percolate `documents` (from [`crate::document`]) against the stored leaves. `registered` is
  /// the number of leaves stored; the request asks for `registered + 1` hits (one hit per matching
  /// query, slots in `_percolator_document_slot`), paging above 10,000. No hit of `sentinel` (the
  /// id [`Self::reset_live`] returned) is [`Error::SentinelMissing`]; other sentinels are skipped.
  pub async fn percolate(
    &self,
    documents: &[Value],
    registered: usize,
    sentinel: &str,
  ) -> Result<Percolation, Error> {
    let mut result = Percolation::default();
    if documents.is_empty() {
      return Ok(result);
    }
    let total = registered + 1;
    let mut after: Option<String> = None;
    let mut seen = 0;
    let mut found = false;
    loop {
      let size = total.saturating_sub(seen).clamp(1, PERCOLATE_PAGE);
      let mut body = json!({
        "query": {"percolate": {"field": "query", "documents": documents}},
        "size": size,
        "sort": [{"leaf": {"order": "asc"}}],
        "track_total_hits": false,
        "_source": false,
      });
      if let Some(after) = &after {
        body["search_after"] = json!([after]);
      }
      let response = self
        .send_as(
          Method::POST,
          &format!("/{LIVE_INDEX}/_search?allow_partial_search_results=false"),
          Some(Body::Json(body)),
          Some(PERCOLATE_OPAQUE_ID),
        )
        .await?;
      complete(&response)?;
      let hits = hits(&response)?;
      for hit in hits {
        let id = hit
          .get("_id")
          .and_then(Value::as_str)
          .ok_or(Error::Decode)?;
        let slots = match hit.pointer("/fields/_percolator_document_slot") {
          Some(Value::Array(slots)) => slots
            .iter()
            .map(|slot| {
              slot
                .as_u64()
                .and_then(|slot| usize::try_from(slot).ok())
                .filter(|&slot| slot < documents.len())
                .ok_or(Error::Decode)
            })
            .collect::<Result<Vec<_>, _>>()?,
          _ => return Err(Error::Decode),
        };
        if id == sentinel {
          found = true;
          if slots.len() != documents.len() {
            return Err(Error::SentinelMissing);
          }
        } else if id.starts_with(SENTINEL) {
          // Another reset's sentinel (the index is shared; not ours to count).
        } else {
          result.matches.insert(LeafId(id.to_owned()), slots);
        }
      }
      seen += hits.len();
      if hits.len() < size {
        break;
      }
      after = Some(
        hits
          .last()
          .and_then(|hit| hit.pointer("/sort/0"))
          .and_then(Value::as_str)
          .ok_or(Error::Decode)?
          .to_owned(),
      );
    }
    if !found {
      return Err(Error::SentinelMissing);
    }
    Ok(result)
  }

  /// Percolate requests ([`Self::percolate`], from any client) still running in the cluster,
  /// abandoned ones included: OpenSearch cancels a search whose connection closed, but a cancelled
  /// percolate still analyzes its documents to the end (`cancel_after_time_interval` marks it the
  /// same way), so requests a client gave up on keep the search pool busy until they finish.
  pub async fn percolates_running(&self) -> Result<usize, Error> {
    let response = self
      .send(
        Method::GET,
        "/_tasks?actions=indices:data/read/search&group_by=none",
        None,
      )
      .await?;
    let tasks = response
      .get("tasks")
      .and_then(Value::as_array)
      .ok_or(Error::Decode)?;
    Ok(
      tasks
        .iter()
        .filter(|task| {
          task.pointer("/headers/X-Opaque-Id").and_then(Value::as_str) == Some(PERCOLATE_OPAQUE_ID)
        })
        .count(),
    )
  }

  /// Read the mirror state; None before the first write.
  pub async fn get_state(&self) -> Result<Option<MirrorState>, Error> {
    let path = format!("/{STATE_INDEX}/_doc/{STATE_DOC}");
    let response = match self.send(Method::GET, &path, None).await {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    if response.get("found").and_then(Value::as_bool) != Some(true) {
      return Ok(None);
    }
    serde_json::from_value(response.get("_source").cloned().ok_or(Error::Decode)?)
      .map(Some)
      .map_err(|_| Error::Decode)
  }

  /// Write the mirror state (creates the state index on first use).
  pub async fn put_state(&self, state: &MirrorState) -> Result<(), Error> {
    self.put_state_doc(STATE_DOC, state).await
  }

  /// The `_source` of the document `id` of `index` (an event index keeps
  /// [`crate::mapping::SOURCE_FIELDS`]); None if there is none.
  pub async fn get_document(&self, index: &str, id: EventId) -> Result<Option<Value>, Error> {
    let path = format!("/{index}/_doc/{}", id.to_hex());
    let response = match self.send(Method::GET, &path, None).await {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    if response.get("found").and_then(Value::as_bool) != Some(true) {
      return Ok(None);
    }
    response
      .get("_source")
      .cloned()
      .map(Some)
      .ok_or(Error::Decode)
  }

  /// Read the source document; None before the first write.
  pub async fn get_source(&self) -> Result<Option<SourceState>, Error> {
    let path = format!("/{STATE_INDEX}/_doc/{SOURCE_DOC}");
    let response = match self.send(Method::GET, &path, None).await {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    if response.get("found").and_then(Value::as_bool) != Some(true) {
      return Ok(None);
    }
    serde_json::from_value(response.get("_source").cloned().ok_or(Error::Decode)?)
      .map(Some)
      .map_err(|_| Error::Decode)
  }

  /// Write the source document (creates the state index, or adds the field, on first use).
  pub async fn put_source(&self, source: &SourceState) -> Result<(), Error> {
    self.put_state_doc(SOURCE_DOC, source).await
  }

  /// `PUT` a whole document of the state index. A missing index, or a mapping without one of its
  /// fields (an index an older release made), is mended once and the write repeated.
  async fn put_state_doc(&self, id: &str, document: &impl Serialize) -> Result<(), Error> {
    let value = serde_json::to_value(document).map_err(|_| Error::Decode)?;
    let path = format!("/{STATE_INDEX}/_doc/{id}");
    match self
      .send(Method::PUT, &path, Some(Body::Json(value.clone())))
      .await
    {
      Err(Error::Status { status: 404, .. }) => (),
      Err(Error::Status {
        status: 400,
        kind: Some(kind),
        ..
      }) if kind == "strict_dynamic_mapping_exception" => (),
      other => return other.map(drop),
    }
    self.ensure_state_index().await?;
    self
      .send(Method::PUT, &path, Some(Body::Json(value)))
      .await
      .map(drop)
  }

  /// Every request goes through here. Returns the parsed JSON
  /// body of a 2xx response; other statuses become [`Error::Status`].
  pub(crate) async fn send(
    &self,
    method: Method,
    path: &str,
    body: Option<Body>,
  ) -> Result<Value, Error> {
    self.send_as(method, path, body, None).await
  }

  /// [`Self::send`] with an `X-Opaque-Id`, which OpenSearch shows on the request's tasks.
  async fn send_as(
    &self,
    method: Method,
    path: &str,
    body: Option<Body>,
    opaque_id: Option<&str>,
  ) -> Result<Value, Error> {
    let (content_type, bytes) = match body {
      Some(Body::Json(value)) => (
        "application/json",
        serde_json::to_vec(&value).map_err(|_| Error::Decode)?,
      ),
      Some(Body::NdJson(bytes)) => ("application/x-ndjson", bytes),
      None => ("application/json", Vec::new()),
    };
    let mut request = Request::builder()
      .method(method)
      .uri(format!("{}{path}", self.base))
      .header(header::CONTENT_TYPE, content_type);
    if let Some(Credentials(value)) = &self.credentials {
      request = request.header(header::AUTHORIZATION, value.clone());
    }
    if let Some(opaque_id) = opaque_id {
      request = request.header("x-opaque-id", opaque_id);
    }
    let request = request
      .body(Full::new(Bytes::from(bytes)))
      .map_err(|_| Error::Url)?;
    let exchange = async {
      let response = self
        .http
        .request(request)
        .await
        .map_err(|_| Error::Unreachable)?;
      let status = response.status();
      let body = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|_| Error::Unreachable)?
        .to_bytes();
      Ok::<_, Error>((status, body))
    };
    let (status, body) = tokio::time::timeout(self.timeout, exchange)
      .await
      .map_err(|_| Error::Timeout)??;
    let value: Value = match serde_json::from_slice(&body) {
      Ok(value) => value,
      // A refusal may be plain text: the security plugin's 401, and its 503 while it starts.
      Err(_) if body.is_empty() || !status.is_success() => Value::Null,
      Err(_) => return Err(Error::Decode),
    };
    if !status.is_success() {
      let error = value.get("error");
      let text = |key| {
        error
          .and_then(|e| e.get(key))
          .and_then(Value::as_str)
          .map(str::to_owned)
      };
      // A search phase failure wraps the cause (e.g. `search_context_missing_exception` for an
      // expired PIT); report the root cause's type.
      let root = error
        .and_then(|e| e.pointer("/root_cause/0/type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
      let root_reason = error
        .and_then(|e| e.pointer("/root_cause/0/reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
      return Err(Error::Status {
        status: status.as_u16(),
        kind: root.or_else(|| text("type")),
        reason: root_reason.or_else(|| text("reason")),
      });
    }
    Ok(value)
  }
}

fn bulk_item(item: &Value) -> Result<BulkItem, Error> {
  let (action, result) = item
    .as_object()
    .and_then(|object| object.iter().next())
    .ok_or(Error::Decode)?;
  let id = result
    .get("_id")
    .and_then(Value::as_str)
    .ok_or(Error::Decode)?
    .to_owned();
  let status = result
    .get("status")
    .and_then(Value::as_u64)
    .and_then(|status| u16::try_from(status).ok())
    .ok_or(Error::Decode)?;
  let outcome = match status {
    200..=299 => BulkOutcome::Done,
    409 => BulkOutcome::VersionConflict,
    404 if action == "delete" => BulkOutcome::NotFound,
    429 | 500.. => BulkOutcome::Retry,
    _ => {
      let error = result.get("error");
      let text = |key| {
        error
          .and_then(|e| e.get(key))
          .and_then(Value::as_str)
          .unwrap_or_default()
      };
      BulkOutcome::Rejected(format!("{}: {}", text("type"), text("reason")))
    }
  };
  Ok(BulkItem {
    id,
    status,
    outcome,
  })
}

/// The event and `origin_seq` a hit's `_source` holds, if it has one.
fn source_of(hit: &Value) -> Result<(Option<Event>, Option<u64>), Error> {
  let Some(source) = hit.get("_source") else {
    return Ok((None, None));
  };
  let event = source
    .get("event")
    .map(|event| serde_json::from_value(event.clone()).map_err(|_| Error::Decode))
    .transpose()?;
  let origin_seq = source
    .get("origin_seq")
    .map(|seq| seq.as_u64().ok_or(Error::Decode))
    .transpose()?;
  Ok((event, origin_seq))
}

/// The events of a feed's answer with their positions, in its order.
fn feed_documents(response: &Value) -> Result<Vec<FeedDoc>, Error> {
  complete(response)?;
  hits(response)?
    .iter()
    .map(|hit| match source_of(hit)? {
      (Some(event), Some(origin_seq)) => Ok(FeedDoc { origin_seq, event }),
      _ => Err(Error::Decode),
    })
    .collect()
}

fn long(value: u64) -> i64 {
  i64::try_from(value).unwrap_or(i64::MAX)
}

/// `timed_out` or failed shards.
pub(crate) fn complete(response: &Value) -> Result<(), Error> {
  let failed = response
    .pointer("/_shards/failed")
    .and_then(Value::as_u64)
    .unwrap_or(0);
  if response.get("timed_out").and_then(Value::as_bool) != Some(false) || failed > 0 {
    return Err(Error::Incomplete);
  }
  Ok(())
}

pub(crate) fn hits(response: &Value) -> Result<&Vec<Value>, Error> {
  response
    .pointer("/hits/hits")
    .and_then(Value::as_array)
    .ok_or(Error::Decode)
}

fn ndjson(body: &mut Vec<u8>, value: &Value) -> Result<(), Error> {
  serde_json::to_writer(&mut *body, value).map_err(|_| Error::Decode)?;
  body.push(b'\n');
  Ok(())
}

/// The `X-Opaque-Id` of percolate requests ([`Client::percolates_running`] counts them).
const PERCOLATE_OPAQUE_ID: &str = "argus-live-percolate";

/// The largest percolate page (OpenSearch's default `max_result_window`).
const PERCOLATE_PAGE: usize = 10_000;

/// A request body.
pub(crate) enum Body {
  Json(Value),
  NdJson(Vec<u8>),
}

/// Largest response read (a percolate or search page of ids stays far below).
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_a_query_built_from_the_documents_is_a_document_rejection() {
    let status = |status, kind: &str, reason: &str| Error::Status {
      status,
      kind: Some(kind.into()),
      reason: Some(reason.into()),
    };
    let offsets = "failed to create query: startOffset must be non-negative, and endOffset must \
                   be >= startOffset, and offsets must not go backwards startOffset=1,endOffset=3";
    assert!(status(400, "query_shard_exception", offsets).is_document_rejected());
    // The index lost its percolator field: re-create it, do not skip documents.
    let lost = status(
      400,
      "query_shard_exception",
      "failed to create query: field [query] does not exist",
    );
    assert!(lost.is_live_index_lost() && !lost.is_document_rejected());
    for other in [
      status(500, "query_shard_exception", offsets),
      status(400, "parsing_exception", "unknown query [percolat]"),
      status(
        400,
        "mapper_parsing_exception",
        "failed to parse field [content]",
      ),
      Error::Timeout,
    ] {
      assert!(!other.is_document_rejected(), "{other:?}");
    }
  }

  /// A count that timed out or lost a shard is an error, whatever numbers it carries, and one
  /// that is never answered ends with the client's timeout.
  #[tokio::test]
  async fn partial_statistics_are_no_statistics() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let count = |answer: Option<Value>| async move {
      let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
      let url = format!("http://{}", listener.local_addr().unwrap());
      let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = tcp.read(&mut request).await.unwrap();
        if let Some(answer) = answer {
          let answer = answer.to_string();
          let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
            answer.len()
          );
          tcp.write_all((head + &answer).as_bytes()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
      });
      let client = Client::new(Config {
        url,
        timeout: Duration::from_millis(500),
        ..Config::default()
      })
      .unwrap();
      let period = crate::stats::Period::Day;
      let result = client.stats("i", &json!({}), period, 1).await;
      server.abort();
      result.unwrap_err()
    };
    let answer = |timed_out: bool, failed: u64| {
      Some(json!({
        "timed_out": timed_out,
        "_shards": {"failed": failed},
        "hits": {"total": {"value": 5}},
      }))
    };
    assert!(matches!(count(answer(true, 0)).await, Error::Incomplete));
    assert!(matches!(count(answer(false, 1)).await, Error::Incomplete));
    assert!(matches!(count(answer(false, 0)).await, Error::Decode));
    assert!(matches!(count(None).await, Error::Timeout));
  }

  #[test]
  fn an_account_is_one_line_and_is_never_printed() {
    let path = std::env::temp_dir().join(format!("argus-os-account-{}", std::process::id()));
    let read = |text: &str| {
      std::fs::write(&path, text).unwrap();
      Credentials::read(&path)
    };
    let account = read("argus-serve:s:e\n").unwrap();
    assert_eq!(account.0, "Basic YXJndXMtc2VydmU6czpl");
    assert_eq!(format!("{account:?}"), "Credentials(Sensitive)");
    for bad in [
      "",
      "\n",
      "argus-serve",
      ":s",
      "argus-serve:",
      "a:b\nc:d\n",
      "a:b c",
      "a:b\r\n",
    ] {
      let error = read(bad).unwrap_err().to_string();
      assert_eq!(error, "not one user:password", "{bad:?}");
    }
    std::fs::remove_file(&path).unwrap();
    assert!(Credentials::read(&path).is_err());
  }

  /// The security plugin refuses in plain text: the status must reach the log and the retries.
  #[tokio::test]
  async fn a_plain_text_refusal_keeps_its_status() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    for (status, body) in [
      (401, "Unauthorized"),
      (503, "OpenSearch Security not initialized."),
      (200, "not JSON"),
    ] {
      let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
      let url = format!("http://{}", listener.local_addr().unwrap());
      tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 4096]).await.unwrap();
        let answer = format!(
          "HTTP/1.1 {status} x\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{body}",
          body.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
      });
      let client = Client::new(Config {
        url,
        ..Config::default()
      })
      .unwrap();
      let error = client.refresh("x").await.unwrap_err();
      match status {
        200 => assert!(matches!(error, Error::Decode), "{error:?}"),
        _ => {
          assert!(
            matches!(error, Error::Status { status: got, .. } if got == status),
            "{error:?}"
          );
          assert_eq!(error.is_retryable(), status == 503);
        }
      }
    }
  }

  #[test]
  fn accepts_only_plain_http_base_urls() {
    for url in [
      "http://opensearch:9200",
      "http://127.0.0.1:9200/",
      "http://example.org",
    ] {
      assert!(
        Client::new(Config {
          url: url.into(),
          ..Config::default()
        })
        .is_ok(),
        "{url}"
      );
    }
    for url in [
      "https://opensearch:9200",
      "http://user:pass@opensearch:9200",
      "http://opensearch:9200/?x=1",
      "opensearch:9200",
      "",
    ] {
      assert!(
        matches!(
          Client::new(Config {
            url: url.into(),
            ..Config::default()
          }),
          Err(Error::Url)
        ),
        "{url}"
      );
    }
  }

  #[test]
  fn a_state_without_updated_at_reads_as_zero() {
    let state: MirrorState = serde_json::from_value(json!({
      "store_id": "s", "index_uuid": "u", "generation": 2, "max_seq": 9
    }))
    .unwrap();
    assert_eq!(state.updated_at, 0);
    assert_eq!(
      serde_json::to_value(MirrorState {
        updated_at: 1_768_446_000,
        ..state
      })
      .unwrap()["updated_at"],
      1_768_446_000
    );
  }

  #[test]
  fn bulk_items_map_statuses_to_outcomes() {
    let item = |action: &str, status: u64| {
      bulk_item(&json!({action: {
        "_id": "x", "status": status,
        "error": {"type": "mapper_parsing_exception", "reason": "bad"}
      }}))
      .unwrap()
      .outcome
    };
    assert_eq!(item("index", 201), BulkOutcome::Done);
    assert_eq!(item("delete", 200), BulkOutcome::Done);
    assert_eq!(item("index", 409), BulkOutcome::VersionConflict);
    assert_eq!(item("delete", 409), BulkOutcome::VersionConflict);
    assert_eq!(item("delete", 404), BulkOutcome::NotFound);
    assert_eq!(item("index", 429), BulkOutcome::Retry);
    assert_eq!(item("index", 503), BulkOutcome::Retry);
    assert_eq!(
      item("index", 400),
      BulkOutcome::Rejected("mapper_parsing_exception: bad".into())
    );
    assert_eq!(
      item("index", 404),
      BulkOutcome::Rejected("mapper_parsing_exception: bad".into())
    );
    assert!(bulk_item(&json!({})).is_err());
  }

  #[test]
  fn incomplete_results_and_retryable_errors() {
    assert!(complete(&json!({"timed_out": false, "_shards": {"failed": 0}})).is_ok());
    assert!(complete(&json!({"timed_out": true, "_shards": {"failed": 0}})).is_err());
    assert!(complete(&json!({"timed_out": false, "_shards": {"failed": 1}})).is_err());
    assert!(complete(&json!({})).is_err());
    let status = |status, kind: &str| Error::Status {
      status,
      kind: Some(kind.into()),
      reason: None,
    };
    assert!(status(429, "x").is_retryable());
    assert!(status(503, "x").is_retryable());
    assert!(!status(400, "x").is_retryable());
    assert!(Error::Timeout.is_retryable());
    assert!(!Error::SentinelMissing.is_retryable());
    assert!(status(404, "search_context_missing_exception").is_pit_missing());
    assert!(!status(404, "index_not_found_exception").is_pit_missing());
  }
}
