use std::{
  collections::{BTreeMap, BTreeSet, HashSet},
  fs,
  os::unix::fs::PermissionsExt,
  path::{Path, PathBuf},
  sync::Arc,
  time::{Duration, Instant},
};

use argus_index::{CommitPayload, Fields, IndexDocument};
use argus_nostr::{EventId, Filter, Pubkey, Signature};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde::Deserialize;
use serde_json::{Value, json};
use tantivy::{
  DocAddress, DocSet, Index, Searcher, TERMINATED,
  merge_policy::{LogMergePolicy, NoMergePolicy},
  query::EnableScoring,
};

use crate::{
  Failure,
  generation::{Snapshot, unix_now},
  live::{FilterQuery, QuerySet, measure_ram},
  search::{
    Admission, Budget, CompiledQuery, Keys, QueryContext, Ranking, SearchOptions, date_range,
    visible,
  },
  test_fixture::event,
};

#[derive(Deserialize)]
struct Question {
  id: String,
  q: String,
}

fn measurement_dir() -> Option<PathBuf> {
  std::env::var_os("ARGUS_S3_MEASURE_DIR").map(PathBuf::from)
}

fn open(root: &Path, fields: &Fields) -> Snapshot {
  let batch = fs::read_to_string(root.join("CURRENT"))
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  Snapshot::open(fields, root, batch, Instant::now()).unwrap()
}

fn addresses(searcher: &Searcher) -> impl Iterator<Item = DocAddress> + '_ {
  searcher
    .segment_readers()
    .iter()
    .enumerate()
    .flat_map(|(ord, segment)| {
      (0..segment.max_doc())
        .filter(|doc| !segment.is_deleted(*doc))
        .map(move |doc| DocAddress::new(ord as u32, doc))
    })
}

fn evaluate(
  fields: &Fields,
  snapshot: &Snapshot,
  question: &Question,
  ranking: Ranking,
  context: &QueryContext<'_>,
) -> (Option<Vec<EventId>>, Value) {
  let started = Instant::now();
  let mut budget = Budget::new(started + Duration::from_secs(5));
  let query = argus_query::parse(&question.q).unwrap();
  let result = CompiledQuery::with_ranking(fields, &query, Filter::default(), context, ranking)
    .and_then(|compiled| {
      compiled.search(fields, &snapshot.searcher, context, 10, true, &mut budget)
    });
  let metrics = json!({
      "candidates": budget.candidates,
      "raw_bytes": budget.raw_bytes,
      "seconds": started.elapsed().as_secs_f64(),
      "result": result.as_ref().err().map_or("ok", |error| error.code),
  });
  (
    result
      .ok()
      .map(|hits| hits.into_iter().map(|hit| hit.admission.id).collect()),
    metrics,
  )
}

