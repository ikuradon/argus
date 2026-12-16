//! Quote candidates and skipped stored reads must give exactly the results
//! of the path that takes every document as a quote candidate and reads
//! every candidate. Single quotes also equal a scan that folds with its own
//! code: NFKC, `normalize` per character with variation selectors kept,
//! and whitespace runs merged.

use std::time::{Duration, Instant};

use argus_index::{CommitPayload, Fields};
use argus_nostr::{Event, Filter, Sensitive};
use argus_rules::IndexedEvent;
use tantivy::{DocAddress, Index, Searcher, Term, merge_policy::NoMergePolicy};
use unicode_normalization::UnicodeNormalization;

use crate::{
  Result,
  search::{Budget, CompiledQuery, Hit, Keys, QueryContext, Ranking},
  test_fixture::event,
};

const NOW: u64 = 1_800_000_000;

/// Characters that change normalization, segmentation or token runs at a
/// quote's edge.
const HAZARDS: &[&str] = &[
  "",
  "\u{301}",
  "\u{3099}",
  "\u{309a}",
  "\u{ff9e}",
  "\u{ff9f}",
  "\u{fe0f}",
  "\u{fe0e}",
  "\u{e0100}",
  "\u{200d}",
  "\u{1f1ef}",
  "\u{600}",
  "\u{903}",
  "\u{94d}",
  "\u{1161}",
  "\u{11a8}",
  "ㅏ",
  "ㄳ",
  "가",
  "\u{1f44d}",
  "\u{1f3fd}",
  "x",
  "X",
  "1",
  " ",
  "。",
  "日",
  "ｶ",
  "ア",
  "İ",
];

const PHRASES: &[&str] = &[
  "Argus",
  "ずんだもん",
  "yabu.me",
  "今日は寒い",
  "おはようございます",
  "雪が降",
  "가나다라",
  "the Argus project",
  "ｻｰﾊﾞｰ",
];

fn contents() -> Vec<String> {
  let mut texts = Vec::new();
  for phrase in PHRASES {
    for (n, left) in HAZARDS.iter().enumerate() {
      // Each hazard alone on either side, doubled, and beside the next one.
      let next = HAZARDS[(n + 1) % HAZARDS.len()];
      texts.push(format!("{left}{phrase}"));
      texts.push(format!("{phrase}{left}"));
      texts.push(format!("{left}{left}{phrase}{left}{left}"));
      texts.push(format!("{next}{phrase}{left}"));
    }
  }
  texts.extend(
    [
      "MyArguses are here",
      "ARGUS",
      "argus",
      "Ａｒｇｕｓ",
      "the argus project",
      "https://yabu.me/notes",
      "yabu.mex",
      "yabu。me",
      "YABU.ME",
      "今日は寒いですね",
      "昨日も今日は寒い日",
      "今日ハ寒い",
      "今日は 寒い",
      "おはようございます！",
      "おはよう ございます",
      "ｵﾊﾖｳｺﾞｻﾞｲﾏｽ",
      "オハヨウゴザイマス",
      "ずんだもんなのだ",
      "ズンダモン",
      "雪が降った",
      "雪が降る",
      "雪ガ降った",
      "!!",
      "!!!",
      "。",
      "日",
      "🇯🇵",
      "👍🏽",
      "ははは",
      "はは",
      "nostr",
      "NOSTR",
      "ＮＯＳＴＲ",
      "Nostr relay",
      "ガイド",
      "ｶﾞｲﾄﾞ",
      "カ\u{3099}イド",
      "ﬁle",
      "file",
      "FILE",
      "ΟΔΟΣ",
      "οδος",
      "οδοσ",
      "x ① y",
      "İstanbul",
      "㌀ アパート",
      "ｽﾞﾝﾀﾞﾓﾝ",
      "ヷ",
      "わ\u{3099}",
      "今日は 寒い",
      "今日は\u{3000}寒い",
      "今日は\n寒い",
      "今日は\t寒い",
      "今日は\r\n寒い",
      "今日は \n\u{3000} 寒い",
      "おはよう ございます",
      "おはよう\r\n\r\nございます",
      "おはよう\u{3000}\u{3000}ございます",
      "❤\u{fe0f}",
      "❤",
    ]
    .map(str::to_owned),
  );
  // Many documents with the same phrase so that limits and ties matter.
  for n in 0..260 {
    texts.push(format!("おはよう {n} の日"));
    if n % 3 == 0 {
      texts.push(format!("今日は寒い {n}"));
    }
  }
  texts
}

