use std::time::Instant;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, RangeQuery, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{Index, Order, Term};

fn main() {
  let dir = std::env::args().nth(1).unwrap();
  let runs: usize = std::env::args().nth(2).map(|s| s.parse().unwrap()).unwrap_or(20);
  let index = Index::open_in_dir(&dir).unwrap();
  let schema = index.schema();
  let f = |n: &str| schema.get_field(n).unwrap();
  let (std_, cjk, kind, ja) = (f("text_std"), f("text_cjk"), f("kind"), f("text_ja"));
  let reader = index.reader_builder().reload_policy(tantivy::ReloadPolicy::Manual).try_into().unwrap();
  let s = reader.searcher();
  println!("docs {} segments {}", s.num_docs(), s.segment_readers().len());
  let t = |fld, w: &str| -> Box<dyn Query> { Box::new(TermQuery::new(Term::from_field_text(fld, w), IndexRecordOption::WithFreqs)) };
  let ph = |fld, ws: &[&str]| -> Box<dyn Query> { Box::new(PhraseQuery::new(ws.iter().map(|w| Term::from_field_text(fld, w)).collect())) };
  let and = |qs: Vec<Box<dyn Query>>| -> Box<dyn Query> { Box::new(BooleanQuery::new(qs.into_iter().map(|q| (Occur::Must, q)).collect())) };
  let or = |qs: Vec<Box<dyn Query>>| -> Box<dyn Query> { Box::new(BooleanQuery::new(qs.into_iter().map(|q| (Occur::Should, q)).collect())) };
  let not = |a: Box<dyn Query>, b: Box<dyn Query>| -> Box<dyn Query> { Box::new(BooleanQuery::new(vec![(Occur::Must, a), (Occur::MustNot, b)])) };
  let kind1 = || -> Box<dyn Query> { Box::new(TermQuery::new(Term::from_field_u64(kind, 1), IndexRecordOption::Basic)) };
  let sum2 = |w: &str| -> Box<dyn Query> { Box::new(BooleanQuery::new(vec![(Occur::Should, t(ja, w)), (Occur::Should, Box::new(BoostQuery::new(t(cjk, w), 0.25)) as Box<dyn Query>)])) };
  let dmax = |w: &str| -> Box<dyn Query> { Box::new(DisjunctionMaxQuery::new(vec![t(ja, w), Box::new(BoostQuery::new(t(cjk, w), 0.25))])) };
  let exp = || -> Box<dyn Query> { Box::new(RangeQuery::new(std::ops::Bound::Unbounded, std::ops::Bound::Included(Term::from_field_u64(f("expiration"), 1790000000)))) };
  let only = std::env::var("ONLY").is_ok();
  let mut cases: Vec<(&str, Box<dyn Query>)> = vec![
    ("です ja+cjk sum", sum2("です")),
    ("です dis_max", dmax("です")),
    ("です dis_max -expired", not(dmax("です"), exp())),
    ("の ja+cjk sum", sum2("の")),
    ("の dis_max", dmax("の")),
    ("の dis_max -expired", not(dmax("の"), exp())),
    ("nostr -expired", not(t(std_, "nostr"), exp())),
  ];
  if !only { cases.extend(vec![
    ("nostr", t(std_, "nostr")),
    ("です", t(cjk, "です")),
    ("の (unigram)", t(cjk, "の")),
    ("argus", t(std_, "argus")),
    ("です nostr (AND)", and(vec![t(cjk, "です"), t(std_, "nostr")])),
    ("です OR nostr", or(vec![t(cjk, "です"), t(std_, "nostr")])),
    ("です -nostr", not(t(cjk, "です"), t(std_, "nostr"))),
    ("です kind:1", and(vec![t(cjk, "です"), kind1()])),
    ("\"ずんだもん\" phrase", ph(cjk, &["ずん", "んだ", "だも", "もん"])),
    ("\"おはようございます\" phrase", ph(cjk, &["おは", "はよ", "よう", "うご", "ござ", "ざい", "いま", "ます"])),
    ("\"yabu.me\" phrase", ph(std_, &["yabu", ".", "me"])),
    ("\"good morning\" phrase", ph(std_, &["good", "morning"])),
  ]); }
  for limit in [20usize, 200] {
    for (name, q) in &cases {
      let count = s.search(q.as_ref(), &Count).unwrap();
      for mode in ["bm25", "new", "old"] {
        let mut ts = Vec::new();
        for i in 0..=runs {
          let st = Instant::now();
          let n = match mode {
            "bm25" => s.search(q.as_ref(), &TopDocs::with_limit(limit).order_by_score()).unwrap().len(),
            "new" => s.search(q.as_ref(), &TopDocs::with_limit(limit).order_by_fast_field::<u64>("created_at", Order::Desc)).unwrap().len(),
            _ => s.search(q.as_ref(), &TopDocs::with_limit(limit).order_by_fast_field::<u64>("created_at", Order::Asc)).unwrap().len(),
          };
          let e = st.elapsed().as_secs_f64() * 1000.0;
          if i > 0 { ts.push(e); }
          std::hint::black_box(n);
        }
        ts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| ts[((ts.len() as f64 - 1.0) * q).round() as usize];
        println!("{limit}\t{name}\t{mode}\tmatches={count}\tp50={:.1}\tp95={:.1}", p(0.5), p(0.95));
      }
    }
  }
}
