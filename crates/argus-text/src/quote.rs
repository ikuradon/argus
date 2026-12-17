//! Quote matching, and the index terms every matching document must have.
//!
//! A quote matches when `q(content)` contains `q(literal)`. `q` takes NFKC,
//! maps each character as `normalize` does except that U+FE0E/FE0F are
//! kept (katakana to hiragana, `char::to_lowercase`; call this `p`), and
//! then replaces every maximal run of White_Space characters with one
//! U+0020. Case, width, kana and the length and kind of whitespace runs
//! are ignored; variation selectors are not.
//!
//! The index stores tokens of `N = normalize(C) = drop_vs(p(C))`. If
//! `q(C) = A + q(L) + B`, then `M = drop_vs(q(L))` occurs in
//! `D = drop_vs(q(C))`, and `D` is `N` with each whitespace run of `p(C)`
//! written as one space: the two have the same characters in the same
//! order apart from whitespace, and whitespace in one where the other has
//! it. This module derives only terms that occur in `N` whatever surrounds
//! `M` and however long each run is. Each step below names the rule it
//! applies (G, E, W, T1-T3); docs/history/s3-design.md summarizes them in the
//! section on quotes.

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::{TokenClass, push_normalized, token_class};

/// `q(text)`; see the module docs.
pub fn fold_quote(text: &str) -> String {
  let mut folded = Folded(String::with_capacity(text.len()));
  for c in text.nfkc() {
    folded.push(c);
  }
  folded.0
}

/// `q` built a character at a time.
struct Folded(String);

impl Folded {
  /// Appends `p(c)` for one NFKC character, merging whitespace runs.
  fn push(&mut self, c: char) {
    if c.is_whitespace() {
      // Every space in the output stands for a run, so a space before
      // this character means the run continues.
      if !self.0.ends_with(' ') {
        self.0.push(' ');
      }
    } else {
      fold_char(c, &mut self.0);
    }
  }

  /// `push` for a `simple` character, without table lookups.
  fn push_simple(&mut self, c: char) {
    match c {
      '\u{30a1}'..='\u{30f6}' => self
        .0
        .push(char::from_u32(u32::from(c) - 0x60).expect("hiragana")),
      '\u{30f7}'..='\u{30fa}' => fold_char(c, &mut self.0),
      c if c.is_whitespace() => self.push(c),
      c => self.0.push(c.to_ascii_lowercase()),
    }
  }
}

/// `p` for one NFKC character that is not White_Space.
fn fold_char(c: char, folded: &mut String) {
  match c {
    '\u{fe0e}' | '\u{fe0f}' => folded.push(c),
    c => push_normalized(c, folded),
  }
}

/// Whether `content` matches a quote whose `fold_quote` is `folded`.
pub fn quote_matches(content: &str, folded: &str) -> bool {
  if content.is_ascii() && !folded.contains(' ') {
    // On ASCII, `q` lowercases and merges whitespace runs. A needle with
    // no space cannot overlap a run, and every other character maps to
    // one character, so compare byte windows. `folded` has no ASCII
    // capital, and a non-ASCII `folded` never equals an ASCII window.
    let needle = folded.as_bytes();
    return needle.is_empty()
      || content
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle));
  }
  fold_content(content).contains(folded)
}

/// `fold_quote`, faster for the usual content. NFKC of a concatenation is
/// the concatenation of the NFKC of its parts when each part after the first
/// starts with a character of canonical combining class 0 and
/// NFKC_Quick_Check=Yes: such a character is never reordered and never
/// composes with what precedes it (UAX #15). Every `simple` character
/// starts a part here. A part that is one `simple` character is its own
/// NFKC; a longer one (a character and the marks after it) is normalized.
/// `p` is per character and the run merging sees the same characters in
/// the same order, so the result is `fold_quote(content)`.
fn fold_content(content: &str) -> String {
  let mut folded = Folded(String::with_capacity(content.len() + 8));
  let mut start = 0;
  for (at, c) in content.char_indices() {
    if simple(c) {
      fold_part(&content[start..at], &mut folded);
      start = at;
    }
  }
  fold_part(&content[start..], &mut folded);
  folded.0
}

fn fold_part(part: &str, folded: &mut Folded) {
  let mut chars = part.chars();
  match (chars.next(), chars.next()) {
    (None, _) => (),
    (Some(c), None) if simple(c) => folded.push_simple(c),
    _ => {
      for c in part.nfkc() {
        folded.push(c);
      }
    }
  }
}

