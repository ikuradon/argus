//! Named feeds (grammar 9): `feed:<naddr>` stands for the search another event (kind 31890,
//! NIP-FE) describes, and `me` for the person `me:` names.
//!
//! [`Definition::compile`] reads the `feed` tag of an event into a tree of this grammar, or
//! refuses it whole: a feed is never answered in part. [`ParsedQuery::expand`] then puts the
//! definitions, which the caller has read, in place of the `feed:` terms. A feed is written by a
//! stranger, so all work here is bounded by [`MAX_CONDITIONS`], not by what the definitions say.

use std::collections::BTreeMap;

use argus_nostr::{Address, Pubkey};
use serde_json::Value;

use crate::{
  Ago, Author, Expr, ExprKind, Instant, Mode, Nip05, ParsedQuery, Predicate, Proximity, QueryError,
  Reference, Sort, Span, Time,
  parser::{MAX_NIP05, combine, positive, visit},
};

/// The longest `feed` tag value read, in bytes.
pub const MAX_DEFINITION_BYTES: usize = 8 * 1024;
/// How deep feeds may use feeds; the one named in the query is the first.
pub const MAX_NESTING: usize = 3;
/// The conditions a query may have once its feeds are in it.
pub const MAX_CONDITIONS: usize = 64;
/// The most distinct feeds of one request.
pub const MAX_FEEDS: usize = 8;
/// The warning when a feed says how to sort or filter and the query cannot follow it.
pub const IGNORED_FEED_MODIFIERS: &str = "ignored_feed_modifiers";
/// How deep the lists of a definition may nest.
const MAX_LISTS: usize = 8;
/// How deep the tree may be with the feeds in it.
const MAX_TREE: usize = 12;
/// 9999-12-31T23:59:59Z, the last time that can be written.
const MAX_UNIX: i64 = 253_402_300_799;
const NOWHERE: Span = Span { start: 0, end: 0 };

/// Why a feed cannot be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedError {
  /// There is no such feed now.
  NotFound,
  /// It is broken, says nothing, or only what it does not want.
  Invalid,
  /// It asks for something this search cannot do.
  Unsupported,
  TooLarge,
}

impl FeedError {
  pub fn code(self) -> &'static str {
    match self {
      Self::NotFound => "feed_not_found",
      Self::Invalid => "invalid_feed",
      Self::Unsupported => "unsupported_feed",
      Self::TooLarge => "feed_too_large",
    }
  }
}

/// How a feed wants to be answered; the query it is used in may say otherwise.
#[derive(Clone, Default, Eq, PartialEq)]
struct Modifiers {
  mode: Option<Mode>,
  sort: Option<Sort>,
  per_author: Option<u8>,
  include_spam: bool,
  nsfw: Option<bool>,
}

/// A feed that can be used. It may still name other feeds.
pub struct Definition {
  expr: Expr,
  modifiers: Modifiers,
  /// It has modifiers that hold for a part of it only, or that a feed cannot set.
  dropped: bool,
}

impl std::fmt::Debug for Definition {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Definition([redacted])")
  }
}

/// Definitions by address; every feed that [`ParsedQuery::feeds`] and [`Definition::feeds`] name
/// and that was read. One that is missing counts as not found.
pub type Definitions = BTreeMap<Address, Result<Definition, FeedError>>;

/// What a list of a definition selects.
enum Part {
  Everything,
  Expr(Expr),
}

struct Compiler<'a> {
  /// Whether a relay URL means this server.
  own_relay: &'a dyn Fn(&str) -> bool,
  /// Conditions that may still be added.
  room: usize,
  /// `search` strings read.
  searches: usize,
  modifiers: Modifiers,
  dropped: bool,
}

impl Definition {
  /// Read the value of a `feed` tag.
  pub fn compile(value: &str, own_relay: &dyn Fn(&str) -> bool) -> Result<Self, FeedError> {
    if value.len() > MAX_DEFINITION_BYTES {
      return Err(FeedError::Invalid);
    }
    let value: Value = serde_json::from_str(value).map_err(|_| FeedError::Invalid)?;
    let mut compiler = Compiler {
      own_relay,
      room: MAX_CONDITIONS,
      searches: 0,
      modifiers: Modifiers::default(),
      dropped: false,
    };
    let Part::Expr(expr) = compiler.part(&value, 1, true)? else {
      return Err(FeedError::Invalid);
    };
    if positive(&expr, true) != Some(true) {
      return Err(FeedError::Invalid);
    }
    let mut dropped = compiler.dropped;
    let mut modifiers = compiler.modifiers;
    if compiler.searches > 1 && modifiers != Modifiers::default() {
      dropped = true;
      modifiers = Modifiers::default();
    }
    Ok(Self {
      expr,
      modifiers,
      dropped,
    })
  }

  /// The feeds this one uses, each once.
  pub fn feeds(&self) -> Vec<Address> {
    feeds(&self.expr)
  }
}