struct Fixture {
  searcher: Searcher,
  events: Vec<(Event, bool)>,
}

/// Two segments, some expired, kind 1111 and tagged documents, and
/// deleted ones.
fn fixture(fields: &Fields) -> Fixture {
  let index = Index::create_in_ram(fields.schema.clone());
  fields.register(&index).unwrap();
  let mut writer = index
    .writer_with_num_threads::<argus_index::IndexDocument>(1, 15_000_000)
    .unwrap();
  writer.set_merge_policy(Box::new(NoMergePolicy));
  let mut events = Vec::new();
  let texts = contents();
  let half = texts.len() / 2;
  for (n, text) in texts.iter().enumerate() {
    let kind = if n % 7 == 3 { 1111 } else { 1 };
    let created = NOW - (n as u64 % 50) * 864_000;
    let tags: Vec<&[&str]> = match n % 11 {
      1 => vec![&["t", "rust"][..]],
      2 => vec![&["expiration", "50"][..]],
      _ => vec![],
    };
    let event = event(text, kind, created, &tags);
    let deleted = n % 13 == 5;
    let origin = n as u64 + 1;
    let indexed = IndexedEvent {
      event: event.clone(),
      sources: [Sensitive::new("test".into())].into(),
      judge_version: 1,
      annotations: Default::default(),
    };
    writer
      .add_document(fields.document(&indexed, origin, origin).unwrap())
      .unwrap();
    events.push((event, deleted));
    if n == half {
      writer.commit().unwrap();
    }
  }
  for (event, deleted) in &events {
    if *deleted {
      writer.delete_term(Term::from_field_bytes(fields.id, event.id.as_bytes()));
    }
  }
  let payload = CommitPayload {
    batch: 1,
    max_seq: events.len() as u64,
    store_id: Some("fixture".into()),
    ..CommitPayload::default()
  };
  let mut commit = writer.prepare_commit().unwrap();
  commit.set_payload(&serde_json::to_string(&payload).unwrap());
  commit.commit().unwrap();
  writer.wait_merging_threads().unwrap();
  let searcher = index.reader().unwrap().searcher();
  assert!(searcher.segment_readers().len() >= 2);
  Fixture { searcher, events }
}

