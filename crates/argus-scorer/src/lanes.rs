//! The two lanes (design §5.2) and the scoring of what they select: one combined record per
//! document, with each model that is due for it.

use std::{
  collections::{HashMap, VecDeque},
  num::NonZeroUsize,
  time::{Duration, Instant},
};

use argus_nostr::EventId;
use argus_proto::{EmbScore, MlScore, ScoreRecord};
use lru::LruCache;
use serde_json::Value;

use crate::{
  laya::Answer,
  metrics::Metrics,
  pool::{Job, Models, Output},
  select::{Class, Doc, Index, Mirror, PROFILE_KIND, Versions},
  state::State,
};

/// Entries of the vector cache (a repeated text reuses its vector): ~0.5 KB each.
const VECTOR_CACHE_ENTRIES: usize = 1 << 16;

/// What the lanes need to know besides the index.
#[derive(Clone, Debug)]
pub struct Settings {
  pub versions: Versions,
  pub new_lane_size: usize,
  pub new_lane_max_lag: Duration,
  pub backlog_page: usize,
  /// Documents scored per backlog step (the new lane runs between steps).
  pub backlog_chunk: usize,
  pub in_flight: Duration,
  pub cache_entries: usize,
  /// A finished backlog pass starts again after this long.
  pub backlog_rest: Duration,
}

/// The new lane's position and what it has seen of the mirror.
pub struct NewLane {
  /// `(max_seq, when it was first seen)`, ascending: the lag of the cursor is the age of the
  /// first entry above it.
  seen: VecDeque<(u64, Instant)>,
}

/// The backlog lane's place in its pass.
pub struct Backlog {
  page: VecDeque<Doc>,
  search_after: Option<Vec<Value>>,
  rest_until: Option<Instant>,
  /// What the pass walks: posts, then profiles (when ruri is on), then a rest.
  pub class: Class,
}

impl Default for Backlog {
  fn default() -> Self {
    Self {
      page: VecDeque::new(),
      search_after: None,
      rest_until: None,
      class: Class::Posts,
    }
  }
}

pub struct Lanes {
  pub settings: Settings,
  pub new_lane: NewLane,
  pub backlog: Backlog,
  in_flight: HashMap<EventId, Instant>,
  /// Laya's answers by the BLAKE3 of the raw text.
  cache: LruCache<[u8; 32], (u8, u8)>,
  /// ruri's int8 vectors and scales by the BLAKE3 of the model input.
  vectors: LruCache<[u8; 32], (Vec<i8>, f32)>,
}

/// What a step did, for the loop and the tests.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Step {
  pub records: Vec<ScoreRecord>,
  /// The new lane's cursor changed (state.json is to be saved after the spool is published).
  pub cursor_moved: bool,
}

fn now_seconds() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_secs())
}

/// The ruri input of a document: the R3-cleaned text of a post, the profile text of a kind 0
/// (design §5.7). None when nothing is left to embed (no vector).
pub fn ruri_input(doc: &Doc) -> Option<String> {
  let text = doc.content.expose();
  let input = if doc.kind == PROFILE_KIND {
    argus_os::clean::profile_text(text)?
  } else {
    argus_os::clean::clean(text)
  };
  (!input.is_empty()).then_some(input)
}

/// One part of a record: decided already, or the slot of a job to run.
enum Part<T> {
  Ready(T),
  Slot(usize),
}

/// Distinct inputs of one model in one step: a spam wave in one page costs one run.
struct Batch {
  inputs: Vec<String>,
  keys: Vec<[u8; 32]>,
  slots: HashMap<[u8; 32], usize>,
}

impl Batch {
  fn new() -> Self {
    Self {
      inputs: Vec::new(),
      keys: Vec::new(),
      slots: HashMap::new(),
    }
  }

  fn slot(&mut self, key: [u8; 32], input: &str) -> usize {
    *self.slots.entry(key).or_insert_with(|| {
      self.inputs.push(input.to_owned());
      self.keys.push(key);
      self.inputs.len() - 1
    })
  }
}