impl Compiler<'_> {
  /// `whole`: what the list says holds for all posts of the feed.
  fn part(&mut self, value: &Value, depth: usize, whole: bool) -> Result<Part, FeedError> {
    let list = value.as_array().ok_or(FeedError::Invalid)?;
    let (name, items) = list.split_first().ok_or(FeedError::Invalid)?;
    let name = name.as_str().ok_or(FeedError::Invalid)?;
    if depth > MAX_LISTS {
      return Err(FeedError::Invalid);
    }
    if name == "global" {
      return Ok(Part::Everything);
    }
    let known = matches!(
      name,
      "union"
        | "intersection"
        | "difference"
        | "search"
        | "kind"
        | "author"
        | "tag"
        | "created_at"
        | "scope"
        | "list"
        | "relay"
    );
    if !known {
      return Err(FeedError::Unsupported);
    }
    if items.is_empty() {
      return Err(FeedError::Invalid);
    }
    match name {
      "union" => {
        let mut parts = Vec::new();
        let mut everything = false;
        for item in items {
          match self.part(item, depth + 1, whole && items.len() == 1)? {
            Part::Expr(expr) => parts.push(expr),
            Part::Everything => everything = true,
          }
        }
        Ok(if everything {
          Part::Everything
        } else {
          Part::Expr(any(parts))
        })
      }
      "intersection" => {
        let mut parts = Vec::new();
        for item in items {
          if let Part::Expr(expr) = self.part(item, depth + 1, whole)? {
            parts.push(expr);
          }
        }
        Ok(all(parts))
      }
      "difference" => {
        let mut parts = Vec::new();
        for (i, item) in items.iter().enumerate() {
          match (self.part(item, depth + 1, whole && i == 0)?, i) {
            (Part::Expr(expr), 0) => parts.push(expr),
            (Part::Everything, 0) => {}
            (Part::Expr(expr), _) => parts.push(node(ExprKind::Not {
              child: Box::new(expr),
            })),
            // everything taken away
            (Part::Everything, _) => return Err(FeedError::Invalid),
          }
        }
        Ok(all(parts))
      }
      "search" => {
        let mut parts = Vec::new();
        for item in items {
          parts.push(self.search(item, whole && items.len() == 1)?);
        }
        Ok(Part::Expr(any(parts)))
      }
      "relay" => {
        let mut own = false;
        for item in items {
          own |= (self.own_relay)(item.as_str().ok_or(FeedError::Invalid)?);
        }
        // without it the feed would hold more than its author meant
        own
          .then_some(Part::Everything)
          .ok_or(FeedError::Unsupported)
      }
      "tag" => {
        let (name, values) = items.split_first().ok_or(FeedError::Invalid)?;
        let name = name.as_str().ok_or(FeedError::Invalid)?;
        if !matches!(name, "#t" | "#p") {
          return Err(FeedError::Unsupported);
        }
        self.values(values, |value| {
          let value = value.as_str()?;
          if name == "#p" {
            return Some(Predicate::Mention(Reference::Pubkey(pubkey(value)?)));
          }
          (!value.trim().is_empty()).then(|| Predicate::Tag(value.to_owned()))
        })
      }
      "kind" => self.values(items, |value| {
        Some(Predicate::Kind(value.as_u64()?.try_into().ok()?))
      }),
      "author" => self.values(items, |value| {
        Some(Predicate::From(Author::Pubkey(pubkey(value.as_str()?)?)))
      }),
      "list" => {
        let mut parts = Vec::new();
        for item in items {
          parts.push(self.list(item)?);
        }
        Ok(Part::Expr(any(parts)))
      }
      "scope" => {
        for item in items {
          match item.as_str() {
            Some("self" | "follows") => {}
            Some(_) => return Err(FeedError::Unsupported),
            None => return Err(FeedError::Invalid),
          }
        }
        self.values(items, |value| {
          Some(if value == "self" {
            Predicate::From(Author::Me)
          } else {
            Predicate::Following(Author::Me)
          })
        })
      }
      _ => {
        let mut parts = Vec::new();
        for item in items {
          match self.times(item)? {
            Part::Expr(expr) => parts.push(expr),
            Part::Everything => return Ok(Part::Everything),
          }
        }
        Ok(Part::Expr(any(parts)))
      }
    }
  }

  fn take(&mut self, conditions: usize) -> Result<(), FeedError> {
    self.room = self
      .room
      .checked_sub(conditions)
      .ok_or(FeedError::TooLarge)?;
    Ok(())
  }

  /// One of `values`.
  fn values(
    &mut self,
    values: &[Value],
    read: impl Fn(&Value) -> Option<Predicate>,
  ) -> Result<Part, FeedError> {
    if values.is_empty() {
      return Err(FeedError::Invalid);
    }
    self.take(values.len())?;
    let leaves = values
      .iter()
      .map(|value| read(value).map(leaf).ok_or(FeedError::Invalid))
      .collect::<Result<_, _>>()?;
    Ok(Part::Expr(any(leaves)))
  }

  /// `{"addresses": […], "mappings": [["p", ["author"]]]}`: the people of any of the lists. These
  /// kinds hold people (`p`) only, so other tags have nothing to map.
  fn list(&mut self, value: &Value) -> Result<Expr, FeedError> {
    let object = value.as_object().ok_or(FeedError::Invalid)?;
    if object
      .keys()
      .any(|key| !matches!(key.as_str(), "addresses" | "mappings"))
    {
      return Err(FeedError::Unsupported);
    }
    if let Some(mappings) = object.get("mappings") {
      let mut people = false;
      for mapping in mappings.as_array().ok_or(FeedError::Invalid)? {
        match mapping.as_array().map(Vec::as_slice) {
          Some([Value::String(tag), Value::Array(feed)]) if tag == "p" => {
            // the proposal writes it both ways
            if !matches!(feed.as_slice(), [Value::String(name)] if name == "author" || name == "authors")
            {
              return Err(FeedError::Unsupported);
            }
            people = true;
          }
          Some([Value::String(_), Value::Array(_)]) => {}
          _ => return Err(FeedError::Invalid),
        }
      }
      if !people {
        return Err(FeedError::Unsupported);
      }
    }
    let addresses = object
      .get("addresses")
      .and_then(Value::as_array)
      .filter(|addresses| !addresses.is_empty())
      .ok_or(FeedError::Invalid)?;
    self.take(addresses.len())?;
    let mut lists = Vec::new();
    for address in addresses {
      let address: Address = address
        .as_str()
        .and_then(|address| address.parse().ok())
        .ok_or(FeedError::Invalid)?;
      if !crate::is_people_list(&address) {
        return Err(FeedError::Unsupported);
      }
      lists.push(leaf(Predicate::In(address)));
    }
    Ok(any(lists))
  }

  /// `{"since": …, "until": …, "relative": ["since"]}`.
  fn times(&mut self, value: &Value) -> Result<Part, FeedError> {
    let object = value.as_object().ok_or(FeedError::Invalid)?;
    let mut relative = Vec::new();
    for (key, value) in object {
      match (key.as_str(), value) {
        ("since" | "until", _) => {}
        ("relative", Value::Array(names)) => {
          for name in names {
            relative.push(name.as_str().ok_or(FeedError::Invalid)?);
          }
        }
        ("relative", _) => return Err(FeedError::Invalid),
        _ => return Err(FeedError::Unsupported),
      }
    }
    let mut parts = Vec::new();
    for (key, value) in object.iter().filter(|(key, _)| *key != "relative") {
      let value = value.as_i64().ok_or(FeedError::Invalid)?;
      let time = if relative.contains(&key.as_str()) {
        // up to now: no condition
        if value == 0 && key == "until" {
          continue;
        }
        let ago = Ago {
          amount: u64::try_from(value)
            .ok()
            .and_then(|seconds| seconds.div_ceil(60).try_into().ok())
            .ok_or(FeedError::Invalid)?,
          unit: 'm',
        };
        if ago.seconds() > crate::date::MAX_AGO_SECONDS {
          return Err(FeedError::Invalid);
        }
        Time::Ago(ago)
      } else if (0..=MAX_UNIX).contains(&value) {
        Time::At(Instant {
          unix: value,
          offset_minutes: 0,
        })
      } else {
        return Err(FeedError::Invalid);
      };
      self.take(1)?;
      parts.push(leaf(if key == "since" {
        Predicate::Since(time)
      } else {
        Predicate::Until(time)
      }));
    }
    Ok(all(parts))
  }

  /// A query of this grammar.
  fn search(&mut self, value: &Value, whole: bool) -> Result<Expr, FeedError> {
    let query =
      crate::parse(value.as_str().ok_or(FeedError::Invalid)?).map_err(|_| FeedError::Invalid)?;
    // it ranks a whole search
    if query.similar.is_some() {
      return Err(FeedError::Unsupported);
    }
    self.searches += 1;
    // the viewer, the page and the transport are the reader's
    self.dropped |= query.me.is_some() || query.offset.is_some();
    let modifiers = Modifiers {
      mode: query.mode,
      sort: query.sort,
      per_author: query.per_author,
      include_spam: query.include_spam,
      nsfw: query.nsfw,
    };
    if whole && self.searches == 1 {
      self.modifiers = modifiers;
    } else {
      self.dropped |= modifiers != Modifiers::default();
    }
    let expr = without_ignored(query.ast).ok_or(FeedError::Invalid)?;
    self.take(conditions(&expr))?;
    Ok(expr)
  }
}