#[test]
fn fixed_corpus_keyword_pool_and_exact_recall() {
  let Some(root) = measurement_dir() else {
    return;
  };
  let fields = Fields::default();
  let snapshot = open(&root.join("corpus/snapshots"), &fields);
  let now: u64 = fs::read_to_string(root.join("clock"))
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  let keys = Keys::new();
  let context = QueryContext { now, keys: &keys };
  let questions: Vec<Question> =
    serde_json::from_slice(&fs::read(root.join("queries.json")).unwrap()).unwrap();
  assert_eq!(questions.len(), 40);
  let exact = |id: &str| matches!(id, "q28" | "q29" | "q30" | "q31");
  let emoji = |id: &str| matches!(id, "q21" | "q22" | "q23");
  let mut oracle = BTreeMap::new();
  for doc in addresses(&snapshot.searcher) {
    let event = fields.stored_event(&snapshot.searcher, doc).unwrap();
    if visible(&event, now) {
      for q in questions.iter().filter(|q| exact(&q.id) || emoji(&q.id)) {
        let literal = if q.id == "q21" {
          // The corpus uses several suffixes for the same face.
          "´・ω・"
        } else {
          q.q.trim_matches('"')
        };
        let found = if exact(&q.id) {
          argus_text::quote_matches(event.content.expose(), &argus_text::fold_quote(literal))
        } else {
          event.content.expose().contains(literal)
        };
        if found {
          oracle
            .entry(q.id.as_str())
            .or_insert_with(HashSet::new)
            .insert(event.id);
        }
      }
    }
  }
  let mut pools = Vec::new();
  let mut methods = Vec::new();
  let mut log = Vec::new();
  let mut errors = Vec::new();
  for q in &questions {
    let mut union = BTreeSet::new();
    let mut method_hits = BTreeMap::new();
    for (name, ranking) in [
      (
        "ja",
        Ranking {
          cjk: false,
          freshness: 0.0,
        },
      ),
      ("ja_cjk", Ranking::default()),
      (
        "ja_cjk_fresh",
        Ranking {
          cjk: true,
          freshness: 1.0,
        },
      ),
    ] {
      let (ids, mut sample) = evaluate(&fields, &snapshot, q, ranking, &context);
      sample["query_id"] = json!(q.id);
      sample["method"] = json!(name);
      if let Some(hits) = ids {
        union.extend(hits.iter().copied());
        if name == "ja_cjk" && (exact(&q.id) || emoji(&q.id)) {
          let count = oracle.get(q.id.as_str()).map_or(0, HashSet::len);
          sample["oracle"] = json!(count);
          sample["hits"] = json!(hits.len());
          if count == 0 {
            errors.push(format!("{} independent oracle was empty", q.id));
          } else if exact(&q.id) {
            let contains = hits
              .iter()
              .filter(|id| oracle[q.id.as_str()].contains(id))
              .count();
            let recall = contains as f64 / count.min(10) as f64;
            sample["recall"] = json!(recall);
            if hits.is_empty() || contains != hits.len() || recall < 0.8 {
              errors.push(format!("{} exact recall or literal check failed", q.id));
            }
          } else {
            let matches = hits
              .iter()
              .filter(|id| oracle[q.id.as_str()].contains(id))
              .count();
            sample["oracle_hits"] = json!(matches);
            if matches == 0 {
              errors.push(format!("{} no independently expected emoji IDs", q.id));
            }
          }
        }
        method_hits.insert(name, hits);
      } else {
        errors.push(format!("{} {name} rejected: {}", q.id, sample["result"]));
      }
      log.push(sample);
    }
    // Hash-sort by the fixed seed and question ID so QA sees no method or rank.
    use sha2::{Digest, Sha256};
    let mut union: Vec<_> = union.into_iter().collect();
    union.sort_unstable_by_key(|id| {
      let mut digest = Sha256::new();
      digest.update(b"argus-s3-pool-v1-seed-23");
      digest.update(q.id.as_bytes());
      digest.update(id.as_bytes());
      <[u8; 32]>::from(digest.finalize())
    });
    pools.push(json!({"query_id":q.id,"candidates":union}));
    methods.push(json!({"query_id":q.id,"methods":method_hits}));
  }
  let known: Vec<Question> =
    serde_json::from_slice(&fs::read(root.join("known.json")).unwrap()).unwrap();
  assert_eq!(known.len(), 20);
  let mut reciprocal = 0.0;
  let mut found = 0;
  for q in &known {
    let (hits, sample) = evaluate(&fields, &snapshot, q, Ranking::default(), &context);
    if let Some(rank) = hits
      .unwrap_or_default()
      .iter()
      .position(|id| id.to_hex() == q.id)
    {
      found += 1;
      reciprocal += 1.0 / (rank + 1) as f64;
    } else if sample["result"] != "ok" {
      errors.push(format!("known item search failed: {}", sample["result"]));
    }
  }
  let count = pools
    .iter()
    .map(|pool| pool["candidates"].as_array().unwrap().len())
    .sum::<usize>();
  let write = |name, data: &Value| {
    fs::write(
      root.join(name),
      serde_json::to_string_pretty(data).unwrap() + "\n",
    )
    .unwrap()
  };
  write("keyword-pool.json", &json!(pools));
  write("keyword-methods.json", &json!(methods));
  write(
    "keyword-costs.json",
    &json!({
        "evaluated_at":now, "generation":snapshot.generation.batch,
        "documents":snapshot.searcher.num_docs(), "pool_entries":count,
        "known_items_hit_at_10":found as f64 / known.len() as f64,
        "known_items_mrr_at_10":reciprocal / known.len() as f64, "samples":log, "errors":errors,
    }),
  );
  assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn two_million_document_quote_budget() {
  let Some(root) = measurement_dir() else {
    return;
  };
  if std::env::var_os("ARGUS_S3_BUILD_STRESS").is_none() {
    return;
  }
  let fields = Fields::default();
  let source = open(&root.join("corpus/snapshots"), &fields);
  let now = unix_now();
  let corpus: Vec<_> = addresses(&source.searcher)
    .map(|address| {
      fields
        .stored_indexed_event(&source.searcher, address)
        .unwrap()
    })
    .filter(|indexed| visible(&indexed.event, now))
    .collect();
  let secp = Secp256k1::new();
  let signing = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([37; 32]).unwrap());
  let target = root.join("stress/snapshots");
  let count = build_copies(
    &fields,
    &corpus,
    &target,
    2_000_000,
    4,
    192_000_000,
    |event, copy| {
      // Preserve searchable text and raw tags. Distinguish copies with a
      // trailing tag and sign them in the synthetic series.
      event.tags.push(vec![
        "argus-load".into(),
        event.id.to_hex(),
        format!("{copy}"),
      ]);
      event.pubkey = Pubkey::from_bytes(signing.x_only_public_key().0.serialize());
      event.id = event.compute_id();
      event.sig = Signature::from_bytes(
        secp
          .sign_schnorr_no_aux_rand(event.id.as_bytes(), &signing)
          .to_byte_array(),
      );
    },
  );
  let snapshot = open(&target, &fields);
  assert_eq!(snapshot.searcher.num_docs(), count);
  let question = Question {
    id: "wide".into(),
    q: "\"の\"".into(),
  };
  let keys = Keys::new();
  let (hits, sample) = evaluate(
    &fields,
    &snapshot,
    &question,
    Ranking::default(),
    &QueryContext { now, keys: &keys },
  );
  fs::write(root.join("quotation-2m.json"), format!("{sample:#}\n")).unwrap();
  assert!(hits.is_none());
  assert_eq!(sample["result"], Failure::EXPENSIVE.code);
}