impl Lanes {
  pub fn new(settings: Settings) -> Self {
    let entries = NonZeroUsize::new(settings.cache_entries.max(1)).expect("at least one");
    let vectors = NonZeroUsize::new(VECTOR_CACHE_ENTRIES).expect("at least one");
    Self {
      settings,
      new_lane: NewLane {
        seen: VecDeque::new(),
      },
      backlog: Backlog::default(),
      in_flight: HashMap::new(),
      cache: LruCache::new(entries),
      vectors: LruCache::new(vectors),
    }
  }

  /// The new lane, once: reset on a new store or an older copy, flood cap, then one page after
  /// the cursor. `state` is updated in place.
  pub fn new_lane(
    &mut self,
    index: &mut dyn Index,
    model: &mut dyn Models,
    metrics: &Metrics,
    mirror: &Mirror,
    state: &mut State,
    now: Instant,
  ) -> anyhow::Result<Step> {
    let mut step = Step::default();
    if state.store_id.as_deref() != Some(mirror.store_id.as_str()) || mirror.max_seq < state.cursor
    {
      // A new store, or a `--restore-events` from an older copy: start at its end. The backlog
      // lane covers what is before.
      tracing::info!(
        phase = "scorer_cursor_reset",
        cursor = state.cursor,
        max_seq = mirror.max_seq,
        new_store = state.store_id.as_deref() != Some(mirror.store_id.as_str()),
      );
      state.store_id = Some(mirror.store_id.clone());
      state.cursor = mirror.max_seq;
      self.new_lane.seen.clear();
      step.cursor_moved = true;
    }
    if self
      .new_lane
      .seen
      .back()
      .is_none_or(|&(seq, _)| mirror.max_seq > seq)
    {
      self.new_lane.seen.push_back((mirror.max_seq, now));
    }
    while self
      .new_lane
      .seen
      .front()
      .is_some_and(|&(seq, _)| seq <= state.cursor)
    {
      self.new_lane.seen.pop_front();
    }
    let lag = self
      .new_lane
      .seen
      .front()
      .map_or(Duration::ZERO, |&(_, since)| {
        now.saturating_duration_since(since)
      });
    metrics
      .lag_seconds
      .with_label_values(&["new"])
      .set(lag.as_secs_f64());
    if lag > self.settings.new_lane_max_lag {
      // Flood cap: fresh posts first; the gap goes to the newest-first backlog lane.
      tracing::warn!(
        phase = "scorer_flood_cap",
        skipped_seqs = mirror.max_seq - state.cursor,
        lag_seconds = lag.as_secs(),
      );
      metrics.flood_cap_total.with_label_values(&["new"]).inc();
      state.cursor = mirror.max_seq;
      self.new_lane.seen.clear();
      step.cursor_moved = true;
      return Ok(step);
    }
    if mirror.max_seq <= state.cursor {
      return Ok(step);
    }
    let size = self.settings.new_lane_size;
    let docs = index.new_docs(
      state.cursor,
      mirror.max_seq,
      size,
      &self.settings.versions.kinds(),
    )?;
    let next = if docs.len() < size {
      mirror.max_seq
    } else {
      docs.last().map_or(mirror.max_seq, |doc| doc.origin_seq)
    };
    step.records = self.score("new", docs, model, metrics, now);
    if next != state.cursor {
      state.cursor = next;
      step.cursor_moved = true;
    }
    Ok(step)
  }

