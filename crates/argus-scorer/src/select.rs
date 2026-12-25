//! Selecting work in OpenSearch (design §5.2): the index is the queue.

use argus_nostr::EventId;
use serde_json::{Value, json};

/// The posts Laya scores and ruri embeds: the kinds a semantic search finds as posts, so serve
/// and the scorer share them.
pub use argus_os::semantic::POST_KINDS;
/// Profiles: ruri only (design §5.2; Laya never scores a profile).
pub use argus_os::semantic::PROFILE_KIND;

/// One selected document. Its content is never logged ([`argus_nostr::Content`]).
#[derive(Clone, Debug)]
pub struct Doc {
  pub id: EventId,
  pub kind: u16,
  pub created_at: u64,
  pub origin_seq: u64,
  pub content: argus_nostr::Content,
  /// The Laya version of its scores; None before it is scored.
  pub ml: Option<String>,
  /// The ruri version of its embedding; None before it is embedded.
  pub emb_v: Option<String>,
  /// Its sort values in the backlog lane (`search_after` of the next page).
  pub sort: Vec<Value>,
}

/// The configured model versions; a model that is off has none.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Versions {
  pub laya: Option<String>,
  pub ruri: Option<String>,
}

impl Versions {
  /// The kinds the lanes select: the posts, and the profiles when ruri is on.
  pub fn kinds(&self) -> Vec<u16> {
    let mut kinds = POST_KINDS.to_vec();
    if self.ruri.is_some() {
      kinds.insert(0, PROFILE_KIND);
    }
    kinds
  }

  /// Whether Laya is due for `doc`: a post without this version's scores.
  pub fn laya_due(&self, doc: &Doc) -> bool {
    self
      .laya
      .as_deref()
      .is_some_and(|version| POST_KINDS.contains(&doc.kind) && doc.ml.as_deref() != Some(version))
  }

  /// Whether ruri is due for `doc`: a post or profile without this version's embedding.
  pub fn ruri_due(&self, doc: &Doc) -> bool {
    self.ruri.as_deref().is_some_and(|version| {
      (POST_KINDS.contains(&doc.kind) || doc.kind == PROFILE_KIND)
        && doc.emb_v.as_deref() != Some(version)
    })
  }
}

/// What a backlog pass walks: the posts first, then the profiles (design §5.7: profiles are
/// embedded after the posts).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Class {
  Posts,
  Profiles,
}

impl Class {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Posts => "posts",
      Self::Profiles => "profiles",
    }
  }
}

/// How far the index is: the mirror state (what is searchable) and the source document (what
/// the store has).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mirror {
  pub store_id: String,
  /// Every document with `origin_seq <= max_seq` is in the index.
  pub max_seq: u64,
  pub updated_at: u64,
  /// The source document, when it is of the same store: `(source_max_seq, updated_at)`.
  pub source: Option<(u64, u64)>,
}

impl Mirror {
  /// Seconds the mirror is behind the store: the source's heartbeat less the mirror's, while the
  /// mirror has not reached the source's `max_seq`; 0 when it has.
  pub fn lag_seconds(&self) -> u64 {
    match self.source {
      Some((source_max_seq, source_updated)) if self.max_seq < source_max_seq => {
        source_updated.saturating_sub(self.updated_at)
      }
      _ => 0,
    }
  }
}

/// What the scorer reads from OpenSearch. A trait so the lanes run against a fake in tests.
pub trait Index {
  fn mirror(&mut self) -> anyhow::Result<Option<Mirror>>;
  /// The mapping version of the index behind the event alias; None without one.
  fn mapping_version(&mut self) -> anyhow::Result<Option<u32>>;
  /// Documents of `kinds` with `origin_seq` in `(after, upto]`, ascending, at most `size`.
  fn new_docs(
    &mut self,
    after: u64,
    upto: u64,
    size: usize,
    kinds: &[u16],
  ) -> anyhow::Result<Vec<Doc>>;
  /// Documents of `class` some configured model is due for, newest first, after `search_after`.
  fn backlog(
    &mut self,
    search_after: Option<&[Value]>,
    size: usize,
    class: Class,
    versions: &Versions,
  ) -> anyhow::Result<Vec<Doc>>;
  /// Documents matching `query`.
  fn count(&mut self, query: &Value) -> anyhow::Result<u64>;
}