/// Write `count` documents, cycling through copies of `corpus`, into a new
/// generation `target/1` and select it. `adapt` makes each copy distinct.
fn build_copies(
  fields: &Fields,
  corpus: &[argus_rules::IndexedEvent],
  target: &Path,
  count: u64,
  threads: usize,
  heap: usize,
  mut adapt: impl FnMut(&mut argus_nostr::Event, u64),
) -> u64 {
  assert!(!corpus.is_empty());
  fs::create_dir_all(target.join("1")).unwrap();
  let index = Index::create_in_dir(target.join("1"), fields.schema.clone()).unwrap();
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(threads, heap)
    .unwrap();
  writer.set_merge_policy(Box::new(NoMergePolicy));
  let mut written = 0;
  'copies: for copy in 0.. {
    for source in corpus {
      let mut indexed = source.clone();
      adapt(&mut indexed.event, copy);
      written += 1;
      writer
        .add_document(fields.document(&indexed, written, written).unwrap())
        .unwrap();
      if written == count {
        break 'copies;
      }
    }
    println!("stress index documents: {written}");
  }
  let payload = CommitPayload {
    batch: 1,
    max_seq: written,
    store_id: Some("stress-fixture".into()),
    ..CommitPayload::default()
  };
  let mut commit = writer.prepare_commit().unwrap();
  commit.set_payload(&serde_json::to_string(&payload).unwrap());
  commit.commit().unwrap();
  writer.set_merge_policy(Box::new(LogMergePolicy::default()));
  writer.wait_merging_threads().unwrap();
  for file in ["meta.json", ".managed.json"] {
    fs::set_permissions(
      target.join("1").join(file),
      fs::Permissions::from_mode(0o644),
    )
    .unwrap();
  }
  fs::write(target.join("CURRENT"), "1\n").unwrap();
  written
}

#[test]
fn matching_a_and_b_on_the_same_two_million_document_snapshots() {
  let Some(root) = measurement_dir() else {
    return;
  };
  if std::env::var_os("ARGUS_S3_COMPARE_LIVE").is_none() {
    return;
  }
  let fields = Fields::default();
  let now = unix_now();
  let first = 2_000_000;
  let mut samples = Vec::new();
  for count in [10, 100] {
    let (snapshot, expected) = burst(&root, &fields, first, count, now);
    let snapshot = Arc::new(snapshot);
    for unique in [false, true] {
      let jobs = Arc::new(
        (0..1000)
          .map(|number| {
            let q = if unique {
              format!("kind:1 -absent{number}")
            } else {
              "kind:1".into()
            };
            let keys = Keys::new();
            let filter = FilterQuery::new(
              &fields,
              &argus_query::parse(&q).unwrap(),
              Filter::default(),
              &QueryContext { now, keys: &keys },
            )
            .unwrap();
            (
              number,
              Arc::new(QuerySet {
                filters: vec![filter],
                _memory: None,
                _leaves: None,
              }),
            )
          })
          .collect::<BTreeMap<_, _>>(),
      );
      for iteration in 0..3 {
        for label in if iteration % 2 == 0 {
          ["a", "b"]
        } else {
          ["b", "a"]
        } {
          let started = Instant::now();
          let cpu_started = cpu_ticks();
          let mut budget = Budget::new(started + Duration::from_secs(5));
          let matches = if label == "b" {
            measure_ram(
              &fields,
              &snapshot,
              first,
              now,
              Arc::clone(&jobs),
              &mut budget,
            )
            .unwrap()
          } else {
            measure_disk(&fields, &snapshot, first, now, &jobs, &mut budget)
          };
          assert_eq!(matches.len(), 1000);
          let mut queued = Vec::with_capacity(matches.len());
          for (version, admitted) in matches {
            assert_eq!(admitted, expected);
            queued.push((version, admitted));
          }
          let elapsed = started.elapsed().as_secs_f64() * 1000.0;
          assert_eq!(queued.len(), 1000);
          samples.push(json!({
                        "mode":label,"iteration":iteration,"new_events":count,"distinct_conditions":unique,
                        "subscriptions":queued.len(),"total_deliveries":queued.iter().map(|(_, a)| a.len()).sum::<usize>(),
                        "match_and_materialize_ms":elapsed,"candidates":budget.candidates,
                        "raw_bytes":budget.raw_bytes,"rss_peak":rss_peak(),
                        "cpu_ticks":cpu_ticks() - cpu_started,
                        "cpu_pressure":fs::read_to_string("/proc/pressure/cpu").unwrap(),
                    }));
        }
      }
    }
  }
  fs::write(
    root.join("live-ab.json"),
    serde_json::to_string_pretty(&samples).unwrap() + "\n",
  )
  .unwrap();
}