const QUERIES: &[&str] = &[
  // The owner's five.
  "\"Argus\"",
  "\"ずんだもん\"",
  "\"yabu.me\"",
  "\"今日は寒い\"",
  "\"おはようございます\"",
  // Common and partial.
  "\"おはよう\"",
  "\"の\"",
  "\"rgu\"",
  "\"雪が降\"",
  "\"は寒\"",
  "\"日は寒\"",
  "\"うござ\"",
  "\"んだも\"",
  "\"ははは\"",
  "\"가나다\"",
  "\"나다라\"",
  "\"the Argus project\"",
  "\"Argus project\"",
  "\"he Argus p\"",
  "\"ｻｰﾊﾞｰ\"",
  "\"ｻｰﾊ\"",
  "\"ーバー\"",
  // Hazards inside the quote.
  "\"今日は寒\u{3099}\"",
  "\"\u{3099}今日は寒\"",
  "\"\u{600}今日は寒い\"",
  "\"今日は寒い\u{301}\"",
  "\"今日は寒い\u{fe0f}\"",
  "\"\u{200d}今日は寒い\"",
  "\"ずんだもん\u{1f1ef}\"",
  "\"가나다\u{11a8}\"",
  "\"가나다ㅏ\"",
  "\"Argus\u{903}\"",
  "\"ｻｰﾊ\u{ff9e}\"",
  "\"İ今日は寒い\"",
  // Case, width and kana mismatches.
  "\"argus\"",
  "\"ARGUS\"",
  "\"Ａｒｇｕｓ\"",
  "\"ｵﾊﾖｳ\"",
  "\"オハヨウ\"",
  "\"ズンダモン\"",
  "\"今日ハ寒い\"",
  "\"YABU.ME\"",
  // Punctuation and single graphemes.
  "\"!!\"",
  "\"。\"",
  "\"日\"",
  "\"🇯🇵\"",
  "\"👍🏽\"",
  "\".\"",
  // Operators, words, tags and attributes.
  "\"今日は寒い\" OR \"Argus\"",
  "\"今日は寒い\" OR kind:1111",
  "\"今日は寒い\" OR 寒い",
  "-\"今日は寒い\" kind:1111",
  "kind:1111 -\"の\"",
  "\"おはよう\" -\"おはようございます\"",
  "\"おはよう\" t:rust",
  "\"おはよう\" -t:rust",
  "\"おはよう\" kind:1111",
  "おはよう \"ございます\"",
  "(\"ずんだもん\" OR ずんだもん) -t:rust",
  "\"Argus\" Argus",
  "argus -\"Argus\"",
  "-(\"の\" OR \"は\") kind:1",
  "(\"今日は寒い\" OR \"おはようございます\") t:rust",
  "\"今日は寒い\" -(kind:1111 OR \"寒いです\")",
  "-(-\"今日は寒い\")",
  "\"今日は寒い\" since:2026-01-01",
  // Case and width fold; kana and the final sigma do not.
  "\"Nostr\"",
  "\"ＮＯＳＴＲ\"",
  "\"nostr relay\"",
  "\"ｶﾞ\"",
  "\"ガ\"",
  "\"ｶﾞｲﾄﾞ\"",
  "\"ﬁ\"",
  "\"fi\"",
  "\"FILE\"",
  "\"ΟΔΟΣ\"",
  "\"οδος\"",
  "\"1\"",
  "\"i\u{307}stanbul\"",
  "\"アパ\"",
  "\"あぱーと\"",
  "\"ｽﾞﾝﾀﾞﾓﾝ\"",
  "\"ヷ\"",
  "\"今日は 寒い\"",
  "\"今日は\u{3000}寒い\"",
  "\"今日は\u{2028}寒い\"",
  "\"今日は \u{a0} 寒い\"",
  "\"おはよう ございます\"",
  "\"おはよう\u{3000}ございます\"",
  "\"よう\u{2003}ござ\"",
  "\"は \"",
  "\" 寒い\"",
  "\"❤\u{fe0f}\"",
  "\"❤\"",
  // Long negated quotes before and after a positive one.
  "-\"今日は寒いですね明日も雪が降るでしょうか本当に\" -\"おはようございます今日もよろしくお願いします皆さん\" -\"雪が降った日の朝は静かで空気が冷たくて気持ちがいい\" -\"ずんだもんなのだ今日も元気に頑張るのだよろしくなのだ\" \"ずんだもん\"",
  "\"ずんだもん\" -\"今日は寒いですね明日も雪が降るでしょうか本当に\" -\"おはようございます今日もよろしくお願いします皆さん\" -\"雪が降った日の朝は静かで空気が冷たくて気持ちがいい\" -\"ずんだもんなのだ今日も元気に頑張るのだよろしくなのだ\"",
  // Quotes below NOT keep the plain bound (Tantivy debug assertions).
  "kind:1 -(since:2027-01-01 -\"ずんだもん\")",
  "kind:1 -(-\"おはよう\" since:2027-01-01)",
  "-(-\"おはよう\" since:2027-01-01) since:2027-01-01",
];

fn search(
  fields: &Fields,
  searcher: &Searcher,
  query: &str,
  limit: usize,
  ranked: bool,
  ranking: Ranking,
  oracle: bool,
) -> (Result<Vec<Hit>>, Budget) {
  search_with(
    fields,
    searcher,
    query,
    Filter::default(),
    limit,
    ranked,
    ranking,
    oracle,
  )
}

