use std::collections::BTreeSet;

use argus_index::{
  CommitPayload, Fields, INLINE_TAG_BYTES, IndexDocument, SCHEMA_VERSION, thread_tags,
};
use argus_nostr::{Event, EventId, Filter, Pubkey, Sensitive, Signature};
use argus_proto::{Annotation, Annotations, SourceId};
use argus_rules::IndexedEvent;
use argus_text::{CjkQueryTokenizer, contains_cjk};
use tantivy::{
  Index, ReloadPolicy, Term,
  collector::{Count, TopDocs},
  query::{PhraseQuery, TermQuery},
  schema::{Document, IndexRecordOption, Value},
  tokenizer::Tokenizer,
};

fn tag(values: &[&str]) -> Vec<String> {
  values.iter().map(|v| (*v).to_owned()).collect()
}

fn event(kind: u16, tags: Vec<Vec<String>>) -> Event {
  Event {
    id: EventId::from_bytes([1; 32]),
    pubkey: Pubkey::from_bytes([2; 32]),
    kind,
    created_at: 7,
    tags,
    content: Sensitive::new("雪が降る ⚡🍣 https://img.example.invalid/p.png".into()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn refs(values: BTreeSet<Sensitive<String>>) -> Vec<String> {
  values
    .into_iter()
    .map(|value| value.expose().clone())
    .collect()
}

#[test]
fn nip10_nip22_nip28_tag_conventions() {
  let root = EventId::from_bytes([3; 32]).to_hex();
  let middle = EventId::from_bytes([4; 32]).to_hex();
  let reply = EventId::from_bytes([5; 32]).to_hex();
  let p = Pubkey::from_bytes([8; 32]).to_hex();

  let marked = event(
    1,
    vec![
      tag(&["e", &reply, "", "reply"]),
      tag(&["e", &middle, "", "mention"]),
      tag(&["e", &root, "", "root"]),
      tag(&["p", &p]),
    ],
  );
  let thread = thread_tags(&marked);
  assert_eq!(refs(thread.root), [format!("e:{root}")]);
  assert_eq!(refs(thread.reply_to), [format!("e:{reply}")]);
  assert_eq!(
    refs(thread.mention),
    [format!("e:{middle}"), format!("p:{p}")]
  );

  let direct = event(1, vec![tag(&["e", &root, "", "root"])]);
  assert_eq!(refs(thread_tags(&direct).reply_to), [format!("e:{root}")]);

  let old = event(
    1,
    vec![
      tag(&["e", &root]),
      tag(&["e", &middle]),
      tag(&["e", &reply]),
    ],
  );
  assert_eq!(refs(thread_tags(&old).root), [format!("e:{root}")]);
  assert_eq!(refs(thread_tags(&old).reply_to), [format!("e:{reply}")]);
  assert_eq!(refs(thread_tags(&old).mention), [format!("e:{middle}")]);

  let addr = format!("0:{p}:");
  let comment = event(
    1111,
    vec![
      tag(&["A", addr.trim_end_matches(':')]),
      tag(&["E", &root]),
      tag(&["I", "https://example.invalid"]),
      tag(&["e", &reply]),
      tag(&["a", &addr]),
      tag(&["i", "urn:fixture:parent"]),
      tag(&["P", &p]),
    ],
  );
  let thread = thread_tags(&comment);
  assert_eq!(thread.root.len(), 3);
  assert_eq!(thread.reply_to.len(), 3);
  assert!(refs(thread.root).contains(&format!("a:{addr}")));
  assert_eq!(refs(thread.mention), [format!("p:{p}")]);

  let channel = event(
    42,
    vec![
      tag(&["e", &root, "", "root"]),
      tag(&["e", &reply, "", "reply"]),
    ],
  );
  assert_eq!(refs(thread_tags(&channel).root), [format!("e:{root}")]);
  assert_eq!(refs(thread_tags(&channel).reply_to), [format!("e:{reply}")]);
  assert!(
    thread_tags(&event(42, vec![tag(&["e", &root, "", "root"])]))
      .reply_to
      .is_empty()
  );
}

#[test]
fn schema_indexes_cjk_phrase_symbols_raw_tags_and_judge_version() {
  let fields = Fields::default();
  assert!(fields.schema.get_field("vec").is_err());
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut input = IndexedEvent {
    event: event(
      1,
      vec![
        tag(&["e", "AbCd"]),
        tag(&["E", "root"]),
        tag(&["expiration", "42"]),
      ],
    ),
    sources: BTreeSet::from([
      SourceId::new("first".into()),
      SourceId::new("second".into()),
    ]),
    annotations: Annotations::from([(
      "test".into(),
      Annotation::Label(Sensitive::new("short".into())),
    )]),
    judge_version: 234,
  };
  let doc = fields.document(&input, 521, 500).unwrap();
  let slots = |field| {
    doc
      .iter_fields_and_values()
      .filter(move |(key, _)| *key == field)
  };
  assert_eq!(slots(fields.source).count(), 2);
  assert_eq!(
    slots(fields.schema_version).next().unwrap().1.as_u64(),
    Some(SCHEMA_VERSION)
  );
  assert_eq!(
    slots(fields.expiration).next().unwrap().1.as_u64(),
    Some(42)
  );

  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
    .unwrap();
  writer.add_document(doc).unwrap();
  let payload = CommitPayload {
    batch: 1,
    max_seq: 521,
    ..CommitPayload::default()
  };
  let mut commit = writer.prepare_commit().unwrap();
  commit.set_payload(&serde_json::to_string(&payload).unwrap());
  commit.commit().unwrap();
  assert_eq!(CommitPayload::read(&index).unwrap(), payload);

  let reader = index.reader().unwrap();
  let searcher = reader.searcher();
  let exact = |term: Term| TermQuery::new(term, IndexRecordOption::Basic);
  let count = |term| searcher.search(&exact(term), &Count).unwrap();
  assert_eq!(
    count(Term::from_field_bytes(fields.id, input.event.id.as_bytes())),
    1
  );
  assert_eq!(count(Term::from_field_text(fields.text_std, "⚡")), 1);
  assert_eq!(count(Term::from_field_text(fields.text_std, "🍣")), 1);
  assert_eq!(count(Term::from_field_text(fields.tag, "e:AbCd")), 1);
  assert_eq!(count(Term::from_field_text(fields.tag, "e:abcd")), 0);
  assert_eq!(count(Term::from_field_text(fields.tag, "E:AbCd")), 0);
  assert_eq!(count(Term::from_field_text(fields.tag, "E:root")), 1);
  assert_eq!(count(Term::from_field_text(fields.source, "second")), 1);
  assert_eq!(count(Term::from_field_u64(fields.judge_version, 234)), 1);
  let judge = searcher
    .search(
      &tantivy::query::QueryParser::for_index(&index, vec![])
        .parse_query("judge.test:short")
        .unwrap(),
      &Count,
    )
    .unwrap();
  assert_eq!(judge, 1);
  let mut analyzer = CjkQueryTokenizer;
  let mut stream = analyzer.token_stream("雪が降");
  let mut terms = Vec::new();
  use tantivy::tokenizer::TokenStream;
  stream
    .process(&mut |t| terms.push((t.position, Term::from_field_text(fields.text_cjk, &t.text))));
  assert_eq!(
    searcher
      .search(&PhraseQuery::new_with_offset(terms), &Count)
      .unwrap(),
    1
  );

  input.event.content = Sensitive::new("words ⚡".into());
  assert!(!contains_cjk(input.event.content.expose()));
  let latin = fields.document(&input, 522, 500).unwrap();
  let has_field = |field| latin.iter_fields_and_values().any(|(key, _)| key == field);
  assert!(has_field(fields.text_std));
  assert!(!has_field(fields.text_ja));
  assert!(!has_field(fields.text_cjk));
  input.event.kind = 4;
  assert!(fields.document(&input, 523, 500).is_err());
}

#[test]
fn incompatible_commit_payload_stops_opening_the_index() {
  let fields = Fields::default();
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
    .unwrap();
  let mut commit = writer.prepare_commit().unwrap();
  let incompatible = CommitPayload {
    schema_version: SCHEMA_VERSION + 1,
    ..CommitPayload::default()
  };
  commit.set_payload(&serde_json::to_string(&incompatible).unwrap());
  commit.commit().unwrap();
  assert!(fields.register(&index).is_err());
}

#[test]
fn snapshot_reader_uses_no_locks_and_refuses_writes() {
  let dir = tempfile::tempdir().unwrap();
  let fields = Fields::default();
  let index = Index::create_in_dir(dir.path(), fields.schema.clone()).unwrap();
  drop(index);
  let index = fields.open_snapshot(dir.path()).unwrap();
  let reader = index
    .reader_builder()
    .reload_policy(ReloadPolicy::Manual)
    .try_into()
    .unwrap();
  let reader: tantivy::IndexReader = reader;
  assert_eq!(reader.searcher().num_docs(), 0);
  assert!(
    index
      .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
      .is_err()
  );
  assert!(
    !dir
      .path()
      .join(&tantivy::directory::META_LOCK.filepath)
      .exists()
  );
}

#[test]
fn raw_tag_candidates_match_filters_across_the_digest_and_tantivy_limits() {
  let fields = Fields::default();
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
    .unwrap();
  let mut fixtures = Vec::new();
  for (ordinal, value) in [
    "a".repeat(INLINE_TAG_BYTES - 1),
    "b".repeat(INLINE_TAG_BYTES),
    "c".repeat(INLINE_TAG_BYTES + 1),
    "d".repeat(65_530),
    "e".repeat(65_531),
    "é".repeat(INLINE_TAG_BYTES / 2),
    "é".repeat(INLINE_TAG_BYTES / 2 + 1),
  ]
  .into_iter()
  .enumerate()
  {
    let mut event = event(
      1,
      vec![tag(&["t", &value, "ignored"]), tag(&["T", "other"])],
    );
    event.id = EventId::from_bytes([ordinal as u8 + 1; 32]);
    let mut filter = Filter::default();
    filter.set_tag('t', vec![value.clone()]);
    assert!(filter.matches(&event));
    let document = IndexedEvent {
      event,
      sources: BTreeSet::new(),
      annotations: Annotations::new(),
      judge_version: 1,
    };
    writer
      .add_document(
        fields
          .document(&document, ordinal as u64, ordinal as u64)
          .unwrap(),
      )
      .unwrap();
    fixtures.push((document.event, filter, value));
  }
  writer.commit().unwrap();
  let reader = index.reader().unwrap();
  let searcher = reader.searcher();
  for (event, filter, value) in fixtures {
    let term = fields.tag_term('t', &value).unwrap();
    assert_eq!(
      term == Term::from_field_text(fields.tag, &format!("t:{value}")),
      value.len() <= INLINE_TAG_BYTES,
    );
    let query = TermQuery::new(term, IndexRecordOption::Basic);
    let hits = searcher
      .search(&query, &TopDocs::with_limit(2).order_by_score())
      .unwrap();
    assert_eq!(hits.len(), 1);
    let address = hits[0].1;
    assert_eq!(fields.stored_event(&searcher, address).unwrap(), event);
    assert!(
      fields
        .matches_stored_filter(&searcher, address, &filter)
        .unwrap()
    );

    let mut wrong = Filter::default();
    wrong.set_tag('T', vec![value]);
    assert!(
      !fields
        .matches_stored_filter(&searcher, address, &wrong)
        .unwrap()
    );
  }
}

#[test]
fn standard_index_does_not_match_flags_across_grapheme_boundaries() {
  let fields = Fields::default();
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut sample = event(1, vec![]);
  sample.content = Sensitive::new("🇯🇵🇺🇸 👍🏽 ⚡️".into());
  let document = IndexedEvent {
    event: sample,
    sources: BTreeSet::new(),
    annotations: Annotations::new(),
    judge_version: 1,
  };
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
    .unwrap();
  writer
    .add_document(fields.document(&document, 1, 1).unwrap())
    .unwrap();
  writer.commit().unwrap();
  let reader = index.reader().unwrap();
  let searcher = reader.searcher();
  for (token, expected) in [("🇯🇵", 1), ("🇺🇸", 1), ("🇵🇺", 0), ("👍🏽", 1), ("👍", 0)]
  {
    let query = TermQuery::new(
      Term::from_field_text(fields.text_std, token),
      IndexRecordOption::Basic,
    );
    assert_eq!(searcher.search(&query, &Count).unwrap(), expected);
  }
}

#[test]
fn standard_index_matches_both_lightning_forms_in_either_query() {
  use tantivy::tokenizer::TokenStream;

  let fields = Fields::default();
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<IndexDocument>(1, 20_000_000)
    .unwrap();
  for (i, lightning) in ["⚡", "⚡️"].into_iter().enumerate() {
    let mut event = event(1, vec![]);
    event.id = EventId::from_bytes([i as u8; 32]);
    event.content = Sensitive::new(lightning.into());
    let doc = IndexedEvent {
      event,
      sources: BTreeSet::new(),
      annotations: Annotations::new(),
      judge_version: 1,
    };
    writer
      .add_document(fields.document(&doc, i as u64, i as u64).unwrap())
      .unwrap();
  }
  writer.commit().unwrap();
  let searcher = index.reader().unwrap().searcher();
  let mut analyzer = index.tokenizers().get(argus_text::STANDARD).unwrap();
  for input in ["⚡", "⚡️", "⚡︎"] {
    let mut tokens = analyzer.token_stream(input);
    let term = Term::from_field_text(fields.text_std, &tokens.next().unwrap().text);
    assert!(tokens.next().is_none());
    let query = TermQuery::new(term, IndexRecordOption::Basic);
    assert_eq!(searcher.search(&query, &Count).unwrap(), 2);
  }
}