fn pubkey(value: &str) -> Option<Pubkey> {
  value.to_ascii_lowercase().parse().ok()
}

fn node(kind: ExprKind) -> Expr {
  Expr {
    kind,
    span: NOWHERE,
  }
}

fn leaf(predicate: Predicate) -> Expr {
  node(ExprKind::Predicate { predicate })
}

/// OR of `parts`, which has one at least.
fn any(parts: Vec<Expr>) -> Expr {
  combine(parts, false)
}

fn all(parts: Vec<Expr>) -> Part {
  if parts.is_empty() {
    Part::Everything
  } else {
    Part::Expr(combine(parts, true))
  }
}

/// `expr` without what a search ignores.
fn without_ignored(expr: Expr) -> Option<Expr> {
  let Expr { kind, span } = expr;
  let kind = match kind {
    ExprKind::Predicate { predicate } => {
      (!predicate.ignored()).then_some(ExprKind::Predicate { predicate })?
    }
    ExprKind::Not { child } => ExprKind::Not {
      child: Box::new(without_ignored(*child)?),
    },
    ExprKind::And { children } => {
      let children: Vec<_> = children.into_iter().filter_map(without_ignored).collect();
      return (!children.is_empty()).then(|| combine(children, true));
    }
    ExprKind::Or { children } => {
      let children: Vec<_> = children.into_iter().filter_map(without_ignored).collect();
      return (!children.is_empty()).then(|| combine(children, false));
    }
  };
  Some(Expr { kind, span })
}