const SOURCE: [&str; 4] = ["event", "origin_seq", "ml", "emb_v"];

pub fn new_lane_body(after: u64, upto: u64, size: usize, kinds: &[u16]) -> Value {
  json!({
    "query": {"bool": {"filter": [
      {"range": {"origin_seq": {"gt": after, "lte": upto}}},
      {"terms": {"kind": kinds}},
    ]}},
    "sort": [{"origin_seq": {"order": "asc"}}],
    "size": size,
    "track_total_hits": false,
    "_source": SOURCE,
  })
}

/// The per-kind predicate of the backlog lane (design §5.2): a post without
/// this Laya version's scores or this ruri version's embedding; a profile without the embedding.
/// None when no model applies to the class (profiles without ruri).
pub fn backlog_query(class: Class, versions: &Versions) -> Option<Value> {
  let missing =
    |field: &str, version: &str| json!({"bool": {"must_not": [{"term": {field: version}}]}});
  let (kinds, due): (Vec<u16>, Vec<Value>) = match class {
    Class::Posts => (
      POST_KINDS.to_vec(),
      [
        versions.laya.as_deref().map(|v| missing("ml", v)),
        versions.ruri.as_deref().map(|v| missing("emb_v", v)),
      ]
      .into_iter()
      .flatten()
      .collect(),
    ),
    Class::Profiles => (
      vec![PROFILE_KIND],
      versions
        .ruri
        .as_deref()
        .map(|v| missing("emb_v", v))
        .into_iter()
        .collect(),
    ),
  };
  if due.is_empty() {
    return None;
  }
  Some(json!({"bool": {
    "filter": [{"terms": {"kind": kinds}}],
    "should": due,
    "minimum_should_match": 1,
  }}))
}

/// Newest first, `search_after` on `(created_at, id)`, no PIT (design §5.2).
pub fn backlog_body(search_after: Option<&[Value]>, size: usize, query: Value) -> Value {
  let mut body = json!({
    "query": query,
    "sort": [{"created_at": {"order": "desc"}}, {"id": {"order": "asc"}}],
    "size": size,
    "track_total_hits": false,
    "_source": SOURCE,
  });
  if let Some(after) = search_after {
    body["search_after"] = Value::Array(after.to_vec());
  }
  body
}

/// The documents a model covers: posts for Laya, posts and profiles for ruri.
pub fn eligible_query(kinds: &[u16]) -> Value {
  json!({"bool": {"filter": [{"terms": {"kind": kinds}}]}})
}

/// Those of [`eligible_query`] that carry `version` in `field` (`ml` or `emb_v`).
pub fn done_query(kinds: &[u16], field: &str, version: &str) -> Value {
  json!({"bool": {"filter": [
    {"terms": {"kind": kinds}},
    {"term": {field: version}},
  ]}})
}

/// The OpenSearch [`Index`]: the event alias and the mirror's state documents.
pub struct OpenSearch {
  client: argus_os::Client,
  runtime: tokio::runtime::Runtime,
}

impl OpenSearch {
  pub fn new(config: argus_os::Config) -> anyhow::Result<Self> {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()?;
    // hyper's pool needs the runtime when the client is built.
    let client = {
      let _guard = runtime.enter();
      argus_os::Client::new(config)?
    };
    Ok(Self { client, runtime })
  }

  fn docs(&self, body: &Value) -> anyhow::Result<Vec<Doc>> {
    let hits = self.runtime.block_on(self.client.select(body))?;
    Ok(
      hits
        .into_iter()
        .map(|hit| Doc {
          id: hit.event.id,
          kind: hit.event.kind,
          created_at: hit.event.created_at,
          origin_seq: hit.origin_seq,
          content: hit.event.content,
          ml: hit.ml,
          emb_v: hit.emb_v,
          sort: hit.sort,
        })
        .collect(),
    )
  }
}

