use std::{
  borrow::Cow,
  fs::File,
  io::{BufRead, BufReader},
  path::Path,
};

use anyhow::{Context, Result, ensure};
use lindera::{dictionary::load_dictionary, mode::Mode, segmenter::Segmenter};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tantivy::{
  Index, IndexSettings, Searcher, TantivyDocument, Term,
  collector::TopDocs,
  query::{BooleanQuery, EmptyQuery, Occur, PhraseQuery, Query, TermQuery},
  schema::{FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TEXT, Value},
  tokenizer::{PreTokenizedString, SimpleTokenizer, Token, TokenStream, Tokenizer},
};
use unicode_normalization::UnicodeNormalization;

pub const METHODS: [&str; 6] = [
  "std",
  "ipadic-before",
  "ipadic-after",
  "unidic-before",
  "unidic-after",
  "cjk2",
];

#[derive(Deserialize)]
pub struct Event {
  pub id: String,
  pub pubkey: String,
  pub kind: u64,
  pub created_at: u64,
  pub content: String,
  pub tags: Vec<Vec<String>>,
  #[serde(skip)]
  pub raw: Vec<u8>,
}

pub struct Corpus {
  pub events: Vec<Event>,
  pub sha256: String,
  pub cjk_count: usize,
}

pub fn event_from_raw(raw: &[u8]) -> Result<Event> {
  let mut event: Event =
    serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("invalid event JSON"))?;
  event.raw = raw.to_vec();
  Ok(event)
}

pub fn load(path: &Path) -> Result<Corpus> {
  let source = BufReader::new(zstd::Decoder::new(File::open(path)?)?);
  let mut events = Vec::with_capacity(200_000);
  let mut sha = Sha256::new();
  let mut cjk_count = 0;
  // Hash the actual decompressed bytes, including newlines.
  let mut source = source;
  loop {
    let mut raw = Vec::new();
    if source.read_until(b'\n', &mut raw)? == 0 {
      break;
    }
    sha.update(&raw);
    while raw.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
      raw.pop();
    }
    let mut event: Event = serde_json::from_slice(&raw)
      .context("invalid event JSON")
      .map_err(|_| anyhow::anyhow!("invalid event JSON at row {}", events.len() + 1))?;
    cjk_count += usize::from(has_cjk(&event.content));
    event.raw = raw;
    events.push(event);
  }
  ensure!(!events.is_empty());
  let sha256 = hex::encode(sha.finalize());
  let ready: serde_json::Value =
    serde_json::from_reader(File::open(path.with_file_name("READY"))?)?;
  ensure!(ready["sha256_uncompressed"] == sha256 && ready["count"] == events.len());
  Ok(Corpus {
    events,
    sha256,
    cjk_count,
  })
}

pub fn create_index(dir: &Path, schema: Schema) -> Result<Index> {
  let mut settings = IndexSettings::default();
  settings.docstore_compress_dedicated_thread = false;
  Ok(
    Index::builder()
      .schema(schema)
      .settings(settings)
      .create_in_dir(dir)?,
  )
}

fn cjk(c: char) -> bool {
  matches!(c, '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{3400}'..='\u{4dbf}' |
        '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' |
        '\u{ac00}'..='\u{d7af}' | '\u{20000}'..='\u{323af}')
}

fn has_cjk(s: &str) -> bool {
  s.chars().any(cjk)
}

fn normalize(s: &str) -> String {
  s.nfkc()
    .flat_map(char::to_lowercase)
    .map(|c| {
      if matches!(c, '\u{30a1}'..='\u{30f6}' | '\u{30fd}'..='\u{30fe}') {
        char::from_u32(c as u32 - 0x60).unwrap()
      } else {
        c
      }
    })
    .collect()
}

fn make_token(position: usize, first: usize, last: usize, value: String) -> Token {
  Token {
    offset_from: first,
    offset_to: last,
    position,
    text: value,
    position_length: 1,
  }
}

pub fn standard(s: &str) -> PreTokenizedString {
  let text = normalize(s);
  let mut tokens = Vec::new();
  let mut tokenizer = SimpleTokenizer::default();
  let mut stream = tokenizer.token_stream(&text);
  while let Some(token) = stream.next() {
    if token.text.len() <= 80 {
      tokens.push(token.clone());
    }
  }
  drop(stream);
  PreTokenizedString { text, tokens }
}

