//! Recent topics (add-ons D): the words that stand out in the posts of a range against the whole
//! index.
//!
//! A `sampler` takes the [`SAMPLE`] best-scoring documents of the range, scored by a seeded
//! `random_score` on `seq`: a random sample spread over the whole range, so 1h, 6h, 24h and 7d
//! each show their own range. (The newest posts, an `exp` decay, gave the same sample for every
//! range on a busy index; a constant score takes the lowest doc ids, the oldest segment's posts.)
//! The seed changes every [`SEED_WINDOW`] seconds, the serve cache of an answer, so an answer is
//! stable while cached. The cost is mostly reading the `_source` of scattered posts: it grows with
//! the range and with the size of the sample. A
//! `significant_text` aggregation re-analyses their text with the `content` analyzer (Sudachi).
//! `content` is not in `_source`, so the text is read from `event.content` (`source_fields`).
//! Background frequencies come from the indexed `content` of the whole index. Hard limits: a
//! sample of [`SAMPLE`] posts, at most [`MAX_TOPICS`] words, an OpenSearch `timeout`. No mapping or
//! index change: `significant_text` needs neither doc values nor fielddata.

use serde_json::{Value, json};

/// Posts sampled at random over the range (the docs suggest 100 to 200 for `significant_text`).
pub const SAMPLE: usize = 200;
/// The most words of one answer.
pub const MAX_TOPICS: usize = 20;
/// Words asked of OpenSearch per word answered: [`keep`] drops function words and URL parts.
const OVERFETCH: usize = 3;
/// Sampled posts a word must be in. Also the per-shard minimum: with the default (in effect 1) a
/// shard sends its `shard_size` best-scoring words, and on a real index those are all words of a
/// single post (seen once in the index, so the most significant), which the final `min_doc_count`
/// then drops: every answer would be empty, while a synthetic bench index has too few such words
/// to show it. Exact on the one-shard event index; with more shards a word in 2 + 2 posts of two
/// shards would be dropped (and the sampler takes [`SAMPLE`] per shard).
pub const MIN_DOC_COUNT: u64 = 3;
/// Seconds one random seed lasts. The serve cache (60 s) already keeps an answer stable; the window
/// makes the body reproducible within it and gives serve instances the same sample.
pub const SEED_WINDOW: u64 = 60;
/// The kinds sampled: short text posts (long-form articles would make the re-analysis heavy).
pub const TOPIC_KINDS: [u16; 3] = [1, 42, 1111];

/// One word of the answer.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Topic {
  pub text: String,
  /// Sampled posts holding it.
  pub count: u64,
  /// Posts of the whole index holding it.
  pub background: u64,
}

/// The `_search` body of the topics of the posts with `created_at >= since`, not expired at
/// `now`, up to the published position `max_origin_seq`, not by the authors of `bots` (a
/// templated bot can supply many of the posts with a word; the background keeps them).
pub fn topics_body(
  now: u64,
  since: u64,
  max_origin_seq: u64,
  timeout_ms: u64,
  bots: &crate::PubkeySet,
) -> Value {
  let long = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
  let mut must_not = vec![json!({"range": {"expiration": {"lte": long(now)}}})];
  if !bots.is_empty() {
    must_not.push(bots.query());
  }
  json!({
    "query": {"function_score": {
      "query": {"bool": {
        "filter": [
          {"range": {"created_at": {"gte": long(since)}}},
          {"range": {"origin_seq": {"lte": long(max_origin_seq)}}},
          {"terms": {"kind": TOPIC_KINDS}}
        ],
        "must_not": must_not
      }},
      // a random sample over the range, the same within a seed window
      "functions": [{"random_score": {"seed": now / SEED_WINDOW, "field": "seq"}}],
      "boost_mode": "replace"
    }},
    "size": 0,
    "track_total_hits": false,
    "timeout": format!("{timeout_ms}ms"),
    "aggs": {"sample": {
      "sampler": {"shard_size": SAMPLE},
      "aggs": {"words": {"significant_text": {
        "field": "content",
        "source_fields": ["event.content"],
        "filter_duplicate_text": true,
        "min_doc_count": MIN_DOC_COUNT,
        "shard_min_doc_count": MIN_DOC_COUNT,
        "size": MAX_TOPICS * OVERFETCH
      }}}
    }}
  })
}

/// The words of a [`topics_body`] response worth showing, most significant first, at most
/// [`MAX_TOPICS`]; the number of posts sampled.
pub fn decode(response: &Value) -> Option<(Vec<Topic>, u64)> {
  let sample = response.pointer("/aggregations/sample")?;
  let sampled = sample.get("doc_count")?.as_u64()?;
  let topics = sample
    .pointer("/words/buckets")?
    .as_array()?
    .iter()
    .map(|bucket| {
      Some(Topic {
        text: bucket.get("key")?.as_str()?.to_owned(),
        count: bucket.get("doc_count")?.as_u64()?,
        background: bucket.get("bg_count")?.as_u64()?,
      })
    })
    .collect::<Option<Vec<_>>>()?
    .into_iter()
    .filter(|topic| keep(&topic.text))
    .take(MAX_TOPICS)
    .collect();
  Some((topics, sampled))
}

