use argus_nostr::Pointer;
use argus_text::{fold_key, host_key, http_url, readable_url, short_key, url_key};
use url::Host;

use crate::{
  Author, Expr, ExprKind, FEED_KIND, Is, MAX_BYTES, MAX_DEPTH as MAX_RESULT_DEPTH, MAX_PER_AUTHOR,
  MAX_SCALARS, MAX_SCALARS_WITH_FEEDS, MAX_SLOP, MIN_PREFIX, Media, Mode, Near, Nip05, ParsedQuery,
  Predicate, Proximity, QueryError, ReactionCount, Reactions, Reference, Relation, Sort, Span,
  UnknownOperator,
};

const MAX_OPERATORS: usize = 8;
/// Distinct NIP-05 identifiers of a query.
pub(crate) const MAX_NIP05: usize = 2;
/// The warning for words that look like operators of unknown keys ([`ParsedQuery::unknown_operators`]).
pub const UNKNOWN_OPERATOR: &str = "unknown_operator";
const MAX_TERMS: usize = 32;
const MAX_DEPTH: usize = 8;
type Result<T> = std::result::Result<T, QueryError>;

pub fn parse(input: &str) -> Result<ParsedQuery> {
  let mut warnings = Vec::new();
  let mut nip05 = Vec::new();
  let (ast, unknown_operators) = parse_tree(input)?;
  let mut mode = None;
  let mut live = None;
  let mut sort = None;
  let mut offset = None;
  let mut include_spam = false;
  let mut nsfw = None;
  let mut prefixes = 0;
  let mut tag_prefixes = 0;
  let mut similar = None;
  let mut per_author = None;
  let mut me = None;
  visit(&ast, true, &mut |predicate, span, mode_allowed| {
    // grammar 6: one word prefix and one hashtag prefix at most (each is a term-dictionary walk)
    let count = match predicate {
      Predicate::Prefix(_) => Some(&mut prefixes),
      Predicate::TagPrefix(_) => Some(&mut tag_prefixes),
      _ => None,
    };
    if let Some(count) = count {
      *count += 1;
      if *count > 1 {
        return Err(QueryError {
          code: "too_many_prefixes",
          span,
        });
      }
    }
    // `similar:` ranks the whole query: once, where a modifier may stand
    if let Predicate::Similar(id) = predicate
      && (!mode_allowed || similar.replace(*id).is_some())
    {
      return Err(QueryError {
        code: "invalid_similar_placement",
        span,
      });
    }
    if let Some(warning) = predicate.warning()
      && !warnings.contains(&warning)
    {
      warnings.push(warning);
    }
    if let Predicate::From(Author::Nip05(id))
    | Predicate::Following(Author::Nip05(id))
    | Predicate::Mention(Reference::Nip05(id)) = predicate
      && !nip05.contains(id)
    {
      nip05.push(id.clone());
      if nip05.len() > MAX_NIP05 {
        return Err(QueryError {
          code: "too_many_nip05",
          span,
        });
      }
    }
    if let Predicate::Mode(value) = predicate
      && (!mode_allowed || mode.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_mode_placement",
        span,
      });
    }
    if let Predicate::Sort(value) = predicate
      && (!mode_allowed || sort.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_sort_placement",
        span,
      });
    }
    if let Predicate::Offset(value) = predicate
      && (!mode_allowed || offset.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_offset_placement",
        span,
      });
    }
    if let Predicate::Live(value) = predicate
      && (!mode_allowed || live.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_live_placement",
        span,
      });
    }
    if let Predicate::Include(value) = predicate
      && value == "spam"
      && (!mode_allowed || std::mem::replace(&mut include_spam, true))
    {
      return Err(QueryError {
        code: "invalid_include_placement",
        span,
      });
    }
    if let Predicate::Nsfw(value) = predicate
      && (!mode_allowed || nsfw.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_nsfw_placement",
        span,
      });
    }
    if let Predicate::PerAuthor(value) = predicate
      && (!mode_allowed || per_author.replace(*value).is_some())
    {
      return Err(QueryError {
        code: "invalid_per_author_placement",
        span,
      });
    }
    if let Predicate::Me(value) = predicate
      && (!mode_allowed || me.replace(value.clone()).is_some())
    {
      return Err(QueryError {
        code: "invalid_me_placement",
        span,
      });
    }
    // a page that skips posts cannot tell which authors the pages before it had
    if per_author.is_some() && offset.is_some_and(|offset| offset > 0) {
      return Err(QueryError {
        code: "per_author_with_offset",
        span,
      });
    }
    Ok(())
  })?;
  if !unknown_operators.is_empty() {
    warnings.push(UNKNOWN_OPERATOR);
  }
  if positive(&ast, true) != Some(true) {
    return Err(QueryError {
      code: "positive_required",
      span: ast.span,
    });
  }
  let names_feeds = names_feeds(&ast, true);
  let mut canonical = String::new();
  ast.render(&mut canonical, 0);
  if canonical != input && parse_tree(&canonical).is_err() {
    return Err(QueryError {
      code: "canonical_query_too_long",
      span: ast.span,
    });
  }
  Ok(ParsedQuery {
    ast,
    canonical,
    warnings,
    unknown_operators,
    synonyms: Vec::new(),
    nip05,
    live,
    mode,
    sort,
    offset,
    include_spam,
    nsfw,
    similar,
    per_author,
    me,
    feed_spans: Vec::new(),
    names_feeds,
  })
}

fn names_feeds(expr: &Expr, polarity: bool) -> bool {
  match &expr.kind {
    ExprKind::Predicate { predicate } => polarity && *predicate == Predicate::Kind(FEED_KIND),
    ExprKind::Not { child } => names_feeds(child, !polarity),
    ExprKind::And { children } | ExprKind::Or { children } => {
      children.iter().any(|child| names_feeds(child, polarity))
    }
  }
}