/// Characters of combining class 0 and NFKC_Quick_Check=Yes whose `p` is
/// an ASCII lowercase, a katakana map or the character itself: ASCII,
/// arrows and other common symbols, CJK punctuation, the usual kana,
/// ideographs, Hangul syllables and emoji. The test
/// `simple_characters_are_boundaries` checks every scalar.
fn simple(c: char) -> bool {
  c.is_ascii()
    || matches!(
      c,
      '\u{2190}'..='\u{21ff}'
        | '\u{2500}'..='\u{27bf}'
        | '\u{3001}'..='\u{3029}'
        | '\u{3041}'..='\u{3096}'
        | '\u{30a1}'..='\u{30fc}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{1f300}'..='\u{1faff}'
    )
}

/// Required terms for a quoted literal. Every list may be empty; then the
/// literal gives no sound term and a caller must treat every document as a
/// candidate.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QuoteTerms {
  /// Whole `text_std` Word tokens.
  pub words: Vec<String>,
  /// Runs of adjacent `text_cjk` grams. A run of two or more grams is a
  /// sequence of bigrams whose positions in the index are consecutive. A
  /// run of one gram is a single unigram or bigram.
  pub cjk: Vec<Vec<String>>,
  /// Whole `text_std` Symbol tokens. Sound, but usually common.
  pub symbols: Vec<String>,
}

impl QuoteTerms {
  pub fn is_empty(&self) -> bool {
    self.words.is_empty() && self.cjk.is_empty() && self.symbols.is_empty()
  }
}

pub fn quote_terms(literal: &str) -> QuoteTerms {
  let mut terms = QuoteTerms::default();
  for part in stable_parts(literal) {
    part_terms(&part, &mut terms);
  }
  terms
}

/// Terms of one part from `stable_parts`, in the context of nothing known.
fn part_terms(part: &str, terms: &mut QuoteTerms) {
  let graphemes: Vec<(&str, TokenClass)> = part
    .graphemes(true)
    .map(|grapheme| (grapheme, token_class(grapheme)))
    .collect();
  let mut start = 0;
  while start < graphemes.len() {
    let class = graphemes[start].1;
    let mut end = start + 1;
    if matches!(class, TokenClass::Word | TokenClass::Cjk) {
      while end < graphemes.len() && graphemes[end].1 == class {
        end += 1;
      }
    }
    let run = &graphemes[start..end];
    match class {
      TokenClass::Skip => (),
      // Rule T1: a Word run is a whole token only when graphemes of another
      // class inside the region end it on both sides.
      TokenClass::Word if start > 0 && end < graphemes.len() => {
        terms.words.push(run.iter().map(|(g, _)| *g).collect());
      }
      TokenClass::Word => (),
      // Rule T2: a Symbol token is always a single grapheme.
      TokenClass::Symbol => terms.symbols.push(run[0].0.to_owned()),
      // Rule T3: CjkTokenizer stores every unigram and every adjacent bigram
      // of a CJK run, and the bigram of graphemes i and i + 1 of a run sits
      // at the run's first position plus i. A partial run in the region is
      // part of one run in the content, so its bigrams keep their offsets.
      TokenClass::Cjk => terms.cjk.push(if run.len() == 1 {
        vec![run[0].0.to_owned()]
      } else {
        run
          .windows(2)
          .map(|pair| format!("{}{}", pair[0].0, pair[1].0))
          .collect()
      }),
    }
    start = end;
  }
}