fn rss_peak() -> String {
  fs::read_to_string("/proc/self/status")
    .unwrap()
    .lines()
    .find_map(|line| line.strip_prefix("VmHWM:").map(str::trim))
    .unwrap_or_default()
    .into()
}

fn cpu_ticks() -> u64 {
  let stat = fs::read_to_string("/proc/self/stat").unwrap();
  let (_, fields) = stat.rsplit_once(") ").unwrap();
  fields
    .split_whitespace()
    .skip(11)
    .take(2)
    .map(|value| value.parse::<u64>().unwrap())
    .sum()
}

fn burst(
  root: &Path,
  fields: &Fields,
  first: u64,
  count: u64,
  now: u64,
) -> (Snapshot, Vec<Admission>) {
  let temp = tempfile::tempdir_in(root).unwrap();
  let target = temp.path().join("2");
  let expected = append_burst(
    &root.join("stress/snapshots/1"),
    &target,
    fields,
    2,
    first + 1..=first + count,
    now,
    |n| format!("argus comparison fixture {n}"),
  );
  let snapshot = Snapshot::open(fields, temp.path(), 2, Instant::now()).unwrap();
  assert_eq!(snapshot.searcher.num_docs(), first + count);
  // Tantivy has mapped the immutable components and does not reopen them in
  // these in-process comparisons.
  (snapshot, expected)
}

#[test]
fn prepare_load_generation_switches() {
  let Some(root) = measurement_dir() else {
    return;
  };
  if std::env::var_os("ARGUS_S3_LOAD_FIXTURES").is_none() {
    return;
  }
  let target = root.join("stress/snapshots");
  let fields = Fields::default();
  let now = unix_now();
  let mut seq = 2_000_000;
  let mut samples = Vec::new();
  let events = std::env::var("ARGUS_S3_LOAD_EVENTS").map_or(10, |n| n.parse().unwrap());
  let bursts = std::env::var("ARGUS_S3_LOAD_BURSTS").map_or(20, |n| n.parse().unwrap());
  assert!(matches!(events, 10 | 100));
  assert!((1..=20).contains(&bursts));
  let mut first = 2;
  if std::env::var_os("ARGUS_S3_LOAD_CAPACITY_FIXTURE").is_some() {
    let quotes = "\"".repeat(65_000);
    let heavy = append_burst(
      &target.join("1"),
      &target.join("2"),
      &fields,
      2,
      seq + 1..=seq + 8,
      now,
      |n| format!("argus codec pressure {n} {quotes}"),
    );
    fs::write(
      root.join("capacity-history.json"),
      serde_json::to_vec(&heavy.iter().map(|item| item.id).collect::<Vec<_>>()).unwrap(),
    )
    .unwrap();
    first = 3;
    seq += 8;
  }
  for batch in first..first + bursts {
    let count = if batch == 21 && events == 10 {
      1
    } else {
      events
    };
    let expected = append_burst(
      &target.join((batch - 1_u64).to_string()),
      &target.join(batch.to_string()),
      &fields,
      batch,
      seq + 1..=seq + count,
      now,
      |n| format!("argus comparison fixture {n}"),
    );
    seq += count;
    samples.push(json!({
        "batch": batch, "seq": seq,
        "ids": expected.iter().map(|entry| entry.id).collect::<Vec<_>>(),
    }));
  }
  fs::write(
    root.join("switches.json"),
    serde_json::to_vec(&samples).unwrap(),
  )
  .unwrap();
}