/// Parts of URLs and file names: they stand out wherever links do.
const URL_PARTS: [&str; 14] = [
  "http", "https", "www", "com", "net", "org", "jp", "html", "png", "jpg", "jpeg", "gif", "webp",
  "mp4",
];

/// The longest word shown (longer ones are ids, URLs and the like).
pub const MAX_TOPIC_CHARS: usize = 32;
/// NIP-19 prefixes: a quoted or mentioned post or profile repeated in the sample is no topic.
const BECH32_PREFIXES: [&str; 6] = ["npub1", "nsec1", "note1", "nevent1", "nprofile1", "naddr1"];

/// Whether a word is a key or an id: a NIP-19 string or a long hex string.
pub(crate) fn is_id(word: &str) -> bool {
  BECH32_PREFIXES
    .iter()
    .any(|prefix| word.starts_with(prefix))
    || (word.len() >= 16 && word.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Whether a word is worth showing: one character only if it is a kanji (`雪`), not kana-only of
/// up to three (particles and endings), not digits or symbols only, not a part of a URL, at most
/// [`MAX_TOPIC_CHARS`], not a NIP-19 string or a long hex string.
pub fn keep(word: &str) -> bool {
  let chars: Vec<char> = word.chars().collect();
  if chars.len() > MAX_TOPIC_CHARS || is_id(word) {
    return false;
  }
  let hiragana = |c: &char| matches!(c, 'ぁ'..='ゟ' | 'ー');
  let kanji = |c: &char| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}');
  (chars.len() > 1 || chars.iter().all(kanji))
    && !(chars.len() <= 3 && chars.iter().all(hiragana))
    && chars.iter().any(|c| c.is_alphabetic())
    && !URL_PARTS.contains(&word)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn body_samples_the_range_at_random_with_limits() {
    let body = topics_body(1_000, 900, 77, 2_000, &crate::PubkeySet::default());
    assert_eq!(body["timeout"], "2000ms");
    assert_eq!(body["size"], 0);
    assert_eq!(body["aggs"]["sample"]["sampler"]["shard_size"], 200);
    let words = &body["aggs"]["sample"]["aggs"]["words"]["significant_text"];
    assert_eq!(words["field"], "content");
    assert_eq!(words["source_fields"], json!(["event.content"]));
    assert_eq!(words["size"], 60);
    // a shard must not fill its candidates with words of one post only (the answer would be empty)
    assert_eq!(words["min_doc_count"], 3);
    assert_eq!(words["shard_min_doc_count"], 3);
    assert_eq!(
      body["query"]["function_score"]["query"]["bool"]["filter"][1],
      json!({"range": {"origin_seq": {"lte": 77}}})
    );
    // a random sample over the range, not the newest posts nor a constant score
    assert_eq!(
      body["query"]["function_score"]["functions"][0],
      json!({"random_score": {"seed": 16, "field": "seq"}})
    );
    assert_eq!(body["query"]["function_score"]["boost_mode"], "replace");
    // no bot list: only expired posts are left out; with one, its authors too
    let must_not =
      |body: &Value| body["query"]["function_score"]["query"]["bool"]["must_not"].clone();
    assert_eq!(
      must_not(&body),
      json!([{"range": {"expiration": {"lte": 1000}}}])
    );
    let bot = argus_nostr::Pubkey::from_bytes([7; 32]);
    let with = topics_body(1_000, 900, 77, 2_000, &crate::PubkeySet::new([bot]));
    assert_eq!(
      must_not(&with),
      json!([{"range": {"expiration": {"lte": 1000}}}, {"terms": {"pubkey": [bot.to_hex()]}}])
    );
    // the seed holds within a window
    assert_eq!(
      topics_body(1_019, 900, 77, 2_000, &crate::PubkeySet::default())["query"]["function_score"]["functions"],
      body["query"]["function_score"]["functions"]
    );
    assert_ne!(
      topics_body(1_020, 900, 77, 2_000, &crate::PubkeySet::default())["query"]["function_score"]["functions"],
      body["query"]["function_score"]["functions"]
    );
  }

  #[test]
  fn decode_drops_function_words_and_url_parts() {
    let bucket =
      |key: &str, n: u64| json!({"key": key, "doc_count": n, "bg_count": n * 3, "score": 0.1});
    let response = json!({"aggregations": {"sample": {"doc_count": 200, "words": {"buckets": [
      bucket("ザップ", 27), bucket("の", 8), bucket("ありがとう", 19), bucket("https", 9),
      bucket("2026", 5), bucket("猫", 4), bucket("リレー", 6), bucket("です", 7),
      bucket(&format!("nevent1{}", "q".repeat(20)), 9), bucket(&"ab12".repeat(5), 9),
      bucket(&"長".repeat(33), 9), bucket(&"長".repeat(32), 3)
    ]}}}});
    let (topics, sampled) = decode(&response).unwrap();
    assert_eq!(sampled, 200);
    assert_eq!(
      topics.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
      ["ザップ", "ありがとう", "猫", "リレー", &"長".repeat(32)]
    );
    assert_eq!(topics[0].background, 81);
    assert!(decode(&json!({})).is_none());
  }
}
