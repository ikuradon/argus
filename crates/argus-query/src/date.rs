use std::fmt;

use serde::{Serialize, Serializer};
use time::{Date, Month, UtcOffset};

const JST_SECONDS: i32 = 9 * 60 * 60;

/// A `since:` / `until:` value: one JST calendar day, `YYYY-MM-DD`. Grammar 3 has no relative
/// words (`今日`, `N日前`, ...): a client turns them into a day before it sends the query, so the
/// meaning of a query never depends on when it is evaluated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Day {
  pub year: u16,
  pub month: u8,
  pub day: u8,
}

impl Day {
  /// The first and the last second of the day in JST (unix seconds, inclusive).
  pub fn bounds(self) -> Option<(i64, i64)> {
    let jst = UtcOffset::from_whole_seconds(JST_SECONDS).ok()?;
    let date = Date::from_calendar_date(
      self.year.into(),
      Month::try_from(self.month).ok()?,
      self.day,
    )
    .ok()?;
    let start = date.midnight().assume_offset(jst).unix_timestamp();
    Some((start, start.checked_add(86_399)?))
  }
}

/// The AST keeps the grammar-2 shape: `{"type":"iso","value":{"year":…,"month":…,"day":…}}`.
impl Serialize for Day {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    #[serde(tag = "type", content = "value", rename_all = "snake_case")]
    enum Wire {
      Iso { year: u16, month: u8, day: u8 },
    }
    Wire::Iso {
      year: self.year,
      month: self.month,
      day: self.day,
    }
    .serialize(serializer)
  }
}

impl fmt::Display for Day {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
  }
}

impl std::str::FromStr for Day {
  type Err = ();

  fn from_str(value: &str) -> Result<Self, ()> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
      || bytes[4] != b'-'
      || bytes[7] != b'-'
      || !bytes
        .iter()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
      return Err(());
    }
    let day = Self {
      year: value[..4].parse().map_err(|_| ())?,
      month: value[5..7].parse().map_err(|_| ())?,
      day: value[8..].parse().map_err(|_| ())?,
    };
    day.bounds().ok_or(())?;
    Ok(day)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn jst_days_are_inclusive_and_leap_days_exist() {
    let leap = "2024-02-29".parse::<Day>().unwrap().bounds().unwrap();
    // 2024-02-29 00:00 JST = 2024-02-28 15:00 UTC
    assert_eq!(leap.0, 1_709_132_400);
    assert_eq!(leap.1 - leap.0, 86_399);
    let next = "2024-03-01".parse::<Day>().unwrap().bounds().unwrap();
    assert_eq!(next.0, leap.1 + 1);
    assert!("2023-02-29".parse::<Day>().is_err());
    assert!("2024-13-01".parse::<Day>().is_err());
    assert!("2024-1-01".parse::<Day>().is_err());
    for removed in ["今日", "昨日", "3日前", "今週", "先週"] {
      assert!(removed.parse::<Day>().is_err(), "{removed}");
    }
    assert_eq!(
      serde_json::to_value("2024-02-29".parse::<Day>().unwrap()).unwrap(),
      serde_json::json!({"type": "iso", "value": {"year": 2024, "month": 2, "day": 29}})
    );
  }
}
