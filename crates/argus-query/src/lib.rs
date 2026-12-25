mod date;
mod feed;
pub mod geo;
mod parser;
mod range;
mod reactions;
mod synonyms;

use std::fmt::{self, Write};

use argus_nostr::{Address, EventId, Pubkey};
use serde::{Deserialize, Serialize};

pub use date::{Ago, Day, Instant, Time};
pub use feed::{
  Definition, Definitions, FeedError, IGNORED_FEED_MODIFIERS, MAX_CONDITIONS, MAX_DEFINITION_BYTES,
  MAX_FEEDS, MAX_NESTING,
};
pub use geo::Geo;
pub use parser::{UNKNOWN_OPERATOR, parse};
pub use range::Range;
pub use reactions::{REACTION_STEPS, ReactionCount, Reactions};
pub use synonyms::Synonyms;

pub const GRAMMAR_VERSION: u8 = 10;
/// The characters of a query, not counting the values of `feed:`, `in:` and `me:`.
pub const MAX_SCALARS: usize = 256;
/// The characters of a query with those.
pub const MAX_SCALARS_WITH_FEEDS: usize = 1_024;
pub const MAX_BYTES: usize = 1_024;
/// How deep `offset:` pages may reach: `offset` plus the page size stays within this many results.
pub const MAX_DEPTH: u16 = 1_000;
/// A named feed (NIP-FE): a saved search that others can use.
pub const FEED_KIND: u16 = 31890;
/// Lists of people (NIP-51): follow sets and starter packs.
pub const LIST_KINDS: [u16; 2] = [30000, 39089];

/// Whether `address` can be a list of people for `in:`. A kind 30000 named `mute` is a mute list in
/// its old form (NIP-51), so the people its owner does not want to read.
pub fn is_people_list(address: &Address) -> bool {
  LIST_KINDS.contains(&address.kind())
    && (address.kind(), address.identifier()) != (LIST_KINDS[0], "mute")
}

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
  /// `"A B"~N` (grammar 5): the quote's tokens in order with at most N further tokens (a CJK
  /// character, or a word of other scripts) among them in total.
  Near(Near),
  From(Author),
  Mention(Reference),
  Reply(Reference),
  Kind(u16),
  Tag(String),
  Since(Time),
  Until(Time),
  Has(Media),
  Site(String),
  /// `include:<value>`. `include:spam` is a modifier ([`ParsedQuery::include_spam`]); other
  /// values are ignored with a warning.
  Include(String),
  /// `language:<ISO 639-1>` (synonym `lang:`): a lowercase two-letter code.
  Language(String),
  /// `following:<npub|hex|nip05>`: posts by the pubkeys of the author's newest kind 3.
  Following(Author),
  /// `in:<naddr>` (grammar 10): posts by the members of a list ([`is_people_list`]).
  In(Address),
  /// `nsfw:true|false`, a modifier ([`ParsedQuery::nsfw`]).
  Nsfw(bool),
  Sentiment(String),
  Domain(String),
  Mode(Mode),
  Sort(Sort),
  /// Results to skip (`offset:`), a page of a ranked list; below [`MAX_DEPTH`].
  Offset(u16),
  Live(bool),
  /// `is:reply` (grammar 5): the post replies to something (it has a `reply_to` reference).
  Is(Is),
  /// `thread:<note|nevent|hex>` (grammar 5): the root post and every post whose root it is.
  Thread(EventId),
  /// `nost*` (grammar 6): a word starting with the stem, which is Latin letters or digits
  /// (normalized, lowercase), at least [`MIN_PREFIX`] of them.
  Prefix(String),
  /// `t:nost*` (grammar 6): a hashtag starting with the stem (any case), at least [`MIN_PREFIX`]
  /// characters.
  TagPrefix(String),
  /// Two words, quotes or OR groups of them near each other (grammar 6): `A BEFORE B`,
  /// `A -AROUND n B`, and `A AROUND n B` where it is not a [`Predicate::Near`].
  Proximity(Proximity),
  /// `similar:<note|nevent|hex>` (grammar 6): posts like the given one, by meaning when the
  /// server has vectors and by its words otherwise. One-shot only.
  Similar(EventId),
  /// `len:>=280` (grammar 7): the characters of the text as written, URLs included.
  Len(Range),
  /// `pow:>=20` (grammar 7): the proof of work the post commits to (NIP-13).
  Pow(Range),
  /// `images:>=2` (grammar 7): how many images the post has.
  Images(Range),
  /// `title:word`, `title:"a b"` (grammar 7; synonym `subject:`): a phrase in the title.
  Title(String),
  /// `quote:<note|nevent|naddr|hex>` (grammar 7): posts that quote this one.
  Quoting(Reference),
  /// `emoji:<shortcode>` (grammar 7, NIP-30), in any case.
  Emoji(String),
  /// `client:<name>` (grammar 7, NIP-89), folded ([`argus_text::fold_key`]).
  Client(String),
  /// `via:<protocol>` (grammar 7, NIP-48), folded.
  Via(String),
  /// `label:<value>`, `label:<namespace>/<value>` (grammar 7, NIP-32), in any case: labels the
  /// author put on the post.
  Label(String),
  /// `geo:<geohash>`, `geo:<geohash>~<radius>` (grammar 7).
  Geo(Geo),
  /// `url:<host>/<path>` (grammar 7): a host, or the start of a URL ([`argus_text::url_key`]).
  Url(String),
  /// `likes:>=10`, `reposts:<5`, `zaps:`, `replies:` (grammar 8): how many people reacted, against
  /// one of [`REACTION_STEPS`]. One-shot only.
  Reactions(Reactions),
  /// `per_author:<1..=10>` (grammar 7), a modifier: at most this many posts of one author.
  PerAuthor(u8),
  /// `feed:<naddr>` (grammar 9): the search that a named feed ([`FEED_KIND`]) describes.
  Feed(Address),
  /// `me:<npub|hex|nip05>` (grammar 9), a modifier: who `me` is in `from:me`, `to:me` and
  /// `following:me`, also those of a feed.
  Me(Author),
}