/// Calls `visitor` for every predicate with whether a query modifier ([`Predicate::is_modifier`])
/// may stand there. Modifiers apply to the whole query wherever they are written, so they are
/// allowed at the root and as a term of any AND, also one inside an OR branch (`a OR b live:true`).
/// They are refused as an OR branch of their own (`a OR live:true`, also a branch of modifiers
/// only such as `a OR (live:true sort:newest)`) and under a negation.
pub(crate) fn visit(
  expr: &Expr,
  allowed: bool,
  visitor: &mut impl FnMut(&Predicate, Span, bool) -> Result<()>,
) -> Result<()> {
  match &expr.kind {
    ExprKind::And { children } => {
      for child in children {
        visit(child, allowed, visitor)?;
      }
    }
    ExprKind::Or { children } => {
      for child in children {
        // a branch made only of modifiers (`a OR (live:true sort:newest)`) is one of its own
        let term_of_and = matches!(&child.kind, ExprKind::And { children }
          if children.iter().any(|term| !is_modifier(term)));
        visit(child, allowed && term_of_and, visitor)?;
      }
    }
    ExprKind::Not { child } => visit(child, false, visitor)?,
    ExprKind::Predicate { predicate } => visitor(predicate, expr.span, allowed)?,
  }
  Ok(())
}

fn is_modifier(expr: &Expr) -> bool {
  matches!(&expr.kind, ExprKind::Predicate { predicate } if predicate.is_modifier())
}

pub(crate) fn positive(expr: &Expr, polarity: bool) -> Option<bool> {
  match &expr.kind {
    ExprKind::Predicate { predicate } => (!predicate.ignored()).then_some(polarity),
    ExprKind::Not { child } => positive(child, !polarity),
    ExprKind::And { children } | ExprKind::Or { children } => {
      let conjunction = matches!(expr.kind, ExprKind::And { .. }) == polarity;
      children
        .iter()
        .filter_map(|child| positive(child, polarity))
        .reduce(|a, b| if conjunction { a || b } else { a && b })
    }
  }
}

fn parse_tree(input: &str) -> Result<(Expr, Vec<UnknownOperator>)> {
  let too_long = |limit| {
    input
      .char_indices()
      .nth(limit)
      .map_or(Ok(()), |(start, c)| {
        Err(QueryError {
          code: "query_too_long",
          span: Span {
            start,
            end: start + c.len_utf8(),
          },
        })
      })
  };
  too_long(MAX_SCALARS_WITH_FEEDS)?;
  let mut parser = Parser {
    input,
    pos: 0,
    operators: 0,
    terms: 0,
    braces: 0,
    brace_group: None,
    unknown: Vec::new(),
    uncounted: 0,
  };
  parser.skip_space();
  let mut result = parser.disjunction(0);
  if result.is_ok() && parser.peek().is_some() {
    result = Err(parser.here("syntax"));
  }
  if let Err(error) = &result {
    // the text after the error may hold a `feed:` or `in:`: only what cannot get shorter is too long
    let rest = input[error.span.start..].to_ascii_lowercase();
    if !["feed:", "feed：", "in:", "in：", "me:", "me："]
      .iter()
      .any(|key| rest.contains(key))
    {
      too_long(MAX_SCALARS + parser.uncounted)?;
    }
    return result.map(|expr| (expr, Vec::new()));
  }
  too_long(MAX_SCALARS + parser.uncounted)?;
  Ok((result?, parser.unknown))
}

pub(crate) fn word_char(c: char) -> bool {
  !c.is_control() && !c.is_whitespace() && !matches!(c, '"' | '(' | ')')
}

struct Parser<'a> {
  input: &'a str,
  pos: usize,
  operators: usize,
  terms: usize,
  /// Brace groups open at the position.
  braces: usize,
  /// The `{` of the term just parsed when it is a brace group of several terms (an OR): its
  /// operator is counted by the caller where the canonical form has parentheses.
  brace_group: Option<Span>,
  /// Words that look like operators of unknown keys, in input order.
  unknown: Vec<UnknownOperator>,
  /// Characters of the values of `feed:`, `in:` and `me:`, which do not count toward [`MAX_SCALARS`].
  uncounted: usize,
}

impl<'a> Parser<'a> {
  fn peek(&self) -> Option<char> {
    self.input[self.pos..].chars().next()
  }

  fn advance(&mut self) -> Option<char> {
    let c = self.peek()?;
    self.pos += c.len_utf8();
    Some(c)
  }

  fn here(&self, code: &'static str) -> QueryError {
    QueryError {
      code,
      span: Span {
        start: self.pos,
        end: self.pos + self.peek().map_or(0, char::len_utf8),
      },
    }
  }

  fn span_since(&self, start: usize) -> Span {
    Span {
      start,
      end: self.pos,
    }
  }

  fn skip_space(&mut self) -> bool {
    let start = self.pos;
    while self.peek().is_some_and(char::is_whitespace) {
      self.advance();
    }
    self.pos > start
  }

  fn count_operator(&mut self, span: Span) -> Result<()> {
    self.operators += 1;
    if self.operators > MAX_OPERATORS {
      return Err(QueryError {
        code: "too_many_operators",
        span,
      });
    }
    Ok(())
  }

