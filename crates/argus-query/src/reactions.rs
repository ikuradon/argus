use std::{fmt, str::FromStr};

use serde::Serialize;

/// The counts a bound can name: a post is indexed with the largest one its count has reached, so
/// only these compare exactly. The same as `argus_rules::REACTION_STEPS` (a test compares them).
pub const REACTION_STEPS: [u32; 18] = [
  1, 2, 3, 5, 10, 20, 30, 50, 100, 200, 300, 500, 1000, 2000, 3000, 5000, 10_000, 20_000,
];

/// What is counted. Each counts people, once each.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactionCount {
  Likes,
  Reposts,
  Zaps,
  Replies,
}

impl ReactionCount {
  /// The operator key, which is also the index field.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Likes => "likes",
      Self::Reposts => "reposts",
      Self::Zaps => "zaps",
      Self::Replies => "replies",
    }
  }
}

/// `likes:>=10` or `likes:<10`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Reactions {
  pub count: ReactionCount,
  /// `>=`; `<` otherwise.
  pub at_least: bool,
  pub step: u32,
}

impl Reactions {
  pub(crate) fn parse(count: ReactionCount, value: &str) -> Option<Self> {
    let (at_least, number) = match value.strip_prefix(">=") {
      Some(number) => (true, number),
      None => (false, value.strip_prefix('<')?),
    };
    REACTION_STEPS
      .into_iter()
      .find(|step| {
        u32::from_str(number).is_ok_and(|n| n == *step) && !number.starts_with(['0', '+'])
      })
      .map(|step| Self {
        count,
        at_least,
        step,
      })
  }
}

impl fmt::Display for Reactions {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}{}", if self.at_least { ">=" } else { "<" }, self.step)
  }
}