/// Pieces of `M` whose graphemes and token classes are the same wherever
/// `M` occurs in `D`, whatever surrounds it, with each space read as the
/// whitespace run it stands for in `N`. Pieces are apart: a term must not
/// join two of them.
fn stable_parts(literal: &str) -> Vec<String> {
  let text: String = fold_quote(literal)
    .chars()
    .filter(|c| !matches!(c, '\u{fe0e}' | '\u{fe0f}'))
    .collect();
  let chars: Vec<(usize, char)> = text.char_indices().collect();
  let solid = |n: usize| plain(chars[n].1) && chars[n].1 != ' ';
  // Rule W: a space of `M` stands for a run of White_Space characters in
  // `N`. No White_Space character is Extend, SpacingMark, ZWJ or Prepend,
  // so between a plain character and one of them there is a boundary
  // either way (GB4, GB5 or GB999), and every grapheme inside the run is
  // whitespace only, which `token_class` makes Skip. A space between two
  // solid (plain, not space) characters is therefore Skip graphemes with
  // boundaries on both sides, however long its run. Any other space, such
  // as one before a mark (U+0384 is a space and U+0301), is unknown text.
  let good_space =
    |n: usize| chars[n].1 == ' ' && n > 0 && n + 1 < chars.len() && solid(n - 1) && solid(n + 1);
  // Rule G: a grapheme boundary between two plain characters holds in any
  // context; so does one beside a good space.
  let cuts: Vec<usize> = (1..chars.len())
    .filter(|&n| (solid(n - 1) && solid(n)) || good_space(n) || good_space(n - 1))
    .collect();
  // Rule E: the text outside the first and last cut can join a neighbour.
  // The neighbour before can end with a Prepend character (U+0600) that
  // joins the first grapheme; the neighbour after can start with an Extend
  // character (U+0334, or U+0307 from lowercasing U+0130) that joins the
  // last one. So both edge graphemes are dropped. Between two cuts, text
  // without a space is verbatim in `N`, and a good space alone is a run of
  // Skip graphemes. Text between two cuts that has another space splits
  // the pieces.
  let mut parts = Vec::new();
  let mut part = String::new();
  for pair in cuts.windows(2) {
    let piece = &text[chars[pair[0]].0..chars[pair[1]].0];
    if !piece.contains(' ') || good_space(pair[0]) {
      part.push_str(piece);
    } else if !part.is_empty() {
      parts.push(std::mem::take(&mut part));
    }
  }
  if !part.is_empty() {
    parts.push(part);
  }
  parts
}

/// Characters whose Grapheme_Cluster_Break value is Other, LV or LVT and
/// that are not Extended_Pictographic, Regional_Indicator, Prepend or any
/// Indic_Conjunct_Break value. No rule of UAX #29 joins two of them, and no
/// look-behind rule (GB9c, GB11, GB12, GB13) can pass over one. The
/// `plain_*` tests check these properties against the segmenter in use.
pub(crate) fn plain(c: char) -> bool {
  matches!(c,
    ' '..='~'
    | '\u{c0}'..='\u{24f}'
    | '\u{370}'..='\u{377}'
    | '\u{37a}'..='\u{37f}'
    | '\u{384}'..='\u{3ff}'
    | '\u{400}'..='\u{482}'
    | '\u{48a}'..='\u{52f}'
    | '\u{3001}'..='\u{3029}'
    | '\u{3041}'..='\u{3096}'
    | '\u{309d}'..='\u{309f}'
    | '\u{30a0}'..='\u{30ff}'
    | '\u{3400}'..='\u{4dbf}'
    | '\u{4e00}'..='\u{9fff}'
    | '\u{f900}'..='\u{faff}'
    | '\u{ac00}'..='\u{d7a3}'
    | '\u{20000}'..='\u{2fa1f}'
    | '\u{30000}'..='\u{3134f}'
  )
}

#[cfg(test)]
mod tests {
  use unicode_normalization::{IsNormalized, is_nfkc_quick};

  use super::*;
  use crate::{CjkTokenizer, StandardTokenizer, contains_cjk, normalize};
  use proptest::prelude::*;
  use std::collections::{BTreeMap, BTreeSet};
  use tantivy_tokenizer_api::{TokenStream, Tokenizer};

  fn graphemes(text: &str) -> Vec<&str> {
    text.graphemes(true).collect()
  }

  fn plain_chars() -> impl Iterator<Item = char> {
    (0..=0x10ffff_u32)
      .filter_map(char::from_u32)
      .filter(|c| plain(*c))
  }

  /// A character `b` that may follow a plain character: the pair breaks
  /// whatever precedes the plain character.
  fn assert_breaks_after_plain(b: char, what: &str) {
    for a in ['a', '日', '가', '각'] {
      assert_eq!(
        graphemes(&format!("{a}{b}")).len(),
        2,
        "{what} {b:?} after {a:?}"
      );
    }
    // GB11: ExtPict Extend* ZWJ x ExtPict.
    assert_eq!(
      graphemes(&format!("\u{1f600}\u{200d}{b}")).last(),
      Some(&b.to_string().as_str()),
      "{what} {b:?} ExtPict"
    );
    // GB9c: Consonant Linker x Consonant.
    assert_eq!(
      graphemes(&format!("\u{915}\u{94d}{b}")).last(),
      Some(&b.to_string().as_str()),
      "{what} {b:?} InCB"
    );
    // GB12/GB13: RI x RI.
    assert_eq!(
      graphemes(&format!("\u{1f1e6}{b}")).len(),
      2,
      "{what} {b:?} RI"
    );
  }