  /// Whether `rest` starts with the end of a token: the input's end, a space or a bracket.
  fn token_end(&self, rest: &str) -> bool {
    rest
      .chars()
      .next()
      .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | ')') || self.closes_brace(c))
  }

  /// A `}` closes a brace group while one is open; elsewhere it is part of a word.
  fn closes_brace(&self, c: char) -> bool {
    c == '}' && self.braces > 0
  }

  /// The length of the OR at the position: `OR`, or `|` (Gmail style, add-ons C) standing alone.
  fn or_len(&self) -> Option<usize> {
    let rest = &self.input[self.pos..];
    let len = if rest.starts_with("OR") {
      2
    } else if rest.starts_with('|') {
      1
    } else {
      return None;
    };
    self.token_end(&rest[len..]).then_some(len)
  }

  fn is_or(&self) -> bool {
    self.or_len().is_some()
  }

  /// An explicit `AND` (add-ons C, upper case only) standing alone: the implicit AND.
  fn is_and(&self) -> bool {
    self.input[self.pos..]
      .strip_prefix("AND")
      .is_some_and(|rest| self.token_end(rest))
  }

  fn or_span(&self) -> Span {
    Span {
      start: self.pos,
      end: self.pos + self.or_len().unwrap_or(2),
    }
  }

  fn disjunction(&mut self, depth: usize) -> Result<Expr> {
    let mut children = vec![self.conjunction(depth)?];
    while self.is_or() {
      let span = self.or_span();
      self.pos = span.end;
      if !self.skip_space() || matches!(self.peek(), None | Some(')')) {
        return Err(QueryError {
          code: "syntax",
          span,
        });
      }
      self.count_operator(span)?;
      children.push(self.conjunction(depth)?);
    }
    Ok(combine(children, false))
  }

  fn conjunction(&mut self, depth: usize) -> Result<Expr> {
    let mut children = vec![self.unary(depth)?];
    // brace groups among the terms: parenthesised in the canonical form if there are others
    let mut braces: Vec<Span> = self.brace_group.take().into_iter().collect();
    loop {
      let separated = self.skip_space();
      if matches!(self.peek(), None | Some(')')) {
        break;
      }
      if !separated {
        return Err(self.here("syntax"));
      }
      if self.is_or() {
        break;
      }
      if self.is_and() {
        // `a AND b` is `a b`: no operator, like the implicit AND
        let span = Span {
          start: self.pos,
          end: self.pos + 3,
        };
        self.pos = span.end;
        if !self.skip_space()
          || matches!(self.peek(), None | Some(')'))
          || self.is_or()
          || self.is_and()
        {
          return Err(QueryError {
            code: "syntax",
            span,
          });
        }
      } else if let Some(relation) = self.relation()? {
        let left = children.pop().expect("a term precedes AROUND");
        // a brace group as a side has the parentheses of the canonical form
        if let Some(brace) = braces.pop_if(|brace| brace.start == left.span.start) {
          self.count_operator(brace)?;
        }
        children.push(self.near(left, relation, depth)?);
        continue;
      }
      children.push(self.unary(depth)?);
      braces.extend(self.brace_group.take());
    }
    if children.len() > 1 {
      for brace in braces {
        self.count_operator(brace)?;
      }
    }
    Ok(combine(children, true))
  }

  /// The digits of `AROUND n` (Gmail style, add-ons C: upper case, spaces, a number ending the
  /// token) at the position, as a byte range. Anything else (`WALK AROUND here`) is words.
  fn around_digits(&self) -> Option<(usize, usize)> {
    let rest = self.input[self.pos..].strip_prefix("AROUND")?;
    let number = rest.trim_start();
    let digits = number.bytes().take_while(u8::is_ascii_digit).count();
    let at = self.input.len() - number.len();
    (number.len() < rest.len() && digits > 0 && self.token_end(&number[digits..]))
      .then_some((at, at + digits))
  }

  /// The number of a relation at `at` (`AROUND 3`, `BEFORE 3`): 1..=[`MAX_SLOP`] without a
  /// leading zero, or `invalid_proximity`.
  fn gap(&self, at: usize, end: usize) -> Result<u8> {
    self.input[at..end]
      .parse::<u8>()
      .ok()
      .filter(|gap| (1..=MAX_SLOP).contains(gap) && self.input.as_bytes()[at] != b'0')
      .ok_or(QueryError {
        code: "invalid_proximity",
        span: Span { start: at, end },
      })
  }

  /// `BEFORE` standing alone at the position (grammar 6, upper case only), and the digits of
  /// `BEFORE n` when a term follows them.
  fn before(&self) -> Option<Option<(usize, usize)>> {
    let rest = self.input[self.pos..].strip_prefix("BEFORE")?;
    if !self.token_end(rest) {
      return None;
    }
    let number = rest.trim_start();
    let digits = number.bytes().take_while(u8::is_ascii_digit).count();
    let after = &number[digits..];
    let at = self.input.len() - number.len();
    // `A BEFORE 3 B`: the digits are the gap only when a term follows them
    let next = after.trim_start();
    let joiner = ["OR", "|", "AND"].iter().any(|or| {
      next
        .strip_prefix(or)
        .is_some_and(|rest| self.token_end(rest))
    });
    let gap = number.len() < rest.len()
      && digits > 0
      && after.starts_with(char::is_whitespace)
      && next
        .chars()
        .next()
        .is_some_and(|c| c != ')' && !self.closes_brace(c))
      && !joiner;
    Some(gap.then_some((at, at + digits)))
  }

  /// A proximity operator after a term (`AROUND n`, `-AROUND n`, `BEFORE`, `BEFORE n`): moves
  /// past it and returns its span and relation.
  fn relation(&mut self) -> Result<Option<(Span, Relation)>> {
    let start = self.pos;
    let relation = if let Some((at, end)) = self.around_digits() {
      self.pos = end;
      Relation::Around(self.gap(at, end)?)
    } else if self.input[start..].starts_with('-')
      && let Some((at, end)) = {
        self.pos += 1;
        let digits = self.around_digits();
        self.pos = start;
        digits
      }
    {
      self.pos = end;
      Relation::NotNear(self.gap(at, end)?)
    } else if let Some(gap) = self.before() {
      match gap {
        Some((at, end)) => {
          self.pos = end;
          Relation::Before(Some(self.gap(at, end)?))
        }
        None => {
          self.pos = start + "BEFORE".len();
          Relation::Before(None)
        }
      }
    } else {
      return Ok(None);
    };
    let span = self.span_since(start);
    self.count_operator(span)?;
    self.skip_space();
    Ok(Some((span, relation)))
  }

  /// `A AROUND n B` of two words (or quotes of one word each): the proximity quote `"A B"~n`.
  /// Otherwise (a phrase, an OR group, `BEFORE`, `-AROUND`) a [`Predicate::Proximity`].
  fn near(
    &mut self,
    left: Expr,
    (operator, relation): (Span, Relation),
    depth: usize,
  ) -> Result<Expr> {
    let invalid = |end| QueryError {
      code: "invalid_around",
      span: Span {
        start: left.span.start,
        end,
      },
    };
    let missing = self
      .peek()
      .is_none_or(|c| c.is_whitespace() || c == ')' || self.closes_brace(c));
    if missing || self.is_or() || self.is_and() {
      return Err(invalid(operator.end));
    }
    let right = self.unary(depth)?;
    if let Some(brace) = self.brace_group.take() {
      self.count_operator(brace)?;
    }
    let (Some(first), Some(mut second)) = (side(&left), side(&right)) else {
      return Err(invalid(right.span.end));
    };
    // `A BEFORE 3`: the digits are a word, written as the quote `"3"` (no gap is read from it)
    if let (Relation::Before(None), [Predicate::Word(word)]) = (relation, second.as_mut_slice())
      && word.bytes().all(|c| c.is_ascii_digit())
    {
      second = vec![Predicate::Quote(std::mem::take(word))];
    }
    let span = Span {
      start: left.span.start,
      end: right.span.end,
    };
    let single = |side: &[Predicate]| match side {
      [Predicate::Word(text) | Predicate::Quote(text)] if !text.contains(char::is_whitespace) => {
        Some(text.clone())
      }
      _ => None,
    };
    let predicate = match (relation, single(&first), single(&second)) {
      (Relation::Around(slop), Some(first), Some(second)) => {
        // the two terms make one
        self.terms -= 1;
        Predicate::Near(Near {
          text: format!("{first} {second}"),
          slop,
        })
      }
      _ => Predicate::Proximity(Proximity {
        left: first,
        right: second,
        relation,
      }),
    };
    Ok(Expr {
      span,
      kind: ExprKind::Predicate { predicate },
    })
  }

  fn unary(&mut self, depth: usize) -> Result<Expr> {
    if self.peek() != Some('-') {
      return self.primary(depth);
    }
    let start = self.pos;
    self.advance();
    self.count_operator(self.span_since(start))?;
    if self.peek() == Some('-') || self.peek().is_some_and(char::is_whitespace) {
      return Err(self.here("syntax"));
    }
    let child = Box::new(self.primary(depth + 1)?);
    if let Some(brace) = self.brace_group.take() {
      self.count_operator(brace)?;
    }
    Ok(Expr {
      span: self.span_since(start),
      kind: ExprKind::Not { child },
    })
  }

  fn primary(&mut self, depth: usize) -> Result<Expr> {
    let start = self.pos;
    if depth > MAX_DEPTH {
      return Err(self.here("too_deep"));
    }
    if self.peek() == Some('(') {
      self.advance();
      self.count_operator(self.span_since(start))?;
      self.skip_space();
      let mut expr = self.disjunction(depth + 1)?;
      if self.peek() != Some(')') {
        return Err(self.here("syntax"));
      }
      self.advance();
      if !matches!(expr.kind, ExprKind::Predicate { .. }) {
        expr.span = self.span_since(start);
      }
      return Ok(expr);
    }
    if self.peek() == Some('{') {
      return self.braces(depth);
    }
    if self.is_or() {
      return Err(QueryError {
        code: "syntax",
        span: self.or_span(),
      });
    }
    if self.is_and() {
      return Err(QueryError {
        code: "syntax",
        span: Span {
          start,
          end: start + 3,
        },
      });
    }
    // `AROUND n` is reserved where a term starts too, so no word form of it exists that the
    // canonical text could read as a proximity
    if let Some((_, end)) = self.around_digits() {
      return Err(QueryError {
        code: "invalid_around",
        span: Span { start, end },
      });
    }
    if self.before().is_some() {
      return Err(QueryError {
        code: "invalid_around",
        span: Span {
          start,
          end: start + "BEFORE".len(),
        },
      });
    }
    // `+word` (Gmail style, add-ons C) is the quote `"word"`; a `+` alone stays a word
    let plus = self.peek() == Some('+')
      && self.input[start + 1..]
        .chars()
        .next()
        .is_some_and(|c| c == '"' || (word_char(c) && !self.closes_brace(c)));
    if plus {
      self.advance();
    }
    let predicate = if plus && self.peek() != Some('"') {
      Predicate::Quote(self.bare()?.to_owned())
    } else if self.peek() == Some('"') {
      let text = self.quoted()?;
      if self.peek() == Some('~') {
        // grammar 5: `"A B"~N`, an operator
        let tilde = self.pos;
        self.advance();
        let digits = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
          self.advance();
        }
        let slop = self.input[digits..self.pos]
          .parse::<u8>()
          .ok()
          .filter(|slop| (1..=MAX_SLOP).contains(slop))
          .filter(|_| self.input.as_bytes()[digits] != b'0');
        let Some(slop) = slop else {
          return Err(QueryError {
            code: "invalid_proximity",
            span: self.span_since(tilde),
          });
        };
        self.count_operator(self.span_since(tilde))?;
        Predicate::Near(Near { text, slop })
      } else {
        Predicate::Quote(text)
      }
    } else {
      let first = self.bare()?;
      // a key known before add-ons C with an ASCII colon keeps its errors (`from: x`); a later key, a
      // synonym, a key in capitals or a full-width colon with nothing after it stays a word
      // (`title: x`, `By: name`)
      let operator = operator_key(first).filter(|(typed, _, separator)| {
        (*separator == 1 && (KEYS[..OLD_KEYS].contains(typed) || *typed == "lang"))
          || first.len() > typed.len() + separator
          || self.peek() == Some('"')
      });
      if let Some((typed, key, separator)) = operator {
        self.pos = start + typed.len() + separator;
        let key_span = self.span_since(start);
        // grammar 4: a modifier (`sort:`, `mode:`, `offset:`, `live:`, `nsfw:`, `include:spam`)
        // is not an operator, so a UI toggle never makes a valid query invalid
        let modifier_key = matches!(
          key,
          "mode" | "sort" | "offset" | "live" | "nsfw" | "per_author" | "me"
        );
        if !modifier_key && key != "include" {
          self.count_operator(key_span)?;
        }
        let predicate = if key == "live" {
          self.live_value()?
        } else {
          let at = self.pos;
          let value = if self.peek() == Some('"') {
            self.quoted()?
          } else {
            self.bare()?.to_owned()
          };
          if matches!(key, "feed" | "in" | "me") {
            self.uncounted += self.input[at..self.pos].chars().count();
          }
          field(key, &typed.to_ascii_lowercase(), value).map_err(|code| QueryError {
            code,
            span: self.span_since(start),
          })?
        };
        if key == "include" && !predicate.is_modifier() {
          self.count_operator(key_span)?;
        }
        predicate
      } else {
        let normalized = argus_text::normalize(first);
        if normalized.len() > MAX_BYTES || normalized.chars().count() > MAX_SCALARS {
          return Err(QueryError {
            code: "normalized_query_too_long",
            span: self.span_since(start),
          });
        }
        if let Some(stem) = prefix_stem(first) {
          let normalized = argus_text::normalize(stem);
          if normalized.chars().count() < MIN_PREFIX
            || !normalized.bytes().all(|c| c.is_ascii_alphanumeric())
          {
            return Err(QueryError {
              code: "invalid_prefix",
              span: self.span_since(start),
            });
          }
          self.count_operator(self.span_since(start))?;
          self.terms += 1;
          let span = self.span_since(start);
          if self.terms > MAX_TERMS {
            return Err(QueryError {
              code: "too_many_terms",
              span,
            });
          }
          return Ok(Expr {
            span,
            kind: ExprKind::Predicate {
              predicate: Predicate::Prefix(normalized),
            },
          });
        }
        if let Some(key) = unknown_operator(first) {
          let planned = PLANNED.contains(&key.to_ascii_lowercase().as_str());
          self.unknown.push(UnknownOperator {
            key: key.to_owned(),
            span: Span {
              start,
              end: start + key.len() + 1,
            },
            suggestion: suggestion(key).filter(|_| !planned),
            planned,
          });
        }
        Predicate::Word(first.to_owned())
      }
    };
    self.terms += 1;
    let span = self.span_since(start);
    if self.terms > MAX_TERMS {
      return Err(QueryError {
        code: "too_many_terms",
        span,
      });
    }
    Ok(Expr {
      span,
      kind: ExprKind::Predicate { predicate },
    })
  }

  /// `{a b c}` (Gmail style, add-ons C): `(a OR b OR c)`. The terms are separated by spaces; an
  /// `OR` or `|` among them changes nothing.
  fn braces(&mut self, depth: usize) -> Result<Expr> {
    let start = self.pos;
    self.advance();
    let brace = self.span_since(start);
    self.braces += 1;
    let mut children = Vec::new();
    loop {
      self.skip_space();
      let mut or = false;
      while self.is_or() {
        self.pos = self.or_span().end;
        or = true;
        if !self.skip_space() {
          return Err(self.here("syntax"));
        }
      }
      match self.peek() {
        Some('}') if !children.is_empty() && !or => break,
        None | Some('}' | ')') => return Err(self.here("syntax")),
        _ => {}
      }
      if !children.is_empty() {
        if !self.input[..self.pos].ends_with(char::is_whitespace) {
          return Err(self.here("syntax"));
        }
        // one OR between each two terms, as in `(a OR b)`
        let at = self.pos;
        self.count_operator(Span {
          start: at,
          end: at + self.peek().map_or(0, char::len_utf8),
        })?;
      }
      children.push(self.unary(depth + 1)?);
      // a group in a group is flattened: no parentheses to count
      self.brace_group = None;
    }
    self.advance();
    self.braces -= 1;
    let mut expr = combine(children, false);
    if !matches!(expr.kind, ExprKind::Predicate { .. }) {
      expr.span = self.span_since(start);
    }
    // the braces count like the parentheses of the canonical form: only where it has them, which
    // the caller knows (a negation, or an AND with other terms)
    self.brace_group = matches!(expr.kind, ExprKind::Or { .. }).then_some(brace);
    Ok(expr)
  }

  fn live_value(&mut self) -> Result<Predicate> {
    let start = self.pos;
    if self.peek() == Some('"') {
      self.quoted_value(true)?;
    } else if self.peek().is_some_and(word_char) {
      match self.bare()? {
        "true" => return Ok(Predicate::Live(true)),
        "false" => return Ok(Predicate::Live(false)),
        _ => {}
      }
    }
    Err(QueryError {
      code: "invalid_live_value",
      span: self.span_since(start),
    })
  }

  fn bare(&mut self) -> Result<&'a str> {
    let start = self.pos;
    while self
      .peek()
      .is_some_and(|c| word_char(c) && !self.closes_brace(c))
    {
      self.advance();
    }
    if self.pos == start {
      return Err(self.here("syntax"));
    }
    Ok(&self.input[start..self.pos])
  }

  fn quoted(&mut self) -> Result<String> {
    self.quoted_value(false)
  }

  fn quoted_value(&mut self, allow_empty: bool) -> Result<String> {
    let start = self.pos;
    self.advance();
    let mut value = String::new();
    while let Some(c) = self.advance() {
      match c {
        '"' => {
          if !allow_empty && value.trim().is_empty() {
            break;
          }
          return Ok(value);
        }
        '\\' => {
          let escape = self.pos - 1;
          match self.advance() {
            Some(c @ ('"' | '\\')) => value.push(c),
            _ => {
              return Err(QueryError {
                code: "syntax",
                span: self.span_since(escape),
              });
            }
          }
        }
        c if c.is_control() => {
          return Err(QueryError {
            code: "syntax",
            span: self.span_since(self.pos - c.len_utf8()),
          });
        }
        c => value.push(c),
      }
    }
    Err(QueryError {
      code: "syntax",
      span: self.span_since(start),
    })
  }
}

