//! When a live search can still get posts it has not matched before.
//!
//! A relative `since:`/`until:` (grammar 5) moves with the clock while a search is live, so a post
//! can start to match long after it is written. Whether it matches depends on time only through its
//! age: it becomes true only at one of the query's edges, seconds after `created_at`.

use std::collections::BTreeSet;

use argus_nostr::Filter;
use argus_query::{Expr, ExprKind, ParsedQuery, Predicate, Time};

/// A time after every absolute bound a query can have.
const LATE: i128 = 1 << 100;

/// What one filter of a REQ (its query and its NIP-01 `since`/`until`) asks of the clock.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Window {
  /// Ages in seconds at which a post can start to match: `a` for `until:-a`, `a + 1` for
  /// `-since:-a`.
  pub edges: BTreeSet<u64>,
  /// The last second at which a post, just written or at an edge, can start to match; None when
  /// there is no such end, 0 when no post ever can (`until:-1h since:-30m`). Everything but the
  /// time bounds counts as possible.
  pub end: Option<u64>,
}

impl Window {
  pub fn new(query: &ParsedQuery, wire: &Filter) -> Self {
    let mut edges = BTreeSet::new();
    collect_edges(&query.ast, false, &mut edges);
    let mut turns = Vec::new();
    collect_turns(&query.ast, &mut turns);
    turns.extend(wire.until.map(i128::from));
    let possible = |age: u64, at: i128| {
      let created_at = at - i128::from(age);
      wire.since.is_none_or(|since| created_at >= since.into())
        && wire.until.is_none_or(|until| created_at <= until.into())
        && can(&query.ast, age, created_at).is_none_or(|(can_match, _)| can_match)
    };
    // follow a post of each age through time: past its last turn nothing changes any more
    let mut end = Some(0);
    for age in std::iter::once(0).chain(edges.iter().copied()) {
      if possible(age, LATE) {
        end = None;
        break;
      }
      let last = turns
        .iter()
        .map(|turn| turn + i128::from(age))
        .filter(|&at| possible(age, at))
        .max()
        .map_or(0, |at| u64::try_from(at.max(0)).unwrap_or(u64::MAX));
      end = end.max(Some(last));
    }
    Self { edges, end }
  }
}

fn collect_edges(expr: &Expr, negated: bool, out: &mut BTreeSet<u64>) {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        collect_edges(child, negated, out);
      }
    }
    ExprKind::Not { child } => collect_edges(child, !negated, out),
    ExprKind::Predicate { predicate } => match predicate {
      Predicate::Until(Time::Ago(ago)) if !negated => {
        out.insert(ago.seconds());
      }
      Predicate::Since(Time::Ago(ago)) if negated => {
        out.insert(ago.seconds() + 1);
      }
      _ => {}
    },
  }
}

/// The last `created_at` before each absolute bound of `expr` changes its answer.
fn collect_turns(expr: &Expr, out: &mut Vec<i128>) {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        collect_turns(child, out);
      }
    }
    ExprKind::Not { child } => collect_turns(child, out),
    ExprKind::Predicate {
      predicate: Predicate::Since(time) | Predicate::Until(time),
    } if !time.relative() => {
      if let Some((start, end)) = time.bounds(0) {
        out.extend([i128::from(start) - 1, i128::from(end)]);
      }
    }
    ExprKind::Predicate { .. } => {}
  }
}