impl Index for OpenSearch {
  fn mirror(&mut self) -> anyhow::Result<Option<Mirror>> {
    let Some(state) = self.runtime.block_on(self.client.get_state())? else {
      return Ok(None);
    };
    let source = self
      .runtime
      .block_on(self.client.get_source())?
      .filter(|source| source.store_id == state.store_id)
      .map(|source| (source.source_max_seq, source.updated_at));
    Ok(Some(Mirror {
      store_id: state.store_id,
      max_seq: state.max_seq,
      updated_at: state.updated_at,
      source,
    }))
  }

  fn mapping_version(&mut self) -> anyhow::Result<Option<u32>> {
    let alias = argus_os::mapping::EVENTS_ALIAS;
    Ok(self.runtime.block_on(self.client.mapping_version(alias))?)
  }

  fn new_docs(
    &mut self,
    after: u64,
    upto: u64,
    size: usize,
    kinds: &[u16],
  ) -> anyhow::Result<Vec<Doc>> {
    if upto <= after {
      return Ok(Vec::new());
    }
    self.docs(&new_lane_body(after, upto, size, kinds))
  }

  fn backlog(
    &mut self,
    search_after: Option<&[Value]>,
    size: usize,
    class: Class,
    versions: &Versions,
  ) -> anyhow::Result<Vec<Doc>> {
    match backlog_query(class, versions) {
      Some(query) => self.docs(&backlog_body(search_after, size, query)),
      None => Ok(Vec::new()),
    }
  }

  fn count(&mut self, query: &Value) -> anyhow::Result<u64> {
    let alias = argus_os::mapping::EVENTS_ALIAS;
    Ok(self.runtime.block_on(self.client.count(alias, query))?)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bodies_select_posts_by_origin_seq_and_newest_first_without_pit() {
    let body = new_lane_body(5, 9, 256, &POST_KINDS);
    assert_eq!(
      body["query"]["bool"]["filter"][0]["range"]["origin_seq"],
      json!({"gt": 5, "lte": 9})
    );
    assert_eq!(body["sort"][0]["origin_seq"]["order"], "asc");
    assert_eq!(
      body["_source"],
      json!(["event", "origin_seq", "ml", "emb_v"])
    );
    let laya = Versions {
      laya: Some("laya-x".into()),
      ruri: None,
    };
    let query = backlog_query(Class::Posts, &laya).unwrap();
    let body = backlog_body(Some(&[json!(100), json!("ab")]), 512, query);
    assert_eq!(body["search_after"], json!([100, "ab"]));
    assert_eq!(
      body["query"]["bool"]["should"],
      json!([{"bool": {"must_not": [{"term": {"ml": "laya-x"}}]}}])
    );
    assert!(body.get("pit").is_none());
    assert!(backlog_query(Class::Profiles, &laya).is_none(), "no ruri");
    let both = Versions {
      laya: Some("laya-x".into()),
      ruri: Some("ruri-y".into()),
    };
    assert_eq!(both.kinds(), [0, 1, 20, 42, 1111, 30023]);
    assert_eq!(laya.kinds(), POST_KINDS);
    let posts = backlog_query(Class::Posts, &both).unwrap();
    assert_eq!(
      posts["bool"]["filter"][0]["terms"]["kind"],
      json!(POST_KINDS)
    );
    assert_eq!(posts["bool"]["should"].as_array().unwrap().len(), 2);
    assert_eq!(posts["bool"]["minimum_should_match"], 1);
    // A profile never gets `ml`, so only the embedding selects it.
    let profiles = backlog_query(Class::Profiles, &both).unwrap();
    assert_eq!(
      profiles,
      json!({"bool": {
        "filter": [{"terms": {"kind": [0]}}],
        "should": [{"bool": {"must_not": [{"term": {"emb_v": "ruri-y"}}]}}],
        "minimum_should_match": 1,
      }})
    );
  }

  #[test]
  fn mirror_lag_counts_only_while_behind() {
    let mut mirror = Mirror {
      store_id: "s".into(),
      max_seq: 10,
      updated_at: 100,
      source: Some((12, 190)),
    };
    assert_eq!(mirror.lag_seconds(), 90);
    mirror.source = Some((10, 190));
    assert_eq!(mirror.lag_seconds(), 0);
    mirror.source = None;
    assert_eq!(mirror.lag_seconds(), 0);
  }
}
