//! The public statistics (`GET /api/stats` of serve): one `_search` with `size: 0` per fixed
//! period, never for a visitor's query.
//!
//! The privacy rule: a client, language or hashtag is named only when at least [`MIN_AUTHORS`]
//! different authors who are not bots used it in the period. OpenSearch counts them per row
//! (`cardinality` on `pubkey`); [`decode`] compares and forgets: a [`Count`] has no field for the
//! number of authors, so it can reach no answer, log or metric. Nothing is keyed by author.
//!
//! Every field has doc values or is indexed since mapping 7: no index change.

use serde::Serialize;
use serde_json::{Value, json};

use crate::PubkeySet;

/// What counts as a post: the kinds a search shows, without profiles and feeds.
pub const STATS_KINDS: [u16; 5] = [1, 20, 42, 1111, 30023];
/// The fewest different authors, bots not counted, behind a row with a name.
pub const MIN_AUTHORS: u64 = 11;
/// The most rows with a name in each list; the other clients and languages are summed.
pub const MAX_ROWS: usize = 20;
/// Rows read per list: enough that rows under [`MIN_AUTHORS`] do not hide those above.
const LANGUAGES_READ: usize = 40;
const CLIENTS_READ: usize = 100;
const HASHTAGS_READ: usize = 300;
/// OpenSearch gives a count up after this (then it is [`crate::Error::Incomplete`]).
const TIMEOUT: &str = "10s";
/// OpenSearch cancels what is left of a count after this.
pub(crate) const CANCEL_AFTER: &str = "12s";

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;

/// A fixed period.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Period {
  Day,
  Week,
  Month,
  Year,
}

impl Period {
  pub const ALL: [Self; 4] = [Self::Day, Self::Week, Self::Month, Self::Year];

  pub fn name(self) -> &'static str {
    match self {
      Self::Day => "24h",
      Self::Week => "7d",
      Self::Month => "30d",
      Self::Year => "1y",
    }
  }

  /// The unit of a bar.
  pub fn bucket(self) -> &'static str {
    match self {
      Self::Day | Self::Week => "hour",
      Self::Month => "day",
      Self::Year => "week",
    }
  }

  /// Seconds of a bar, and where one starts: hours, JST days, or weeks from Monday 0:00 JST.
  fn bars(self) -> (i64, i64) {
    match self {
      Self::Day | Self::Week => (HOUR, 0),
      Self::Month => (DAY, 15 * HOUR),
      Self::Year => (7 * DAY, 3 * DAY + 15 * HOUR),
    }
  }

  /// The start of the first bar at `now`: every bar is whole but the last.
  pub fn since(self, now: u64) -> i64 {
    let (width, offset) = self.bars();
    let whole = match self {
      Self::Day => 24,
      Self::Week => 7 * 24,
      Self::Month => 30,
      Self::Year => 52,
    };
    (long(now) - offset).div_euclid(width) * width + offset - whole * width
  }

  /// Whether hashtags are counted. Not for 24 hours: hardly one of them has [`MIN_AUTHORS`].
  pub fn hashtags(self) -> bool {
    self != Self::Day
  }
}

/// Hashtags and clients that are never shown. `Debug` shows nothing of them.
#[derive(Clone, Default)]
pub struct Hidden(Vec<String>);

impl std::fmt::Debug for Hidden {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Hidden([redacted])")
  }
}

impl Hidden {
  /// The words of `text`, separated by commas or line breaks (a client's name can have spaces),
  /// as the index writes hashtags and clients. A leading `#` is dropped, and a full-width comma is
  /// a comma inside a word.
  pub fn parse(text: &str) -> Self {
    let mut words: Vec<_> = text
      .split([',', '\n'])
      .filter_map(argus_text::fold_key)
      .filter_map(|word| argus_text::fold_key(word.trim_start_matches('#')))
      .collect();
    words.sort_unstable();
    words.dedup();
    Self(words)
  }
}

/// Posts by name, most posts first.
pub type Rows = Vec<(String, u64)>;

/// A list whose small rows are summed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Named {
  pub top: Rows,
  /// Posts of everything not in `top`.
  pub other: u64,
  /// Posts that have no value.
  pub none: u64,
}

/// Posts by what is attached (one with an image and a video counts in both).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Media {
  pub image: u64,
  pub video: u64,
  pub none: u64,
}

/// The numbers of one period, as serve answers them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Count {
  pub range: &'static str,
  /// When it was counted; the last bar ends here.
  pub at: u64,
  pub bucket: &'static str,
  pub total: u64,
  /// (bar start, posts), every bar in order.
  pub times: Vec<(i64, u64)>,
  pub kinds: Vec<(u16, u64)>,
  pub languages: Named,
  pub clients: Named,
  /// Posts of bots not counted; absent where [`Period::hashtags`] is false.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub hashtags: Option<Rows>,
  pub media: Media,
  /// Posts by authors whose profile says bot.
  pub bots: u64,
}

