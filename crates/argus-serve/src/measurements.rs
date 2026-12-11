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
        if event.content.expose().contains(literal) {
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
  let target = root.join("stress/snapshots");
  fs::create_dir_all(target.join("1")).unwrap();
  let index = Index::create_in_dir(target.join("1"), fields.schema.clone()).unwrap();
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(4, 192_000_000)
    .unwrap();
  writer.set_merge_policy(Box::new(NoMergePolicy));
  let secp = Secp256k1::new();
  let signing = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([37; 32]).unwrap());
  let mut count = 0;
  let now = unix_now();
  for copy in 0.. {
    for address in addresses(&source.searcher) {
      let mut indexed = fields
        .stored_indexed_event(&source.searcher, address)
        .unwrap();
      let event = &mut indexed.event;
      if !visible(event, now) {
        continue;
      }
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
      count += 1;
      writer
        .add_document(fields.document(&indexed, count, count).unwrap())
        .unwrap();
      if count == 2_000_000 {
        break;
      }
    }
    println!("stress index documents: {count}");
    assert_ne!(count, 0);
    if count == 2_000_000 {
      break;
    }
  }
  let payload = CommitPayload {
    batch: 1,
    max_seq: count,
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
  let snapshot = open(&target, &fields);
  assert_eq!(snapshot.searcher.num_docs(), 2_000_000);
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