fn append_burst(
  source: &Path,
  target: &Path,
  fields: &Fields,
  batch: u64,
  range: std::ops::RangeInclusive<u64>,
  now: u64,
  content: impl Fn(u64) -> String,
) -> Vec<Admission> {
  assert!(
    std::process::Command::new("cp")
      .arg("-al")
      .arg(source)
      .arg(target)
      .status()
      .unwrap()
      .success()
  );
  let index = Index::open_in_dir(target).unwrap();
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 15_000_000)
    .unwrap();
  writer.set_merge_policy(Box::new(NoMergePolicy));
  let mut expected = Vec::new();
  let last = *range.end();
  for n in range {
    let event = event(&content(n), 1, now, &[]);
    expected.push(Admission {
      id: event.id,
      origin: n,
    });
    let event = argus_rules::IndexedEvent {
      event,
      sources: [argus_nostr::Sensitive::new("stress-fixture".into())].into(),
      judge_version: 1,
      annotations: Default::default(),
    };
    writer
      .add_document(fields.document(&event, n, n).unwrap())
      .unwrap();
  }
  let payload = CommitPayload {
    batch,
    max_seq: last,
    store_id: Some("stress-fixture".into()),
    ..CommitPayload::default()
  };
  let mut commit = writer.prepare_commit().unwrap();
  commit.set_payload(&serde_json::to_string(&payload).unwrap());
  commit.commit().unwrap();
  writer.wait_merging_threads().unwrap();
  for file in ["meta.json", ".managed.json"] {
    fs::set_permissions(target.join(file), fs::Permissions::from_mode(0o644)).unwrap();
  }
  expected
}

fn measure_disk(
  fields: &Fields,
  snapshot: &Snapshot,
  start: u64,
  now: u64,
  jobs: &BTreeMap<u64, Arc<QuerySet>>,
  budget: &mut Budget,
) -> Vec<(u64, Vec<Admission>)> {
  let searcher = &snapshot.searcher;
  let range = date_range(fields.origin_seq, Some(start + 1), Some(snapshot.max_seq));
  let weight = range
    .weight(EnableScoring::disabled_from_searcher(searcher))
    .unwrap();
  let allowed: Vec<_> = searcher
    .segment_readers()
    .iter()
    .map(|segment| {
      let mut docs = Vec::new();
      let mut scorer = weight.scorer(segment, 1.0).unwrap();
      while scorer.doc() != TERMINATED {
        docs.push(scorer.doc());
        scorer.advance();
      }
      docs
    })
    .collect();
  let keys = Keys::new();
  let context = QueryContext { now, keys: &keys };
  let mut known = BTreeMap::new();
  jobs
    .iter()
    .map(|(number, job)| {
      let filter = &job.filters[0];
      let admitted = known.entry(filter.key).or_insert_with(|| {
        let mut matches: Vec<_> = filter
          .compiled
          .search_with_options(
            fields,
            searcher,
            &context,
            SearchOptions {
              limit: 1024,
              ranked: false,
              allowed: Some(&allowed),
            },
            budget,
          )
          .unwrap()
          .into_iter()
          .map(|hit| hit.admission)
          .collect();
        matches.sort_unstable_by_key(|a| (a.origin, a.id));
        matches
      });
      (*number, admitted.clone())
    })
    .collect()
}

// Quote candidates on a full-size-shape index. Opt-in like the S3
// measurements. ARGUS_QUOTE_BENCH_DIR holds the generation; build it with
// ARGUS_QUOTE_BENCH_CORPUS (events.jsonl.zst) and ARGUS_QUOTE_BENCH_BUILD=1,
// then measure with ARGUS_QUOTE_BENCH_MEASURE=1. Run the measurement under
// `taskset` to model the serve CPU limit.

fn bench_dir(step: &str) -> Option<PathBuf> {
  let dir = std::env::var_os("ARGUS_QUOTE_BENCH_DIR").map(PathBuf::from)?;
  std::env::var_os(step).is_some().then_some(dir)
}