/// What `predicate` costs: a proximity is as many conditions as it has texts.
fn weight(predicate: &Predicate) -> usize {
  match predicate {
    Predicate::Proximity(Proximity { left, right, .. }) => left.len() + right.len(),
    _ if predicate.ignored() => 0,
    _ => 1,
  }
}

pub(crate) fn conditions(expr: &Expr) -> usize {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => children.iter().map(conditions).sum(),
    ExprKind::Not { child } => conditions(child),
    ExprKind::Predicate { predicate } => weight(predicate),
  }
}

fn depth(expr: &Expr) -> usize {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      1 + children.iter().map(depth).max().unwrap_or_default()
    }
    ExprKind::Not { child } => 1 + depth(child),
    ExprKind::Predicate { .. } => 1,
  }
}

fn each(expr: &Expr, visitor: &mut impl FnMut(&Predicate, Span)) {
  match &expr.kind {
    ExprKind::And { children } | ExprKind::Or { children } => {
      for child in children {
        each(child, visitor);
      }
    }
    ExprKind::Not { child } => each(child, visitor),
    ExprKind::Predicate { predicate } => visitor(predicate, expr.span),
  }
}

fn feeds(expr: &Expr) -> Vec<Address> {
  let mut found = Vec::new();
  each(expr, &mut |predicate, _| {
    if let Predicate::Feed(address) = predicate
      && !found.contains(address)
    {
      found.push(address.clone());
    }
  });
  found
}

/// Puts definitions and the viewer into a tree.
struct Expansion<'a> {
  definitions: &'a Definitions,
  me: Option<&'a Author>,
  /// Conditions the tree may still get.
  room: usize,
  /// The feeds being expanded, outermost first.
  open: Vec<&'a Address>,
  /// The modifiers of the feed in the query are followed.
  follow_modifiers: bool,
  /// Modifiers of a feed were left out.
  dropped: bool,
}

impl<'a> Expansion<'a> {
  /// `expr` expanded. `at` is the `feed:` term it comes from.
  fn build(&mut self, expr: &'a Expr, at: Option<Span>) -> Result<Expr, QueryError> {
    let span = at.unwrap_or(expr.span);
    let error = |code| QueryError { code, span };
    let kind = match &expr.kind {
      ExprKind::And { children } | ExprKind::Or { children } => {
        let mut built = Vec::with_capacity(children.len());
        for child in children {
          built.push(self.build(child, at)?);
        }
        let mut whole = combine(built, matches!(expr.kind, ExprKind::And { .. }));
        whole.span = span;
        return Ok(whole);
      }
      ExprKind::Not { child } => ExprKind::Not {
        child: Box::new(self.build(child, at)?),
      },
      ExprKind::Predicate {
        predicate: Predicate::Feed(address),
      } => {
        if self.open.contains(&address) {
          return Err(error("feed_cycle"));
        }
        if self.open.len() == MAX_NESTING {
          return Err(error("feed_too_deep"));
        }
        let definition = match self.definitions.get(address) {
          Some(Ok(definition)) => definition,
          Some(Err(reason)) => return Err(error(reason.code())),
          None => return Err(error(FeedError::NotFound.code())),
        };
        self.dropped |= definition.dropped
          || (definition.modifiers != Modifiers::default()
            && !(self.follow_modifiers && self.open.is_empty()));
        self.open.push(address);
        let built = self.build(&definition.expr, Some(span))?;
        self.open.pop();
        return Ok(built);
      }
      ExprKind::Predicate { predicate } => {
        self.room = self
          .room
          .checked_sub(weight(predicate))
          .ok_or(error(FeedError::TooLarge.code()))?;
        let me = || self.me.cloned().ok_or(error("me_required"));
        let predicate = match predicate {
          Predicate::From(Author::Me) => Predicate::From(me()?),
          Predicate::Following(Author::Me) => Predicate::Following(me()?),
          Predicate::Mention(Reference::Me) => Predicate::Mention(match me()? {
            Author::Pubkey(key) => Reference::Pubkey(key),
            Author::Nip05(id) => Reference::Nip05(id),
            Author::Me => Reference::Me,
          }),
          other => other.clone(),
        };
        ExprKind::Predicate { predicate }
      }
    };
    Ok(Expr { kind, span })
  }
}

impl ParsedQuery {
  /// The feeds the query names, each once.
  pub fn feeds(&self) -> Vec<Address> {
    feeds(&self.ast)
  }

