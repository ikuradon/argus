mod date;
mod parser;

use std::fmt::{self, Write};

use argus_nostr::{Address, EventId, Pubkey};
use serde::{Deserialize, Serialize};

pub use date::Day;
pub use parser::parse;

pub const GRAMMAR_VERSION: u8 = 3;
pub const MAX_SCALARS: usize = 256;
pub const MAX_BYTES: usize = 1_024;
/// How deep `offset:` pages may reach: `offset` plus the page size stays within this many results.
pub const MAX_DEPTH: u16 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Span {
  pub start: usize,
  pub end: usize,
}

#[derive(Debug, thiserror::Error, Serialize)]
#[error("{code}")]
pub struct QueryError {
  pub code: &'static str,
  pub span: Span,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct Expr {
  #[serde(flatten)]
  pub kind: ExprKind,
  #[serde(skip)]
  pub span: Span,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExprKind {
  And { children: Vec<Expr> },
  Or { children: Vec<Expr> },
  Not { child: Box<Expr> },
  Predicate { predicate: Predicate },
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Predicate {
  Word(String),
  Quote(String),
  From(Author),
  Mention(Reference),
  Reply(Reference),
  Kind(u16),
  Tag(String),
  Since(Day),
  Until(Day),
  Has(Media),
  Site(String),
  Include(String),
  Language(String),
  Nsfw(String),
  Sentiment(String),
  Domain(String),
  Mode(Mode),
  Sort(Sort),
  /// Results to skip (`offset:`), a page of a ranked list; below [`MAX_DEPTH`].
  Offset(u16),
  Live(bool),
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Author {
  Pubkey(Pubkey),
  Nip05(Nip05),
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Deserialize, Serialize)]
pub struct Nip05 {
  pub name: String,
  pub domain: String,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Reference {
  Pubkey(Pubkey),
  Event(EventId),
  Address(Address),
  External(String),
}

impl Reference {
  pub fn index_key(&self) -> String {
    match self {
      Self::Pubkey(key) => format!("p:{}", key.to_hex()),
      Self::Event(id) => format!("e:{}", id.to_hex()),
      Self::Address(addr) => format!("a:{}", addr.to_wire()),
      Self::External(value) => format!("i:{value}"),
    }
  }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
  Image,
  Video,
  Url,
}

impl Media {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Image => "image",
      Self::Video => "video",
      Self::Url => "url",
    }
  }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
  Keyword,
}

/// Result order (`sort:`). Only the OpenSearch backend orders by it; the tantivy backend
/// ignores it like `mode:keyword`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
  /// `created_at` descending (the default).
  Newest,
  /// Relevance score descending.
  Relevance,
}

impl Sort {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Newest => "newest",
      Self::Relevance => "relevance",
    }
  }
}

pub struct ParsedQuery {
  pub ast: Expr,
  pub warnings: Vec<&'static str>,
  pub nip05: Vec<Nip05>,
  pub live: Option<bool>,
  /// The `sort:` key, when given.
  pub sort: Option<Sort>,
  /// The `offset:` key, when given.
  pub offset: Option<u16>,
  canonical: String,
}

impl fmt::Debug for ParsedQuery {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("ParsedQuery([redacted])")
  }
}

impl ParsedQuery {
  pub fn canonical(&self) -> &str {
    &self.canonical
  }
}

impl Predicate {
  pub fn ignored(&self) -> bool {
    self.warning().is_some()
      || matches!(
        self,
        Self::Mode(_) | Self::Sort(_) | Self::Offset(_) | Self::Live(_)
      )
  }

  fn warning(&self) -> Option<&'static str> {
    Some(match self {
      Self::Include(_) => "ignored_include",
      Self::Language(_) => "ignored_language",
      Self::Nsfw(_) => "ignored_nsfw",
      Self::Sentiment(_) => "ignored_sentiment",
      Self::Domain(_) => "ignored_domain",
      // abolished: a search in newest order stays open anyway (accepted for old links)
      Self::Live(_) => "ignored_live",
      _ => return None,
    })
  }

  fn render(&self, output: &mut String) {
    let (key, value) = match self {
      Self::Word(word) => {
        output.push_str(word);
        return;
      }
      Self::Quote(quote) => {
        render_value(output, quote, true);
        return;
      }
      Self::From(Author::Pubkey(key)) => ("from", key.to_hex()),
      Self::From(Author::Nip05(id)) => ("from", format!("{}@{}", id.name, id.domain)),
      Self::Mention(Reference::Pubkey(key)) => ("to", key.to_hex()),
      Self::Mention(reference) => ("to", reference.index_key()),
      Self::Reply(Reference::Event(id)) => ("reply", id.to_hex()),
      Self::Reply(reference) => ("reply", reference.index_key()),
      Self::Kind(value) => ("kind", value.to_string()),
      Self::Tag(value) => ("t", value.clone()),
      Self::Since(date) => ("since", date.to_string()),
      Self::Until(date) => ("until", date.to_string()),
      Self::Has(media) => ("has", media.as_str().into()),
      Self::Site(value) => ("site", value.clone()),
      Self::Include(value) => ("include", value.clone()),
      Self::Language(value) => ("language", value.clone()),
      Self::Nsfw(value) => ("nsfw", value.clone()),
      Self::Sentiment(value) => ("sentiment", value.clone()),
      Self::Domain(value) => ("domain", value.clone()),
      Self::Mode(Mode::Keyword) => ("mode", "keyword".into()),
      Self::Sort(sort) => ("sort", sort.as_str().into()),
      Self::Offset(value) => ("offset", value.to_string()),
      Self::Live(value) => ("live", value.to_string()),
    };
    write!(output, "{key}:").expect("writing to String succeeds");
    render_value(output, &value, false);
  }
}

fn render_value(output: &mut String, value: &str, quoted: bool) {
  if !quoted && value.chars().all(parser::word_char) {
    output.push_str(value);
    return;
  }
  output.push('"');
  for c in value.chars() {
    if matches!(c, '"' | '\\') {
      output.push('\\');
    }
    output.push(c);
  }
  output.push('"');
}

impl Expr {
  fn render(&self, output: &mut String, parent: u8) {
    let precedence = match &self.kind {
      ExprKind::Or { .. } => 1,
      ExprKind::And { .. } => 2,
      ExprKind::Not { .. } => 3,
      ExprKind::Predicate { .. } => 4,
    };
    if precedence < parent {
      output.push('(');
    }
    match &self.kind {
      ExprKind::Or { children } | ExprKind::And { children } => {
        let separator = if precedence == 1 { " OR " } else { " " };
        for (i, child) in children.iter().enumerate() {
          if i > 0 {
            output.push_str(separator);
          }
          child.render(output, precedence);
        }
      }
      ExprKind::Not { child } => {
        output.push('-');
        child.render(output, precedence + 1);
      }
      ExprKind::Predicate { predicate } => predicate.render(output),
    }
    if precedence < parent {
      output.push(')');
    }
  }
}
