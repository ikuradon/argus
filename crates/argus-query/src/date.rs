use std::fmt;

use serde::{Serialize, Serializer};
use time::{Date, Month, PrimitiveDateTime, Time as ClockTime, UtcOffset};

const JST_SECONDS: i32 = 9 * 60 * 60;
/// The longest relative time (`-3650d`): about ten years.
pub(crate) const MAX_AGO_SECONDS: u64 = 3_650 * 86_400;

/// A `since:` / `until:` value (grammar 5):
/// - `YYYY-MM-DD`: one JST calendar day (since: its first second, until: its last);
/// - `YYYY-MM-DDTHH:MM[:SS]` with `Z` or `±HH:MM`: that instant (ISO 8601 with an offset);
/// - `-N` and a unit `m` (minutes), `h` (hours), `d` (days) or `w` (weeks): N units before the
///   time the query is evaluated. An HTTP search fixes that time on its first page (the cursor
///   keeps it); in a live REQ it moves with the clock, so `until:-1h` delivers a post when it is
///   an hour old.
///
/// The relative words of grammar 2 (`今日`, `N日前`, ...) stay a client's to resolve.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Time {
  Day(Day),
  At(Instant),
  Ago(Ago),
}

/// One JST calendar day, `YYYY-MM-DD`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Day {
  pub year: u16,
  pub month: u8,
  pub day: u8,
}

/// An instant with the offset it was written in (kept for the canonical form).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Instant {
  pub unix: i64,
  pub offset_minutes: i16,
}

/// `-N{m,h,d,w}`, before the evaluation time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ago {
  pub amount: u32,
  pub unit: char,
}

impl Ago {
  pub fn seconds(self) -> u64 {
    let unit = match self.unit {
      'm' => 60,
      'h' => 3_600,
      'd' => 86_400,
      _ => 7 * 86_400,
    };
    u64::from(self.amount) * unit
  }
}

impl Time {
  /// The first and the last second the value covers (unix seconds, inclusive) when the query is
  /// evaluated at `now`: a whole JST day, or one instant.
  pub fn bounds(self, now: u64) -> Option<(i64, i64)> {
    match self {
      Self::Day(day) => day.bounds(),
      Self::At(at) => Some((at.unix, at.unix)),
      Self::Ago(ago) => {
        let at = i64::try_from(now.checked_sub(ago.seconds())?).ok()?;
        Some((at, at))
      }
    }
  }

  /// Whether the value depends on the evaluation time.
  pub fn relative(self) -> bool {
    matches!(self, Self::Ago(_))
  }
}

impl Day {
  /// The first and the last second of the day in JST (unix seconds, inclusive).
  pub fn bounds(self) -> Option<(i64, i64)> {
    let jst = UtcOffset::from_whole_seconds(JST_SECONDS).ok()?;
    let start = self.date()?.midnight().assume_offset(jst).unix_timestamp();
    Some((start, start.checked_add(86_399)?))
  }

  fn date(self) -> Option<Date> {
    Date::from_calendar_date(
      self.year.into(),
      Month::try_from(self.month).ok()?,
      self.day,
    )
    .ok()
  }
}

/// The AST: a day keeps the grammar-2 shape `{"type":"iso","value":{"year":…,"month":…,"day":…}}`;
/// an instant is `{"type":"instant","value":"2026-12-20T10:00:00+09:00"}` and a relative time
/// `{"type":"relative","value":"-7d"}` (their canonical text).
impl Serialize for Time {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    #[serde(tag = "type", content = "value", rename_all = "snake_case")]
    enum Wire {
      Iso { year: u16, month: u8, day: u8 },
      Instant(String),
      Relative(String),
    }
    match self {
      Self::Day(day) => Wire::Iso {
        year: day.year,
        month: day.month,
        day: day.day,
      },
      Self::At(_) => Wire::Instant(self.to_string()),
      Self::Ago(_) => Wire::Relative(self.to_string()),
    }
    .serialize(serializer)
  }
}