/// A side of a proximity: a word or a quote, or an OR group of them.
fn side(expr: &Expr) -> Option<Vec<Predicate>> {
  let text = |expr: &Expr| match &expr.kind {
    ExprKind::Predicate {
      predicate: predicate @ (Predicate::Word(_) | Predicate::Quote(_)),
    } => Some(predicate.clone()),
    _ => None,
  };
  match &expr.kind {
    ExprKind::Or { children } => children.iter().map(text).collect(),
    _ => text(expr).map(|predicate| vec![predicate]),
  }
}

pub(crate) fn combine(mut children: Vec<Expr>, conjunction: bool) -> Expr {
  if children.len() == 1 {
    return children.remove(0);
  }
  let span = Span {
    start: children.first().unwrap().span.start,
    end: children.last().unwrap().span.end,
  };
  let children = children
    .into_iter()
    .flat_map(|expr| match expr.kind {
      ExprKind::And { children } if conjunction => children,
      ExprKind::Or { children } if !conjunction => children,
      _ => vec![expr],
    })
    .collect();
  let kind = if conjunction {
    ExprKind::And { children }
  } else {
    ExprKind::Or { children }
  };
  Expr { span, kind }
}

/// The canonical key of an operator key: a key of the grammar or a synonym of one (grammar 5,
/// add-ons C), compared without regard to ASCII case.
fn canonical_key(key: &str) -> Option<&'static str> {
  let key = key.to_ascii_lowercase();
  KEYS
    .iter()
    .find(|known| **known == key)
    .copied()
    .or_else(|| {
      SYNONYMS
        .iter()
        .find(|(synonym, _)| *synonym == key)
        .map(|(_, canonical)| *canonical)
    })
}