fn long(value: u64) -> i64 {
  i64::try_from(value).unwrap_or(i64::MAX)
}

/// The `_search` body of `period` at `now`, with the authors of `bots` and without the names of
/// `hidden`: they are excluded inside the query, so each frees its place.
pub fn stats_body(period: Period, now: u64, bots: &PubkeySet, hidden: &Hidden) -> Value {
  let bots = bots.query();
  let people = json!({"cardinality": {"field": "pubkey", "precision_threshold": 100}});
  let terms = |field: &str, size: usize, exclude: &[String]| {
    let mut terms = json!({"field": field, "size": size});
    if !exclude.is_empty() {
      terms["exclude"] = json!(exclude);
    }
    terms
  };
  let not_bots = json!({"bool": {"must_not": [bots]}});
  let named = |terms: Value| json!({"terms": terms, "aggs": {"people": {"filter": not_bots, "aggs": {"n": people}}}});
  let (width, offset) = period.bars();
  let since = period.since(now);
  let mut aggs = json!({
    "times": {"histogram": {
      "field": "created_at",
      "interval": width,
      "offset": offset,
      "min_doc_count": 0,
      "extended_bounds": {"min": since, "max": long(now)}
    }},
    "kind": {"terms": {"field": "kind", "size": STATS_KINDS.len()}},
    "lang": named(terms("lang", LANGUAGES_READ, &[])),
    "client": named(terms("client", CLIENTS_READ, &hidden.0)),
    "no_lang": {"missing": {"field": "lang"}},
    "no_client": {"missing": {"field": "client"}},
    "media": {"filters": {"filters": {
      "image": {"term": {"has": "image"}},
      "video": {"term": {"has": "video"}},
      "none": {"bool": {"must_not": [{"terms": {"has": ["image", "video"]}}]}}
    }}},
    "bots": {"filter": bots}
  });
  if period.hashtags() {
    // the posts of bots are out already
    aggs["tags"] = json!({"filter": not_bots, "aggs": {"hashtag": {
      "terms": terms("hashtag", HASHTAGS_READ, &hidden.0),
      "aggs": {"people": {"filter": {"match_all": {}}, "aggs": {"n": people}}}
    }}});
  }
  json!({
    "query": {"bool": {
      "filter": [
        {"range": {"created_at": {"gte": since, "lte": long(now)}}},
        {"terms": {"kind": STATS_KINDS}}
      ],
      "must_not": [{"range": {"expiration": {"lte": long(now)}}}]
    }},
    "size": 0,
    "track_total_hits": true,
    "timeout": TIMEOUT,
    "aggs": aggs
  })
}

/// The numbers in the response to [`stats_body`] of `period` at `now`; None when it has not the
/// expected shape.
pub fn decode(response: &Value, period: Period, now: u64) -> Option<Count> {
  let aggregations = response.get("aggregations")?;
  let posts = |path: &str| aggregations.pointer(path)?.as_u64();
  let total = response.pointer("/hits/total/value")?.as_u64()?;
  let named = |rows: &str, none: &str| {
    let top = rows_shown(aggregations.pointer(rows)?)?;
    let none = posts(none)?;
    let shown: u64 = top.iter().map(|(_, posts)| posts).sum();
    Some(Named {
      // a post with two clients is in two rows
      other: total.saturating_sub(shown).saturating_sub(none),
      top,
      none,
    })
  };
  Some(Count {
    range: period.name(),
    at: now,
    bucket: period.bucket(),
    total,
    times: buckets(aggregations.pointer("/times/buckets")?, |key| {
      key.as_f64().map(|key| key as i64)
    })?,
    kinds: buckets(aggregations.pointer("/kind/buckets")?, |key| {
      u16::try_from(key.as_u64()?).ok()
    })?,
    languages: named("/lang/buckets", "/no_lang/doc_count")?,
    clients: named("/client/buckets", "/no_client/doc_count")?,
    hashtags: if period.hashtags() {
      Some(rows_shown(aggregations.pointer("/tags/hashtag/buckets")?)?)
    } else {
      None
    },
    media: Media {
      image: posts("/media/buckets/image/doc_count")?,
      video: posts("/media/buckets/video/doc_count")?,
      none: posts("/media/buckets/none/doc_count")?,
    },
    bots: posts("/bots/doc_count")?,
  })
}

fn buckets<K>(buckets: &Value, key: impl Fn(&Value) -> Option<K>) -> Option<Vec<(K, u64)>> {
  buckets
    .as_array()?
    .iter()
    .map(|bucket| Some((key(bucket.get("key")?)?, bucket.get("doc_count")?.as_u64()?)))
    .collect()
}