#[allow(clippy::too_many_arguments)]
fn search_with(
  fields: &Fields,
  searcher: &Searcher,
  query: &str,
  filter: Filter,
  limit: usize,
  ranked: bool,
  ranking: Ranking,
  oracle: bool,
) -> (Result<Vec<Hit>>, Budget) {
  let keys = Keys::new();
  let context = QueryContext {
    now: NOW,
    keys: &keys,
  };
  let parsed = argus_query::parse(query).unwrap();
  let mut budget = Budget::new(Instant::now() + Duration::from_secs(60));
  let compiled = if oracle {
    CompiledQuery::all_candidates(fields, &parsed, filter, &context, ranking, false)
  } else {
    CompiledQuery::with_ranking(fields, &parsed, filter, &context, ranking)
  };
  let result = compiled
    .and_then(|compiled| compiled.search(fields, searcher, &context, limit, ranked, &mut budget));
  (result, budget)
}

/// `q`, written apart from `argus_text::fold_quote`.
fn q(text: &str) -> String {
  let mut out = String::new();
  for d in text.nfkc() {
    if d.is_whitespace() {
      if !out.ends_with(' ') {
        out.push(' ');
      }
    } else if matches!(d, '\u{fe0e}' | '\u{fe0f}') {
      out.push(d);
    } else {
      out.push_str(&argus_text::normalize(&d.to_string()));
    }
  }
  out
}

fn literal_scan(fixture: &Fixture, literal: &str) -> usize {
  let literal = q(literal);
  fixture
    .events
    .iter()
    .filter(|(event, deleted)| {
      !deleted && crate::search::visible(event, NOW) && q(event.content.expose()).contains(&literal)
    })
    .count()
}

#[test]
fn quotes_fold_case_width_kana_and_whitespace() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let count = |query: &str| {
    let (hits, _) = search(
      &fields,
      &fixture.searcher,
      query,
      10_000,
      true,
      Ranking::default(),
      false,
    );
    hits.unwrap().len()
  };
  // Visible documents whose content is one of `texts`.
  let among = |texts: &[&str]| {
    fixture
      .events
      .iter()
      .filter(|(event, deleted)| {
        !deleted
          && crate::search::visible(event, NOW)
          && texts.contains(&event.content.expose().as_str())
      })
      .count()
  };
  // Each group of spellings finds the same documents, at least the ones
  // written with these contents.
  for (queries, texts) in [
    (
      &["\"Nostr\"", "\"ＮＯＳＴＲ\"", "\"nostr\""][..],
      &["nostr", "NOSTR", "ＮＯＳＴＲ", "Nostr relay"][..],
    ),
    (&["\"ｶﾞ\"", "\"ガ\""], &["ガイド", "ｶﾞｲﾄﾞ", "カ\u{3099}イド"]),
    (&["\"ﬁ\"", "\"fi\""], &["ﬁle", "file", "FILE"]),
    (
      &["\"ずんだもん\"", "\"ズンダモン\"", "\"ｽﾞﾝﾀﾞﾓﾝ\""],
      &["ずんだもんなのだ", "ズンダモン", "ｽﾞﾝﾀﾞﾓﾝ"],
    ),
    (&["\"ヷ\"", "\"わ\u{3099}\""], &["ヷ", "わ\u{3099}"]),
    (
      &[
        "\"今日は 寒い\"",
        "\"今日は\u{3000}寒い\"",
        "\"今日は\u{2028}寒い\"",
        "\"今日は \u{a0} 寒い\"",
      ],
      &[
        "今日は 寒い",
        "今日は\u{3000}寒い",
        "今日は\n寒い",
        "今日は\t寒い",
        "今日は\r\n寒い",
        "今日は \n\u{3000} 寒い",
      ],
    ),
    (
      &["\"おはよう ございます\"", "\"おはよう\u{3000}ございます\""],
      &[
        "おはよう ございます",
        "おはよう\r\n\r\nございます",
        "おはよう\u{3000}\u{3000}ございます",
      ],
    ),
  ] {
    let expected = among(texts);
    assert!(expected >= 2, "{queries:?}");
    for query in queries {
      assert_eq!(count(query), count(queries[0]), "{query}");
      assert!(count(query) >= expected, "{query}");
    }
  }
  // A space needs whitespace in the content.
  assert!(count("\"今日は 寒い\"") < count("\"今日は寒い\""));
  // A quote of whitespace only is a syntax error, as an empty one is, and
  // so is a control character such as a newline inside a quote.
  for query in [
    "\"\"",
    "\" \"",
    "\"\u{3000}\u{a0}\"",
    "\" \" kind:1",
    "\"a\nb\"",
  ] {
    assert!(argus_query::parse(query).is_err(), "{query:?}");
  }
  // Σ lowercases to σ, never to ς.
  assert_eq!(count("\"ΟΔΟΣ\""), among(&["ΟΔΟΣ", "οδοσ"]));
  assert_eq!(count("\"οδος\""), among(&["οδος"]));
}