/// The most posts of one author `per_author:` can ask for.
pub const MAX_PER_AUTHOR: u8 = 10;

/// The fewest letters of a prefix stem (`nost*`, `t:nos*`).
pub const MIN_PREFIX: usize = 3;

/// A proximity of two sides (grammar 6). Each side is one word or quote, or an OR group of them
/// (`(東京 OR 大阪) AROUND 3 タワー`); a quote is a phrase.
#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct Proximity {
  /// Word or quote predicates only.
  pub left: Vec<Predicate>,
  pub right: Vec<Predicate>,
  pub relation: Relation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Relation {
  /// `A AROUND n B`: both, in either order, with at most n tokens between them.
  Around(u8),
  /// `A BEFORE B` / `A BEFORE n B`: A and later B, with at most n tokens between them if given.
  Before(Option<u8>),
  /// `A -AROUND n B`: an A with no B within n tokens of it.
  NotNear(u8),
}

impl Proximity {
  /// The texts of one side.
  pub fn texts(side: &[Predicate]) -> impl Iterator<Item = &str> {
    side.iter().filter_map(|predicate| match predicate {
      Predicate::Word(text) | Predicate::Quote(text) => Some(text.as_str()),
      _ => None,
    })
  }
}

/// The largest `~N` of a proximity quote.
pub const MAX_SLOP: u8 = 10;

#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct Near {
  pub text: String,
  /// 1..=[`MAX_SLOP`].
  pub slop: u8,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Is {
  Reply,
  /// `is:bot` (grammar 6 addendum): the author's newest profile (kind 0) says `"bot": true`
  /// (NIP-24), from serve's list of such authors.
  Bot,
  /// `is:quote` (grammar 7): the post quotes another one.
  Quote,
  /// `is:bridged` (grammar 7): the post came from another protocol (NIP-48).
  Bridged,
}