  /// Put `definitions` in place of the `feed:` terms and the person of `me:` in place of `me`.
  /// Every search goes through this, with or without feeds; a tree that did not cannot be
  /// searched with. Errors, and what a feed's conditions are later blamed for, point at the
  /// `feed:` term in the query. `sort_given`: the request sets the order beside the query.
  pub fn expand(&mut self, definitions: &Definitions, sort_given: bool) -> Result<(), QueryError> {
    let mut uses = 0;
    let mut place = None;
    visit(&self.ast, true, &mut |predicate, span, allowed| {
      if let Predicate::Feed(address) = predicate {
        uses += 1;
        place = allowed.then(|| (address.clone(), span));
        self.feed_spans.push(span);
      }
      Ok(())
    })?;
    // the only feed, standing where a modifier may, also says how to answer
    let place = place.filter(|_| uses == 1);
    let mut expansion = Expansion {
      definitions,
      me: self.me.as_ref(),
      room: MAX_CONDITIONS,
      open: Vec::new(),
      follow_modifiers: place.is_some(),
      dropped: false,
    };
    let ast = expansion.build(&self.ast, None)?;
    let mut dropped = expansion.dropped;
    if uses > 0 && depth(&ast) > MAX_TREE {
      return Err(QueryError {
        code: FeedError::TooLarge.code(),
        span: self.ast.span,
      });
    }
    self.ast = ast;
    if let Some((address, span)) = place
      && let Some(Ok(definition)) = definitions.get(&address)
    {
      dropped |= self.follow(&definition.modifiers, span, sort_given);
    }
    if dropped {
      self.warnings.push(IGNORED_FEED_MODIFIERS);
    }
    self.recount()
  }

  /// Take over `modifiers` where the query says nothing itself, as if they were written in it.
  /// Whether one was left out.
  fn follow(&mut self, modifiers: &Modifiers, span: Span, sort_given: bool) -> bool {
    let mut added = Vec::new();
    if let (None, Some(mode)) = (self.mode, modifiers.mode) {
      self.mode = Some(mode);
      added.push(Predicate::Mode(mode));
    }
    if let (None, Some(sort), false) = (self.sort, modifiers.sort, sort_given) {
      self.sort = Some(sort);
      added.push(Predicate::Sort(sort));
    }
    if modifiers.include_spam && !self.include_spam {
      self.include_spam = true;
      added.push(Predicate::Include("spam".into()));
    }
    if let (None, Some(nsfw)) = (self.nsfw, modifiers.nsfw) {
      self.nsfw = Some(nsfw);
      added.push(Predicate::Nsfw(nsfw));
    }
    let mut left_out = false;
    if let (None, Some(most)) = (self.per_author, modifiers.per_author) {
      // as in a typed query, the two do not go together
      if self.offset.is_some_and(|offset| offset > 0) {
        left_out = true;
      } else {
        self.per_author = Some(most);
        added.push(Predicate::PerAuthor(most));
      }
    }
    if !added.is_empty() {
      let whole = self.ast.span;
      let mut children = vec![std::mem::replace(
        &mut self.ast,
        node(ExprKind::And {
          children: Vec::new(),
        }),
      )];
      children.extend(added.into_iter().map(|predicate| Expr {
        kind: ExprKind::Predicate { predicate },
        span,
      }));
      self.ast = combine(children, true);
      self.ast.span = whole;
    }
    left_out
  }

  /// The limits of a query that count what it holds, for the expanded tree.
  fn recount(&mut self) -> Result<(), QueryError> {
    let mut nip05: Vec<Nip05> = Vec::new();
    let (mut prefixes, mut tag_prefixes) = (0, 0);
    let mut failed = None;
    each(&self.ast, &mut |predicate, span| {
      let code = match predicate {
        Predicate::From(Author::Nip05(id))
        | Predicate::Following(Author::Nip05(id))
        | Predicate::Mention(Reference::Nip05(id)) => {
          if !nip05.contains(id) {
            nip05.push(id.clone());
          }
          (nip05.len() > MAX_NIP05).then_some("too_many_nip05")
        }
        Predicate::Prefix(_) => {
          prefixes += 1;
          (prefixes > 1).then_some("too_many_prefixes")
        }
        Predicate::TagPrefix(_) => {
          tag_prefixes += 1;
          (tag_prefixes > 1).then_some("too_many_prefixes")
        }
        _ => None,
      };
      if let (None, Some(code)) = (&failed, code) {
        failed = Some(QueryError { code, span });
      }
    });
    self.nip05 = nip05;
    failed.map_or(Ok(()), Err)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{parse, render};
  use serde_json::json;

  const OWN: &str = "wss://search.example.com/";

  fn compile(value: Value) -> Result<Definition, FeedError> {
    Definition::compile(&value.to_string(), &|url| url == OWN)
  }

  fn text(value: Value) -> String {
    render(&compile(value).unwrap().expr)
  }

  fn hex(n: u8) -> String {
    format!("{n:02x}").repeat(32)
  }

  fn address(d: &str) -> Address {
    format!("31890:{}:{d}", hex(1)).parse().unwrap()
  }

  /// A query that names feed `d`.
  fn feed(d: &str) -> String {
    format!("feed:a:31890:{}:{d}", hex(1))
  }

  fn definitions(feeds: &[(&str, Value)]) -> Definitions {
    feeds
      .iter()
      .map(|(d, value)| (address(d), compile(value.clone())))
      .collect()
  }

  fn expanded(q: &str, feeds: &[(&str, Value)]) -> Result<ParsedQuery, QueryError> {
    let mut query = parse(q).unwrap();
    query.expand(&definitions(feeds), false)?;
    Ok(query)
  }

  fn code(q: &str, feeds: &[(&str, Value)]) -> &'static str {
    expanded(q, feeds).err().map_or("", |error| error.code)
  }