impl Serialize for Day {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    Time::Day(*self).serialize(serializer)
  }
}

impl fmt::Display for Day {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
  }
}

impl fmt::Display for Time {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Day(day) => day.fmt(f),
      Self::Ago(ago) => write!(f, "-{}{}", ago.amount, ago.unit),
      Self::At(at) => {
        let offset = i32::from(at.offset_minutes) * 60;
        let local = UtcOffset::from_whole_seconds(offset)
          .ok()
          .and_then(|offset| {
            Some(
              time::OffsetDateTime::from_unix_timestamp(at.unix)
                .ok()?
                .to_offset(offset),
            )
          })
          .ok_or(fmt::Error)?;
        write!(
          f,
          "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
          local.year(),
          u8::from(local.month()),
          local.day(),
          local.hour(),
          local.minute(),
          local.second()
        )?;
        if at.offset_minutes == 0 {
          f.write_str("Z")
        } else {
          let sign = if at.offset_minutes < 0 { '-' } else { '+' };
          let minutes = at.offset_minutes.unsigned_abs();
          write!(f, "{sign}{:02}:{:02}", minutes / 60, minutes % 60)
        }
      }
    }
  }
}

fn digits(value: &str, len: usize) -> Option<u32> {
  (value.len() == len && value.bytes().all(|c| c.is_ascii_digit()))
    .then(|| value.parse().ok())
    .flatten()
}

impl std::str::FromStr for Day {
  type Err = ();

  fn from_str(value: &str) -> Result<Self, ()> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
      return Err(());
    }
    let day = Self {
      year: digits(&value[..4], 4)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?,
      month: digits(&value[5..7], 2)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?,
      day: digits(&value[8..], 2)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?,
    };
    day.bounds().ok_or(())?;
    Ok(day)
  }
}

impl std::str::FromStr for Time {
  type Err = ();