impl Is {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Reply => "reply",
      Self::Bot => "bot",
      Self::Quote => "quote",
      Self::Bridged => "bridged",
    }
  }
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Author {
  Pubkey(Pubkey),
  Nip05(Nip05),
  /// The person `me:` names, until [`ParsedQuery::expand`].
  Me,
}

/// The canonical text.
impl fmt::Display for Author {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Pubkey(key) => f.write_str(&key.to_hex()),
      Self::Nip05(id) => write!(f, "{}@{}", id.name, id.domain),
      Self::Me => f.write_str("me"),
    }
  }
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
  /// `to:` / `mention:` with a NIP-05 identifier (grammar 5), resolved to a pubkey like `from:`.
  Nip05(Nip05),
  /// As [`Author::Me`].
  Me,
}

impl Reference {
  /// The index term of the reference; None for a NIP-05 identifier (resolve it first) and `me`.
  pub fn index_key(&self) -> Option<String> {
    Some(match self {
      Self::Pubkey(key) => format!("p:{}", key.to_hex()),
      Self::Event(id) => format!("e:{}", id.to_hex()),
      Self::Address(addr) => format!("a:{}", addr.to_wire()),
      Self::External(value) => format!("i:{value}"),
      Self::Nip05(_) | Self::Me => return None,
    })
  }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
  Image,
  Video,
  Url,
  /// Grammar 7, as the three below.
  Audio,
  /// A content warning (NIP-36).
  Cw,
  /// A custom emoji (NIP-30).
  Emoji,
  Hashtag,
}

impl Media {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Image => "image",
      Self::Video => "video",
      Self::Url => "url",
      Self::Audio => "audio",
      Self::Cw => "cw",
      Self::Emoji => "emoji",
      Self::Hashtag => "hashtag",
    }
  }
}

/// How the words of a query are matched (`mode:`): as keywords (the default), by meaning
/// (`semantic`: ruri-v3 vectors, the words rank and the operators filter), or keywords first and
/// meaning after them (`hybrid`). Answered by serve's semantic search (design §7.2).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
  Keyword,
  Hybrid,
  Semantic,
}

impl Mode {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Keyword => "keyword",
      Self::Hybrid => "hybrid",
      Self::Semantic => "semantic",
    }
  }
}

/// Result order (`sort:`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
  /// `created_at` descending (the default).
  Newest,
  /// Relevance score descending.
  Relevance,
  /// Most reactions first (grammar 8).
  Top,
  /// Many reactions and recent first (grammar 8).
  Hot,
}

impl Sort {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Newest => "newest",
      Self::Relevance => "relevance",
      Self::Top => "top",
      Self::Hot => "hot",
    }
  }
}

/// A word that looks like an operator whose key the grammar does not know (`author:x` before
/// add-ons C, `colour:red`). It is searched as a word; this only explains it (warning
/// [`UNKNOWN_OPERATOR`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UnknownOperator {
  /// The key as typed, without the colon.
  pub key: String,
  /// The key and its colon in the input (UTF-8 bytes, end excluded).
  pub span: Span,
  /// The canonical key nearest to it (a typo or a synonym of one), if any.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub suggestion: Option<&'static str>,
  /// The key is planned but not supported yet (`likes:`).
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub planned: bool,
}