  #[test]
  fn each_part_of_a_definition_becomes_a_condition() {
    let (a, b) = (hex(2), hex(3));
    for (value, expected) in [
      (
        json!(["search", "猫 -犬", "bird"]),
        "猫 -犬 OR bird".to_owned(),
      ),
      (json!(["kind", 1, 42]), "kind:1 OR kind:42".into()),
      (
        json!(["author", a.to_uppercase(), b]),
        format!("from:{a} OR from:{b}"),
      ),
      (json!(["tag", "#t", "cat", "犬"]), "t:cat OR t:犬".into()),
      (json!(["tag", "#p", a]), format!("to:{a}")),
      (
        json!(["scope", "self", "follows"]),
        "from:me OR following:me".into(),
      ),
      (
        json!(["created_at", {"since": 0, "until": 90}]),
        "since:1970-01-01T00:00:00Z until:1970-01-01T00:01:30Z".into(),
      ),
      (
        json!(["created_at", {"since": 3601, "until": 0, "relative": ["since", "until"]}]),
        "since:-61m".into(),
      ),
      (
        json!([
          "intersection",
          ["search", "猫"],
          ["relay", "wss://x.example", OWN],
          ["global"]
        ]),
        "猫".into(),
      ),
      (
        json!([
          "union",
          ["intersection", ["kind", 1], ["tag", "#t", "a", "b"]],
          ["search", "猫"]
        ]),
        "kind:1 (t:a OR t:b) OR 猫".into(),
      ),
      (
        json!(["difference", ["kind", 1], ["search", "a b"], ["author", a]]),
        format!("kind:1 -(a b) -from:{a}"),
      ),
      (
        json!(["list", {"addresses": [format!("30000:{a}:x"), format!("39089:{b}:a b")]}]),
        format!("in:a:30000:{a}:x OR in:\"a:39089:{b}:a b\""),
      ),
      (
        json!(["intersection",
          ["list",
            {"addresses": [format!("30000:{a}:x")], "mappings": [["t", ["tag", "#t"]], ["p", ["author"]]]},
            {"addresses": [format!("30000:{a}:y")], "mappings": [["p", ["authors"]]]}],
          ["kind", 1]]),
        format!("(in:a:30000:{a}:x OR in:a:30000:{a}:y) kind:1"),
      ),
      // what the grammar ignores is not there
      (json!(["search", "猫 domain:x"]), "猫".into()),
    ] {
      assert_eq!(text(value.clone()), expected, "{value}");
    }
  }

  #[test]
  fn a_definition_is_refused_whole() {
    use FeedError::{Invalid, TooLarge, Unsupported};
    let list = |kind: &str, d: &str| json!({"addresses": [format!("{kind}:{}:{d}", hex(1))]});
    let mapped =
      |mappings: Value| json!({"addresses": [format!("30000:{}:x", hex(1))], "mappings": mappings});
    let deep = (0..8).fold(json!(["kind", 1]), |inner, _| json!(["union", inner]));
    for (value, expected) in [
      (json!({}), Invalid),
      (json!([]), Invalid),
      (json!([1]), Invalid),
      (json!(["global"]), Invalid),
      (json!(["relay", OWN]), Invalid),
      (json!(["union"]), Invalid),
      (json!(["union", ["kind", 1], ["global"]]), Invalid),
      (json!(["kind"]), Invalid),
      (json!(["kind", 65536]), Invalid),
      (json!(["kind", "1"]), Invalid),
      (json!(["author", "npub1x"]), Invalid),
      (json!(["tag", "#t"]), Invalid),
      (json!(["tag", "#t", " "]), Invalid),
      (json!(["search", "("]), Invalid),
      (json!(["search", "-猫"]), Invalid),
      (json!(["search", "a".repeat(257)]), Invalid),
      (json!(["difference", ["global"], ["kind", 1]]), Invalid),
      (json!(["difference", ["kind", 1], ["global"]]), Invalid),
      (json!(["created_at", {}]), Invalid),
      (json!(["created_at", {"since": -1}]), Invalid),
      (
        json!(["created_at", {"since": u64::MAX, "relative": ["since"]}]),
        Invalid,
      ),
      (deep, Invalid),
      (json!(["created_at", {"around": 1}]), Unsupported),
      (json!(["relay", "wss://x.example"]), Unsupported),
      (json!(["tag", "#e", hex(1)]), Unsupported),
      (json!(["scope", "network"]), Unsupported),
      (json!(["scope", "self", "followers"]), Unsupported),
      (
        json!(["search", format!("similar:{}", hex(1))]),
        Unsupported,
      ),
      (json!(["dvm", {}]), Unsupported),
      (json!(["wot", {}]), Unsupported),
      (json!(["list"]), Invalid),
      (json!(["list", {}]), Invalid),
      (json!(["list", "x"]), Invalid),
      (json!(["list", {"addresses": []}]), Invalid),
      (
        json!(["list", list("30000", "x"), {"addresses": []}]),
        Invalid,
      ),
      (
        json!(["difference", ["kind", 1], ["list", {"addresses": []}]]),
        Invalid,
      ),
      (json!(["list", {"addresses": ["x"]}]), Invalid),
      (json!(["list", {"addresses": [1]}]), Invalid),
      (json!(["list", list("30000", "mute")]), Unsupported),
      (json!(["list", list("30015", "x")]), Unsupported),
      (json!(["list", list("3", "")]), Unsupported),
      (
        json!(["list", {"addresses": [format!("30000:{}:x", hex(1))], "relays": []}]),
        Unsupported,
      ),
      (json!(["list", mapped(json!([]))]), Unsupported),
      (
        json!(["list", mapped(json!([["t", ["tag", "#t"]]]))]),
        Unsupported,
      ),
      (
        json!(["list", mapped(json!([["p", ["tag", "#p"]]]))]),
        Unsupported,
      ),
      (json!(["list", mapped(json!([["p"]]))]), Invalid),
      (json!(["label", {}]), Unsupported),
      (json!(["union", ["kind", 1], ["new-thing"]]), Unsupported),
      (json!(["kind", 1]), TooLarge),
    ] {
      let value = if expected == TooLarge {
        json!(["kind"])
          .as_array()
          .unwrap()
          .iter()
          .cloned()
          .chain((0..=MAX_CONDITIONS).map(Value::from))
          .collect()
      } else {
        value
      };
      assert_eq!(compile(value.clone()).err(), Some(expected), "{value}");
    }
    let long = format!("[\"tag\",\"#t\",\"{}\"]", "a".repeat(MAX_DEFINITION_BYTES));
    assert_eq!(
      Definition::compile(&long, &|_| false).err(),
      Some(FeedError::Invalid)
    );
    assert_eq!(
      Definition::compile(&"[".repeat(8_000), &|_| false).err(),
      Some(FeedError::Invalid)
    );
  }

