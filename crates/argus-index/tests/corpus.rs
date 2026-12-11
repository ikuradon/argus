use std::{
  collections::BTreeSet,
  fs::File,
  io::{BufRead, BufReader},
  path::PathBuf,
};

use argus_index::Fields;
use argus_nostr::{DEFAULT_INPUT_BYTES, Event};
use argus_text::normalize;
use tantivy::{
  Index, Term,
  collector::DocSetCollector,
  query::TermQuery,
  schema::{IndexRecordOption, TantivyDocument},
};

const TERMS: [&str; 7] = ["rust", "iphone", "zap", "twitter", "nip", "youtube", "⚡"];
const SAMPLE_SIZE: usize = 20_000;

fn contains_ascii_word(text: &str, word: &str) -> bool {
  text.match_indices(word).any(|(start, _)| {
    let bytes = text.as_bytes();
    let before = start.checked_sub(1).and_then(|start| bytes.get(start));
    let after = bytes.get(start + word.len());
    !before.is_some_and(u8::is_ascii_alphanumeric) && !after.is_some_and(u8::is_ascii_alphanumeric)
  })
}

#[test]
fn corpus_standard_field_matches_word_and_q22_ground_truth() {
  let default_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/eval");
  let root = std::env::var_os("ARGUS_EVAL_DATA").map_or(default_path, PathBuf::from);
  let file = match File::open(root.join("events.jsonl.zst")) {
    Ok(file) => file,
    Err(error)
      if error.kind() == std::io::ErrorKind::NotFound
        && std::env::var_os("ARGUS_REQUIRE_DATA").is_none() =>
    {
      eprintln!("SKIP: local corpus is absent; run just check-data to require it");
      return;
    }
    Err(error) => panic!("cannot open corpus: {}", error.kind()),
  };
  let fields = Fields::default();
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<TantivyDocument>(1, 30_000_000)
    .unwrap();
  let mut expected: [BTreeSet<u64>; TERMS.len()] = std::array::from_fn(|_| BTreeSet::new());
  let reader = BufReader::new(zstd::Decoder::new(file).expect("zstd decoder"));
  let mut count = 0;
  let mut vs16_count = 0;
  for line in reader.lines().take(SAMPLE_SIZE) {
    let Ok(line) = line else {
      panic!("cannot read corpus line");
    };
    let event = Event::from_json(line.as_bytes(), DEFAULT_INPUT_BYTES).expect("valid corpus event");
    let raw = event.content.expose();
    vs16_count += usize::from(raw.contains("⚡️"));
    let normalized = normalize(raw);
    for (slot, term) in expected.iter_mut().zip(TERMS) {
      let matches = if term == "⚡" {
        raw.contains('⚡')
      } else {
        contains_ascii_word(&normalized, term)
      };
      if matches {
        slot.insert(count as u64);
      }
    }
    let mut doc = TantivyDocument::default();
    doc.add_text(fields.text_std, event.content.expose());
    doc.add_u64(fields.seq, count as u64);
    writer.add_document(doc).unwrap();
    count += 1;
  }
  assert_eq!(count, SAMPLE_SIZE);
  assert!(vs16_count > 0);
  println!("q22: {vs16_count} sample documents contain lightning with VS16");
  writer.commit().unwrap();
  let reader = index.reader().unwrap();
  let searcher = reader.searcher();
  let seqs: Vec<_> = searcher
    .segment_readers()
    .iter()
    .map(|segment| segment.fast_fields().u64("seq").unwrap())
    .collect();
  for (word, expected) in TERMS.into_iter().zip(expected) {
    let query = TermQuery::new(
      Term::from_field_text(fields.text_std, word),
      IndexRecordOption::Basic,
    );
    let actual: BTreeSet<_> = searcher
      .search(&query, &DocSetCollector)
      .unwrap()
      .into_iter()
      .map(|address| {
        seqs[address.segment_ord as usize]
          .first(address.doc_id)
          .unwrap()
      })
      .collect();
    println!(
      "{word}: {} indexed, {} expected",
      actual.len(),
      expected.len()
    );
    assert!(!expected.is_empty());
    assert!(
      actual == expected,
      "standard field result set differs for {word}"
    );
  }
}