/// Whether `expr` can match, and can fail to match, a post of this age written at `created_at`;
/// None where the search ignores it.
fn can(expr: &Expr, age: u64, created_at: i128) -> Option<(bool, bool)> {
  let sure = |matches: bool| (matches, !matches);
  Some(match &expr.kind {
    ExprKind::Not { child } => {
      let (yes, no) = can(child, age, created_at)?;
      (no, yes)
    }
    ExprKind::And { children } | ExprKind::Or { children } => {
      let and = matches!(expr.kind, ExprKind::And { .. });
      children
        .iter()
        .filter_map(|child| can(child, age, created_at))
        .reduce(|a, b| {
          if and {
            (a.0 && b.0, a.1 || b.1)
          } else {
            (a.0 || b.0, a.1 && b.1)
          }
        })?
    }
    ExprKind::Predicate { predicate } => match predicate {
      _ if predicate.ignored() => return None,
      Predicate::Since(Time::Ago(ago)) => sure(age <= ago.seconds()),
      Predicate::Until(Time::Ago(ago)) => sure(age >= ago.seconds()),
      Predicate::Since(time) => sure(
        time
          .bounds(0)
          .is_some_and(|(start, _)| created_at >= start.into()),
      ),
      Predicate::Until(time) => sure(
        time
          .bounds(0)
          .is_some_and(|(_, end)| created_at <= end.into()),
      ),
      _ => (true, true),
    },
  })
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  // 2026-12-20T01:00:00Z
  const T: u64 = 1_797_728_400;

  fn window(text: &str, wire: serde_json::Value) -> Window {
    let wire: Filter = serde_json::from_value(wire).unwrap();
    Window::new(&argus_query::parse(text).unwrap(), &wire)
  }

  #[test]
  fn edges_are_the_ages_at_which_a_post_can_start_to_match() {
    let edges = |text: &str| -> Vec<u64> { window(text, json!({})).edges.into_iter().collect() };
    let none: [u64; 0] = [];
    assert_eq!(edges("猫"), none);
    assert_eq!(edges("猫 since:-1h"), none);
    assert_eq!(edges("猫 until:2026-12-20 since:2026-12-01"), none);
    assert_eq!(edges("猫 until:-1h"), [3_600]);
    assert_eq!(edges("猫 -since:-1h"), [3_601]);
    assert_eq!(edges("猫 -until:-1h"), none);
    assert_eq!(edges("猫 -(犬 until:-1h)"), none);
    assert_eq!(edges("猫 -(犬 since:-1h)"), [3_601]);
    assert_eq!(edges("(猫 until:-1h) OR (犬 until:-2d)"), [3_600, 172_800]);
    assert_eq!(edges("until:-3650d"), [315_360_000]);
  }

  #[test]
  fn a_search_ends_when_nothing_can_start_to_match() {
    let end = |text: &str, wire: serde_json::Value| window(text, wire).end;
    let none = json!({});
    // open towards the future
    for text in [
      "猫",
      "猫 since:-1h",
      "猫 until:-1h",
      "猫 -since:-1h",
      "猫 since:-2h until:-1h",
      "猫 since:-1h until:-1h",
      "since:2027-01-01",
      "猫 -until:2026-12-20T01:00Z",
      "猫 OR until:2026-12-20T01:00Z",
      "until:-1h OR until:2026-12-20T01:00Z",
      "猫 -(犬 since:2026-12-20T01:00Z)",
    ] {
      assert_eq!(end(text, none.clone()), None, "{text}");
    }
    let until = "2026-12-20T01:00Z";
    assert_eq!(end(&format!("猫 until:{until}"), none.clone()), Some(T));
    assert_eq!(
      end(&format!("猫 -since:{until}"), none.clone()),
      Some(T - 1)
    );
    assert_eq!(end("猫", json!({"until": T})), Some(T));
    // the earlier bound of a conjunction, the later one of a disjunction
    assert_eq!(
      end(&format!("猫 until:{until}"), json!({"until": T - 60})),
      Some(T - 60)
    );
    assert_eq!(
      end(
        &format!("until:{until} OR until:2026-12-20T02:00Z"),
        none.clone()
      ),
      Some(T + 3_600)
    );
    // the posts up to T are of age an hour later
    assert_eq!(end("猫 until:-1h", json!({"until": T})), Some(T + 3_600));
    assert_eq!(
      end(&format!("猫 until:-1h until:{until}"), none.clone()),
      Some(T + 3_600)
    );
    // never
    assert_eq!(end("猫 until:-1h since:-30m", none.clone()), Some(0));
    assert_eq!(end("猫 since:-1h -since:-1h", none.clone()), Some(0));
    assert_eq!(
      end("猫 since:2026-12-21 until:2026-12-20", none.clone()),
      Some(0)
    );
    assert_eq!(end("猫", json!({"since": T + 1, "until": T})), Some(0));
    // a bound past every date
    assert_eq!(end("猫", json!({"until": u64::MAX})), Some(u64::MAX));
    // an ignored term is no term
    assert_eq!(
      end(&format!("until:{until} domain:example.org"), none),
      Some(T)
    );
  }
}