pub struct ParsedQuery {
  pub ast: Expr,
  pub warnings: Vec<&'static str>,
  /// Words that look like operators of unknown keys, in input order.
  pub unknown_operators: Vec<UnknownOperator>,
  /// Words that also find others, after [`Self::expand_synonyms`].
  pub synonyms: Vec<Synonyms>,
  pub nip05: Vec<Nip05>,
  pub live: Option<bool>,
  /// The `mode:` key, when given.
  pub mode: Option<Mode>,
  /// The `sort:` key, when given.
  pub sort: Option<Sort>,
  /// The `offset:` key, when given.
  pub offset: Option<u16>,
  /// `include:spam` was given (turns off the default spam filter).
  pub include_spam: bool,
  /// The `nsfw:` key, when given.
  pub nsfw: Option<bool>,
  /// The post of `similar:` (grammar 6), when given.
  pub similar: Option<EventId>,
  /// The `per_author:` key (grammar 7), when given.
  pub per_author: Option<u8>,
  /// The `me:` key (grammar 9), when given.
  pub me: Option<Author>,
  /// Where the `feed:` terms were, after [`Self::expand`].
  pub(crate) feed_spans: Vec<Span>,
  /// The query as typed asks for `kind:31890` (not negated). Feeds are texts of strangers, so no
  /// other search returns them.
  pub names_feeds: bool,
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
  /// Whether the search tree drops this predicate: a modifier, or a key the search ignores.
  pub fn ignored(&self) -> bool {
    self.warning().is_some() || self.is_modifier()
  }

  /// Whether the predicate needs fields that event indexes before mapping 7 do not have.
  pub fn needs_mapping_7(&self) -> bool {
    matches!(
      self,
      Self::Len(_)
        | Self::Pow(_)
        | Self::Images(_)
        | Self::Title(_)
        | Self::Quoting(_)
        | Self::Emoji(_)
        | Self::Client(_)
        | Self::Via(_)
        | Self::Label(_)
        | Self::Geo(_)
        | Self::Url(_)
        | Self::Reactions(_)
        | Self::Sort(Sort::Top | Sort::Hot)
        | Self::Is(Is::Quote | Is::Bridged)
        | Self::Has(Media::Audio | Media::Cw | Media::Emoji | Media::Hashtag)
    )
  }

  /// Whether the predicate asks for reaction counts, which a server may not have.
  pub fn needs_reaction_counts(&self) -> bool {
    matches!(self, Self::Reactions(_) | Self::Sort(Sort::Top | Sort::Hot))
  }

  /// A query modifier: it sets how the whole query is answered, is not matched, may stand only
  /// where `sort:` may, and does not count toward the operator limit (grammar 4).
  pub fn is_modifier(&self) -> bool {
    match self {
      Self::Mode(_)
      | Self::Sort(_)
      | Self::Offset(_)
      | Self::Live(_)
      | Self::Nsfw(_)
      | Self::PerAuthor(_)
      | Self::Me(_) => true,
      Self::Include(value) => value == "spam",
      _ => false,
    }
  }