/// The keys from before add-ons C: the first ones of [`KEYS`].
const OLD_KEYS: usize = 23;
const KEYS: [&str; 42] = [
  "from",
  "to",
  "mention",
  "reply",
  "kind",
  "t",
  "since",
  "until",
  "has",
  "site",
  "include",
  "language",
  "following",
  "nsfw",
  "sentiment",
  "domain",
  "mode",
  "sort",
  "offset",
  "live",
  "is",
  "thread",
  "similar",
  "len",
  "pow",
  "images",
  "title",
  "quote",
  "emoji",
  "client",
  "via",
  "label",
  "geo",
  "url",
  "per_author",
  "likes",
  "reposts",
  "zaps",
  "replies",
  "feed",
  "me",
  "in",
];

/// Other names of keys, read as the canonical key (`lang:` since grammar 4, the rest since
/// add-ons C). Typo guesses (`form:`) are not synonyms; they are suggested only.
pub(crate) const SYNONYMS: [(&str, &str); 11] = [
  ("lang", "language"),
  ("author", "from"),
  ("by", "from"),
  ("mentions", "mention"),
  ("tag", "t"),
  ("hashtag", "t"),
  ("after", "since"),
  ("before", "until"),
  ("newer_than", "since"),
  ("older_than", "until"),
  ("subject", "title"),
];

