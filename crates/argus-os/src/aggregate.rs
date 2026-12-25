//! Counts of a query for the WebUI: posts over time (hour or JST-day buckets) and posts by kind,
//! with hard limits so that it stays a light query: a bounded range ([`Bucket::max_span`], at most
//! [`MAX_BUCKETS`] + 1 buckets when the range does not start on a bucket), at most [`MAX_KINDS`]
//! kinds, `size: 0` and an OpenSearch `timeout` (a timed-out answer is [`crate::Error::Incomplete`],
//! never partial counts).
//!
//! `created_at` and `kind` are numeric fields with doc values (mapping 1 onwards): no index change.

use serde_json::{Value, json};

use crate::Translation;

/// The most kinds returned (the rest is summed as `other`).
pub const MAX_KINDS: usize = 20;
/// The most whole time buckets of one answer (one more when the range starts inside a bucket).
pub const MAX_BUCKETS: i64 = 400;
/// JST midnight is 15:00 UTC: day buckets start there.
const JST_DAY_OFFSET: i64 = 15 * 3_600;

/// The width of a time bucket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bucket {
  Hour,
  /// A JST calendar day.
  Day,
}

impl Bucket {
  pub fn seconds(self) -> i64 {
    match self {
      Self::Hour => 3_600,
      Self::Day => 86_400,
    }
  }

  /// The longest range (seconds) of one answer: 14 days of hours, 400 days of days.
  pub fn max_span(self) -> i64 {
    match self {
      Self::Hour => 14 * 86_400,
      Self::Day => MAX_BUCKETS * 86_400,
    }
  }

  pub fn as_str(self) -> &'static str {
    match self {
      Self::Hour => "hour",
      Self::Day => "day",
    }
  }

  fn offset(self) -> i64 {
    match self {
      Self::Hour => 0,
      Self::Day => JST_DAY_OFFSET,
    }
  }

  /// The start of the bucket holding `at`.
  pub fn start(self, at: i64) -> i64 {
    let (width, offset) = (self.seconds(), self.offset());
    (at - offset).div_euclid(width) * width + offset
  }
}

/// The counts of one aggregation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Aggregation {
  /// (bucket start, posts), every bucket of the range in order, empty ones included.
  pub times: Vec<(i64, u64)>,
  /// (kind, posts), most posts first, at most [`MAX_KINDS`].
  pub kinds: Vec<(u16, u64)>,
  /// Posts of the kinds beyond [`MAX_KINDS`].
  pub other_kinds: u64,
}

/// The `_search` body of the counts of `translation` with `created_at` in `[since, until]`
/// (inclusive unix seconds; the caller checks the range against [`Bucket::max_span`]).
pub fn aggregate_body(
  translation: &Translation,
  since: i64,
  until: i64,
  bucket: Bucket,
  timeout_ms: u64,
) -> Value {
  json!({
    "query": {"bool": {
      "filter": [
        translation.query,
        {"range": {"created_at": {"gte": since, "lte": until}}}
      ]
    }},
    "size": 0,
    "track_total_hits": false,
    "timeout": format!("{timeout_ms}ms"),
    "aggs": {
      "times": {"histogram": {
        "field": "created_at",
        "interval": bucket.seconds(),
        "offset": bucket.offset(),
        "min_doc_count": 0,
        "extended_bounds": {"min": since, "max": until}
      }},
      "kinds": {"terms": {"field": "kind", "size": MAX_KINDS}}
    }
  })
}

/// The counts in an aggregation response (`aggregations` of [`aggregate_body`]).
pub fn decode(response: &Value) -> Option<Aggregation> {
  let aggregations = response.get("aggregations")?;
  let number = |value: &Value| {
    value
      .as_f64()
      .filter(|n| n.fract() == 0.0)
      .map(|n| n as i64)
  };
  let times = aggregations
    .pointer("/times/buckets")?
    .as_array()?
    .iter()
    .map(|bucket| {
      Some((
        number(bucket.get("key")?)?,
        bucket.get("doc_count")?.as_u64()?,
      ))
    })
    .collect::<Option<Vec<_>>>()?;
  let kinds = aggregations.get("kinds")?;
  Some(Aggregation {
    times,
    kinds: kinds
      .get("buckets")?
      .as_array()?
      .iter()
      .map(|bucket| {
        Some((
          u16::try_from(bucket.get("key")?.as_u64()?).ok()?,
          bucket.get("doc_count")?.as_u64()?,
        ))
      })
      .collect::<Option<Vec<_>>>()?,
    other_kinds: kinds.get("sum_other_doc_count")?.as_u64()?,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn buckets_start_on_hours_and_jst_days() {
    // 2026-01-01T00:00:00+09:00
    let midnight = 1_767_193_200;
    assert_eq!(Bucket::Day.start(midnight), midnight);
    assert_eq!(Bucket::Day.start(midnight + 86_399), midnight);
    assert_eq!(Bucket::Day.start(midnight - 1), midnight - 86_400);
    assert_eq!(Bucket::Hour.start(midnight + 3_601), midnight + 3_600);
    assert_eq!(Bucket::Day.max_span() / Bucket::Day.seconds(), MAX_BUCKETS);
    assert!(Bucket::Hour.max_span() / Bucket::Hour.seconds() <= MAX_BUCKETS);
  }

  #[test]
  fn decodes_counts() {
    let response = json!({"aggregations": {
      "times": {"buckets": [{"key": 3600.0, "doc_count": 2}, {"key": 7200.0, "doc_count": 0}]},
      "kinds": {"sum_other_doc_count": 1, "buckets": [{"key": 1, "doc_count": 2}]}
    }});
    assert_eq!(
      decode(&response),
      Some(Aggregation {
        times: vec![(3_600, 2), (7_200, 0)],
        kinds: vec![(1, 2)],
        other_kinds: 1,
      })
    );
    assert_eq!(decode(&json!({})), None);
  }
}