  fn warning(&self) -> Option<&'static str> {
    Some(match self {
      Self::Include(value) if value != "spam" => "ignored_include",
      // no score is stored yet, so nothing is hidden
      Self::Nsfw(false) => "ignored_nsfw",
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
      Self::Near(near) => {
        render_value(output, &near.text, true);
        write!(output, "~{}", near.slop).expect("writing to String succeeds");
        return;
      }
      Self::Prefix(stem) => {
        output.push_str(stem);
        output.push('*');
        return;
      }
      Self::Proximity(proximity) => {
        proximity.render(output);
        return;
      }
      Self::From(author) => ("from", author.to_string()),
      Self::Mention(Reference::Pubkey(key)) => ("to", key.to_hex()),
      Self::Mention(Reference::Nip05(id)) => ("to", format!("{}@{}", id.name, id.domain)),
      Self::Mention(Reference::Me) => ("to", "me".into()),
      Self::Mention(reference) => ("to", reference.index_key().unwrap_or_default()),
      Self::Reply(Reference::Event(id)) => ("reply", id.to_hex()),
      Self::Reply(reference) => ("reply", reference.index_key().unwrap_or_default()),
      Self::Kind(value) => ("kind", value.to_string()),
      Self::Tag(value) => ("t", value.clone()),
      Self::Since(date) => ("since", date.to_string()),
      Self::Until(date) => ("until", date.to_string()),
      Self::Has(media) => ("has", media.as_str().into()),
      Self::Site(value) => ("site", value.clone()),
      Self::Include(value) => ("include", value.clone()),
      Self::Language(value) => ("language", value.clone()),
      Self::Following(author) => ("following", author.to_string()),
      Self::In(address) => ("in", format!("a:{}", address.to_wire())),
      Self::Me(author) => ("me", author.to_string()),
      Self::Feed(address) => ("feed", format!("a:{}", address.to_wire())),
      Self::Nsfw(value) => ("nsfw", value.to_string()),
      Self::Sentiment(value) => ("sentiment", value.clone()),
      Self::Domain(value) => ("domain", value.clone()),
      Self::Mode(mode) => ("mode", mode.as_str().into()),
      Self::Sort(sort) => ("sort", sort.as_str().into()),
      Self::Offset(value) => ("offset", value.to_string()),
      Self::Live(value) => ("live", value.to_string()),
      Self::Is(value) => ("is", value.as_str().into()),
      Self::Thread(id) => ("thread", id.to_hex()),
      Self::TagPrefix(stem) => ("t", format!("{stem}*")),
      Self::Similar(id) => ("similar", id.to_hex()),
      Self::Len(range) => ("len", range.to_string()),
      Self::Pow(range) => ("pow", range.to_string()),
      Self::Images(range) => ("images", range.to_string()),
      Self::Title(text) => ("title", text.clone()),
      Self::Quoting(Reference::Event(id)) => ("quote", id.to_hex()),
      Self::Quoting(reference) => ("quote", reference.index_key().unwrap_or_default()),
      Self::Emoji(name) => ("emoji", name.clone()),
      Self::Client(name) => ("client", name.clone()),
      Self::Via(protocol) => ("via", protocol.clone()),
      Self::Label(label) => ("label", label.clone()),
      Self::Geo(geo) => ("geo", geo.to_string()),
      Self::Url(url) => ("url", url.clone()),
      Self::Reactions(reactions) => (reactions.count.as_str(), reactions.to_string()),
      Self::PerAuthor(count) => ("per_author", count.to_string()),
    };
    write!(output, "{key}:").expect("writing to String succeeds");
    render_value(output, &value, false);
  }
}

impl Proximity {
  fn render(&self, output: &mut String) {
    let side = |output: &mut String, side: &[Predicate]| {
      if side.len() > 1 {
        output.push('(');
      }
      for (i, predicate) in side.iter().enumerate() {
        if i > 0 {
          output.push_str(" OR ");
        }
        predicate.render(output);
      }
      if side.len() > 1 {
        output.push(')');
      }
    };
    side(output, &self.left);
    match self.relation {
      Relation::Around(n) => write!(output, " AROUND {n} "),
      Relation::Before(None) => write!(output, " BEFORE "),
      Relation::Before(Some(n)) => write!(output, " BEFORE {n} "),
      Relation::NotNear(n) => write!(output, " -AROUND {n} "),
    }
    .expect("writing to String succeeds");
    side(output, &self.right);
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

/// The canonical text of `expr` (as [`ParsedQuery::canonical`] renders a whole query).
pub fn render(expr: &Expr) -> String {
  let mut output = String::new();
  expr.render(&mut output, 0);
  output
}

impl Expr {
  /// Whether the query asks for reaction counts ([`Predicate::Reactions`]).
  pub fn counts_reactions(&self) -> bool {
    match &self.kind {
      ExprKind::And { children } | ExprKind::Or { children } => {
        children.iter().any(Self::counts_reactions)
      }
      ExprKind::Not { child } => child.counts_reactions(),
      ExprKind::Predicate { predicate } => matches!(predicate, Predicate::Reactions(_)),
    }
  }

  fn render(&self, output: &mut String, parent: u8) {
    let precedence = match &self.kind {
      ExprKind::Or { .. } => 1,
      ExprKind::And { .. } => 2,
      ExprKind::Not { .. } => 3,
      // `a BEFORE b` is several tokens: parenthesised under a negation
      ExprKind::Predicate {
        predicate: Predicate::Proximity(_),
      } => 2,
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