/// Keys planned but not supported yet: an unknown operator of one is marked as planned.
const PLANNED: [&str; 0] = [];

/// The key of a term written `key:value` (or `key：value`, a full-width colon) when the key is
/// one of the grammar or a synonym: the key as typed, its canonical form and the length of the
/// separator in bytes.
fn operator_key(term: &str) -> Option<(&str, &'static str, usize)> {
  let (at, separator) = term.char_indices().find(|(_, c)| matches!(c, ':' | '：'))?;
  let typed = &term[..at];
  canonical_key(typed).map(|key| (typed, key, separator.len_utf8()))
}

/// The stem of a prefix term (grammar 6): a word ending in one `*` whose other characters are
/// letters or digits (`nost*`, `東京*`). Other words with a `*` (`*`, `a*b`, `https://x/*`) stay
/// words.
fn prefix_stem(word: &str) -> Option<&str> {
  let stem = word.strip_suffix('*')?;
  (!stem.is_empty() && stem.chars().all(char::is_alphanumeric)).then_some(stem)
}

/// A word that looks like an operator of an unknown key (`author:x` before add-ons C,
/// `-colour:red`): two to twenty ASCII letters or `_`, a colon and a value that does not start
/// with `//` (a URL) and is not a NIP-21 URI (`nostr:npub1…`). It stays a word; the key is
/// returned for a warning.
fn unknown_operator(word: &str) -> Option<&str> {
  let (key, value) = word.split_once(':')?;
  ((2..=20).contains(&key.len())
    && key.bytes().all(|c| c.is_ascii_alphabetic() || c == b'_')
    && !value.is_empty()
    && !value.starts_with("//")
    && !key.eq_ignore_ascii_case("nostr")
    && canonical_key(key).is_none())
  .then_some(key)
}

/// The canonical key nearest to an unknown key: by restricted Damerau–Levenshtein distance over
/// the keys and synonyms, at most 1 for a key of 4 letters and 2 for a longer one; a shorter key
/// only when two of its letters are swapped.
fn suggestion(key: &str) -> Option<&'static str> {
  let key = key.to_ascii_lowercase();
  let limit = if key.len() <= 4 { 1 } else { 2 };
  KEYS
    .iter()
    .map(|known| (*known, *known))
    .chain(SYNONYMS.iter().copied())
    // a key of up to 3 letters only as two letters swapped (`ot:` → `to:`): words such as `No:`,
    // `id:` or `at:` are near too many short keys
    .filter(|(name, _)| key.len() > 3 || swapped(&key, name))
    .map(|(name, canonical)| (distance(&key, name), canonical))
    .filter(|(distance, _)| *distance <= limit)
    .min_by_key(|(distance, _)| *distance)
    .map(|(_, canonical)| canonical)
}

/// `b` is `a` with two neighbouring letters swapped.
fn swapped(a: &str, b: &str) -> bool {
  let (a, b) = (a.as_bytes(), b.as_bytes());
  let diff: Vec<usize> = (0..a.len()).filter(|&i| b.get(i) != Some(&a[i])).collect();
  a.len() == b.len()
    && diff.len() == 2
    && diff[1] == diff[0] + 1
    && a[diff[0]] == b[diff[1]]
    && a[diff[1]] == b[diff[0]]
}

/// Restricted Damerau–Levenshtein (optimal string alignment) distance of two ASCII strings.
fn distance(a: &str, b: &str) -> usize {
  let (a, b) = (a.as_bytes(), b.as_bytes());
  let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
  for (i, row) in rows.iter_mut().enumerate() {
    row[0] = i;
  }
  for (j, cell) in rows[0].iter_mut().enumerate() {
    *cell = j;
  }
  for i in 1..=a.len() {
    for j in 1..=b.len() {
      let cost = usize::from(a[i - 1] != b[j - 1]);
      let mut best = (rows[i - 1][j] + 1)
        .min(rows[i][j - 1] + 1)
        .min(rows[i - 1][j - 1] + cost);
      if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
        best = best.min(rows[i - 2][j - 2] + 1);
      }
      rows[i][j] = best;
    }
  }
  rows[a.len()][b.len()]
}