/// A WS filter with `#t` and a query with no raw leaf still reads stored
/// events to check the tags, so it takes the read path.
#[test]
fn tag_filters_without_raw_leaves_equal_the_all_candidates_path() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let mut filter = Filter::default();
  filter.set_tag('t', vec!["rust".into()]);
  for query in ["おはよう", "今日は寒い", "kind:1", "-おはよう kind:1"] {
    for limit in [1, 20, 200] {
      let run = |oracle| {
        let (hits, budget) = search_with(
          &fields,
          &fixture.searcher,
          query,
          filter.clone(),
          limit,
          true,
          Ranking::default(),
          oracle,
        );
        (hits.unwrap(), budget)
      };
      let (expected, before) = run(true);
      let (actual, after) = run(false);
      assert_eq!(expected, actual, "{query:?} limit {limit}");
      assert!(!expected.is_empty(), "{query:?}");
      assert!(after.raw_bytes <= before.raw_bytes, "{query:?}");
    }
  }
}

#[test]
fn quoted_results_equal_the_all_candidates_path() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let fresh = Ranking {
    cjk: true,
    freshness: 1.0,
  };
  let mut narrowed = 0;
  let mut fewer_reads = 0;
  for query in QUERIES {
    // HTTP pages are slices of the first 200; WS uses limits up to 100.
    for (limit, ranked, ranking) in [
      (1, true, Ranking::default()),
      (20, true, Ranking::default()),
      (100, true, Ranking::default()),
      (200, true, Ranking::default()),
      (1, false, Ranking::default()),
      (100, false, Ranking::default()),
      (1, true, fresh),
      (100, true, fresh),
    ] {
      {
        let (expected, before) = search(
          &fields,
          &fixture.searcher,
          query,
          limit,
          ranked,
          ranking,
          true,
        );
        let (actual, after) = search(
          &fields,
          &fixture.searcher,
          query,
          limit,
          ranked,
          ranking,
          false,
        );
        match (&expected, &actual) {
          (Ok(expected), Ok(actual)) => {
            assert_eq!(expected, actual, "{query:?} limit {limit} ranked {ranked}");
            let addresses = |hits: &[Hit]| {
              hits
                .iter()
                .map(|hit| hit.address)
                .collect::<Vec<DocAddress>>()
            };
            assert_eq!(addresses(expected), addresses(actual), "{query:?}");
          }
          (Err(expected), Err(actual)) => assert_eq!(expected.code, actual.code, "{query:?}"),
          _ => panic!("{query:?}: {:?} / {:?}", expected.is_ok(), actual.is_ok()),
        }
        assert!(after.candidates <= before.candidates, "{query:?}");
        assert!(after.raw_bytes <= before.raw_bytes, "{query:?}");
        narrowed += usize::from(after.candidates < before.candidates);
        fewer_reads += usize::from(after.raw_bytes < before.raw_bytes);
      }
    }
    // A single quote also equals the independent literal scan.
    if let Some(literal) = query
      .strip_prefix('"')
      .and_then(|rest| rest.strip_suffix('"'))
      .filter(|literal| !literal.contains('"'))
    {
      let (hits, _) = search(
        &fields,
        &fixture.searcher,
        query,
        10_000,
        true,
        Ranking::default(),
        false,
      );
      assert_eq!(
        hits.unwrap().len(),
        literal_scan(&fixture, literal),
        "{query:?}"
      );
    }
  }
  assert!(narrowed > 100, "{narrowed}");
  assert!(fewer_reads > 100, "{fewer_reads}");
}