  /// One backlog step: up to `backlog_chunk` documents of the current page, a new page when it is
  /// used up. A pass over the posts is followed by one over the profiles (ruri on), then a rest.
  pub fn backlog_step(
    &mut self,
    index: &mut dyn Index,
    model: &mut dyn Models,
    metrics: &Metrics,
    now: Instant,
  ) -> anyhow::Result<Step> {
    if self.backlog.rest_until.is_some_and(|until| now < until) {
      return Ok(Step::default());
    }
    self.backlog.rest_until = None;
    if self.backlog.page.is_empty() {
      let page = index.backlog(
        self.backlog.search_after.as_deref(),
        self.settings.backlog_page,
        self.backlog.class,
        &self.settings.versions,
      )?;
      match page.last() {
        None => {
          // The pass is over: the filter removed what was finished, `search_after` got past
          // what failed. The profiles follow the posts; after them, a rest and the top again.
          self.backlog.search_after = None;
          tracing::info!(
            phase = "scorer_backlog_pass_done",
            class = self.backlog.class.as_str()
          );
          match self.backlog.class {
            Class::Posts if self.settings.versions.ruri.is_some() => {
              self.backlog.class = Class::Profiles;
            }
            _ => {
              self.backlog.class = Class::Posts;
              self.backlog.rest_until = Some(now + self.settings.backlog_rest);
              metrics.lag_seconds.with_label_values(&["backlog"]).set(0.0);
            }
          }
          return Ok(Step::default());
        }
        Some(last) => self.backlog.search_after = Some(last.sort.clone()),
      }
      self.backlog.page = page.into();
    }
    let take = self.settings.backlog_chunk.min(self.backlog.page.len());
    let docs: Vec<Doc> = self.backlog.page.drain(..take).collect();
    if let Some(oldest) = docs.iter().map(|doc| doc.created_at).min() {
      metrics
        .lag_seconds
        .with_label_values(&["backlog"])
        .set(now_seconds().saturating_sub(oldest) as f64);
    }
    Ok(Step {
      records: self.score("backlog", docs, model, metrics, now),
      cursor_moved: false,
    })
  }