  #[test]
  fn a_feed_stands_where_its_term_was() {
    let feeds = [
      ("a", json!(["search", "猫 OR 犬"])),
      ("b", json!(["search", format!("{} kind:1", feed("a"))])),
    ];
    let q = format!("t:x -({} OR 鳥)", feed("a"));
    let query = expanded(&q, &feeds).unwrap();
    assert_eq!(render(&query.ast), "t:x -(猫 OR 犬 OR 鳥)");
    assert_eq!(query.canonical(), q);
    let query = expanded(&format!("{} -鳥", feed("b")), &feeds).unwrap();
    assert_eq!(render(&query.ast), "(猫 OR 犬) kind:1 -鳥");
    // the conditions of a feed are blamed on its term
    let span = Span {
      start: 0,
      end: feed("b").len(),
    };
    let mut spans = Vec::new();
    each(&query.ast, &mut |_, span| spans.push(span));
    assert_eq!(spans[..3], [span; 3]);
    // the same feed twice is no cycle
    let twice = format!("{} {}", feed("a"), feed("b"));
    assert_eq!(
      render(&expanded(&twice, &feeds).unwrap().ast),
      "(猫 OR 犬) (猫 OR 犬) kind:1"
    );
    assert_eq!(parse(&twice).unwrap().feeds(), [address("a"), address("b")]);
  }

  #[test]
  fn feeds_that_cannot_be_used_name_their_term() {
    let a = json!(["search", feed("b")]);
    let looped = [
      ("a", a.clone()),
      ("b", json!(["search", format!("猫 {}", feed("a"))])),
    ];
    assert_eq!(code(&feed("a"), &looped), "feed_cycle");
    let chain = [
      ("a", a),
      ("b", json!(["search", feed("c")])),
      ("c", json!(["search", feed("d")])),
      ("d", json!(["search", "猫"])),
    ];
    assert_eq!(code(&feed("a"), &chain), "feed_too_deep");
    assert_eq!(code(&feed("b"), &chain), "");
    let q = format!("猫 -{}", feed("x"));
    let error = expanded(&q, &[]).unwrap_err();
    assert_eq!(error.code, "feed_not_found");
    assert_eq!(&q[error.span.start..error.span.end], feed("x"));
    let bad = [("x", json!(["wot", {}])), ("y", json!(["kind"]))];
    assert_eq!(code(&q, &bad), "unsupported_feed");
    assert_eq!(code(&feed("y"), &bad), "invalid_feed");
  }

  /// 100 × 100 × 1,000 conditions in three small definitions.
  #[test]
  fn a_feed_of_feeds_of_feeds_ends_at_the_limit() {
    let many = |d: &str, n: usize| {
      let mut list = vec![json!("search")];
      list.extend(std::iter::repeat_n(json!(feed(d)), n));
      Value::from(list)
    };
    let words = |n: usize| {
      let mut list = vec![json!("search")];
      list.extend((0..n).map(|i| json!(format!("w{i}"))));
      Value::from(list)
    };
    let started = std::time::Instant::now();
    assert_eq!(compile(many("b", 80)).err(), Some(FeedError::TooLarge));
    assert_eq!(compile(words(1_000)).err(), Some(FeedError::TooLarge));
    let feeds = [("a", many("b", 60)), ("b", many("c", 60)), ("c", words(60))];
    assert_eq!(code(&feed("a"), &feeds), "feed_too_large");
    assert!(started.elapsed().as_millis() < 500);
    // exactly at the limit
    let feeds = [("c", words(MAX_CONDITIONS))];
    assert_eq!(code(&feed("c"), &feeds), "");
    assert_eq!(code(&format!("{} x", feed("c")), &feeds), "feed_too_large");
    // a proximity costs as many conditions as it has texts
    let near = json!(["search", "(a OR b OR c) BEFORE (d OR e)"]);
    let mut list = vec![json!("union")];
    list.extend(std::iter::repeat_n(near, 13));
    assert_eq!(compile(list.into()).err(), Some(FeedError::TooLarge));
  }

