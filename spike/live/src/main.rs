use std::{
  collections::HashMap,
  env, fs,
  ops::Bound::{Excluded, Included},
  path::Path,
  time::Instant,
};

use anyhow::{Context, Result, ensure};
use argus_spike_eval::{Analyzer, Corpus, Fields, create_index, load, standard};
use serde_json::{Value, json};
use tantivy::{
  DocAddress, Index, ReloadPolicy, Searcher, TantivyDocument, Term,
  collector::DocSetCollector,
  merge_policy::NoMergePolicy,
  query::{BooleanQuery, Occur, Query, RangeQuery},
  schema::Value as _,
};

const REPLICAS: usize = 10;
const SUBSCRIPTIONS: usize = 1000;

fn sequence_range(field: tantivy::schema::Field, low: u64, high: u64) -> RangeQuery {
  RangeQuery::new(
    Excluded(Term::from_field_u64(field, low)),
    Included(Term::from_field_u64(field, high)),
  )
}

fn manual_reader(index: &Index) -> tantivy::Result<tantivy::IndexReader> {
  index
    .reader_builder()
    .reload_policy(ReloadPolicy::Manual)
    .try_into()
}

fn prepare(corpus: &Corpus, path: &Path, analyzer: &Analyzer) -> Result<(Index, Fields, Value)> {
  let (schema, fields) = Fields::schema();
  let index = create_index(path, schema)?;
  let t = Instant::now();
  let mut writer = index.writer_with_num_threads(2, 280_000_000)?;
  writer.set_merge_policy(Box::new(NoMergePolicy));
  for replica in 0..REPLICAS {
    let mut previous = 0;
    for (i, e) in corpus.events.iter().enumerate() {
      let seq = (replica * corpus.events.len() + i + 1) as u64;
      ensure!(seq > previous);
      writer.add_document(fields.document(e, seq, replica as u64, analyzer)?)?;
      previous = seq;
    }
  }
  writer.commit()?;
  let ids = index.searchable_segment_ids()?;
  let build = t.elapsed().as_secs_f64();
  let t = Instant::now();
  if ids.len() > 1 {
    writer.merge(&ids).wait()?;
  }
  writer.wait_merging_threads()?;
  ensure!(index.searchable_segment_ids()?.len() == 1);
  let bytes: u64 = fs::read_dir(path)?
    .filter_map(|e| e.ok())
    .map(|e| e.metadata().map(|m| m.len()))
    .collect::<std::io::Result<Vec<_>>>()?
    .iter()
    .sum();
  Ok((
    index,
    fields,
    json!({"build_s":build, "merge_s":t.elapsed().as_secs_f64(),
        "premerge_segments":ids.len(), "postmerge_segments":1, "disk_bytes":bytes}),
  ))
}

fn terms(corpus: &Corpus) -> Vec<String> {
  let mut frequencies = HashMap::new();
  for event in corpus.events.iter().step_by(3) {
    for token in standard(&event.content).tokens {
      if token.text.len() >= 2 && token.text.bytes().all(|b| b.is_ascii_alphabetic()) {
        *frequencies.entry(token.text).or_insert(0) += 1;
      }
    }
  }
  let mut words = frequencies
    .into_iter()
    .filter(|(_, freq)| *freq >= 2)
    .collect::<Vec<_>>();
  words.sort_unstable_by(|(a, na), (b, nb)| nb.cmp(na).then_with(|| a.cmp(b)));
  words.into_iter().take(110).map(|(word, _)| word).collect()
}

fn make_queries(
  fields: &Fields,
  corpus: &Corpus,
  analyzer: &Analyzer,
) -> Result<Vec<Box<dyn Query>>> {
  let words = terms(corpus);
  ensure!(words.len() == 110);
  let mut queries = Vec::with_capacity(SUBSCRIPTIONS);
  for a in &words[..10] {
    for b in &words[10..] {
      queries.push(Box::new(BooleanQuery::new(vec![
        (Occur::Should, fields.query(a, analyzer, false)?),
        (Occur::Should, fields.query(b, analyzer, false)?),
      ])) as Box<dyn Query>);
    }
  }
  // Ensure the fixture has a positive match for whichever trailing window was drawn.
  queries[0] = Box::new(tantivy::query::AllQuery);
  Ok(queries)
}