  fn from_str(value: &str) -> Result<Self, ()> {
    if let Some(rest) = value.strip_prefix('-') {
      let unit = rest.chars().last().ok_or(())?;
      let amount = &rest[..rest.len() - unit.len_utf8()];
      if !matches!(unit, 'm' | 'h' | 'd' | 'w')
        || amount.is_empty()
        || amount.len() > 7
        || amount.starts_with('0')
        || !amount.bytes().all(|c| c.is_ascii_digit())
      {
        return Err(());
      }
      let ago = Ago {
        amount: amount.parse().map_err(|_| ())?,
        unit,
      };
      if ago.seconds() > MAX_AGO_SECONDS {
        return Err(());
      }
      return Ok(Self::Ago(ago));
    }
    let Some((date, clock)) = value.split_once('T') else {
      return value.parse().map(Self::Day);
    };
    let day: Day = date.parse()?;
    let (clock, offset) = if let Some(clock) = clock.strip_suffix('Z') {
      (clock, 0)
    } else {
      let at = clock.rfind(['+', '-']).ok_or(())?;
      let (clock, offset) = clock.split_at(at);
      let sign = if offset.starts_with('-') { -1 } else { 1 };
      let (hours, minutes) = offset[1..].split_once(':').ok_or(())?;
      let (hours, minutes) = (digits(hours, 2).ok_or(())?, digits(minutes, 2).ok_or(())?);
      if hours > 23 || minutes > 59 {
        return Err(());
      }
      (
        clock,
        sign * i32::try_from(hours * 60 + minutes).map_err(|_| ())?,
      )
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hour, minute, second) = match parts.as_slice() {
      [h, m] => (digits(h, 2), digits(m, 2), Some(0)),
      [h, m, s] => (digits(h, 2), digits(m, 2), digits(s, 2)),
      _ => return Err(()),
    };
    let clock = ClockTime::from_hms(
      hour.ok_or(())?.try_into().map_err(|_| ())?,
      minute.ok_or(())?.try_into().map_err(|_| ())?,
      second.ok_or(())?.try_into().map_err(|_| ())?,
    )
    .map_err(|_| ())?;
    let offset_minutes = i16::try_from(offset).map_err(|_| ())?;
    let unix = PrimitiveDateTime::new(day.date().ok_or(())?, clock)
      .assume_offset(UtcOffset::from_whole_seconds(offset * 60).map_err(|_| ())?)
      .unix_timestamp();
    // the UTC instant must be a date too (9999-12-31T23:00-05:00 is year 10000 in UTC), so
    // that the canonical form can always be written
    time::OffsetDateTime::from_unix_timestamp(unix).map_err(|_| ())?;
    Ok(Self::At(Instant {
      unix,
      offset_minutes,
    }))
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

  #[test]
  fn instants_and_relative_times() {
    let at: Time = "2026-12-20T10:00+09:00".parse().unwrap();
    // 2026-12-20 01:00 UTC
    assert_eq!(at.bounds(0), Some((1_797_728_400, 1_797_728_400)));
    assert_eq!(at.to_string(), "2026-12-20T10:00:00+09:00");
    let utc: Time = "2026-12-20T01:00:00Z".parse().unwrap();
    assert_eq!(utc.bounds(0), at.bounds(0));
    assert_eq!(utc.to_string(), "2026-12-20T01:00:00Z");
    let west: Time = "2026-12-19T20:00:00-05:00".parse().unwrap();
    assert_eq!(west.bounds(0), at.bounds(0));
    assert_eq!(west.to_string(), "2026-12-19T20:00:00-05:00");
    assert_eq!(
      serde_json::to_value(at).unwrap(),
      serde_json::json!({"type": "instant", "value": "2026-12-20T10:00:00+09:00"})
    );
    for bad in [
      "2026-12-20T10:00",
      "2026-12-20T24:00Z",
      "2026-12-20T10:60Z",
      "2026-12-20T10:00:61Z",
      "2026-12-20T10Z",
      "2026-12-20T10:00+9:00",
      "2026-12-20T10:00+24:00",
      "2026-02-30T10:00Z",
      "2026-12-20t10:00Z",
      "2026-12-20 10:00Z",
    ] {
      assert!(bad.parse::<Time>().is_err(), "{bad}");
    }
    let week: Time = "-2w".parse().unwrap();
    assert_eq!(week.bounds(2_000_000), Some((790_400, 790_400)));
    assert_eq!(week.to_string(), "-2w");
    assert!(week.relative());
    assert_eq!(
      "-30m".parse::<Time>().unwrap().bounds(3_600),
      Some((1_800, 1_800))
    );
    assert_eq!("-3h".parse::<Time>().unwrap().bounds(3_600), None);
    assert_eq!("-3650d".parse::<Time>().unwrap().to_string(), "-3650d");
    assert_eq!(
      serde_json::to_value("-7d".parse::<Time>().unwrap()).unwrap(),
      serde_json::json!({"type": "relative", "value": "-7d"})
    );
    for bad in [
      "-0d", "-07d", "-3651d", "-1y", "-d", "-1.5h", "now-1h", "-1H", "+1d", "-٣d",
    ] {
      assert!(bad.parse::<Time>().is_err(), "{bad}");
    }
    assert!(matches!("2026-12-20".parse::<Time>(), Ok(Time::Day(_))));
    // the UTC instant must stay within the years 0000-9999 as well
    for bad in ["9999-12-31T23:00-05:00", "9999-12-31T23:59-23:59"] {
      assert!(bad.parse::<Time>().is_err(), "{bad}");
    }
    for edge in [
      "9999-12-31T23:59:59Z",
      "9999-12-31T23:59+09:00",
      "0000-01-01T00:00+09:00",
    ] {
      let time: Time = edge.parse().unwrap();
      assert_eq!(time.to_string().parse::<Time>(), Ok(time), "{edge}");
    }
  }
}