fn env_number(name: &str, default: u64) -> u64 {
  std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

/// The eval corpus as indexable events, in file order.
fn bench_corpus(now: u64) -> Vec<argus_rules::IndexedEvent> {
  use std::io::BufRead;
  let path = std::env::var_os("ARGUS_QUOTE_BENCH_CORPUS").expect("ARGUS_QUOTE_BENCH_CORPUS");
  let reader = std::io::BufReader::new(zstd::Decoder::new(fs::File::open(path).unwrap()).unwrap());
  reader
    .lines()
    .map(|line| argus_nostr::Event::from_json(line.unwrap().as_bytes(), 1 << 20).unwrap())
    .filter(|event| argus_rules::is_indexed_kind(event.kind) && visible(event, now))
    .map(|event| argus_rules::IndexedEvent {
      event,
      sources: [argus_nostr::Sensitive::new("quote-bench".into())].into(),
      judge_version: 1,
      annotations: Default::default(),
    })
    .collect()
}

#[test]
fn quote_bench_build() {
  let Some(dir) = bench_dir("ARGUS_QUOTE_BENCH_BUILD") else {
    return;
  };
  let fields = Fields::default();
  let now = unix_now();
  let corpus = bench_corpus(now);
  let count = env_number("ARGUS_QUOTE_BENCH_DOCS", 9_600_000);
  let threads = env_number("ARGUS_QUOTE_BENCH_THREADS", 8) as usize;
  let started = Instant::now();
  // Copies keep the text, tags and authors, and differ by a trailing tag
  // and the recomputed ID. Signatures are not recomputed: serve never
  // verifies a stored event, and the stored size is unchanged.
  let written = build_copies(
    &fields,
    &corpus,
    &dir.join("snapshots"),
    count,
    threads,
    threads * 500_000_000,
    |event, copy| {
      event.tags.push(vec![
        "argus-load".into(),
        event.id.to_hex(),
        format!("{copy}"),
      ]);
      event.id = event.compute_id();
    },
  );
  let seconds = started.elapsed().as_secs_f64();
  let snapshot = open(&dir.join("snapshots"), &fields);
  let summary = json!({
    "corpus_events": corpus.len(),
    "documents": snapshot.searcher.num_docs(),
    "written": written,
    "segments": snapshot.searcher.segment_readers().len(),
    "threads": threads,
    "build_seconds": seconds,
    "built_at": now,
  });
  println!("{summary:#}");
  fs::write(dir.join("build.json"), format!("{summary:#}\n")).unwrap();
}

/// Evict the generation's files from the page cache. The caller must not
/// keep them mapped.
fn evict(dir: &Path) {
  use std::os::fd::AsRawFd;
  for entry in fs::read_dir(dir).unwrap() {
    let path = entry.unwrap().path();
    if path.is_dir() {
      evict(&path);
    } else if let Ok(file) = fs::File::open(&path) {
      // SAFETY: a valid descriptor; the advice does not change data.
      let status =
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
      assert_eq!(status, 0);
    }
  }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
  let rank = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len());
  sorted[rank - 1]
}

#[test]
fn quote_bench_measure() {
  let Some(dir) = bench_dir("ARGUS_QUOTE_BENCH_MEASURE") else {
    return;
  };
  let fields = Fields::default();
  let runs = env_number("ARGUS_QUOTE_BENCH_RUNS", 20) as usize;
  let label = std::env::var("ARGUS_QUOTE_BENCH_LABEL").unwrap_or_else(|_| "run".into());
  let only = std::env::var("ARGUS_QUOTE_BENCH_QUERIES").ok();
  let modes: Vec<String> = std::env::var("ARGUS_QUOTE_BENCH_MODES")
    .unwrap_or_else(|_| "warm,cold".into())
    .split(',')
    .map(str::to_owned)
    .collect();
  let now = unix_now();
  let keys = Keys::new();
  let context = QueryContext { now, keys: &keys };
  let words = [
    "Argus",
    "ずんだもん",
    "yabu.me",
    "今日は寒い",
    "おはようございます",
  ];
  let mut queries: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
  queries.extend(words.iter().map(|w| (*w).to_owned()));
  queries.extend(["\"おはよう\"", "\"の\"", "nostr", "です"].map(str::to_owned));
  // Round 1: case, width, kana and spaces fold, and a quote below two NOTs.
  queries.extend(
    [
      "\"Nostr\"",
      "\"ＮＯＳＴＲ\"",
      "kind:1 -(-\"おはようございます\")",
      "\"ズンダモン\"",
      "\"今日は 寒い\"",
    ]
    .map(str::to_owned),
  );
  if let Some(only) = &only {
    let wanted: Vec<usize> = only.split(',').map(|n| n.parse().unwrap()).collect();
    queries = wanted.into_iter().map(|n| queries[n].clone()).collect();
  }
  let root = dir.join("snapshots");
  let generation = root.join("1");
  let mut snapshot = Some(open(&root, &fields));
  let mut samples = Vec::new();
  let mut table = Vec::new();
  for path in ["before", "after"] {
    for query in &queries {
      let parsed = argus_query::parse(query).unwrap();
      for (mode, limit) in modes.iter().flat_map(|mode| {
        let limits: &[usize] = if mode == "cold" { &[200] } else { &[200, 20] };
        limits.iter().map(move |limit| (mode.clone(), *limit))
      }) {
        let mut seconds = Vec::new();
        let mut last = json!(null);
        // One unmeasured run warms the cache for the warm series.
        for run in 0..runs + usize::from(mode == "warm") {
          if mode == "cold" {
            // Unmap the old generation before the eviction.
            drop(snapshot.take());
            evict(&generation);
            snapshot = Some(open(&root, &fields));
          }
          let searcher = &snapshot.as_ref().unwrap().searcher;
          let started = Instant::now();
          let mut budget = Budget::new(started + Duration::from_secs(5));
          let compiled = if path == "before" {
            CompiledQuery::all_candidates(
              &fields,
              &parsed,
              Filter::default(),
              &context,
              Ranking::default(),
              false,
            )
          } else {
            CompiledQuery::new(&fields, &parsed, Filter::default(), &context)
          }
          .unwrap();
          let result = compiled.search(&fields, searcher, &context, limit, true, &mut budget);
          let elapsed = started.elapsed().as_secs_f64();
          let sample = json!({
            "label": label, "path": path, "query": query, "mode": mode, "limit": limit,
            "run": run, "seconds": elapsed, "candidates": budget.candidates,
            "stored_reads": budget.stored_reads, "raw_bytes": budget.raw_bytes,
            "results": result.as_ref().map_or(0, Vec::len),
            "status": result.as_ref().map_or_else(|error| error.status, |_| 200),
            "code": result.as_ref().err().map_or("ok", |error| error.code),
          });
          if mode == "warm" && run == 0 {
            continue;
          }
          seconds.push(elapsed);
          last = sample.clone();
          samples.push(sample);
        }
        seconds.sort_by(f64::total_cmp);
        let row = json!({
          "path": path, "query": query, "mode": mode, "limit": limit,
          "p50_ms": percentile(&seconds, 0.5) * 1000.0, "p95_ms": percentile(&seconds, 0.95) * 1000.0,
          "candidates": last["candidates"], "stored_reads": last["stored_reads"],
          "results": last["results"], "status": last["status"],
        });
        println!("{row}");
        table.push(row);
      }
    }
  }
  fs::write(
    dir.join(format!("measure-{label}.json")),
    serde_json::to_string_pretty(&json!({"samples": samples, "table": table})).unwrap() + "\n",
  )
  .unwrap();
}

