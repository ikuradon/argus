//! Semantic and hybrid search (design §7.2): the query vector and the `knn` hits.
//!
//! - The query vector: ruri-v3 of the query's ranking words with the query prefix, embedded in
//!   process by one of `embed_permits` sessions of one ONNX Runtime thread each. A request that
//!   waits longer than `permit_wait_millis` for one answers `semantic_busy`; vectors are kept by
//!   their text in an LRU.
//! - The hits: one `knn` search of at most [`argus_os::semantic::K`] documents embedded with the
//!   same version as the query (the scorer's `[scorer.ruri]` must be serve's `[serve.semantic]`),
//!   in similarity order, or newest first with an explicit `sort:newest`.
//! - Answers: `unsupported_mode` while semantic search is off; `semantic_unavailable` while the
//!   searched index has no vector field (mapping before 6, during the rebuild into it);
//!   `invalid_mode` for a query without ranking words or with profiles and posts together.

use std::{
  num::NonZeroUsize,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use argus_os::{SearchHit, semantic::SemanticError};
use argus_proto::SemanticConfig;
use argus_query::{Mode, ParsedQuery};
use lru::LruCache;
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::{Failure, Result, Server};

/// The first mapping with the vector field.
pub(crate) const VECTOR_MAPPING: u32 = 6;

pub(crate) const UNSUPPORTED_MODE: Failure =
  Failure::new(422, "unsupported_mode", "unsupported: search mode");
pub(crate) const INVALID_MODE: Failure = Failure::new(
  400,
  "invalid_mode",
  "invalid: semantic search needs words, and searches either profiles (kind:0) or posts",
);
pub(crate) const SEMANTIC_BUSY: Failure =
  Failure::new(503, "semantic_busy", "error: semantic search busy");
pub(crate) const SEMANTIC_UNAVAILABLE: Failure = Failure::new(
  503,
  "semantic_unavailable",
  "error: semantic search unavailable until the index has vectors",
);

enum Engine {
  /// Idle sessions; a permit holder takes one and the blocking task puts it back (also when the
  /// request is cancelled meanwhile).
  Ruri(Arc<Mutex<Vec<argus_scorer::ruri::Embedder>>>),
  /// Tests: [`fake_vector`].
  #[cfg(test)]
  Fake,
}

/// The query embedder.
pub(crate) struct Semantic {
  /// The embedding version of the documents searched (`emb_v`).
  pub version: String,
  engine: Engine,
  permits: Arc<Semaphore>,
  wait: Duration,
  cache: Mutex<LruCache<String, Arc<Vec<f32>>>>,
}

impl Semantic {
  /// The embedder of `config`, all sessions loaded; None when semantic search is off.
  pub fn load(config: &SemanticConfig) -> anyhow::Result<Option<Arc<Self>>> {
    if !config.enabled {
      return Ok(None);
    }
    anyhow::ensure!(
      (1..=8).contains(&config.embed_permits),
      "[serve.semantic] embed_permits must be 1 to 8"
    );
    let precision = match config.precision.as_str() {
      "fp32" => argus_scorer::laya::Precision::Fp32,
      "int8" => argus_scorer::laya::Precision::Int8,
      _ => anyhow::bail!("[serve.semantic] precision must be \"fp32\" or \"int8\""),
    };
    let shared = argus_scorer::ruri::Shared::new(&config.dir, precision);
    let version = argus_scorer::version::ruri(&shared.graph(), &config.size, precision)
      .map_err(|error| anyhow::anyhow!("cannot read the ruri graph: {error}"))?;
    let mut sessions = (0..config.embed_permits)
      .map(|_| shared.embedder())
      .collect::<anyhow::Result<Vec<_>>>()?;
    // Another model size gives vectors the mapping does not index: nothing would be found.
    let probe = sessions[0].embed_query("検索")?;
    anyhow::ensure!(
      probe.len() == argus_os::mapping::EMB_DIMENSIONS,
      "[serve.semantic] the model gives {} dimensions, the event index takes {}",
      probe.len(),
      argus_os::mapping::EMB_DIMENSIONS
    );
    tracing::info!(
      phase = "semantic_ready",
      version,
      permits = config.embed_permits
    );
    Ok(Some(Arc::new(Self::with(
      version,
      Engine::Ruri(Arc::new(Mutex::new(sessions))),
      config,
    ))))
  }

  fn with(version: String, engine: Engine, config: &SemanticConfig) -> Self {
    Self {
      version,
      engine,
      permits: Arc::new(Semaphore::new(config.embed_permits.max(1))),
      wait: Duration::from_millis(config.permit_wait_millis),
      cache: Mutex::new(LruCache::new(
        NonZeroUsize::new(config.cache_entries.max(1)).expect("at least one"),
      )),
    }
  }

  /// A fake embedder ([`fake_vector`]) of version `fake-ruri`.
  #[cfg(test)]
  pub fn fake(config: &SemanticConfig) -> Arc<Self> {
    Arc::new(Self::with("fake-ruri".into(), Engine::Fake, config))
  }

  /// The vector of `text`, from the cache or embedded within the permit wait and `end`.
  pub async fn vector(
    &self,
    text: &str,
    end: Instant,
    metrics: &crate::metrics::Metrics,
  ) -> Result<Arc<Vec<f32>>> {
    if let Some(vector) = self.cache.lock().unwrap().get(text).cloned() {
      metrics
        .semantic_requests
        .with_label_values(&["cached"])
        .inc();
      return Ok(vector);
    }
    let wait = self.wait.min(end.saturating_duration_since(Instant::now()));
    let permit = match tokio::time::timeout(wait, Arc::clone(&self.permits).acquire_owned()).await {
      Ok(Ok(permit)) => permit,
      _ => {
        metrics.semantic_requests.with_label_values(&["busy"]).inc();
        return Err(SEMANTIC_BUSY);
      }
    };
    let started = Instant::now();
    let vector = match &self.engine {
      Engine::Ruri(sessions) => {
        let input = text.to_owned();
        on_session(sessions, permit, move |session| session.embed_query(&input))
          .await?
          .map_err(|error| {
            tracing::warn!(phase = "semantic_embed_failed", error = %format_args!("{error:#}"));
            Failure::UNAVAILABLE
          })?
      }
      #[cfg(test)]
      Engine::Fake => {
        drop(permit);
        fake_vector(text)
      }
    };
    metrics
      .semantic_embed
      .observe(started.elapsed().as_secs_f64());
    metrics.semantic_requests.with_label_values(&["ok"]).inc();
    let vector = Arc::new(vector);
    self
      .cache
      .lock()
      .unwrap()
      .put(text.to_owned(), Arc::clone(&vector));
    Ok(vector)
  }

  #[cfg(test)]
  pub fn hold_permits(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let count = u32::try_from(self.permits.available_permits()).ok()?;
    Arc::clone(&self.permits).try_acquire_many_owned(count).ok()
  }
}

/// Runs `work` on an idle session of `pool` in a blocking task that owns the session and `permit`
/// until it ends: the session goes back to the pool (and the permit is released) even when the
/// caller stops waiting or `work` panics, so the sessions and the permits always match.
async fn on_session<S: Send + 'static, R: Send + 'static>(
  pool: &Arc<Mutex<Vec<S>>>,
  permit: tokio::sync::OwnedSemaphorePermit,
  work: impl FnOnce(&mut S) -> R + Send + 'static,
) -> Result<R> {
  struct Lease<S> {
    pool: Arc<Mutex<Vec<S>>>,
    session: Option<S>,
    _permit: tokio::sync::OwnedSemaphorePermit,
  }
  impl<S> Drop for Lease<S> {
    fn drop(&mut self) {
      if let Some(session) = self.session.take() {
        self
          .pool
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner)
          .push(session);
      }
    }
  }
  let session = pool.lock().unwrap().pop().ok_or(Failure::UNAVAILABLE)?;
  let mut lease = Lease {
    pool: Arc::clone(pool),
    session: Some(session),
    _permit: permit,
  };
  tokio::task::spawn_blocking(move || work(lease.session.as_mut().expect("leased")))
    .await
    .map_err(|_| Failure::UNAVAILABLE)
}

