mod links;
mod quote;

pub use links::{Features, Media, extract_features};
pub use quote::{QuoteTerms, fold_quote, quote_matches, quote_terms};

use lindera::{mode::Mode, segmenter::Segmenter};
use std::{borrow::Cow, sync::OnceLock};
use tantivy_tokenizer_api::{Token, TokenStream, Tokenizer};
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

pub const STANDARD: &str = "argus_std";
pub const JAPANESE: &str = "argus_ja";
pub const CJK: &str = "argus_cjk";

mod unidic {
  lindera_dictionary::embedded_dictionary!("/lindera-unidic", UniDicLoader);
}

pub const UNIDIC_NOTICE: &str = include_str!(concat!(
  env!("LINDERA_WORK_DIR"),
  "/lindera-unidic/NOTICE.txt"
));

pub fn normalize(text: &str) -> String {
  let mut normalized = String::with_capacity(text.len());
  for c in text.nfkc() {
    push_normalized(c, &mut normalized);
  }
  normalized
}

/// The context-free map `normalize` applies to each NFKC character.
fn push_normalized(c: char, normalized: &mut String) {
  match c {
    '\u{fe0e}' | '\u{fe0f}' => (),
    '\u{30f7}'..='\u{30fa}' => {
      normalized.push(char::from_u32(u32::from(c) - 0x30f7 + 0x308f).expect("hiragana"));
      normalized.push('\u{3099}');
    }
    '\u{30a1}'..='\u{30f6}' | '\u{30fd}'..='\u{30fe}' => {
      normalized.push(char::from_u32(u32::from(c) - 0x60).expect("hiragana"));
    }
    c => normalized.extend(c.to_lowercase()),
  }
}

pub fn is_cjk(c: char) -> bool {
  matches!(
    c.script(),
    Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul | Script::Bopomofo
  ) || matches!(c, 'ー' | 'ｰ')
}

pub fn contains_cjk(text: &str) -> bool {
  text.chars().any(is_cjk)
}

/// Offsets refer to the original input even when NFKC expands a grapheme.
struct Normalized<'a> {
  original: &'a str,
  text: Cow<'a, str>,
  offsets: Option<Vec<(usize, usize)>>,
}

impl<'a> Normalized<'a> {
  fn new(original: &'a str) -> Self {
    let text = normalize(original);
    if text == original {
      return Self {
        original,
        text: Cow::Borrowed(original),
        offsets: None,
      };
    }
    let mut by_grapheme = String::with_capacity(text.len());
    let mut offsets = Vec::with_capacity(text.len());
    for (from, grapheme) in original.grapheme_indices(true) {
      let normalized = normalize(grapheme);
      by_grapheme.push_str(&normalized);
      offsets.extend(std::iter::repeat_n(
        (from, from + grapheme.len()),
        normalized.len(),
      ));
    }
    // NFKC can compose across original grapheme boundaries (compatibility
    // Hangul Jamo). Use the whole source span when no exact mapping exists.
    if by_grapheme != text {
      offsets = vec![(0, original.len()); text.len()];
    }
    Self {
      original,
      text: Cow::Owned(text),
      offsets: Some(offsets),
    }
  }

  fn token(&self, from: usize, to: usize, position: usize) -> Token {
    let (offset_from, offset_to) = self
      .offsets
      .as_ref()
      .map_or((from, to), |offsets| (offsets[from].0, offsets[to - 1].1));
    debug_assert!(offset_to <= self.original.len());
    Token {
      offset_from,
      offset_to,
      position,
      text: self.text[from..to].to_owned(),
      position_length: 1,
    }
  }
}

#[derive(Clone, Default)]
pub struct StandardTokenizer;

#[derive(Clone, Default)]
pub struct CjkTokenizer;

/// Query counterpart of CjkTokenizer. Each CJK run uses its bigrams, with
/// a unigram only for a run of length one.
#[derive(Clone, Default)]
pub struct CjkQueryTokenizer;

#[derive(Clone)]
pub struct JapaneseTokenizer(Segmenter);

impl JapaneseTokenizer {
  pub fn new() -> anyhow::Result<Self> {
    static SEGMENTER: OnceLock<Result<Segmenter, ()>> = OnceLock::new();
    let segmenter = SEGMENTER
      .get_or_init(|| {
        unidic::load()
          .map(|dictionary| Segmenter::new(Mode::Normal, dictionary, None))
          .map_err(|_| ())
      })
      .as_ref()
      .map_err(|_| anyhow::anyhow!("cannot load embedded UniDic"))?;
    Ok(Self(segmenter.clone()))
  }
}