/// Quotes below NOT derive no terms, so negated quotes written first do
/// not use up the query's quote-term budget or retained bytes.
#[test]
fn negated_quotes_do_not_take_the_term_budget() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let negated = [
    "今日は寒いですね明日も雪が降るでしょうか本当に",
    "おはようございます今日もよろしくお願いします皆さん",
    "雪が降った日の朝は静かで空気が冷たくて気持ちがいい",
    "ずんだもんなのだ今日も元気に頑張るのだよろしくなのだ",
  ]
  .map(|text| format!("-\"{text}\""))
  .join(" ");
  let first = format!("{negated} \"ずんだもん\"");
  let last = format!("\"ずんだもん\" {negated}");
  let keys = Keys::new();
  let context = QueryContext {
    now: NOW,
    keys: &keys,
  };
  let compiled = |query: &str| {
    let parsed = argus_query::parse(query).unwrap();
    CompiledQuery::new(&fields, &parsed, Filter::default(), &context).unwrap()
  };
  let candidates = |query: &str| {
    let (hits, budget) = search(
      &fields,
      &fixture.searcher,
      query,
      200,
      true,
      Ranking::default(),
      false,
    );
    hits.unwrap();
    budget.candidates
  };
  let alone = candidates("\"ずんだもん\"");
  assert!(alone * 4 < fixture.searcher.num_docs() as usize, "{alone}");
  assert_eq!(candidates(&first), alone);
  assert_eq!(candidates(&last), alone);
  assert_eq!(
    compiled(&first).retained_bytes(),
    compiled(&last).retained_bytes()
  );
}

#[test]
fn owner_queries_read_few_stored_events() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let total = fixture.searcher.num_docs() as usize;
  for query in ["\"今日は寒い\"", "\"ずんだもん\"", "\"おはようございます\""] {
    let (_, before) = search(
      &fields,
      &fixture.searcher,
      query,
      20,
      true,
      Ranking::default(),
      true,
    );
    let (_, after) = search(
      &fields,
      &fixture.searcher,
      query,
      20,
      true,
      Ranking::default(),
      false,
    );
    assert!(before.candidates >= total, "{query}");
    assert!(
      after.candidates * 4 < before.candidates,
      "{query}: {} of {}",
      after.candidates,
      before.candidates
    );
  }
  // A frequent quote with a full heap reads only events that can still
  // enter it.
  let (_, before) = search(
    &fields,
    &fixture.searcher,
    "\"おはよう\"",
    1,
    true,
    Ranking::default(),
    true,
  );
  let (_, after) = search(
    &fields,
    &fixture.searcher,
    "\"おはよう\"",
    1,
    true,
    Ranking::default(),
    false,
  );
  assert!(
    after.raw_bytes * 4 < before.raw_bytes,
    "{} of {}",
    after.raw_bytes,
    before.raw_bytes
  );
}

#[test]
fn live_matches_equal_the_all_candidates_path() {
  let fields = Fields::default();
  let fixture = fixture(&fields);
  let keys = Keys::new();
  let context = QueryContext {
    now: NOW,
    keys: &keys,
  };
  for query in QUERIES {
    let parsed = argus_query::parse(query).unwrap();
    let narrowed = CompiledQuery::subscription(&fields, &parsed, Filter::default(), &context);
    let oracle = CompiledQuery::all_candidates(
      &fields,
      &parsed,
      Filter::default(),
      &context,
      Ranking::default(),
      true,
    );
    let (Ok(narrowed), Ok(oracle)) = (narrowed, oracle) else {
      continue;
    };
    for (ord, segment) in fixture.searcher.segment_readers().iter().enumerate() {
      for doc in 0..segment.max_doc() {
        let address = DocAddress::new(ord as u32, doc);
        let event = fields.stored_event(&fixture.searcher, address).unwrap();
        let run = |compiled: &CompiledQuery| {
          let mut budget = Budget::new(Instant::now() + Duration::from_secs(60));
          compiled
            .live_match_at(
              &fixture.searcher,
              address,
              &event,
              10,
              NOW,
              None,
              &mut budget,
            )
            .unwrap()
        };
        assert_eq!(run(&narrowed), run(&oracle), "{query:?}");
      }
    }
  }
}