  /// The records of `docs`: finished and in-flight documents skipped; for each model due, empty
  /// input decided without it, repeated input from the cache, the rest through the models. One
  /// record per document with every part that succeeded.
  fn score(
    &mut self,
    lane: &str,
    docs: Vec<Doc>,
    model: &mut dyn Models,
    metrics: &Metrics,
    now: Instant,
  ) -> Vec<ScoreRecord> {
    let expiry = self.settings.in_flight;
    self
      .in_flight
      .retain(|_, since| now.saturating_duration_since(*since) < expiry);
    let versions = self.settings.versions.clone();
    type Pending = (
      EventId,
      Option<Part<(u8, u8)>>,
      Option<Part<Option<(Vec<i8>, f32)>>>,
    );
    let mut pending: Vec<Pending> = Vec::new();
    let mut laya = Batch::new();
    let mut ruri = Batch::new();
    let mut skipped = 0;
    for doc in docs {
      let (laya_due, ruri_due) = (versions.laya_due(&doc), versions.ruri_due(&doc));
      if !(laya_due || ruri_due) || self.in_flight.contains_key(&doc.id) {
        skipped += 1;
        continue;
      }
      let laya_part = laya_due.then(|| {
        let text = doc.content.expose();
        if text.trim().is_empty() {
          return Part::Ready((0, 0));
        }
        let key = *blake3::hash(text.as_bytes()).as_bytes();
        match self.cache.get(&key) {
          Some(&scores) => Part::Ready(scores),
          None => Part::Slot(laya.slot(key, text)),
        }
      });
      let ruri_part = ruri_due.then(|| match ruri_input(&doc) {
        None => Part::Ready(None),
        Some(input) => {
          let key = *blake3::hash(input.as_bytes()).as_bytes();
          match self.vectors.get(&key) {
            Some(vector) => Part::Ready(Some(vector.clone())),
            None => Part::Slot(ruri.slot(key, &input)),
          }
        }
      });
      pending.push((doc.id, laya_part, ruri_part));
    }
    let laya_runs = laya.inputs.len();
    let jobs: Vec<Job> = std::mem::take(&mut laya.inputs)
      .into_iter()
      .map(Job::Laya)
      .chain(std::mem::take(&mut ruri.inputs).into_iter().map(Job::Ruri))
      .collect();
    let mut outputs = if jobs.is_empty() {
      Vec::new()
    } else {
      model.run(jobs)
    };
    let ruri_outputs = outputs.split_off(laya_runs.min(outputs.len()));
    let failed = |error: anyhow::Error| {
      tracing::warn!(phase = "scorer_post_failed", lane, error = %format_args!("{error:#}"));
    };
    let answers: Vec<Option<(u8, u8)>> = outputs
      .into_iter()
      .map(|output| match output {
        Ok(Output::Laya(Answer { spam, nsfw })) => {
          Some((Answer::percent(spam), Answer::percent(nsfw)))
        }
        Ok(Output::Ruri(_)) => {
          failed(anyhow::anyhow!("a ruri output for a Laya job"));
          None
        }
        Err(error) => {
          failed(error);
          None
        }
      })
      .collect();
    let embedded: Vec<Option<(Vec<i8>, f32)>> = ruri_outputs
      .into_iter()
      .map(|output| match output {
        Ok(Output::Ruri(vector)) => Some(crate::ruri::quantize(&vector)),
        Ok(Output::Laya(_)) => {
          failed(anyhow::anyhow!("a Laya output for a ruri job"));
          None
        }
        Err(error) => {
          failed(error);
          None
        }
      })
      .collect();
    for (slot, scores) in answers.iter().enumerate() {
      if let Some(scores) = scores {
        self.cache.put(laya.keys[slot], *scores);
      }
    }
    for (slot, vector) in embedded.iter().enumerate() {
      if let Some(vector) = vector {
        self.vectors.put(ruri.keys[slot], vector.clone());
      }
    }
    let (mut scored, mut empty, mut cached, mut errors) = (0, 0, 0, 0);
    let mut records = Vec::new();
    for (id, laya_part, ruri_part) in pending {
      let mut ran = false;
      let mut failed_part = false;
      let mut all_empty = true;
      let ml = match laya_part {
        None => None,
        Some(Part::Ready(scores)) => {
          all_empty &= scores == (0, 0);
          Some(scores)
        }
        Some(Part::Slot(slot)) => {
          ran = true;
          all_empty = false;
          let scores = answers.get(slot).copied().flatten();
          failed_part |= scores.is_none();
          scores
        }
      };
      let emb = match ruri_part {
        None => None,
        Some(Part::Ready(vector)) => {
          all_empty &= vector.is_none();
          Some(vector)
        }
        Some(Part::Slot(slot)) => {
          ran = true;
          all_empty = false;
          let vector = embedded.get(slot).cloned().flatten();
          failed_part |= vector.is_none();
          vector.map(Some)
        }
      };
      if failed_part {
        errors += 1;
      }
      let record = ScoreRecord {
        id,
        ml: ml.map(|(spam, nsfw)| MlScore {
          v: versions.laya.clone().expect("due only with a version"),
          spam,
          nsfw,
        }),
        emb: emb.map(|vector| {
          let (q, s) = match vector {
            Some((q, s)) => (Some(q), Some(s)),
            None => (None, None),
          };
          EmbScore {
            v: versions.ruri.clone().expect("due only with a version"),
            q,
            s,
          }
        }),
      };
      if record.ml.is_none() && record.emb.is_none() {
        // Every part failed: left for the next pass.
        continue;
      }
      if !failed_part {
        if ran {
          scored += 1;
        } else if all_empty {
          empty += 1;
        } else {
          cached += 1;
        }
      }
      self.in_flight.insert(id, now);
      records.push(record);
    }
    metrics.count(lane, "skipped", skipped);
    metrics.count(lane, "empty", empty);
    metrics.count(lane, "cached", cached);
    metrics.count(lane, "scored", scored);
    metrics.count(lane, "error", errors);
    records
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use argus_nostr::Sensitive;
  use serde_json::json;

  use super::*;
  use crate::select::{POST_KINDS, backlog_query};

  /// A fake event index: documents by id, with the filters and sorts of the real one.
  #[derive(Default)]
  struct Fake {
    docs: BTreeMap<EventId, Doc>,
    backlog_calls: Vec<(Class, Option<Vec<Value>>)>,
  }

  fn id(n: u32) -> EventId {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    EventId::from_bytes(bytes)
  }

  impl Fake {
    fn add(&mut self, n: u32, kind: u16, origin_seq: u64, text: &str, ml: Option<&str>) {
      self.add_embedded(n, kind, origin_seq, text, ml, None);
    }

    fn add_embedded(
      &mut self,
      n: u32,
      kind: u16,
      origin_seq: u64,
      text: &str,
      ml: Option<&str>,
      emb_v: Option<&str>,
    ) {
      self.docs.insert(
        id(n),
        Doc {
          id: id(n),
          kind,
          created_at: 1_000 + u64::from(n),
          origin_seq,
          content: Sensitive::new(text.into()),
          ml: ml.map(str::to_owned),
          emb_v: emb_v.map(str::to_owned),
          sort: Vec::new(),
        },
      );
    }

    /// What ingest and the mirror would do with `records`.
    fn apply(&mut self, records: &[ScoreRecord]) {
      for record in records {
        let doc = self.docs.get_mut(&record.id).unwrap();
        if let Some(ml) = &record.ml {
          doc.ml = Some(ml.v.clone());
        }
        if let Some(emb) = &record.emb {
          doc.emb_v = Some(emb.v.clone());
        }
      }
    }
  }

  /// The backlog predicate of [`backlog_query`], evaluated on a fake document.
  fn due(class: Class, versions: &Versions, doc: &Doc) -> bool {
    let query = backlog_query(class, versions);
    let Some(query) = query else { return false };
    let kinds: Vec<u16> =
      serde_json::from_value(query["bool"]["filter"][0]["terms"]["kind"].clone()).unwrap();
    kinds.contains(&doc.kind)
      && query["bool"]["should"]
        .as_array()
        .unwrap()
        .iter()
        .any(|clause| {
          let term = &clause["bool"]["must_not"][0]["term"];
          let (field, version) = term.as_object().unwrap().iter().next().unwrap();
          let held = if field == "ml" { &doc.ml } else { &doc.emb_v };
          held.as_deref() != version.as_str()
        })
  }

  impl Index for Fake {
    fn mirror(&mut self) -> anyhow::Result<Option<Mirror>> {
      unreachable!()
    }

    fn mapping_version(&mut self) -> anyhow::Result<Option<u32>> {
      unreachable!()
    }

    fn new_docs(
      &mut self,
      after: u64,
      upto: u64,
      size: usize,
      kinds: &[u16],
    ) -> anyhow::Result<Vec<Doc>> {
      let mut docs: Vec<Doc> = self
        .docs
        .values()
        .filter(|doc| doc.origin_seq > after && doc.origin_seq <= upto)
        .filter(|doc| kinds.contains(&doc.kind))
        .cloned()
        .collect();
      docs.sort_by_key(|doc| doc.origin_seq);
      docs.truncate(size);
      Ok(docs)
    }

    fn backlog(
      &mut self,
      search_after: Option<&[Value]>,
      size: usize,
      class: Class,
      versions: &Versions,
    ) -> anyhow::Result<Vec<Doc>> {
      self
        .backlog_calls
        .push((class, search_after.map(<[Value]>::to_vec)));
      let key = |doc: &Doc| (std::cmp::Reverse(doc.created_at), doc.id.to_hex());
      let after = search_after.map(|values| {
        (
          std::cmp::Reverse(values[0].as_u64().unwrap()),
          values[1].as_str().unwrap().to_owned(),
        )
      });
      let mut docs: Vec<Doc> = self
        .docs
        .values()
        .filter(|doc| due(class, versions, doc))
        .filter(|doc| after.as_ref().is_none_or(|after| key(doc) > *after))
        .cloned()
        .collect();
      docs.sort_by_key(key);
      docs.truncate(size);
      for doc in &mut docs {
        doc.sort = vec![json!(doc.created_at), json!(doc.id.to_hex())];
      }
      Ok(docs)
    }

    fn count(&mut self, _: &Value) -> anyhow::Result<u64> {
      unreachable!()
    }
  }

  /// Laya: P = the text's length / 100, so a record tells which text it came from. ruri: a
  /// vector whose first component is the input's length. Counts calls; "fail" fails both.
  #[derive(Default)]
  struct Model {
    texts: usize,
    embedded: Vec<String>,
  }

  impl Models for Model {
    fn run(&mut self, jobs: Vec<Job>) -> Vec<anyhow::Result<Output>> {
      jobs
        .into_iter()
        .map(|job| match job {
          Job::Laya(text) => {
            self.texts += 1;
            if text == "fail" {
              return Err(anyhow::anyhow!("boom"));
            }
            Ok(Output::Laya(Answer {
              spam: text.len() as f32 / 100.0,
              nsfw: 0.0,
            }))
          }
          Job::Ruri(text) => {
            self.embedded.push(text.clone());
            if text == "fail" || text == "ruri fails" {
              return Err(anyhow::anyhow!("boom"));
            }
            Ok(Output::Ruri(vec![text.chars().count() as f32, 1.0]))
          }
        })
        .collect()
    }
  }

  fn settings() -> Settings {
    Settings {
      versions: Versions {
        laya: Some("laya-v1".into()),
        ruri: None,
      },
      new_lane_size: 2,
      new_lane_max_lag: Duration::from_secs(600),
      backlog_page: 3,
      backlog_chunk: 2,
      in_flight: Duration::from_secs(600),
      cache_entries: 100,
      backlog_rest: Duration::from_secs(60),
    }
  }

  fn with_ruri() -> Settings {
    let mut settings = settings();
    settings.versions.ruri = Some("ruri-v1".into());
    settings
  }

  fn mirror(store: &str, max_seq: u64) -> Mirror {
    Mirror {
      store_id: store.into(),
      max_seq,
      updated_at: 0,
      source: None,
    }
  }

  #[test]
  fn new_lane_pages_by_origin_seq_skips_finished_and_resets_on_a_new_store() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    index.add(1, 1, 1, "a", None);
    index.add(2, 0, 2, "profile", None);
    index.add(3, 1, 3, "abc", Some("laya-v1"));
    index.add(4, 30023, 4, "  \n", None);
    index.add(5, 1111, 5, "abcd", None);
    let mut lanes = Lanes::new(settings());
    let mut model = Model::default();
    let mut state = State::default();
    let now = Instant::now();
    // First sight of a store: the cursor starts at its end, nothing older is taken.
    let step = lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 0),
        &mut state,
        now,
      )
      .unwrap();
    assert!(step.cursor_moved && step.records.is_empty());
    assert_eq!((state.store_id.as_deref(), state.cursor), (Some("s"), 0));
    // Size 2: posts at 1 and 3 (without ruri the profile is not selected), the cursor stops at 3.
    let step = lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 5),
        &mut state,
        now,
      )
      .unwrap();
    assert_eq!(state.cursor, 3);
    assert_eq!(step.records.len(), 1, "3 is finished");
    assert_eq!(step.records[0].id, id(1));
    assert_eq!(step.records[0].ml.as_ref().unwrap().spam, 1);
    assert!(step.records[0].emb.is_none(), "ruri is off");
    let step = lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 5),
        &mut state,
        now,
      )
      .unwrap();
    assert_eq!(state.cursor, 5);
    let scores: Vec<_> = step
      .records
      .iter()
      .map(|record| (record.id, record.ml.as_ref().unwrap().spam))
      .collect();
    assert_eq!(
      scores,
      vec![(id(4), 0), (id(5), 4)],
      "empty text: 0 without Laya"
    );
    assert_eq!(model.texts, 2);
    // A restore from an older copy, then another store: back to its end.
    lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 2),
        &mut state,
        now,
      )
      .unwrap();
    assert_eq!(state.cursor, 2);
    lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("t", 9),
        &mut state,
        now,
      )
      .unwrap();
    assert_eq!((state.store_id.as_deref(), state.cursor), (Some("t"), 9));
  }

  #[test]
  fn flood_cap_jumps_the_cursor_to_the_newest() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    for n in 1..=10 {
      index.add(n, 1, u64::from(n), "spam wave", None);
    }
    let mut lanes = Lanes::new(settings());
    let mut model = Model::default();
    let mut state = State {
      store_id: Some("s".into()),
      cursor: 0,
      spool_counter: 0,
    };
    let start = Instant::now();
    lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 10),
        &mut state,
        start,
      )
      .unwrap();
    assert_eq!(state.cursor, 2);
    // Ten minutes later the oldest unscored post is still waiting: jump.
    let later = start + Duration::from_secs(601);
    let step = lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 10),
        &mut state,
        later,
      )
      .unwrap();
    assert!(step.cursor_moved && step.records.is_empty());
    assert_eq!(state.cursor, 10);
    assert_eq!(metrics.flood_cap_total.with_label_values(&["new"]).get(), 1);
    // The repeated text was scored once (content-hash cache).
    assert_eq!(model.texts, 1);
  }

  #[test]
  fn backlog_goes_newest_first_with_search_after_and_skips_finished_posts() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    index.add(1, 1, 1, "one", None);
    index.add(2, 1, 2, "two", Some("laya-v1"));
    index.add(3, 0, 3, "profile", None);
    index.add(4, 1, 4, "fail", None);
    index.add(5, 42, 5, "five5", None);
    index.add(6, 1, 6, "six", Some("laya-old"));
    let mut lanes = Lanes::new(settings());
    let mut model = Model::default();
    let now = Instant::now();
    let mut ids = Vec::new();
    for _ in 0..4 {
      let step = lanes
        .backlog_step(&mut index, &mut model, &metrics, now)
        .unwrap();
      ids.extend(step.records.iter().map(|record| record.id));
    }
    // 6 (old version), 5, 4 (fails: left for the next pass), then the next page: 1.
    assert_eq!(ids, vec![id(6), id(5), id(1)]);
    assert_eq!(index.backlog_calls.len(), 3, "two pages and the empty end");
    assert!(index.backlog_calls[0].1.is_none());
    assert_eq!(
      index.backlog_calls[1].1.as_ref().unwrap()[0],
      json!(1_004),
      "search_after the last of the first page"
    );
    assert!(
      index
        .backlog_calls
        .iter()
        .all(|(class, _)| *class == Class::Posts),
      "no profile pass without ruri"
    );
    // The pass is over: it rests, then starts from the top; in-flight posts are not taken again.
    assert!(
      lanes
        .backlog_step(&mut index, &mut model, &metrics, now)
        .unwrap()
        .records
        .is_empty()
    );
    let after_rest = now + Duration::from_secs(61);
    let step = lanes
      .backlog_step(&mut index, &mut model, &metrics, after_rest)
      .unwrap();
    assert!(
      step.records.is_empty(),
      "only in-flight and failing posts are left"
    );
    assert_eq!(
      metrics
        .posts_total
        .with_label_values(&["backlog", "error"])
        .get(),
      1
    );
  }

  #[test]
  fn with_ruri_a_post_gets_one_combined_record_and_a_profile_only_an_embedding() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    // A post: cleaned before ruri (URL and hashtag go), raw for Laya.
    index.add(1, 1, 1, "猫 https://example.com/a.png #tag", None);
    // A profile: name and about; never Laya.
    index.add(
      2,
      0,
      2,
      r#"{"name":"ねこ","about":"猫が好き","picture":"https://e.com/p.png"}"#,
      None,
    );
    // Empty after cleaning: an embedding version without a vector; Laya still runs on the raw text.
    index.add(3, 1, 3, "https://example.com/only", None);
    // Scored by Laya already: ruri alone.
    index.add(4, 1, 4, "laya done", Some("laya-v1"));
    // A profile of invalid JSON: no vector.
    index.add(5, 0, 5, "not json", None);
    let mut lanes = Lanes::new(with_ruri());
    let mut model = Model::default();
    let mut state = State {
      store_id: Some("s".into()),
      cursor: 0,
      spool_counter: 0,
    };
    lanes.settings.new_lane_size = 10;
    let step = lanes
      .new_lane(
        &mut index,
        &mut model,
        &metrics,
        &mirror("s", 5),
        &mut state,
        Instant::now(),
      )
      .unwrap();
    let records: BTreeMap<EventId, &ScoreRecord> = step
      .records
      .iter()
      .map(|record| (record.id, record))
      .collect();
    assert_eq!(records.len(), 5);
    let post = records[&id(1)];
    assert_eq!(post.ml.as_ref().unwrap().v, "laya-v1");
    assert_eq!(
      post.ml.as_ref().unwrap().spam,
      34,
      "Laya saw the raw text (bytes)"
    );
    let emb = post.emb.as_ref().unwrap();
    assert_eq!(emb.v, "ruri-v1");
    assert_eq!(emb.q.as_ref().unwrap(), &vec![127, 127], "quantized [1, 1]");
    let profile = records[&id(2)];
    assert!(profile.ml.is_none(), "Laya never scores a profile");
    assert!(profile.emb.as_ref().unwrap().q.is_some());
    let empty = records[&id(3)];
    assert!(empty.ml.is_some());
    let empty = empty.emb.as_ref().unwrap();
    assert!(empty.q.is_none() && empty.s.is_none());
    let ruri_only = records[&id(4)];
    assert!(ruri_only.ml.is_none() && ruri_only.emb.is_some());
    let invalid = records[&id(5)].emb.as_ref().unwrap();
    assert!(invalid.q.is_none());
    for record in &step.records {
      record.check().unwrap();
    }
    assert_eq!(model.embedded, vec!["猫", "ねこ\n猫が好き", "laya done"]);
    assert_eq!(
      model.texts, 2,
      "posts 1 and 3 only: never the profiles or the finished 4"
    );
  }

  #[test]
  fn a_part_that_fails_leaves_the_other_and_the_document_is_tried_again() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    index.add(1, 1, 1, "ruri fails", None);
    index.add(2, 1, 2, "fail", None);
    let mut lanes = Lanes::new(with_ruri());
    let mut model = Model::default();
    let step = lanes
      .backlog_step(&mut index, &mut model, &metrics, Instant::now())
      .unwrap();
    assert_eq!(step.records.len(), 1, "both parts of 2 failed");
    let record = &step.records[0];
    assert_eq!(record.id, id(1));
    assert!(record.ml.is_some() && record.emb.is_none());
    assert_eq!(
      metrics
        .posts_total
        .with_label_values(&["backlog", "error"])
        .get(),
      2
    );
    // Applied: Laya is done for 1, ruri still due.
    index.apply(&step.records);
    let doc = &index.docs[&id(1)];
    assert!(
      !Versions {
        ruri: None,
        ..lanes.settings.versions.clone()
      }
      .laya_due(doc)
    );
    assert!(lanes.settings.versions.ruri_due(doc));
  }

  #[test]
  fn the_backlog_walks_the_posts_then_the_profiles_and_never_takes_a_finished_one_again() {
    let metrics = Metrics::new().unwrap();
    let mut index = Fake::default();
    // Profiles are newer than the posts, but come after them.
    index.add(9, 0, 9, r#"{"name":"新しい人"}"#, None);
    index.add(1, 1, 1, "post one", None);
    index.add(2, 1, 2, "post two", Some("laya-v1"));
    // Finished: a post with both versions and a profile with the embedding.
    index.add_embedded(3, 1, 3, "done", Some("laya-v1"), Some("ruri-v1"));
    index.add_embedded(8, 0, 8, r#"{"name":"done"}"#, None, Some("ruri-v1"));
    let mut lanes = Lanes::new(with_ruri());
    lanes.settings.backlog_page = 10;
    lanes.settings.backlog_chunk = 10;
    let mut model = Model::default();
    let now = Instant::now();
    let mut order = Vec::new();
    for _ in 0..4 {
      let step = lanes
        .backlog_step(&mut index, &mut model, &metrics, now)
        .unwrap();
      index.apply(&step.records);
      order.extend(step.records.iter().map(|record| record.id));
    }
    assert_eq!(order, vec![id(2), id(1), id(9)]);
    let classes: Vec<Class> = index
      .backlog_calls
      .iter()
      .map(|(class, _)| *class)
      .collect();
    assert_eq!(
      classes,
      [Class::Posts, Class::Posts, Class::Profiles, Class::Profiles]
    );
    // Resting after the profiles; then nothing is due in either class.
    assert_eq!(lanes.backlog.class, Class::Posts);
    let later = now + Duration::from_secs(3600);
    for _ in 0..3 {
      assert!(
        lanes
          .backlog_step(&mut index, &mut model, &metrics, later)
          .unwrap()
          .records
          .is_empty()
      );
    }
    for doc in index.docs.values() {
      assert!(!lanes.settings.versions.laya_due(doc), "{:?}", doc.id);
      assert!(!lanes.settings.versions.ruri_due(doc), "{:?}", doc.id);
      if doc.kind == PROFILE_KIND {
        assert!(doc.ml.is_none());
      }
    }
    assert!(POST_KINDS.contains(&1));
  }
}