  #[test]
  fn plain_characters_break_on_both_sides() {
    let mut count = 0;
    for p in plain_chars() {
      count += 1;
      assert_breaks_after_plain(p, "plain");
      // Not Prepend, Extend, ZWJ or SpacingMark when it is the left one.
      assert_eq!(graphemes(&format!("{p}a")).len(), 2, "{p:?} before a");
      // Hangul: only syllables join a leading jamo, and none takes a vowel.
      let joins_leading = graphemes(&format!("\u{1100}{p}")).len() == 1;
      assert_eq!(
        joins_leading,
        ('\u{ac00}'..='\u{d7a3}').contains(&p),
        "{p:?}"
      );
      assert_eq!(
        graphemes(&format!("{p}\u{1161}")).len() == 1,
        ('\u{ac00}'..='\u{d7a3}').contains(&p) && (u32::from(p) - 0xac00) % 28 == 0,
        "{p:?} V"
      );
    }
    assert!(count > 100_000);
  }

  fn scalars() -> impl Iterator<Item = char> {
    (0..=0x10ffff_u32).filter_map(char::from_u32)
  }

  fn drop_vs(text: &str) -> String {
    text
      .chars()
      .filter(|c| !matches!(c, '\u{fe0e}' | '\u{fe0f}'))
      .collect()
  }

  /// `p` of the module docs, without merging whitespace.
  fn p(text: &str) -> String {
    let mut out = String::new();
    for d in text.nfkc() {
      if d.is_whitespace() {
        out.push(d);
      } else {
        fold_char(d, &mut out);
      }
    }
    out
  }