/// The predicate of a canonical key and its value. `typed` is the key as written, in lowercase:
/// `tag:` and `hashtag:` drop one leading `#` of the value (`t:` keeps it).
fn field(key: &str, typed: &str, value: String) -> std::result::Result<Predicate, &'static str> {
  const INVALID: &str = "invalid_value";
  const INVALID_DATE: &str = "invalid_date";
  Ok(match key {
    "from" => Predicate::From(author_or_me(&value).ok_or(INVALID)?),
    "to" | "mention" if value.eq_ignore_ascii_case("me") => Predicate::Mention(Reference::Me),
    "to" | "mention" => Predicate::Mention(reference(&value, true).ok_or(INVALID)?),
    "reply" => Predicate::Reply(reference(&value, false).ok_or(INVALID)?),
    "kind" if value.bytes().all(|c| c.is_ascii_digit()) => {
      Predicate::Kind(value.parse().map_err(|_| INVALID)?)
    }
    "t" => {
      let tag = if typed == "t" {
        value.as_str()
      } else {
        value.strip_prefix('#').unwrap_or(&value)
      };
      match (tag, prefix_stem(tag)) {
        ("", _) => return Err(INVALID),
        // grammar 6: `t:nos*`, a hashtag prefix of at least MIN_PREFIX characters
        (_, Some(stem)) if stem.chars().count() < MIN_PREFIX => return Err("invalid_prefix"),
        (_, Some(stem)) => Predicate::TagPrefix(stem.to_owned()),
        (tag, None) => Predicate::Tag(tag.to_owned()),
      }
    }
    "similar" => match reference(&value, false) {
      Some(Reference::Event(id)) => Predicate::Similar(id),
      _ => return Err(INVALID),
    },
    // grammar 5: a JST day, an instant with an offset, or `-N{m,h,d,w}` (crate::Time); relative
    // words (`今日`, `N日前`, ...) stay a client's to resolve
    "since" | "until" => {
      let time = if matches!(typed, "newer_than" | "older_than") {
        gmail_age(&value)
      } else {
        value.parse().ok()
      }
      .ok_or(INVALID_DATE)?;
      if key == "since" {
        Predicate::Since(time)
      } else {
        Predicate::Until(time)
      }
    }
    "has" => Predicate::Has(match value.as_str() {
      "image" | "images" | "photo" | "photos" | "picture" | "pictures" => Media::Image,
      "video" | "videos" | "movie" | "movies" => Media::Video,
      "url" | "link" | "links" => Media::Url,
      "audio" => Media::Audio,
      "cw" => Media::Cw,
      "emoji" => Media::Emoji,
      "hashtag" | "hashtags" => Media::Hashtag,
      "zap" => return Err("unsupported_has_zap"),
      _ => return Err(INVALID),
    }),
    "site" => Predicate::Site(domain(&value).ok_or(INVALID)?),
    "include" => Predicate::Include(value),
    // ISO 639-1; `lang:` is a synonym canonicalised to `language:`
    "language" if value.len() == 2 && value.bytes().all(|c| c.is_ascii_lowercase()) => {
      Predicate::Language(value)
    }
    "following" => Predicate::Following(author_or_me(&value).ok_or(INVALID)?),
    "me" => Predicate::Me(author(&value).ok_or(INVALID)?),
    "feed" => match quoted_post(&value) {
      Some(Reference::Address(address)) if address.kind() == FEED_KIND => Predicate::Feed(address),
      _ => return Err(INVALID),
    },
    "in" => match quoted_post(&value) {
      Some(Reference::Address(address)) if crate::is_people_list(&address) => {
        Predicate::In(address)
      }
      _ => return Err(INVALID),
    },
    "nsfw" => Predicate::Nsfw(match value.as_str() {
      "true" => true,
      "false" => false,
      _ => return Err(INVALID),
    }),
    "is" => Predicate::Is(match value.as_str() {
      "reply" | "replies" => Is::Reply,
      "bot" | "bots" => Is::Bot,
      "quote" | "quotes" => Is::Quote,
      "bridged" => Is::Bridged,
      _ => return Err(INVALID),
    }),
    "thread" => match reference(&value, false) {
      Some(Reference::Event(id)) => Predicate::Thread(id),
      _ => return Err(INVALID),
    },
    // grammar 7
    "len" => Predicate::Len(value.parse().map_err(|_| INVALID)?),
    "pow" => Predicate::Pow(value.parse().map_err(|_| INVALID)?),
    "images" => Predicate::Images(value.parse().map_err(|_| INVALID)?),
    // no prefix: `*` would be a symbol the title does not have
    "title" if prefix_stem(&value).is_none() => Predicate::Title(value),
    "quote" => Predicate::Quoting(quoted_post(&value).ok_or(INVALID)?),
    "emoji" => {
      let name = value.strip_prefix(':').unwrap_or(&value);
      let name = name.strip_suffix(':').unwrap_or(name);
      Predicate::Emoji(short_key(name).ok_or(INVALID)?.to_owned())
    }
    "client" => Predicate::Client(fold_key(&value).ok_or(INVALID)?),
    "via" => Predicate::Via(fold_key(&value).ok_or(INVALID)?),
    "label" => Predicate::Label(short_key(&value).ok_or(INVALID)?.to_owned()),
    "geo" => Predicate::Geo(value.parse().map_err(|_| INVALID)?),
    "url" => Predicate::Url(url_prefix(&value).ok_or(INVALID)?),
    "per_author" => match value.parse::<u8>() {
      Ok(count) if (1..=MAX_PER_AUTHOR).contains(&count) && !value.starts_with(['0', '+']) => {
        Predicate::PerAuthor(count)
      }
      _ => return Err(INVALID),
    },
    // grammar 8
    "likes" => reactions(ReactionCount::Likes, &value)?,
    "reposts" => reactions(ReactionCount::Reposts, &value)?,
    "zaps" => reactions(ReactionCount::Zaps, &value)?,
    "replies" => reactions(ReactionCount::Replies, &value)?,
    "sentiment" => Predicate::Sentiment(value),
    "domain" => Predicate::Domain(value),
    "mode" => Predicate::Mode(match value.as_str() {
      "keyword" => Mode::Keyword,
      "hybrid" => Mode::Hybrid,
      "semantic" => Mode::Semantic,
      _ => return Err(INVALID),
    }),
    "offset" if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) => {
      match value.parse::<u16>() {
        Ok(n) if n < MAX_RESULT_DEPTH => Predicate::Offset(n),
        _ => return Err(INVALID),
      }
    }
    "sort" => Predicate::Sort(match value.as_str() {
      "newest" | "new" | "latest" | "recent" => Sort::Newest,
      "relevance" | "relevant" | "score" => Sort::Relevance,
      "top" => Sort::Top,
      "hot" => Sort::Hot,
      _ => return Err(INVALID),
    }),
    _ => return Err(INVALID),
  })
}