fn seq(searcher: &Searcher, address: DocAddress) -> Result<u64> {
  searcher
    .segment_reader(address.segment_ord)
    .fast_fields()
    .u64("origin_seq")?
    .first(address.doc_id)
    .context("origin sequence")
}

fn matches(searcher: &Searcher, query: &dyn Query) -> Result<Vec<u64>> {
  let mut result = searcher
    .search(query, &DocSetCollector)?
    .into_iter()
    .map(|address| seq(searcher, address))
    .collect::<Result<Vec<_>>>()?;
  result.sort_unstable();
  Ok(result)
}

fn trial(
  index: &Index,
  searcher: &Searcher,
  fields: &Fields,
  analyzer: &Analyzer,
  high: u64,
  batch: u64,
  queries: &[Box<dyn Query>],
) -> Result<Value> {
  let low = high - batch;
  let t = Instant::now();
  let range_results = queries
    .iter()
    .map(|query| {
      let q = BooleanQuery::intersection(vec![
        query.box_clone(),
        Box::new(sequence_range(fields.origin_seq, low, high)),
      ]);
      matches(searcher, &q)
    })
    .collect::<Result<Vec<_>>>()?;
  let range_ms = t.elapsed().as_secs_f64() * 1000.0;

  let t = Instant::now();
  let addresses = searcher.search(
    &sequence_range(fields.origin_seq, low, high),
    &DocSetCollector,
  )?;
  ensure!(addresses.len() == batch as usize);
  let ram = Index::create_in_ram(index.schema());
  let mut writer = ram.writer_with_num_threads(1, 20_000_000)?;
  for address in addresses {
    let doc: TantivyDocument = searcher.doc(address)?;
    let raw = doc
      .get_first(fields.raw)
      .and_then(|v| v.as_bytes())
      .context("raw")?;
    let event = argus_spike_eval::event_from_raw(raw)?;
    writer.add_document(fields.document(&event, seq(searcher, address)?, 0, analyzer)?)?;
  }
  writer.commit()?;
  let ram_searcher = manual_reader(&ram)?.searcher();
  let ram_build_ms = t.elapsed().as_secs_f64() * 1000.0;
  let t = Instant::now();
  let ram_results = queries
    .iter()
    .map(|query| matches(&ram_searcher, query.as_ref()))
    .collect::<Result<Vec<_>>>()?;
  let ram_match_ms = t.elapsed().as_secs_f64() * 1000.0;
  ensure!(
    ram_results == range_results,
    "different matched origin_seq sets"
  );
  Ok(
    json!({"committed_documents":batch, "unique_queries":queries.len(), "open_subscriptions":SUBSCRIPTIONS,
        "range_ms":range_ms, "ram_build_ms":ram_build_ms, "ram_match_ms":ram_match_ms,
        "ram_total_ms":ram_build_ms+ram_match_ms,
        "matches_before_fanout":ram_results.iter().map(Vec::len).sum::<usize>()}),
  )
}

fn main() -> Result<()> {
  let args: Vec<_> = env::args().collect();
  let corpus = load(Path::new(args.get(1).context("corpus file")?))?;
  let analyzer = Analyzer::new("cjk2")?;
  let (index, fields, build) = prepare(
    &corpus,
    Path::new(args.get(2).context("scratch directory")?),
    &analyzer,
  )?;
  let searcher = manual_reader(&index)?.searcher();
  let high = searcher.num_docs();
  ensure!(high as usize == corpus.events.len() * REPLICAS);
  let queries = make_queries(&fields, &corpus, &analyzer)?;
  let mut samples = vec![];
  for repeat in 1..=2 {
    for batch in [10, 100] {
      for (distribution, queries) in [
        ("all-distinct", queries.as_slice()),
        ("all-identical", &queries[..1]),
      ] {
        let mut stats = trial(&index, &searcher, &fields, &analyzer, high, batch, queries)?;
        stats["repeat"] = json!(repeat);
        stats["distribution"] = json!(distribution);
        samples.push(stats);
      }
    }
  }
  println!(
    "{}",
    json!({"tantivy":"0.27.0","analyzer":"cjk2","documents":high,
        "base_documents":corpus.events.len(),"source_sha256":corpus.sha256,"build":build,"trials":samples})
  );
  Ok(())
}