/// Stage 2 options for quotes with no required term in the existing
/// fields, measured and not implemented. (a) scans the text_std term
/// dictionary for terms that contain, start or end with an edge token. (b)
/// estimates a character n-gram field from the unique corpus.
#[test]
fn quote_bench_stage2() {
  let Some(dir) = bench_dir("ARGUS_QUOTE_BENCH_STAGE2") else {
    return;
  };
  use tantivy::{
    collector::Count,
    query::RegexQuery,
    schema::{IndexRecordOption, Schema, TextFieldIndexing, TextOptions},
  };
  let fields = Fields::default();
  let snapshot = open(&dir.join("snapshots"), &fields);
  let searcher = &snapshot.searcher;
  let mut report = serde_json::Map::new();
  // (a) Dictionary scans.
  let usage = searcher.space_usage().unwrap();
  let mut segments = Vec::new();
  for (segment, used) in searcher.segment_readers().iter().zip(usage.segments()) {
    let terms = segment.inverted_index(fields.text_std).unwrap();
    let bytes = used
      .termdict()
      .fields()
      .filter(|field| field.field_name() == "text_std")
      .map(|field| field.total().get_bytes())
      .sum::<u64>();
    segments.push(json!({
      "documents": segment.num_docs(), "text_std_terms": terms.terms().num_terms(),
      "text_std_termdict_bytes": bytes,
    }));
  }
  report.insert("segments".into(), json!(segments));
  let mut scans = Vec::new();
  for token in ["argus", "yabu", "me"] {
    for warm in [false, true] {
      let started = Instant::now();
      let (mut contains, mut prefix, mut suffix, mut postings, mut scanned) = (0, 0, 0, 0_u64, 0);
      for segment in searcher.segment_readers() {
        let index = segment.inverted_index(fields.text_std).unwrap();
        let mut stream = index.terms().stream().unwrap();
        while let Some((key, info)) = stream.next() {
          scanned += 1;
          let Ok(text) = std::str::from_utf8(key) else {
            continue;
          };
          if text.contains(token) {
            contains += 1;
            postings += u64::from(info.doc_freq);
            prefix += usize::from(text.starts_with(token));
            suffix += usize::from(text.ends_with(token));
          }
        }
      }
      let stream_seconds = started.elapsed().as_secs_f64();
      let started = Instant::now();
      let query = RegexQuery::from_pattern(&format!(".*{token}.*"), fields.text_std).unwrap();
      let documents = searcher.search(&query, &Count).unwrap();
      let regex_seconds = started.elapsed().as_secs_f64();
      let scan = json!({
        "token": token, "warm": warm, "terms_scanned": scanned, "terms_containing": contains,
        "terms_with_prefix": prefix, "terms_with_suffix": suffix, "postings_containing": postings,
        "stream_seconds": stream_seconds, "regex_count_seconds": regex_seconds,
        "regex_documents": documents,
      });
      println!("{scan}");
      scans.push(scan);
    }
  }
  report.insert("dictionary_scans".into(), json!(scans));
  // Vocabulary growth of text_std over unique texts, to extrapolate the
  // production dictionary.
  let now = unix_now();
  let corpus = bench_corpus(now);
  let mut vocabulary = std::collections::HashSet::new();
  let mut growth = Vec::new();
  for (n, indexed) in corpus.iter().enumerate() {
    let mut stream = tantivy::tokenizer::Tokenizer::token_stream(
      &mut argus_text::StandardTokenizer,
      indexed.event.content.expose(),
    );
    while tantivy::tokenizer::TokenStream::advance(&mut stream) {
      let text = &tantivy::tokenizer::TokenStream::token(&stream).text;
      if !vocabulary.contains(text) {
        vocabulary.insert(text.clone());
      }
    }
    if (n + 1) % 25_000 == 0 || n + 1 == corpus.len() {
      growth.push(json!({"documents": n + 1, "terms": vocabulary.len()}));
    }
  }
  report.insert("vocabulary_growth".into(), json!(growth));
  // (b) n-gram field over normalized non-CJK text, from the unique corpus.
  let mut builds = Vec::new();
  for (name, sizes) in [
    ("baseline", &[][..]),
    ("trigram", &[3][..]),
    ("bigram_trigram", &[2, 3][..]),
  ] {
    let folder = dir.join(format!("ngram-{name}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let started = Instant::now();
    let index = if sizes.is_empty() {
      let index = Index::create_in_dir(&folder, fields.schema.clone()).unwrap();
      fields.register(&index).unwrap();
      let mut writer = index
        .writer_with_num_threads::<IndexDocument>(4, 2_000_000_000)
        .unwrap();
      for (n, indexed) in corpus.iter().enumerate() {
        writer
          .add_document(
            fields
              .document(indexed, n as u64 + 1, n as u64 + 1)
              .unwrap(),
          )
          .unwrap();
      }
      writer.commit().unwrap();
      writer.wait_merging_threads().unwrap();
      index
    } else {
      let mut schema = Schema::builder();
      let field = schema.add_text_field(
        "text_ngram",
        TextOptions::default().set_indexing_options(
          TextFieldIndexing::default()
            .set_tokenizer("argus_ngram")
            .set_index_option(IndexRecordOption::Basic),
        ),
      );
      let index = Index::create_in_dir(&folder, schema.build()).unwrap();
      index
        .tokenizers()
        .register("argus_ngram", NgramTokenizer(sizes.to_vec()));
      let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(4, 2_000_000_000)
        .unwrap();
      for indexed in &corpus {
        let mut doc = tantivy::TantivyDocument::default();
        doc.add_text(field, indexed.event.content.expose());
        writer.add_document(doc).unwrap();
      }
      writer.commit().unwrap();
      writer.wait_merging_threads().unwrap();
      index
    };
    let seconds = started.elapsed().as_secs_f64();
    let reader = index.reader().unwrap();
    let usage = reader.searcher().space_usage().unwrap();
    let bytes = usage.total().get_bytes();
    let build = json!({
      "variant": name, "documents": corpus.len(), "seconds": seconds, "bytes": bytes,
      "segments": reader.searcher().segment_readers().len(),
    });
    println!("{build}");
    builds.push(build);
  }
  report.insert("ngram_builds".into(), json!(builds));
  fs::write(
    dir.join("stage2.json"),
    serde_json::to_string_pretty(&Value::Object(report)).unwrap() + "\n",
  )
  .unwrap();
}

/// Character n-grams of normalized text, skipping any n-gram with a CJK or
/// whitespace character: CJK already has text_cjk.
#[derive(Clone)]
struct NgramTokenizer(Vec<usize>);

impl tantivy::tokenizer::Tokenizer for NgramTokenizer {
  type TokenStream<'a> = tantivy::tokenizer::PreTokenizedStream;

  fn token_stream(&mut self, text: &str) -> Self::TokenStream<'_> {
    let chars: Vec<char> = argus_text::normalize(text).chars().collect();
    let mut tokens = Vec::new();
    for &size in &self.0 {
      for (position, window) in chars.windows(size).enumerate() {
        if window
          .iter()
          .any(|c| argus_text::is_cjk(*c) || c.is_whitespace())
        {
          continue;
        }
        tokens.push(tantivy::tokenizer::Token {
          offset_from: 0,
          offset_to: 0,
          position,
          text: window.iter().collect(),
          position_length: 1,
        });
      }
    }
    tantivy::tokenizer::PreTokenizedString {
      text: String::new(),
      tokens,
    }
    .into()
  }
}