  /// Every maximal White_Space run as one U+0020.
  fn merge_runs(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
      if !c.is_whitespace() {
        out.push(c);
      } else if !out.ends_with(' ') {
        out.push(' ');
      }
    }
    out
  }

  #[test]
  fn normalize_is_drop_vs_of_p() {
    for c in scalars() {
      let text = c.to_string();
      assert_eq!(drop_vs(&p(&text)), normalize(&text), "{c:?}");
      assert_eq!(fold_quote(&text), merge_runs(&p(&text)), "{c:?}");
      // q never maps a character to nothing.
      assert!(!fold_quote(&text).is_empty(), "{c:?}");
      // p of a character that is not White_Space has none, so merging
      // only ever touches whitespace that was there after NFKC.
      for d in text.nfkc().filter(|d| !d.is_whitespace()) {
        let mut mapped = String::new();
        fold_char(d, &mut mapped);
        assert!(!mapped.chars().any(char::is_whitespace), "{c:?}");
      }
    }
  }

  #[test]
  fn folding_examples() {
    let matches = |content: &str, quote: &str| quote_matches(content, &fold_quote(quote));
    for content in [
      "nostr",
      "NOSTR",
      "ＮＯＳＴＲ",
      "I like Nostr.",
      "ｎｏｓｔｒ",
    ] {
      assert!(matches(content, "Nostr"), "{content}");
      assert!(matches(content, "ＮＯＳＴＲ"), "{content}");
    }
    assert!(matches("ガ", "ｶﾞ"));
    assert!(matches("ｶﾞ", "ガ"));
    assert!(matches("fi", "ﬁ"));
    assert!(matches("ﬁ", "fi"));
    assert!(matches("１２３", "123"));
    // Kana fold.
    for content in ["ズンダモン", "ずんだもん", "ｽﾞﾝﾀﾞﾓﾝ"] {
      assert!(matches(content, "ずんだもん"), "{content}");
      assert!(matches(content, "ズンダモン"), "{content}");
    }
    assert!(matches("ヷ", "わ\u{3099}"));
    // Whitespace runs of any kind and length are one space; no trimming.
    for content in [
      "今日は 寒い",
      "今日は\n\n寒い",
      "今日は\u{3000}寒い",
      "今日は\t 寒い",
      "今日は\r\n寒い",
    ] {
      assert!(matches(content, "今日は 寒い"), "{content:?}");
      assert!(
        matches(content, "今日は\u{3000}\u{3000}寒い"),
        "{content:?}"
      );
    }
    assert!(!matches("今日は寒い", "今日は 寒い"));
    assert!(!matches("今日は寒い", " 寒い"));
    assert!(matches("a  b", "a b"));
    assert!(matches("a\u{a0}b", "a b"));
    // No final-sigma rule: Σ folds to σ, and ς stays ς.
    assert!(matches("ΟΔΟΣ", "οδοσ"));
    assert!(!matches("οδος", "ΟΔΟΣ"));
    // Variation selectors are kept.
    assert!(!matches("❤", "❤\u{fe0f}"));
    // A folded quote can start or end inside an expansion.
    assert!(matches("ﬁx", "ix"));
    assert!(matches("İ", "i"));
    assert!(matches("x ① y", "1"));
    // U+0384 is a space and a mark after NFKC.
    assert!(matches("a \u{384}b", "a \u{301}b"));
    // ASCII fast path and general path agree.
    for (content, quote) in [
      ("Rust", "rust"),
      ("RUST!", "st!"),
      ("ab", "abc"),
      ("ab", "é"),
      ("a \t b", "a b"),
      ("a\x0bb", "a b"),
    ] {
      assert_eq!(
        matches(content, quote),
        fold_quote(content).contains(&fold_quote(quote)),
        "{content} {quote}"
      );
    }
  }

  #[test]
  fn simple_characters_are_boundaries() {
    use unicode_normalization::char::canonical_combining_class;
    for c in scalars().filter(|c| simple(*c)) {
      let hex = c as u32;
      assert_eq!(canonical_combining_class(c), 0, "{hex:x}");
      assert_eq!(
        is_nfkc_quick(std::iter::once(c)),
        IsNormalized::Yes,
        "{hex:x}"
      );
      for before in ["", "x", " "] {
        let mut slow = Folded(before.into());
        slow.push(c);
        let mut fast = Folded(before.into());
        fast.push_simple(c);
        assert_eq!(fast.0, slow.0, "{hex:x}");
      }
    }
  }

  #[test]
  fn fold_content_is_fold_quote() {
    // Each scalar alone, and before a mark that composes with some.
    for c in scalars() {
      for mark in ["", "\u{301}", "\u{3099}", "\u{11a8}", " "] {
        let text = format!("{c}{mark}");
        assert_eq!(fold_content(&text), fold_quote(&text), "{:x}", c as u32);
      }
    }
  }

  fn terms(text: &str) -> QuoteTerms {
    quote_terms(text)
  }

  #[test]
  fn owner_queries() {
    assert!(terms("Argus").is_empty());
    assert_eq!(
      terms("yabu.me"),
      QuoteTerms {
        symbols: vec![".".into()],
        ..Default::default()
      }
    );
    assert_eq!(
      terms("ずんだもん").cjk,
      vec![vec!["んだ".to_owned(), "だも".into()]]
    );
    assert_eq!(
      terms("今日は寒い").cjk,
      vec![vec!["日は".to_owned(), "は寒".into()]]
    );
    assert_eq!(terms("おはようございます").cjk.len(), 1);
    assert_eq!(terms("おはようございます").cjk[0].len(), 6);
    assert_eq!(terms("おはよう").cjk, vec![vec!["はよ".to_owned()]]);
    assert!(terms("の").is_empty());
    assert_eq!(terms("the Argus project").words, vec!["argus".to_owned()]);
    assert_eq!(
      terms("ＲＵＳＴは楽しい").cjk,
      vec![vec!["は楽".to_owned(), "楽し".into()]]
    );
    // The last grapheme is always dropped, marks included.
    assert_eq!(terms("今日は寒\u{3099}").cjk, vec![vec!["日は".to_owned()]]);
    // Case and width fold before the terms are derived.
    assert!(terms("ＮＯＳＴＲ").is_empty());
    assert_eq!(terms("ＲＵＳＴ"), terms("rust"));
    assert_eq!(terms("x ＲＵＳＴ y").words, vec!["rust".to_owned()]);
    // Half-width katakana: the voiced mark may follow in the content.
    assert_eq!(
      terms("ｻｰﾊﾞｰﾀﾞ").cjk,
      vec![vec!["ーば".to_owned(), "ばー".into()]]
    );
    // Kana fold.
    assert_eq!(terms("ズンダモン"), terms("ずんだもん"));
    assert_eq!(terms("ｽﾞﾝﾀﾞﾓﾝ"), terms("ずんだもん"));
    // A space between plain characters is a delimiter, of any run.
    let spaced = QuoteTerms {
      cjk: vec![vec!["日は".to_owned()], vec!["寒".to_owned()]],
      ..Default::default()
    };
    assert_eq!(terms("今日は 寒い"), spaced);
    assert_eq!(terms("今日は\u{3000}\n寒い"), spaced);
    assert_eq!(terms("x rust y").words, vec!["rust".to_owned()]);
    // A space beside a mark is unknown text: no term crosses it, and the
    // word before it is not known to end there.
    assert_eq!(terms("x rust \u{301}y z").words, Vec::<String>::new());
    // The piece from は to 寒 holds that space, so it is dropped whole.
    assert_eq!(
      terms("今日は\u{384}寒い今日").cjk,
      vec![vec!["日".to_owned()], vec!["い今".to_owned()]]
    );
  }

  #[derive(Debug, Default)]
  struct Indexed {
    std: BTreeSet<String>,
    cjk: BTreeMap<String, BTreeSet<usize>>,
  }

  fn indexed(content: &str) -> Indexed {
    let mut out = Indexed::default();
    let mut stream = StandardTokenizer.token_stream(content);
    while stream.advance() {
      out.std.insert(stream.token().text.clone());
    }
    if contains_cjk(&normalize(content)) {
      let mut stream = CjkTokenizer.token_stream(content);
      while stream.advance() {
        let token = stream.token();
        out
          .cjk
          .entry(token.text.clone())
          .or_default()
          .insert(token.position);
      }
    }
    out
  }

  /// Whether `quote` matches `content`; if it does, every derived term must
  /// be in the index of `content`.
  fn check(content: &str, quote: &str) -> std::result::Result<bool, String> {
    if !quote_matches(content, &fold_quote(quote)) {
      return Ok(false);
    }
    let terms = quote_terms(quote);
    let index = indexed(content);
    for word in terms.words.iter().chain(&terms.symbols) {
      if !index.std.contains(word) {
        return Err(format!("text_std lacks {word:?}"));
      }
    }
    for run in &terms.cjk {
      let starts = index
        .cjk
        .get(&run[0])
        .ok_or_else(|| format!("text_cjk lacks {:?}", run[0]))?;
      let aligned = starts.iter().any(|start| {
        run.iter().enumerate().all(|(offset, gram)| {
          index
            .cjk
            .get(gram)
            .is_some_and(|positions| positions.contains(&(start + offset)))
        })
      });
      if !aligned {
        return Err(format!("text_cjk lacks the phrase {run:?}"));
      }
    }
    Ok(true)
  }

  /// Characters that change normalization, segmentation or token runs at
  /// an edge, and plain characters that let the quote produce terms.
  const HAZARDS: &[&str] = &[
    "\u{301}",
    "\u{323}",
    "\u{308}",
    "\u{3099}",
    "\u{309a}",
    "\u{ff9e}",
    "\u{ff9f}",
    "\u{309b}",
    "\u{fe0e}",
    "\u{fe0f}",
    "\u{e0100}",
    "\u{200d}",
    "\u{20e3}",
    "\u{1f1ef}",
    "\u{1f1f5}",
    "\u{600}",
    "\u{110bd}",
    "\u{903}",
    "\u{915}",
    "\u{94d}",
    "\u{1100}",
    "\u{1161}",
    "\u{11a8}",
    "ㄱ",
    "ㅏ",
    "ㄳ",
    "가",
    "각",
    "\u{1f600}",
    "\u{1f3fd}",
    "\u{2764}",
    "\u{f73}",
    "\u{b47}",
    "\u{b3e}",
    "İ",
    "Σ",
    "ß",
    "ǅ",
    "㍿",
    "ﬁ",
    "①",
    "\u{a0}",
    "\u{3000}",
    "\t",
    "\n",
    "\r",
    "\u{85}",
    "ｶ",
    "ｻ",
    "ｰ",
    "ｱ",
    "ヷ",
    "カ",
    "ガ",
    "ぱ",
    "\u{334}",
    "\u{307}",
    "\u{384}",
    " \u{301}",
    "\n\u{301}",
    "\r\n",
    " \t\n ",
  ];
  /// Every White_Space character, CR LF and mixed runs.
  const WHITESPACE: &[&str] = &[
    "\t",
    "\n",
    "\u{b}",
    "\u{c}",
    "\r",
    " ",
    "\u{85}",
    "\u{a0}",
    "\u{1680}",
    "\u{2000}",
    "\u{2001}",
    "\u{2002}",
    "\u{2003}",
    "\u{2004}",
    "\u{2005}",
    "\u{2006}",
    "\u{2007}",
    "\u{2008}",
    "\u{2009}",
    "\u{200a}",
    "\u{2028}",
    "\u{2029}",
    "\u{202f}",
    "\u{205f}",
    "\u{3000}",
    "\r\n",
    "\r\n\r\n",
    " \t\u{3000}\n",
    "\u{a0}\u{a0}",
  ];

  #[test]
  fn whitespace_list_is_complete() {
    let listed: BTreeSet<char> = WHITESPACE.iter().flat_map(|s| s.chars()).collect();
    let all: BTreeSet<char> = scalars().filter(|c| c.is_whitespace()).collect();
    assert_eq!(listed, all);
  }

  /// `quote` with every whitespace run written as `run`.
  fn respace(quote: &str, run: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in quote.chars() {
      if c.is_whitespace() {
        if !in_run {
          out.push_str(run);
        }
        in_run = true;
      } else {
        out.push(c);
        in_run = false;
      }
    }
    out
  }
  /// Characters whose `q` is several characters, so a folded quote can
  /// start or end inside one of them.
  const EXPANSIONS: &[&str] = &[
    "ﬁ", "ﬂ", "ﬃ", "㌀", "㍿", "㋿", "①", "⑳", "⑴", "İ", "½", "™", "Ⅻ", "㎏", "ｶﾞ", "ＡＢ", "ß",
    "ẞ", "Σ", "ς", "ǅ", "\u{212a}", "\u{212b}", "ヷ", "ﾟ", "\u{fdfa}", "㈱", "№", "…", "‥", "ŉ",
    "ΐ",
  ];
  const PLAIN: &[&str] = &[
    "a", "B", "z", "0", "7", " ", ".", "-", "_", "#", "é", "Ä", "ω", "Ж", "あ", "は", "の", "ん",
    "日", "本", "語", "ー", "、", "。", "「", "가", "나", "Ａ", "ア", "ﾝ", "々", "〆", "𠮷",
  ];

  fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
      3 => proptest::sample::select(PLAIN).prop_map(str::to_owned),
      2 => proptest::sample::select(HAZARDS).prop_map(str::to_owned),
      1 => proptest::sample::select(EXPANSIONS).prop_map(str::to_owned),
      1 => proptest::sample::select(WHITESPACE).prop_map(str::to_owned),
    ]
  }

  fn text(max: usize) -> impl Strategy<Value = String> {
    proptest::collection::vec(piece(), 0..max).prop_map(|pieces| pieces.concat())
  }

  fn neighbour() -> impl Strategy<Value = String> {
    proptest::collection::vec(
      proptest::sample::select(HAZARDS).prop_map(str::to_owned),
      0..4,
    )
    .prop_map(|pieces| pieces.concat())
  }

  proptest! {
    #![proptest_config(ProptestConfig { cases: 20_000, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn required_terms_are_indexed(
      prefix in prop_oneof![neighbour(), text(4)],
      quote in text(12),
      suffix in prop_oneof![neighbour(), text(4)],
      run in proptest::option::of(proptest::sample::select(WHITESPACE)),
    ) {
      // The content writes the quote's whitespace runs differently.
      let middle = run.map_or_else(|| quote.clone(), |run| respace(&quote, run));
      let content = format!("{prefix}{middle}{suffix}");
      if let Err(problem) = check(&content, &quote) {
        prop_assert!(false, "{problem}: {prefix:?} + {middle:?} + {suffix:?} for {quote:?}");
      }
    }

    /// Any quote that matches has `q(quote)` as a substring of `q(content)`.
    /// Taking a substring of `q(content)` as the quote reaches occurrences
    /// that do not line up with the content's own characters.
    #[test]
    fn substrings_of_the_folded_content(
      content in text(16),
      from in 0.0..1.0_f64,
      length in 1..14_usize,
    ) {
      prop_assert_eq!(fold_content(&content), fold_quote(&content));
      let folded: Vec<char> = fold_quote(&content).chars().collect();
      let start = ((folded.len() as f64) * from) as usize;
      let quote: String = folded.iter().skip(start).take(length).collect();
      if let Err(problem) = check(&content, &quote) {
        prop_assert!(false, "{problem}: {content:?} quoted as {quote:?}");
      }
    }
  }

  #[test]
  fn every_hazard_on_each_side_of_fixed_quotes() {
    let quotes = [
      "今日は寒い",
      "ずんだもん",
      "おはようございます",
      "the Argus project",
      "a b c",
      "雪が降",
      "ｻｰﾊﾞｰ",
      "가나다라",
      "日本 語 です",
      "x.y.z",
      "Ab日本語Cd",
      "é日本é",
      "!!!",
      "あ い う",
      "今日は 寒い",
      "おはよう\u{3000}ございます",
      "x rust\ty",
      "a \u{384}b c d",
    ];
    let mut produced = 0;
    for quote in quotes {
      produced += usize::from(!quote_terms(quote).is_empty());
      for left in HAZARDS.iter().chain(PLAIN) {
        for right in HAZARDS.iter().chain(PLAIN) {
          for (variant, (prefix, suffix)) in [
            (left.to_string(), right.to_string()),
            (format!("{left}{left}"), format!("{right}{right}")),
            (format!("日{left}"), format!("{right}日")),
          ]
          .into_iter()
          .enumerate()
          {
            // Rewriting runs changes nothing in a quote without one; the
            // single-neighbour variant is enough for the rewritten runs.
            let runs: &[&str] = if variant == 0 && quote.contains(char::is_whitespace) {
              &["", "\n\n", "\r\n", "\u{3000}"]
            } else {
              &[""]
            };
            for run in runs {
              let middle = if run.is_empty() {
                quote.to_owned()
              } else {
                respace(quote, run)
              };
              check(&format!("{prefix}{middle}{suffix}"), quote).unwrap_or_else(|problem| {
                panic!("{problem}: {prefix:?} + {middle:?} + {suffix:?} for {quote:?}")
              });
            }
          }
        }
      }
    }
    assert!(produced >= 10);
  }

  /// Every substring of `q(content)` as a quote, for contents that put an
  /// expansion next to plain text on either side.
  #[test]
  fn every_folded_substring_around_expansions() {
    let mut checked = 0;
    let mut with_terms = 0;
    for expansion in EXPANSIONS {
      for (left, right) in [
        ("今日は寒い", "ずんだもん"),
        ("the Argus", "project x"),
        ("ab", "cd"),
        ("가나다", "라마"),
        ("おは", "よう"),
      ] {
        for content in [
          format!("{left}{expansion}{right}"),
          format!("{left}{expansion}{expansion}{right}"),
          format!("{expansion}{left} {right}{expansion}"),
        ] {
          let folded: Vec<char> = fold_quote(&content).chars().collect();
          for start in 0..folded.len() {
            for end in start + 1..=folded.len().min(start + 16) {
              let quote: String = folded[start..end].iter().collect();
              let matched = check(&content, &quote)
                .unwrap_or_else(|problem| panic!("{problem}: {content:?} quoted as {quote:?}"));
              checked += usize::from(matched);
              with_terms += usize::from(matched && !quote_terms(&quote).is_empty());
            }
          }
        }
      }
    }
    assert!(
      checked > 10_000 && with_terms > 1_000,
      "{checked} {with_terms}"
    );
  }

  /// `normalize`, the tokenizers and `fold_quote` read these Unicode tables.
  /// A new version can change how a character normalizes, lowercases or
  /// segments, and then documents indexed before it miss quotes and words
  /// that match them. A change here needs a reindex.
  #[test]
  fn unicode_tables_are_pinned() {
    let widen = |(major, minor, update): (u8, u8, u8)| {
      (u64::from(major), u64::from(minor), u64::from(update))
    };
    let versions = [
      (
        "unicode-normalization",
        widen(unicode_normalization::UNICODE_VERSION),
      ),
      (
        "unicode-segmentation",
        unicode_segmentation::UNICODE_VERSION,
      ),
      ("unicode-script", unicode_script::UNICODE_VERSION),
      ("std char", widen(char::UNICODE_VERSION)),
    ];
    assert_eq!(
      versions,
      [
        ("unicode-normalization", (18, 0, 0)),
        ("unicode-segmentation", (17, 0, 0)),
        ("unicode-script", (17, 0, 0)),
        ("std char", (18, 0, 0)),
      ],
      "a Unicode table changed: bump argus_index::SCHEMA_VERSION, reindex \
       (docs/operations.md), then update this test"
    );
  }
}
