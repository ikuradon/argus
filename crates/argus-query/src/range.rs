use std::{fmt, str::FromStr};

use serde::Serialize;

/// A range of whole numbers (grammar 7): `>=N`, `<=N`, `>N`, `<N`, `N..M` (both included) or `N`.
/// Both ends are included; one of them is always there.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Range {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub min: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub max: Option<u32>,
}

#[derive(Debug)]
pub struct RangeError;

impl FromStr for Range {
  type Err = RangeError;

  fn from_str(value: &str) -> Result<Self, RangeError> {
    // nine digits: every bound fits the integer fields
    let number = |text: &str| {
      (1..=9)
        .contains(&text.len())
        .then_some(text)
        .filter(|text| text.bytes().all(|c| c.is_ascii_digit()))
        .and_then(|text| text.parse::<u32>().ok())
        .ok_or(RangeError)
    };
    let (min, max) = if let Some(n) = value.strip_prefix(">=") {
      (Some(number(n)?), None)
    } else if let Some(n) = value.strip_prefix("<=") {
      (None, Some(number(n)?))
    } else if let Some(n) = value.strip_prefix('>') {
      let above = number(n)? + 1;
      (Some(number(&above.to_string())?), None)
    } else if let Some(n) = value.strip_prefix('<') {
      (None, Some(number(n)?.checked_sub(1).ok_or(RangeError)?))
    } else if let Some((from, to)) = value.split_once("..") {
      let (from, to) = (number(from)?, number(to)?);
      if from > to {
        return Err(RangeError);
      }
      (Some(from), Some(to))
    } else {
      let n = number(value)?;
      (Some(n), Some(n))
    };
    Ok(Self { min, max })
  }
}

impl fmt::Display for Range {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match (self.min, self.max) {
      (Some(min), Some(max)) if min == max => write!(f, "{min}"),
      (Some(min), Some(max)) => write!(f, "{min}..{max}"),
      (Some(min), None) => write!(f, ">={min}"),
      (None, Some(max)) => write!(f, "<={max}"),
      (None, None) => Ok(()),
    }
  }
}