/// A deterministic vector of [`argus_os::mapping::EMB_DIMENSIONS`] for tests: one unit per
/// whitespace-separated word on a dimension of its own (by FNV-1a), normalized. Texts sharing words
/// are similar.
#[cfg(test)]
pub(crate) fn fake_vector(text: &str) -> Vec<f32> {
  let dimensions = argus_os::mapping::EMB_DIMENSIONS;
  let mut vector = vec![0f32; dimensions];
  for word in text.split_whitespace() {
    let hash = word.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
      (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    vector[(hash % dimensions as u64) as usize] += 1.0;
  }
  let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
  vector.iter_mut().for_each(|v| *v /= norm);
  vector
}

/// The mode of `query`: keyword unless `mode:` says otherwise.
pub(crate) fn mode(query: &ParsedQuery) -> Mode {
  query.mode.unwrap_or(Mode::Keyword)
}

/// The mode `server` answers `query` in: `mode:` when given; a `similar:` query (grammar 6)
/// without one by meaning when the server embeds and the index has vectors, by the post's words
/// (`more_like_this`) otherwise.
pub(crate) fn mode_for(server: &Server, query: &ParsedQuery) -> Mode {
  match (query.mode, query.similar) {
    (Some(mode), _) => mode,
    (None, Some(_))
      if server.semantic.is_some() && server.views.mapping_version() >= VECTOR_MAPPING =>
    {
      Mode::Semantic
    }
    _ => Mode::Keyword,
  }
}

/// A count of a `similar:` query: a ranking has no count.
pub(crate) const SIMILAR_UNSUPPORTED: Failure = Failure::new(
  422,
  "unsupported_similar",
  "unsupported: similar: is answered by a search, not a count",
);
/// The most characters of a post's text a `similar:` query reads.
pub(crate) const SIMILAR_TEXT_CHARS: usize = 2_000;

pub(crate) const SIMILAR_NOT_FOUND: Failure = Failure::new(
  422,
  "similar_not_found",
  "invalid: the post of similar: is not indexed or has no text",
);

/// The post of `query`'s `similar:`, read from the index (its text is not stored apart from the
/// event): None without `similar:`, [`SIMILAR_NOT_FOUND`] when it is not indexed or has no text.
pub(crate) async fn similar_post(
  server: &Server,
  query: &ParsedQuery,
  end: Instant,
) -> Result<Option<argus_os::SimilarPost>> {
  let Some(id) = query.similar else {
    return Ok(None);
  };
  let os = &server.os;
  let event = crate::os::within(end, async {
    os.post(&id).await.map_err(|error| os.os_failure(&error))
  })
  .await??
  .ok_or(SIMILAR_NOT_FOUND)?;
  // bounded: the text is the key of the embedding cache, the whole input of the embedder and the
  // `like` of `more_like_this` (analysed in full); the model reads about 512 tokens anyway
  // the texts that are indexed: a picture may have a description only
  let text: String = argus_os::attributes::texts(&event)
    .join("\n")
    .trim()
    .chars()
    .take(SIMILAR_TEXT_CHARS)
    .collect();
  if text.is_empty() {
    return Err(SIMILAR_NOT_FOUND);
  }
  Ok(Some(argus_os::SimilarPost { id, text }))
}

/// The embedder for a semantic or hybrid search: on, and the index has vectors.
pub(crate) fn ready(server: &Server) -> Result<&Arc<Semantic>> {
  let semantic = server.semantic.as_ref().ok_or(UNSUPPORTED_MODE)?;
  if server.views.mapping_version() < VECTOR_MAPPING {
    server
      .metrics
      .semantic_requests
      .with_label_values(&["unavailable"])
      .inc();
    return Err(SEMANTIC_UNAVAILABLE);
  }
  Ok(semantic)
}

/// The failure of a semantic query that cannot be built.
pub(crate) fn failure(error: SemanticError) -> Failure {
  match error {
    SemanticError::NoWords | SemanticError::MixedKinds => INVALID_MODE,
    SemanticError::Translate(argus_os::TranslateError::Invalid { span }) => match span {
      Some(span) => Failure::INVALID.at(span),
      None => Failure::INVALID,
    },
  }
}

/// The `knn` hits of `query` (at most K): by similarity, or newest first when `newest`. `exclude`
/// is the keyword query of a hybrid search.
pub(crate) async fn hits(
  server: &Server,
  semantic: &Semantic,
  query: &argus_os::semantic::SemanticQuery,
  exclude: Option<&Value>,
  newest: bool,
  end: Instant,
) -> Result<Vec<SearchHit>> {
  let vector = semantic.vector(&query.text, end, &server.metrics).await?;
  let body = argus_os::semantic::knn_body(&vector, &query.filter, exclude);
  let os = &server.os;
  let mut hits = crate::os::within(end, async {
    os.knn(&body).await.map_err(|error| os.os_failure(&error))
  })
  .await??;
  if newest {
    hits.sort_by(|a, b| (b.key.created_at, a.key.id).cmp(&(a.key.created_at, b.key.id)));
  }
  Ok(hits)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn fake_vectors_are_unit_length_and_share_words() {
    let cat = fake_vector("猫");
    let both = fake_vector("猫 犬");
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
    assert!((dot(&cat, &cat) - 1.0).abs() < 1e-6);
    assert!(dot(&cat, &both) > 0.7);
    assert!(dot(&cat, &fake_vector("鳥")) < 0.01);
  }

  /// A caller that stops waiting (a client gone) leaves the session to the blocking task, which
  /// puts it back with the permit: every later request still finds a session.
  #[tokio::test]
  async fn a_cancelled_embedding_returns_its_session_and_permit() {
    let pool = Arc::new(Mutex::new(vec![1u32, 2]));
    let permits = Arc::new(Semaphore::new(2));
    let (started, wait) = std::sync::mpsc::channel::<()>();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let permit = Arc::clone(&permits).acquire_owned().await.unwrap();
    let call = tokio::spawn({
      let pool = Arc::clone(&pool);
      async move {
        on_session(&pool, permit, move |session| {
          started.send(()).unwrap();
          gate.recv().unwrap();
          *session
        })
        .await
      }
    });
    tokio::task::spawn_blocking(move || wait.recv().unwrap())
      .await
      .unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    assert_eq!(pool.lock().unwrap().len(), 1, "still running");
    release.send(()).unwrap();
    for _ in 0..100 {
      if pool.lock().unwrap().len() == 2 {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pool.lock().unwrap().len(), 2);
    assert_eq!(permits.available_permits(), 2);
    // A panic returns the session too.
    let permit = Arc::clone(&permits).acquire_owned().await.unwrap();
    let failed = on_session(&pool, permit, |_: &mut u32| -> u32 { panic!("embedding") }).await;
    assert_eq!(failed.unwrap_err().code, Failure::UNAVAILABLE.code);
    assert_eq!(pool.lock().unwrap().len(), 2);
    assert_eq!(permits.available_permits(), 2);
  }

  #[tokio::test]
  async fn a_request_without_a_permit_in_time_is_busy_and_vectors_are_cached() {
    let config = SemanticConfig {
      embed_permits: 1,
      permit_wait_millis: 20,
      ..SemanticConfig::default()
    };
    let semantic = Semantic::fake(&config);
    let metrics = crate::metrics::Metrics::new().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let first = semantic.vector("猫", end, &metrics).await.unwrap();
    let held = semantic.hold_permits().unwrap();
    // Cached: no permit needed.
    assert_eq!(semantic.vector("猫", end, &metrics).await.unwrap(), first);
    let busy = semantic.vector("犬", end, &metrics).await.unwrap_err();
    assert_eq!(busy.code, "semantic_busy");
    drop(held);
    assert!(semantic.vector("犬", end, &metrics).await.is_ok());
    let count = |result| metrics.semantic_requests.with_label_values(&[result]).get();
    assert_eq!((count("ok"), count("cached"), count("busy")), (2, 1, 1));
  }
}