fn reactions(count: ReactionCount, value: &str) -> std::result::Result<Predicate, &'static str> {
  Reactions::parse(count, value)
    .map(Predicate::Reactions)
    .ok_or("invalid_step")
}

/// The post of `quote:`: an event, or the address of a replaceable one.
fn quoted_post(value: &str) -> Option<Reference> {
  if let Ok(Pointer::Address { address, .. }) = value.parse() {
    return Some(Reference::Address(address));
  }
  match reference(value, false)? {
    reference @ (Reference::Event(_) | Reference::Address(_)) => Some(reference),
    _ => None,
  }
}

/// The value of `url:`: a host alone (`example.com`; any port and path), or the start of a
/// [`url_key`] (`example.com/a`, `example.com:8080/`), kept as [`readable_url`]. The scheme may be
/// left out.
fn url_prefix(value: &str) -> Option<String> {
  // `://` further on belongs to the path or the query (`web.archive.org/web/2020/https://…`)
  let scheme = value.split_once("://").is_some_and(|(scheme, _)| {
    !scheme.is_empty() && scheme.bytes().all(|c| c.is_ascii_alphanumeric())
  });
  let written = if scheme {
    http_url(value)?
  } else {
    http_url(&format!("https://{value}"))?
  };
  if !host_key(&written)?.contains(['.', ':']) {
    return None;
  }
  let key = url_key(&written)?;
  Some(match key.strip_suffix('/') {
    Some(host) if Some(host) == host_key(&written) => host.to_owned(),
    _ => readable_url(&key),
  })
}

/// A Gmail age (`newer_than:2d`, `older_than:1y`; add-ons C): N days (`d`), weeks (`w`),
/// months (`m`, 30 days each) or years (`y`, 365 days each), as the relative time `-N{d,w}`.
fn gmail_age(value: &str) -> Option<crate::Time> {
  let last = value.chars().last()?;
  let amount = &value[..value.len() - last.len_utf8()];
  let unit = last.to_ascii_lowercase();
  if amount.is_empty() || amount.len() > 7 || !amount.bytes().all(|c| c.is_ascii_digit()) {
    return None;
  }
  let amount: u32 = amount.parse().ok()?;
  let (amount, unit) = match unit {
    'd' | 'w' => (amount, unit),
    'm' => (amount.checked_mul(30)?, 'd'),
    'y' => (amount.checked_mul(365)?, 'd'),
    _ => return None,
  };
  format!("-{amount}{unit}").parse().ok()
}

fn author_or_me(value: &str) -> Option<Author> {
  if value.eq_ignore_ascii_case("me") {
    return Some(Author::Me);
  }
  author(value)
}

fn author(value: &str) -> Option<Author> {
  if let Ok(key) = value.to_ascii_lowercase().parse() {
    return Some(Author::Pubkey(key));
  }
  if let Ok(Pointer::Npub(key)) = value.parse() {
    return Some(Author::Pubkey(key));
  }
  nip05(value).map(Author::Nip05)
}

/// A NIP-05 identifier. Grammar 5: a bare domain is `_@domain`, and the local part is
/// lowercased (NIP-05 allows only `a-z0-9-_.`, clients often write capitals).
fn nip05(value: &str) -> Option<Nip05> {
  let Some((name, host)) = value.split_once('@') else {
    return Some(Nip05 {
      name: "_".into(),
      domain: domain(value)?,
    });
  };
  let name = name.to_ascii_lowercase();
  if name.is_empty()
    || name.len() > 64
    || !name
      .bytes()
      .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.'))
  {
    return None;
  }
  Some(Nip05 {
    name,
    domain: domain(host)?,
  })
}

fn domain(input: &str) -> Option<String> {
  if input
    .chars()
    .any(|c| matches!(c, ':' | '/' | '%' | '\\' | '?' | '#' | '@' | '[' | ']'))
  {
    return None;
  }
  let Host::Domain(value) = Host::parse(input).ok()? else {
    return None;
  };
  let value = value.strip_suffix('.').unwrap_or(&value);
  if !value.contains('.')
    || value.len() > 253
    || !value.split('.').all(|label| {
      !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    })
  {
    return None;
  }
  Some(value.to_ascii_lowercase())
}

fn reference(value: &str, mention: bool) -> Option<Reference> {
  if let Some((prefix, suffix)) = value.split_once(':') {
    return match prefix {
      "e" => suffix
        .to_ascii_lowercase()
        .parse()
        .ok()
        .map(Reference::Event),
      "a" => {
        let (kind, tail) = suffix.split_once(':')?;
        let (key, d) = tail
          .split_once(':')
          .map_or((tail, None), |(key, d)| (key, Some(d)));
        let mut normalized = format!("{kind}:{}", key.to_ascii_lowercase());
        if let Some(d) = d {
          normalized.push(':');
          normalized.push_str(d);
        }
        normalized.parse().ok().map(Reference::Address)
      }
      "i" if !suffix.trim().is_empty() => Some(Reference::External(suffix.into())),
      _ => None,
    };
  }
  if mention && let Ok(key) = value.to_ascii_lowercase().parse() {
    return Some(Reference::Pubkey(key));
  }
  if !mention && let Ok(id) = value.to_ascii_lowercase().parse() {
    return Some(Reference::Event(id));
  }
  match value.parse().ok() {
    Some(Pointer::Npub(key)) if mention => Some(Reference::Pubkey(key)),
    Some(Pointer::Note(id) | Pointer::Event { id, .. }) => Some(Reference::Event(id)),
    Some(_) => None,
    None if mention => nip05(value).map(Reference::Nip05),
    None => None,
  }
}