/// Whether a name may be shown at all: no word of it is a key or an id (also in `nostr:npub1…`),
/// and it does not start with `#`. Some clients write the `#` into the tag, and `#word` would be a
/// second row beside `word`, one that hiding `word` does not reach. A name with a control character
/// (a line break) is nothing anybody typed as a tag, and would break the line it is written in.
fn may_be_named(name: &str) -> bool {
  !name.starts_with('#')
    && !name.chars().any(char::is_control)
    && !name
      .split(|c: char| !c.is_alphanumeric())
      .any(crate::topics::is_id)
}

/// The first [`MAX_ROWS`] rows that may be named: enough authors and [`may_be_named`].
fn rows_shown(buckets: &Value) -> Option<Rows> {
  let mut rows = Rows::new();
  for bucket in buckets.as_array()? {
    let name = bucket.get("key")?.as_str()?;
    let people = bucket.pointer("/people/n/value")?.as_u64()?;
    if people >= MIN_AUTHORS && may_be_named(name) && rows.len() < MAX_ROWS {
      rows.push((name.to_owned(), bucket.get("doc_count")?.as_u64()?));
    }
  }
  Some(rows)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 2026-12-27T14:40:00+09:00, a Sunday.
  const NOW: u64 = 1_798_350_000;

  fn row(name: &str, posts: u64, people: u64) -> Value {
    json!({"key": name, "doc_count": posts, "people": {"doc_count": posts, "n": {"value": people}}})
  }

  fn response(lang: &[Value], client: &[Value], hashtag: &[Value]) -> Value {
    json!({
      "timed_out": false,
      "hits": {"total": {"value": 1_000, "relation": "eq"}},
      "aggregations": {
        "times": {"buckets": [{"key": 3600.0, "doc_count": 1_000}]},
        "kind": {"buckets": [{"key": 1, "doc_count": 1_000}]},
        "lang": {"buckets": lang},
        "client": {"buckets": client},
        "no_lang": {"doc_count": 100},
        "no_client": {"doc_count": 200},
        "media": {"buckets": {
          "image": {"doc_count": 3}, "video": {"doc_count": 2}, "none": {"doc_count": 995}
        }},
        "bots": {"doc_count": 50},
        "tags": {"doc_count": 950, "hashtag": {"buckets": hashtag}}
      }
    })
  }

  #[test]
  fn periods_start_on_a_bar() {
    let bars = |period: Period| {
      let (width, offset) = period.bars();
      let since = period.since(NOW);
      assert_eq!((since - offset).rem_euclid(width), 0);
      (long(NOW) - since).div_euclid(width) + 1
    };
    assert_eq!(Period::ALL.map(bars), [25, 169, 31, 53]);
    // 2026-11-27 0:00 JST, and Monday 2025-12-22 0:00 JST
    assert_eq!(Period::Month.since(NOW), 1_795_705_200);
    assert_eq!(Period::Year.since(NOW), 1_766_329_200);
  }

  /// The privacy rule: a row with 10 authors is folded, one with 11 is shown.
  #[test]
  fn a_row_with_10_authors_is_folded_and_one_with_11_is_shown() {
    let rows = [row("a", 300, 11), row("b", 200, 10)];
    let count = decode(&response(&rows, &rows, &rows), Period::Week, NOW).unwrap();
    let shown = vec![("a".to_owned(), 300)];
    let named = |none, other| Named {
      top: shown.clone(),
      other,
      none,
    };
    assert_eq!(count.languages, named(100, 600));
    assert_eq!(count.clients, named(200, 500));
    // a hashtag under the line is left out
    assert_eq!(count.hashtags, Some(shown.clone()));
  }

  #[test]
  fn at_most_20_rows_are_named_and_never_a_key_or_an_id() {
    let mut rows = vec![
      row(&format!("npub1{}", "q".repeat(58)), 30, 50),
      row(&"ab12".repeat(16), 30, 50),
      row(&format!("nostr:npub1{}", "q".repeat(58)), 30, 50),
      row(&format!("@{}", "ab12".repeat(16)), 30, 50),
    ];
    rows.extend((0..25).map(|n| row(&format!("row{n}"), 10, 50)));
    let count = decode(&response(&rows, &rows, &rows), Period::Year, NOW).unwrap();
    for top in [
      &count.languages.top,
      &count.clients.top,
      count.hashtags.as_ref().unwrap(),
    ] {
      assert_eq!(top.len(), MAX_ROWS);
      assert_eq!(top[0].0, "row0");
    }
    assert_eq!(count.clients.other, 1_000 - 200 - 200);
  }

  /// `["t", "#word"]` is in the index as `#word`: hiding `word` must be enough.
  #[test]
  fn a_name_written_with_its_hash_sign_is_never_shown() {
    let rows = [row("#word", 30, 50), row("##word", 30, 50)];
    let count = decode(&response(&rows, &rows, &rows), Period::Week, NOW).unwrap();
    assert_eq!(count.hashtags, Some(Vec::new()));
    assert_eq!((count.clients.top.len(), count.clients.other), (0, 800));
  }

  #[test]
  fn a_name_with_a_line_break_or_another_control_character_is_never_shown() {
    let rows = [
      row("two\nlines", 30, 50),
      row("\u{1b}[31mred", 30, 50),
      row("nul\0", 30, 50),
      row("two words", 30, 50),
    ];
    let count = decode(&response(&rows, &rows, &rows), Period::Week, NOW).unwrap();
    assert_eq!(count.hashtags, Some(vec![("two words".to_owned(), 30)]));
    assert_eq!(count.clients.top, [("two words".to_owned(), 30)]);
    assert_eq!(count.clients.other, 1_000 - 200 - 30);
  }

  #[test]
  fn a_list_can_be_empty() {
    let count = decode(&response(&[], &[], &[]), Period::Week, NOW).unwrap();
    assert_eq!(count.hashtags, Some(Vec::new()));
    assert_eq!(count.languages.other, 900);
  }

  /// The answer has exactly these fields: none for the number of authors.
  #[test]
  fn the_number_of_authors_is_in_no_field() {
    let rows = [row("a", 300, 77)];
    let count = decode(&response(&rows, &rows, &rows), Period::Week, NOW).unwrap();
    let answer = serde_json::to_value(&count).unwrap();
    assert_eq!(
      answer,
      json!({
        "range": "7d", "at": NOW, "bucket": "hour", "total": 1_000,
        "times": [[3600, 1_000]], "kinds": [[1, 1_000]],
        "languages": {"top": [["a", 300]], "other": 600, "none": 100},
        "clients": {"top": [["a", 300]], "other": 500, "none": 200},
        "hashtags": [["a", 300]],
        "media": {"image": 3, "video": 2, "none": 995},
        "bots": 50
      })
    );
    assert!(!format!("{count:?}").contains("77"));
  }

  #[test]
  fn the_24_hours_have_no_hashtags() {
    let body = stats_body(Period::Day, NOW, &PubkeySet::default(), &Hidden::default());
    assert!(body["aggs"].get("tags").is_none());
    let mut answer = response(&[], &[], &[]);
    answer["aggregations"]
      .as_object_mut()
      .unwrap()
      .remove("tags");
    let count = decode(&answer, Period::Day, NOW).unwrap();
    let answer = serde_json::to_value(&count).unwrap();
    assert!(answer.get("hashtags").is_none());
  }

  #[test]
  fn the_body_leaves_bots_and_hidden_names_out() {
    let bot = argus_nostr::Pubkey::from_bytes([7; 32]);
    let hidden = Hidden::parse(" #Spam, Ｆｏｏ Client,\nspam,, #");
    let body = stats_body(Period::Week, NOW, &PubkeySet::new([bot]), &hidden);
    let bots = json!({"terms": {"pubkey": [bot.to_hex()]}});
    let not_bots = json!({"bool": {"must_not": [bots]}});
    assert_eq!(body["aggs"]["client"]["aggs"]["people"]["filter"], not_bots);
    assert_eq!(body["aggs"]["lang"]["aggs"]["people"]["filter"], not_bots);
    assert_eq!(body["aggs"]["tags"]["filter"], not_bots);
    let exclude = json!(["foo client", "spam"]);
    assert_eq!(body["aggs"]["client"]["terms"]["exclude"], exclude);
    assert_eq!(
      body.pointer("/aggs/tags/aggs/hashtag/terms/exclude"),
      Some(&exclude)
    );
    // languages have no hidden names, and an empty list is no clause
    assert!(body["aggs"]["lang"]["terms"].get("exclude").is_none());
    let body = stats_body(Period::Week, NOW, &PubkeySet::default(), &Hidden::default());
    assert!(body["aggs"]["client"]["terms"].get("exclude").is_none());
    assert_eq!(body["timeout"], "10s");
  }

  #[test]
  fn a_full_width_comma_is_part_of_a_hidden_name() {
    assert_eq!(Hidden::parse("Foo， Inc., b").0, ["b", "foo, inc."]);
  }

  #[test]
  fn the_hidden_list_is_not_in_debug() {
    let shown = format!("{:?}", Hidden::parse("secretword"));
    assert!(!shown.contains("secretword"), "{shown}");
  }

  #[test]
  fn another_shape_is_no_count() {
    assert_eq!(decode(&json!({}), Period::Day, NOW), None);
    let mut answer = response(&[row("a", 1, 1)], &[], &[]);
    answer["aggregations"]["lang"]["buckets"][0]["people"] = json!({});
    assert_eq!(decode(&answer, Period::Week, NOW), None);
  }
}
