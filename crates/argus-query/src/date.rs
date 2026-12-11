use std::fmt;

use serde::Serialize;
use time::{Date, Duration, Month, OffsetDateTime, UtcOffset};

const JST_SECONDS: i32 = 9 * 60 * 60;

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RelativeDate {
  Iso { year: u16, month: u8, day: u8 },
  DaysAgo(u16),
  ThisWeek,
  LastWeek,
}

impl RelativeDate {
  pub fn bounds(self, now: u64) -> Option<(i64, i64)> {
    let jst = UtcOffset::from_whole_seconds(JST_SECONDS).ok()?;
    let (first, days) = match self {
      Self::Iso { year, month, day } => (
        Date::from_calendar_date(year.into(), Month::try_from(month).ok()?, day).ok()?,
        1,
      ),
      _ => {
        let current = OffsetDateTime::from_unix_timestamp(i64::try_from(now).ok()?)
          .ok()?
          .checked_to_offset(jst)?
          .date();
        let monday = i64::from(current.weekday().number_days_from_monday());
        let (offset, length) = match self {
          Self::DaysAgo(count) => (i64::from(count), 1),
          Self::ThisWeek => (monday, 7),
          Self::LastWeek => (monday + 7, 7),
          Self::Iso { .. } => unreachable!(),
        };
        (current.checked_sub(Duration::days(offset))?, length)
      }
    };
    let start = first.midnight().assume_offset(jst).unix_timestamp();
    let end = start.checked_add(days * 86_400 - 1)?;
    Some((start, end))
  }
}

impl fmt::Display for RelativeDate {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Iso { year, month, day } => write!(f, "{year:04}-{month:02}-{day:02}"),
      Self::DaysAgo(0) => f.write_str("今日"),
      Self::DaysAgo(1) => f.write_str("昨日"),
      Self::DaysAgo(n) => write!(f, "{n}日前"),
      Self::ThisWeek => f.write_str("今週"),
      Self::LastWeek => f.write_str("先週"),
    }
  }
}

impl std::str::FromStr for RelativeDate {
  type Err = ();

  fn from_str(value: &str) -> Result<Self, ()> {
    match value {
      "今日" => Ok(Self::DaysAgo(0)),
      "昨日" => Ok(Self::DaysAgo(1)),
      "今週" => Ok(Self::ThisWeek),
      "先週" => Ok(Self::LastWeek),
      _ => {
        if let Some(days) = value.strip_suffix("日前") {
          if days.is_empty() || !days.bytes().all(|c| c.is_ascii_digit()) {
            return Err(());
          }
          let n: u16 = days.parse().map_err(|_| ())?;
          return (n <= 3_650).then_some(Self::DaysAgo(n)).ok_or(());
        }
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
        let iso = Self::Iso {
          year: value[..4].parse().map_err(|_| ())?,
          month: value[5..7].parse().map_err(|_| ())?,
          day: value[8..].parse().map_err(|_| ())?,
        };
        iso.bounds(0).ok_or(())?;
        Ok(iso)
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn jst_midnight_monday_and_leap_day_are_inclusive() {
    let today = RelativeDate::DaysAgo(0);
    let sunday = "2024-03-03"
      .parse::<RelativeDate>()
      .unwrap()
      .bounds(0)
      .unwrap();
    let sunday_end = sunday.1 as u64;
    assert_eq!(today.bounds(sunday_end), Some(sunday));
    let monday = today.bounds(sunday_end + 1).unwrap();
    assert_eq!(monday.0 as u64, sunday_end + 1);
    assert_eq!(monday.1 - monday.0, 86_399);
    assert_eq!(
      RelativeDate::ThisWeek.bounds(sunday_end + 1).unwrap().0,
      monday.0
    );
    assert_eq!(
      RelativeDate::LastWeek.bounds(sunday_end + 1).unwrap().1,
      sunday.1
    );
    assert_eq!(
      RelativeDate::DaysAgo(3).bounds(sunday_end),
      "2024-02-29".parse::<RelativeDate>().unwrap().bounds(0)
    );
    assert!(RelativeDate::DaysAgo(0).bounds(u64::MAX).is_none());
    assert!("3650日前".parse::<RelativeDate>().is_ok());
    assert!("3651日前".parse::<RelativeDate>().is_err());
  }
}