pub struct Tokens {
  pending: std::vec::IntoIter<Token>,
  current: Token,
}

impl From<Vec<Token>> for Tokens {
  fn from(tokens: Vec<Token>) -> Self {
    Self {
      pending: tokens.into_iter(),
      current: Token::default(),
    }
  }
}

impl TokenStream for Tokens {
  fn advance(&mut self) -> bool {
    if let Some(token) = self.pending.next() {
      self.current = token;
      true
    } else {
      false
    }
  }
  fn token(&self) -> &Token {
    &self.current
  }
  fn token_mut(&mut self) -> &mut Token {
    &mut self.current
  }
}

impl Tokenizer for StandardTokenizer {
  type TokenStream<'a> = Tokens;

  fn token_stream(&mut self, text: &str) -> Tokens {
    split(&Normalized::new(text), None).into()
  }
}

impl Tokenizer for CjkTokenizer {
  type TokenStream<'a> = Tokens;

  fn token_stream(&mut self, text: &str) -> Tokens {
    split(&Normalized::new(text), Some(true)).into()
  }
}

impl Tokenizer for CjkQueryTokenizer {
  type TokenStream<'a> = Tokens;

  fn token_stream(&mut self, text: &str) -> Tokens {
    split(&Normalized::new(text), Some(false)).into()
  }
}

impl Tokenizer for JapaneseTokenizer {
  type TokenStream<'a> = Tokens;

  fn token_stream(&mut self, text: &str) -> Tokens {
    let text = Normalized::new(text);
    match self.0.segment(Cow::Borrowed(text.text.as_ref())) {
      Ok(tokens) => tokens
        .into_iter()
        .filter(|token| !token.surface.trim().is_empty())
        .enumerate()
        .map(|(pos, token)| text.token(token.byte_start, token.byte_end, pos))
        .collect::<Vec<_>>()
        .into(),
      Err(_) => split(&text, Some(false)).into(),
    }
  }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TokenClass {
  Skip,
  Cjk,
  Word,
  Symbol,
}

fn token_class(grapheme: &str) -> TokenClass {
  let first = grapheme
    .chars()
    .next()
    .expect("a grapheme has at least one scalar");
  if first.is_whitespace() || first.is_control() {
    if grapheme
      .chars()
      .all(|c| c.is_whitespace() || c.is_control())
    {
      TokenClass::Skip
    } else {
      // NFKC can turn a visible spacing mark into a space with a mark.
      TokenClass::Symbol
    }
  } else if is_cjk(first) {
    TokenClass::Cjk
  } else if first.is_alphanumeric() && !grapheme.ends_with('\u{20e3}') {
    TokenClass::Word
  } else {
    TokenClass::Symbol
  }
}

fn split(text: &Normalized<'_>, cjk_unigrams: Option<bool>) -> Vec<Token> {
  let mut graphemes = text.text.grapheme_indices(true).peekable();
  let end = text.text.len();
  let mut position = 0;
  let mut tokens = Vec::new();

  while let Some((from, grapheme)) = graphemes.next() {
    let class = token_class(grapheme);
    if class == TokenClass::Skip {
      continue;
    }
    if let Some(unigrams) = cjk_unigrams
      && class == TokenClass::Cjk
    {
      let mut first = from;
      while let Some((second, next)) = graphemes.next_if(|(_, g)| token_class(g) == class) {
        if unigrams {
          tokens.push(text.token(first, second, position));
        }
        tokens.push(text.token(first, second + next.len(), position));
        position += 1;
        first = second;
      }
      if unigrams || first == from {
        let to = graphemes.peek().map_or(end, |(offset, _)| *offset);
        tokens.push(text.token(first, to, position));
      }
      // Reserve the last grapheme's position even in query mode.
    } else {
      if matches!(class, TokenClass::Word | TokenClass::Cjk) {
        while graphemes
          .next_if(|(_, g)| token_class(g) == class)
          .is_some()
        {}
      }
      let to = graphemes.peek().map_or(end, |(offset, _)| *offset);
      tokens.push(text.token(from, to, position));
    }
    position += 1;
  }
  tokens
}