  #[test]
  fn limits_of_a_query_count_what_its_feeds_hold() {
    let feeds = [
      ("p", json!(["search", "abc* t:abc*"])),
      ("n", json!(["search", "from:a@x.org OR from:b@x.org"])),
    ];
    assert_eq!(code(&feed("p"), &feeds), "");
    assert_eq!(
      code(&format!("{} def*", feed("p")), &feeds),
      "too_many_prefixes"
    );
    assert_eq!(
      code(&format!("{} t:def*", feed("p")), &feeds),
      "too_many_prefixes"
    );
    assert_eq!(expanded(&feed("n"), &feeds).unwrap().nip05.len(), 2);
    assert_eq!(
      code(&format!("{} to:c@x.org", feed("n")), &feeds),
      "too_many_nip05"
    );
  }

  #[test]
  fn me_is_the_person_named_in_the_query() {
    let feeds = [("f", json!(["scope", "follows"]))];
    let me = hex(9);
    let q = format!("{} -from:me -to:me me:{me}", feed("f"));
    assert_eq!(
      render(&expanded(&q, &feeds).unwrap().ast),
      format!("following:{me} -from:{me} -to:{me} me:{me}")
    );
    for q in [feed("f"), "from:me".into(), "猫 -to:me".into()] {
      assert_eq!(code(&q, &feeds), "me_required", "{q}");
    }
    let query = expanded("to:me from:me me:a@x.org", &[]).unwrap();
    assert_eq!(query.nip05.len(), 1);
    // nobody has to be looked up for a `me:` without a use
    assert!(expanded("猫 me:a@x.org", &[]).unwrap().nip05.is_empty());
  }

  #[test]
  fn the_only_feed_of_a_query_says_how_to_answer() {
    let relevant = "猫 sort:relevance per_author:2 include:spam nsfw:true";
    let feeds = [
      ("r", json!(["search", relevant])),
      ("two", json!(["search", relevant, "犬"])),
      (
        "part",
        json!(["union", ["search", "猫 sort:top"], ["kind", 1]]),
      ),
      ("outer", json!(["search", feed("r")])),
      ("page", json!(["search", "猫 offset:20 live:true"])),
    ];
    let query = |q: &str| expanded(q, &feeds).unwrap();
    let r = query(&format!("{} kind:1", feed("r")));
    assert_eq!(
      (r.sort, r.per_author, r.include_spam, r.nsfw),
      (Some(Sort::Relevance), Some(2), true, Some(true))
    );
    assert!(r.warnings.is_empty());
    // in the tree too, as if they were typed
    assert!(render(&r.ast).contains("sort:relevance"));
    // what the query says stays
    let typed = query(&format!("{} sort:newest", feed("r")));
    assert_eq!(
      (typed.sort, typed.per_author),
      (Some(Sort::Newest), Some(2))
    );
    let mut body = parse(&feed("r")).unwrap();
    body.expand(&definitions(&feeds), true).unwrap();
    assert_eq!((body.sort, body.warnings.len()), (None, 0));
    let page = query(&format!("{} offset:20", feed("r")));
    assert_eq!((page.per_author, page.offset), (None, Some(20)));
    assert_eq!(page.warnings, [IGNORED_FEED_MODIFIERS]);
    for q in [
      format!("{} OR 鳥", feed("r")),
      format!("鳥 -{}", feed("r")),
      format!("{} {}", feed("r"), feed("page")),
      feed("two"),
      feed("part"),
      feed("outer"),
    ] {
      let query = query(&q);
      assert_eq!((query.sort, query.per_author), (None, None), "{q}");
      assert!(!render(&query.ast).contains("sort:"), "{q}");
      assert_eq!(query.warnings, [IGNORED_FEED_MODIFIERS], "{q}");
    }
    let page = query(&feed("page"));
    assert_eq!((page.offset, page.live), (None, None));
    assert_eq!(page.warnings, [IGNORED_FEED_MODIFIERS]);
  }

  #[test]
  fn the_kind_of_feeds_counts_only_where_it_is_typed() {
    let feeds = [("f", json!(["kind", 31890]))];
    assert!(!expanded(&feed("f"), &feeds).unwrap().names_feeds);
    let typed = format!("{} kind:31890", feed("f"));
    assert!(expanded(&typed, &feeds).unwrap().names_feeds);
  }

  #[test]
  fn synonyms_work_in_a_feed_and_are_not_told() {
    let mut words = vec![json!("search")];
    words.extend(std::iter::repeat_n(json!("寿司"), 60));
    let feeds = [("s", json!(["search", "寿司"])), ("many", words.into())];
    let mut query = expanded(&format!("{} 寿司", feed("s")), &feeds).unwrap();
    query.expand_synonyms();
    assert_eq!(render(&query.ast).matches("sushi").count(), 2);
    assert_eq!(query.synonyms.len(), 1);
    let mut query = expanded(&feed("many"), &feeds).unwrap();
    query.expand_synonyms();
    assert!(conditions(&query.ast) <= 128);
    assert!(render(&query.ast).contains("sushi"));
  }
}