fn bigrams(text: String, query: bool) -> PreTokenizedString {
  fn category(c: char) -> u8 {
    if cjk(c) {
      1
    } else if c.is_alphanumeric() {
      2
    } else if !c.is_ascii() && !c.is_whitespace() {
      3
    } else {
      0
    }
  }
  let chars: Vec<_> = text.char_indices().collect();
  let end_offset = |i: usize| chars.get(i).map_or(text.len(), |(offset, _)| *offset);
  let mut tokens = Vec::new();
  let mut position = 0;
  let mut first = 0;
  while first < chars.len() {
    let class = category(chars[first].1);
    let mut end = first + 1;
    while class != 3 && end < chars.len() && category(chars[end].1) == class {
      end += 1;
    }
    if class == 1 {
      for i in first..end {
        if !query || end - first == 1 {
          let (a, b) = (end_offset(i), end_offset(i + 1));
          tokens.push(make_token(position, a, b, text[a..b].into()));
        }
        if i + 1 < end {
          let (a, b) = (end_offset(i), end_offset(i + 2));
          tokens.push(make_token(position, a, b, text[a..b].into()));
          position += 1;
        }
      }
      position += 1;
    } else if class != 0 {
      let (a, b) = (end_offset(first), end_offset(end));
      if b - a <= 80 {
        tokens.push(make_token(position, a, b, text[a..b].into()));
      }
      position += 1;
    }
    first = end;
  }
  PreTokenizedString { text, tokens }
}

pub enum Analyzer {
  Standard,
  Bigrams,
  Lindera {
    segmenter: Box<Segmenter>,
    before: bool,
  },
}

impl Analyzer {
  pub fn new(method: &str) -> Result<Self> {
    if method == "std" {
      return Ok(Self::Standard);
    }
    if method == "cjk2" {
      return Ok(Self::Bigrams);
    }
    let (kind, order) = method.split_once('-').context("unknown analyzer")?;
    let dictionary = load_dictionary(&format!("embedded://{kind}"))?;
    Ok(Self::Lindera {
      segmenter: Box::new(Segmenter::new(Mode::Normal, dictionary, None)),
      before: order == "before",
    })
  }

  fn japanese(&self, s: &str, query: bool) -> Result<PreTokenizedString> {
    match self {
      Self::Standard => Ok(standard(s)),
      Self::Bigrams => Ok(bigrams(normalize(s), query)),
      Self::Lindera { segmenter, before } => {
        let text = if *before { normalize(s) } else { s.to_owned() };
        let tokens = segmenter
          .segment(Cow::Borrowed(&text))
          .map_err(|_| anyhow::anyhow!("Japanese segmentation failed"))?
          .into_iter()
          .enumerate()
          .filter_map(|(position, token)| {
            let value = if *before {
              token.surface.into_owned()
            } else {
              normalize(&token.surface)
            };
            if value.is_empty() || value.len() > 80 || value.chars().all(char::is_whitespace) {
              None
            } else {
              Some(make_token(
                position,
                token.byte_start,
                token.byte_end,
                value,
              ))
            }
          })
          .collect();
        Ok(PreTokenizedString { text, tokens })
      }
    }
  }
}

pub struct Fields {
  id: Field,
  pubkey: Field,
  kind: Field,
  created_at: Field,
  seq: Field,
  pub origin_seq: Field,
  std: Field,
  ja: Field,
  tag: Field,
  expiration: Field,
  source: Field,
  pub raw: Field,
}

impl Fields {
  pub fn schema() -> (Schema, Self) {
    let mut schema = Schema::builder();
    let fields = Self {
      id: schema.add_bytes_field("id", INDEXED | FAST | STORED),
      pubkey: schema.add_bytes_field("pubkey", INDEXED | FAST),
      kind: schema.add_u64_field("kind", INDEXED | FAST),
      created_at: schema.add_u64_field("created_at", INDEXED | FAST),
      seq: schema.add_u64_field("seq", INDEXED | FAST),
      origin_seq: schema.add_u64_field("origin_seq", INDEXED | FAST),
      std: schema.add_text_field("text_std", TEXT),
      ja: schema.add_text_field("text_ja", TEXT),
      tag: schema.add_text_field("tag", STRING),
      expiration: schema.add_u64_field("expiration", FAST),
      source: schema.add_u64_field("source", INDEXED | FAST),
      raw: schema.add_bytes_field("raw", STORED),
    };
    (schema.build(), fields)
  }

