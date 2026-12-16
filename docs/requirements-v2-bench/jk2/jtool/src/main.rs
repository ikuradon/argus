// J vs K bench tool. export: dump alive docs as OpenSearch bulk files. run: J queries.
use argus_index::Fields;
use argus_text::{CjkQueryTokenizer, JapaneseTokenizer, StandardTokenizer, contains_cjk};
use serde::Deserialize;
use std::io::Write;
use std::time::Instant;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, BoostQuery, Occur, PhraseQuery, Query, RangeQuery, TermQuery};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::tokenizer::{TokenStream, Tokenizer};
use tantivy::{DocAddress, Order, Searcher, Term};

#[derive(Deserialize, Clone)]
struct Leaf { #[serde(default)] w: Option<String>, #[serde(default)] p: Option<String> }
#[derive(Deserialize, Clone)]
struct Q { id: String, #[serde(default)] all: Vec<Leaf>, #[serde(default)] any: Vec<Leaf>, #[serde(default)] not: Vec<Leaf>,
  #[serde(default)] kind: Option<u64>, #[serde(default)] author: Option<String> }

fn toks<T: Tokenizer>(t: &mut T, s: &str) -> Vec<(usize, String)> {
  let mut st = t.token_stream(s); let mut v = Vec::new();
  while st.advance() { let k = st.token(); v.push((k.position, k.text.clone())); } v
}

struct B { f: Fields, ja: JapaneseTokenizer }
impl B {
  fn seq(&self, field: tantivy::schema::Field, ts: Vec<(usize, String)>) -> Option<Box<dyn Query>> {
    if ts.is_empty() { return None; }
    if ts.len() == 1 { return Some(Box::new(TermQuery::new(Term::from_field_text(field, &ts[0].1), IndexRecordOption::WithFreqsAndPositions))); }
    let base = ts[0].0;
    Some(Box::new(PhraseQuery::new_with_offset(ts.into_iter().map(|(p, t)| (p - base, Term::from_field_text(field, &t))).collect())))
  }
  fn and_terms(&self, field: tantivy::schema::Field, ts: Vec<(usize, String)>) -> Option<Box<dyn Query>> {
    if ts.is_empty() { return None; }
    let mut seen = std::collections::BTreeSet::new();
    let c: Vec<(Occur, Box<dyn Query>)> = ts.into_iter().filter(|(_, t)| seen.insert(t.clone())).map(|(_, t)| (Occur::Must, Box::new(TermQuery::new(Term::from_field_text(field, &t), IndexRecordOption::WithFreqs)) as Box<dyn Query>)).collect();
    if c.len() == 1 { return Some(c.into_iter().next().unwrap().1); }
    Some(Box::new(BooleanQuery::new(c)))
  }
  fn leaf(&self, l: &Leaf) -> Box<dyn Query> {
    if let Some(w) = &l.w {
      if contains_cjk(w) {
        let mut ja = self.ja.clone();
        let a = if std::env::var("JA_PHRASE").is_ok() { self.seq(self.f.text_ja, toks(&mut ja, w)) } else { self.and_terms(self.f.text_ja, toks(&mut ja, w)) };
        let b = self.seq(self.f.text_cjk, toks(&mut CjkQueryTokenizer, w));
        let mut c: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        if let Some(a) = a { c.push((Occur::Should, a)); }
        if let Some(b) = b { c.push((Occur::Should, Box::new(BoostQuery::new(b, 0.25)))); }
        Box::new(BooleanQuery::new(c))
      } else {
        self.and_terms(self.f.text_std, toks(&mut StandardTokenizer, w)).expect("empty word")
      }
    } else {
      let p = l.p.as_ref().unwrap();
      if contains_cjk(p) { self.seq(self.f.text_cjk, toks(&mut CjkQueryTokenizer, p)).unwrap() }
      else { self.seq(self.f.text_std, toks(&mut StandardTokenizer, p)).unwrap() }
    }
  }
  fn query(&self, q: &Q, now: u64) -> Box<dyn Query> {
    let mut c: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for l in &q.all { c.push((Occur::Must, self.leaf(l))); }
    if !q.any.is_empty() {
      c.push((Occur::Must, Box::new(BooleanQuery::new(q.any.iter().map(|l| (Occur::Should, self.leaf(l))).collect()))));
    }
    for l in &q.not { c.push((Occur::MustNot, self.leaf(l))); }
    if let Some(k) = q.kind { c.push((Occur::Must, Box::new(TermQuery::new(Term::from_field_u64(self.f.kind, k), IndexRecordOption::Basic)))); }
    if let Some(a) = &q.author {
      let bytes: Vec<u8> = (0..a.len()).step_by(2).map(|i| u8::from_str_radix(&a[i..i + 2], 16).unwrap()).collect();
      c.push((Occur::Must, Box::new(TermQuery::new(Term::from_field_bytes(self.f.pubkey, &bytes), IndexRecordOption::Basic))));
    }
    // NIP-40: drop events already expired (expiration column; absent = u64::MAX sentinel in Argus)
    c.push((Occur::MustNot, Box::new(RangeQuery::new(std::ops::Bound::Unbounded, std::ops::Bound::Included(Term::from_field_u64(self.f.expiration, now))))));
    Box::new(BooleanQuery::new(c))
  }
}

fn ids(s: &Searcher, f: &Fields, docs: &[DocAddress]) -> Vec<String> {
  docs.iter().map(|d| s.stored_event(&f, *d)).collect()
}
trait SE { fn stored_event(&self, f: &Fields, d: DocAddress) -> String; }
impl SE for Searcher { fn stored_event(&self, f: &Fields, d: DocAddress) -> String { f.stored_event(self, d).map(|e| e.id.to_hex()).unwrap_or_default() } }

fn main() {
  let a: Vec<String> = std::env::args().collect();
  let f = Fields::default();
  let index = f.open_snapshot(&a[2]).expect("open");
  let reader = index.reader_builder().reload_policy(tantivy::ReloadPolicy::Manual).try_into().unwrap();
  let s = reader.searcher();
  eprintln!("docs {} segments {}", s.num_docs(), s.segment_readers().len());
  match a[1].as_str() {
    "export" => {
      // bulk files of 20k docs each into dir a[3]
      let out = std::path::Path::new(&a[3]); std::fs::create_dir_all(out).unwrap();
      let (mut n, mut file_no) = (0usize, 0usize);
      let mut buf: Vec<u8> = Vec::new();
      for (ord, seg) in s.segment_readers().iter().enumerate() {
        let store = seg.get_store_reader(64).unwrap();
        for doc in seg.doc_ids_alive() {
          let d: tantivy::TantivyDocument = store.get(doc).unwrap();
          let raw = d.get_first(f.raw).and_then(|v| v.as_bytes()).unwrap();
          let ev: serde_json::Value = serde_json::from_slice(raw).unwrap();
          let exp = d.get_first(f.expiration).and_then(|v| v.as_u64());
          let tags: Vec<String> = ev["tags"].as_array().map(|t| t.iter().filter(|x| x[0] == "t").filter_map(|x| x[1].as_str().map(str::to_owned)).collect()).unwrap_or_default();
          let id = ev["id"].as_str().unwrap();
          writeln!(buf, "{{\"index\":{{\"_id\":\"{id}\"}}}}").unwrap();
          // tag: every single-letter tag flattened to "k:v" (t lowercased); host: URL hosts in content plus parent domains (for site:)
          let tagkv: Vec<String> = ev["tags"].as_array().map(|t| t.iter().filter_map(|x| { let k = x[0].as_str()?; let v = x[1].as_str()?; if k.chars().count() != 1 { return None; } Some(if k == "t" { format!("t:{}", v.to_lowercase()) } else { format!("{k}:{v}") }) }).collect()).unwrap_or_default();
          let content = ev["content"].as_str().unwrap_or("");
          let mut hosts = std::collections::BTreeSet::new();
          for (i, _) in content.match_indices("://") {
            let pre = &content[..i]; if !(pre.ends_with("http") || pre.ends_with("https")) { continue; }
            let rest = &content[i + 3..];
            let end = rest.find(|c: char| c == '/' || c == '?' || c == '#' || c == ':' || c.is_whitespace() || !c.is_ascii()).unwrap_or(rest.len());
            let h = rest[..end].trim_end_matches('.').to_ascii_lowercase();
            if !h.contains('.') { continue; }
            let parts: Vec<&str> = h.split('.').collect();
            for j in 0..parts.len() - 1 { hosts.insert(parts[j..].join(".")); }
          }
          let mut o = serde_json::json!({"pubkey": ev["pubkey"], "kind": ev["kind"], "created_at": ev["created_at"], "content": ev["content"], "t": tags, "tag": tagkv, "host": hosts.into_iter().collect::<Vec<_>>()});
          if let Some(e) = exp { if e != u64::MAX { o["expiration"] = e.into(); } }
          serde_json::to_writer(&mut buf, &o).unwrap(); buf.push(b'\n');
          n += 1;
          if n % 20000 == 0 { std::fs::write(out.join(format!("b{file_no:05}.ndjson")), &buf).unwrap(); buf.clear(); file_no += 1; }
        }
        eprintln!("segment {ord} done, {n}");
      }
      if !buf.is_empty() { std::fs::write(out.join(format!("b{file_no:05}.ndjson")), &buf).unwrap(); }
      eprintln!("exported {n}");
    }
    "run" => {
      // a[3] queries jsonl, a[4] runs, a[5] limit, a[6] now
      let b = B { f: f.clone(), ja: JapaneseTokenizer::new().unwrap() };
      let runs: usize = a[4].parse().unwrap(); let limit: usize = a[5].parse().unwrap(); let now: u64 = a[6].parse().unwrap();
      for line in std::fs::read_to_string(&a[3]).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let q: Q = serde_json::from_str(line).unwrap();
        for mode in ["new", "rel"] {
          let mut ts = Vec::new(); let mut top = Vec::new();
          for i in 0..=runs {
            let st = Instant::now();
            let query = b.query(&q, now);
            let docs: Vec<DocAddress> = if mode == "new" {
              s.search(query.as_ref(), &TopDocs::with_limit(limit).order_by_fast_field::<u64>("created_at", Order::Desc)).unwrap().into_iter().map(|x| x.1).collect()
            } else {
              s.search(query.as_ref(), &TopDocs::with_limit(limit).order_by_score()).unwrap().into_iter().map(|x| x.1).collect()
            };
            let got = ids(&s, &f, &docs);
            let e = st.elapsed().as_secs_f64() * 1000.0;
            if i > 0 { ts.push(e); } else { top = got; }
          }
          ts.sort_by(|x, y| x.partial_cmp(y).unwrap());
          let p = |r: f64| ts[((ts.len() as f64 - 1.0) * r).round() as usize];
          let count = if mode == "new" { s.search(b.query(&q, now).as_ref(), &Count).unwrap() } else { 0 };
          println!("{}", serde_json::json!({"sys":"J","id":q.id,"mode":mode,"limit":limit,"count":count,"p50":p(0.5),"p95":p(0.95),"max":p(1.0),"top":top}));
        }
      }
    }
    "ids" => {
      let b = B { f: f.clone(), ja: JapaneseTokenizer::new().unwrap() };
      let now: u64 = a[5].parse().unwrap();
      for line in std::fs::read_to_string(&a[3]).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let q: Q = serde_json::from_str(line).unwrap();
        if q.id != a[4] { continue; }
        let docs = s.search(b.query(&q, now).as_ref(), &tantivy::collector::DocSetCollector).unwrap();
        for d in docs { println!("{}", s.stored_event(&f, d)); }
      }
    }
    _ => panic!("export|run|ids"),
  }
}
