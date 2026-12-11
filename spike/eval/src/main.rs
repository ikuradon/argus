use std::{
  collections::{BTreeMap, BTreeSet},
  env,
  fs::{self, File},
  path::Path,
  time::Instant,
};

use anyhow::{Context, Result, ensure};
use argus_spike_eval::{Analyzer, Corpus, Fields, METHODS, create_index, load, search};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tantivy::{Index, ReloadPolicy, merge_policy::NoMergePolicy};

#[derive(Deserialize)]
struct Questions {
  queries: Vec<Question>,
}

#[derive(Deserialize)]
struct Question {
  id: String,
  q: String,
}

fn order(query: &str, id: &str) -> [u8; 32] {
  Sha256::digest(format!("argus-blind-v1:{query}:{id}").as_bytes()).into()
}

fn run(corpus: &Corpus, scratch: &Path, pool: Option<&Path>) -> Result<serde_json::Value> {
  let questions: Questions = serde_yaml::from_reader(File::open("../../eval/queries.yaml")?)?;
  // The known items are part of the unpublished evaluation dataset (see eval/README.md).
  let known_path = env::var_os("ARGUS_KNOWN_ITEMS").context("ARGUS_KNOWN_ITEMS")?;
  let known: Vec<Question> = serde_yaml::from_reader(File::open(known_path)?)?;
  ensure!(questions.queries.len() == 40 && known.len() == 20);
  let mut measure = Vec::new();
  let mut pooled = BTreeMap::<String, BTreeSet<String>>::new();
  for method in METHODS {
    let dir = scratch.join(method);
    fs::create_dir(&dir)?;
    let analyzer = Analyzer::new(method)?;
    let (schema, fields) = Fields::schema();
    let index = create_index(&dir, schema)?;
    let start = Instant::now();
    let mut writer = index.writer_with_num_threads(1, 100_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for (i, event) in corpus.events.iter().enumerate() {
      writer.add_document(fields.document(event, i as u64 + 1, 0, &analyzer)?)?;
    }
    writer.commit()?;
    let ids = index.searchable_segment_ids()?;
    if ids.len() > 1 {
      writer.merge(&ids).wait()?;
    }
    writer.wait_merging_threads()?;
    let build_ms = start.elapsed().as_secs_f64() * 1000.0;
    let reader: tantivy::IndexReader = index
      .reader_builder()
      .reload_policy(ReloadPolicy::Manual)
      .try_into()?;
    let searcher = reader.searcher();
    ensure!(searcher.num_docs() as usize == corpus.events.len());
    let mut ranked_ids = BTreeMap::new();
    for question in &questions.queries {
      let ids = search(&searcher, &fields, &analyzer, &question.q)?;
      pooled
        .entry(question.id.clone())
        .or_default()
        .extend(ids.iter().cloned());
      ranked_ids.insert(&question.id, ids);
    }
    let mut ranks = BTreeMap::new();
    let mut hits = 0;
    let mut reciprocal = 0.0;
    for question in &known {
      let ids = search(&searcher, &fields, &analyzer, &question.q)?;
      let rank = ids.iter().position(|id| id == &question.id).map(|i| i + 1);
      if let Some(rank) = rank {
        hits += 1;
        reciprocal += 1.0 / rank as f64;
      }
      ranks.insert(&question.id, rank);
    }
    let size = size(&index, &searcher, &dir)?;
    let docs = corpus.events.len() as f64;
    measure.push(json!({"method":method,"build_ms":build_ms,"docs_per_sec":docs*1000.0/build_ms,
            "hit_at_10":hits as f64 / known.len() as f64,"mrr_at_10":reciprocal / known.len() as f64,
            "known_item_ranks":ranks, "top_10_ids_by_query":ranked_ids, "size":size}));
    drop(searcher);
    drop(reader);
    drop(index);
    fs::remove_dir_all(&dir)?;
  }
  if let Some(path) = pool {
    let out: Vec<_> = questions
      .queries
      .into_iter()
      .map(|q| {
        let mut candidates: Vec<_> = pooled
          .remove(&q.id)
          .unwrap_or_default()
          .into_iter()
          .collect();
        candidates.sort_by_key(|id| order(&q.id, id));
        let candidates: Vec<_> = candidates
          .into_iter()
          .enumerate()
          .map(|(i, id)| json!({"id":id, "rank":i+1}))
          .collect();
        json!({"id":q.id, "q":q.q, "candidates":candidates})
      })
      .collect();
    serde_json::to_writer_pretty(File::create(path)?, &out)?;
    use std::io::Write;
    fs::OpenOptions::new()
      .append(true)
      .open(path)?
      .write_all(b"\n")?;
  }
  Ok(
    json!({"documents":corpus.events.len(),"cjk_documents":corpus.cjk_count,
        "uncompressed_sha256":corpus.sha256,"tantivy":"0.27.0","lindera":"7.3.0","writer_threads":1,
        "writer_budget_bytes":100_000_000,"methods":measure}),
  )
}

fn size(index: &Index, searcher: &tantivy::Searcher, dir: &Path) -> Result<serde_json::Value> {
  let usage = searcher.space_usage()?;
  let mut field_bytes = BTreeMap::new();
  let mut store = 0;
  for segment in usage.segments() {
    for component in [
      segment.termdict(),
      segment.postings(),
      segment.positions(),
      segment.fast_fields(),
      segment.fieldnorms(),
    ] {
      for field in component.fields() {
        *field_bytes.entry(field.field_name()).or_insert(0u64) += field.total().get_bytes();
      }
    }
    store += segment.store().total().get_bytes();
  }
  let mut files = 0;
  for path in index
    .load_metas()?
    .list_segment_files()
    .into_iter()
    .chain(["meta.json".into()])
  {
    if let Ok(entry) = fs::metadata(dir.join(path)) {
      files += entry.len();
    }
  }
  let bytes_per_doc = files as f64 / searcher.num_docs() as f64;
  Ok(
    json!({"disk_bytes":files,"bytes_per_doc":bytes_per_doc,"bytes_at_9_5m":bytes_per_doc*9_500_000.0,
        "field_bytes":field_bytes,"stored_document_bytes":store,"segments":usage.segments().len()}),
  )
}

fn main() -> Result<()> {
  let args: Vec<_> = env::args().collect();
  let corpus = load(Path::new(args.get(1).context("corpus file")?))?;
  let result = run(
    &corpus,
    Path::new(args.get(2).context("scratch directory")?),
    args.get(3).map(Path::new),
  )?;
  println!("{result}");
  Ok(())
}
