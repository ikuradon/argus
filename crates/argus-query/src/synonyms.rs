//! Synonyms (design §5.5): a bare word also finds the other words of its group in
//! `synonyms.txt`. The parsed query keeps its canonical form and the tree it was written as;
//! serve expands the tree it searches with, so the search, the counts and the live percolator
//! agree.

use std::{collections::HashMap, sync::LazyLock};

use serde::Serialize;

use crate::{Expr, ExprKind, Mode, ParsedQuery, Predicate, Span};

/// The leaves a query may gain. With the 32 terms of the grammar it stays within [`MAX_LEAVES`].
const MAX_ADDED: usize = 96;
/// The leaves of a query with its synonyms; one with feeds may gain fewer.
const MAX_LEAVES: usize = 128;

/// A word that also finds others.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Synonyms {
  pub span: Span,
  /// The other words of its group, in the order of the dictionary.
  pub words: Vec<&'static str>,
}

static GROUPS: LazyLock<Vec<Vec<&'static str>>> = LazyLock::new(|| {
  include_str!("synonyms.txt")
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .map(|line| line.split(',').map(str::trim).collect())
    .collect()
});

/// The normalised word → its group.
static WORDS: LazyLock<HashMap<String, usize>> = LazyLock::new(|| {
  GROUPS
    .iter()
    .enumerate()
    .flat_map(|(group, words)| words.iter().map(move |word| (key(word), group)))
    .collect()
});

fn key(word: &str) -> String {
  argus_text::normalize(word).to_lowercase()
}

impl ParsedQuery {
  /// Add the synonyms of the bare words to [`Self::ast`], in keyword mode, and name them in
  /// [`Self::synonyms`]. Not of a negated word, which would hide more than it says, and not of a side of a proximity. The
  /// canonical form stays as written.
  pub fn expand_synonyms(&mut self) {
    if self.synonyms.is_empty() && matches!(self.mode, None | Some(Mode::Keyword)) {
      let mut room = MAX_ADDED.min(MAX_LEAVES.saturating_sub(crate::feed::conditions(&self.ast)));
      expand(&mut self.ast, &mut room, &mut self.synonyms);
      // the words of a feed are not the reader's
      let feeds = &self.feed_spans;
      self
        .synonyms
        .retain(|synonyms| !feeds.contains(&synonyms.span));
    }
  }
}

fn expand(expr: &mut Expr, room: &mut usize, found: &mut Vec<Synonyms>) {
  let span = expr.span;
  match &mut expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        expand(child, room, found);
      }
    }
    ExprKind::Not { .. } => {}
    ExprKind::Predicate { predicate } => {
      let Predicate::Word(word) = predicate else {
        return;
      };
      let written = key(word);
      let Some(group) = WORDS.get(&written) else {
        return;
      };
      let words: Vec<_> = GROUPS[*group]
        .iter()
        .copied()
        .filter(|word| key(word) != written)
        .collect();
      if words.len() > *room {
        return;
      }
      *room -= words.len();
      let children = std::iter::once(Predicate::Word(word.clone()))
        .chain(words.iter().map(|word| Predicate::Quote((*word).into())))
        .map(|predicate| Expr {
          kind: ExprKind::Predicate { predicate },
          span,
        })
        .collect();
      expr.kind = ExprKind::Or { children };
      found.push(Synonyms { span, words });
    }
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;

  use super::*;
  use crate::{parse, render};

  fn expanded(q: &str) -> (String, usize) {
    let mut query = parse(q).unwrap();
    let canonical = query.canonical().to_owned();
    query.expand_synonyms();
    assert_eq!(query.canonical(), canonical);
    (render(&query.ast), query.synonyms.len())
  }

  #[test]
  fn the_dictionary_keeps_its_own_rules() {
    let mut seen = BTreeSet::new();
    for group in GROUPS.iter() {
      assert!((2..=4).contains(&group.len()), "{group:?}");
      for word in group {
        assert!(!word.is_empty() && !word.contains('"'), "{group:?}");
        assert!(seen.insert(key(word)), "{word} twice");
      }
      // one that no bare word can name would never be used
      assert!(
        group
          .iter()
          .any(|word| !word.contains(' ') && expanded(word).1 == 1)
      );
    }
  }

  #[test]
  fn only_bare_positive_words_of_a_keyword_search_are_expanded() {
    let or = "寿司 OR \"鮨\" OR \"sushi\"";
    assert_eq!(expanded("寿司"), (or.into(), 1));
    assert_eq!(expanded("ＳＵＳＨＩ").1, 1);
    assert_eq!(
      expanded("Sushi kind:1").0,
      "(Sushi OR \"寿司\" OR \"鮨\") kind:1"
    );
    assert_eq!(expanded("(寿司 OR 天ぷら) 東京").1, 2);
    for same in [
      "\"寿司\"",
      "天ぷら -寿司",
      "天ぷら -(寿司 OR 東京)",
      "寿司 AROUND 3 東京",
      "\"寿司 東京\"~3",
      "title:寿司",
      "t:寿司",
      "寿司屋",
      "寿司 mode:semantic",
      "寿司 mode:hybrid",
    ] {
      let ast = render(&parse(same).unwrap().ast);
      assert_eq!(expanded(same), (ast, 0), "{same}");
    }
  }

  #[test]
  fn an_expanded_query_stays_within_128_leaves() {
    let mut query = parse(&["暗号資産"; 32].join(" ")).unwrap();
    query.expand_synonyms();
    assert_eq!(query.synonyms.len(), MAX_ADDED / 3);
    // 32 written and 96 added
    assert_eq!(render(&query.ast).matches("cryptocurrency").count(), 32);
  }
}