  pub fn document(
    &self,
    event: &Event,
    seq: u64,
    replica: u64,
    analyzer: &Analyzer,
  ) -> Result<TantivyDocument> {
    let mut doc = TantivyDocument::new();
    let original_id = hex::decode(&event.id).context("invalid event ID")?;
    let mut raw = Cow::Borrowed(event.raw.as_slice());
    if replica == 0 {
      doc.add_bytes(self.id, &original_id);
    } else {
      let id: [u8; 32] = Sha256::new()
        .chain_update(&original_id)
        .chain_update(replica.to_le_bytes())
        .finalize()
        .into();
      doc.add_bytes(self.id, &id);
      // Keep the synthetic raw document's ID in sync with its indexed ID.
      let id_text = event.id.as_bytes();
      let found = event
        .raw
        .windows(id_text.len())
        .position(|s| s == id_text)
        .context("event ID unavailable in raw JSON")?;
      let mut replacement = event.raw.clone();
      replacement[found..found + id_text.len()].copy_from_slice(hex::encode(id).as_bytes());
      raw = Cow::Owned(replacement);
    }
    doc.add_bytes(
      self.pubkey,
      &hex::decode(&event.pubkey).map_err(|_| anyhow::anyhow!("invalid author"))?,
    );
    doc.add_u64(self.kind, event.kind);
    doc.add_u64(self.created_at, event.created_at);
    doc.add_u64(self.seq, seq);
    doc.add_u64(self.origin_seq, seq);
    doc.add_u64(self.source, 1);
    doc.add_bytes(self.raw, raw.as_ref());
    doc.add_pre_tokenized_text(self.std, standard(&event.content));
    if !matches!(analyzer, Analyzer::Standard) && has_cjk(&event.content) {
      doc.add_pre_tokenized_text(self.ja, analyzer.japanese(&event.content, false)?);
    }
    let mut expiration = u64::MAX;
    for tag in &event.tags {
      if let [name, value, ..] = tag.as_slice() {
        if name.len() == 1 {
          doc.add_text(self.tag, format!("{name}:{value}"));
        }
        if name == "expiration" {
          expiration = expiration.min(value.parse().unwrap_or(u64::MAX));
        }
      }
    }
    doc.add_u64(self.expiration, expiration);
    Ok(doc)
  }

  pub fn query(&self, s: &str, analyzer: &Analyzer, phrase: bool) -> Result<Box<dyn Query>> {
    let (field, words) = if !matches!(analyzer, Analyzer::Standard) && has_cjk(s) {
      (self.ja, analyzer.japanese(s, true)?)
    } else {
      (self.std, standard(s))
    };
    let terms: Vec<_> = words
      .tokens
      .iter()
      .map(|token| (token.position, Term::from_field_text(field, &token.text)))
      .collect();
    let query: Box<dyn Query> = match terms.len() {
      0 => Box::new(EmptyQuery),
      1 => Box::new(TermQuery::new(
        terms[0].1.clone(),
        IndexRecordOption::WithFreqs,
      )),
      _ if phrase => Box::new(PhraseQuery::new_with_offset(terms)),
      _ => Box::new(BooleanQuery::new(
        terms
          .into_iter()
          .map(|(_, t)| {
            (
              Occur::Must,
              Box::new(TermQuery::new(t, IndexRecordOption::WithFreqs)) as Box<dyn Query>,
            )
          })
          .collect(),
      )),
    };
    Ok(query)
  }
}

pub fn search(
  searcher: &Searcher,
  fields: &Fields,
  analyzer: &Analyzer,
  s: &str,
) -> Result<Vec<String>> {
  let exact = s.strip_prefix('"').and_then(|q| q.strip_suffix('"'));
  let q = fields.query(exact.unwrap_or(s), analyzer, exact.is_some())?;
  let docs = searcher.search(
    &*q,
    &TopDocs::with_limit(if exact.is_some() { 1000 } else { 10 }).order_by_score(),
  )?;
  let mut hits = Vec::new();
  for (_, address) in docs {
    let doc: TantivyDocument = searcher.doc(address)?;
    if let Some(needle) = exact {
      let data = doc
        .get_first(fields.raw)
        .and_then(|v| v.as_bytes())
        .context("raw")?;
      let event: Event =
        serde_json::from_slice(data).map_err(|_| anyhow::anyhow!("stored event JSON"))?;
      if !event.content.contains(needle) {
        continue;
      }
    }
    hits.push(hex::encode(
      doc
        .get_first(fields.id)
        .and_then(|v| v.as_bytes())
        .context("event ID")?,
    ));
    if hits.len() == 10 {
      break;
    }
  }
  Ok(hits)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn normalizes_width_case_and_kana() {
    assert_eq!(normalize("ｶﾀｶﾅ"), normalize("カタカナ"));
    assert_eq!(normalize("ＡＢＣ"), normalize("abc"));
    assert_eq!(normalize("りんご"), normalize("リンゴ"));
  }

  #[test]
  fn cjk_query_uses_bigrams_with_a_single_character_fallback() {
    let analyze = |text, for_query| {
      bigrams(normalize(text), for_query)
        .tokens
        .into_iter()
        .map(|token| token.text)
        .collect::<Vec<_>>()
    };
    assert_eq!(analyze("東京都", true), ["東京", "京都"]);
    assert_eq!(analyze("京", true), ["京"]);
    assert_eq!(analyze("東京都", false), ["東", "東京", "京", "京都", "都"]);
  }
}
