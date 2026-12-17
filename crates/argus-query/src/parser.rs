use argus_nostr::Pointer;
use url::Host;

use crate::{
  Author, Expr, ExprKind, MAX_BYTES, MAX_DEPTH as MAX_RESULT_DEPTH, MAX_SCALARS, Media, Mode,
  Nip05, ParsedQuery, Predicate, QueryError, Reference, Sort, Span,
};

const MAX_OPERATORS: usize = 5;
const MAX_TERMS: usize = 32;
const MAX_DEPTH: usize = 8;
type Result<T> = std::result::Result<T, QueryError>;

pub fn parse(input: &str) -> Result<ParsedQuery> {
  let mut warnings = Vec::new();
  let mut nip05 = Vec::new();
  let ast = parse_tree(input)?;
  let mut modes = 0;
  let mut live = None;
  let mut sort = None;
  let mut offset = None;
  visit(&ast, true, &mut |predicate, span, mode_allowed| {
    if let Some(warning) = predicate.warning()
      && !warnings.contains(&warning)
    {
      warnings.push(warning);
    }
    if let Predicate::From(Author::Nip05(id)) = predicate
      && !nip05.contains(id)
    {
      nip05.push(id.clone());
      if nip05.len() > 2 {
        return Err(QueryError {
          code: "too_many_nip05",
          span,
        });
      }
    }
    if let Predicate::Mode(_) = predicate {
      modes += 1;
      if modes > 1 || !mode_allowed {
        return Err(QueryError {
          code: "invalid_mode_placement",
          span,
        });
      }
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
    Ok(())
  })?;
  if positive(&ast, true) != Some(true) {
    return Err(QueryError {
      code: "positive_required",
      span: ast.span,
    });
  }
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
    nip05,
    live,
    sort,
    offset,
  })
}

/// Calls `visitor` for every predicate with whether a query modifier (`live:`, `sort:`, `mode:`)
/// may stand there. Modifiers apply to the whole query wherever they are written, so they are
/// allowed at the root and as a term of any AND, also one inside an OR branch (`a OR b live:true`).
/// They are refused as an OR branch of their own (`a OR live:true`, also a branch of modifiers
/// only such as `a OR (live:true sort:newest)`) and under a negation.
fn visit(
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
  matches!(
    &expr.kind,
    ExprKind::Predicate {
      predicate: Predicate::Live(_)
        | Predicate::Sort(_)
        | Predicate::Mode(_)
        | Predicate::Offset(_)
    }
  )
}

fn positive(expr: &Expr, polarity: bool) -> Option<bool> {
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

fn parse_tree(input: &str) -> Result<Expr> {
  if let Some((start, c)) = input.char_indices().nth(MAX_SCALARS) {
    return Err(QueryError {
      code: "query_too_long",
      span: Span {
        start,
        end: start + c.len_utf8(),
      },
    });
  }
  let mut parser = Parser {
    input,
    pos: 0,
    operators: 0,
    terms: 0,
  };
  parser.skip_space();
  let expr = parser.disjunction(0)?;
  if parser.peek().is_some() {
    return Err(parser.here("syntax"));
  }
  Ok(expr)
}

pub(crate) fn word_char(c: char) -> bool {
  !c.is_control() && !c.is_whitespace() && !matches!(c, '"' | '(' | ')')
}

struct Parser<'a> {
  input: &'a str,
  pos: usize,
  operators: usize,
  terms: usize,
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

  fn is_or(&self) -> bool {
    self.input[self.pos..]
      .strip_prefix("OR")
      .is_some_and(|rest| {
        rest
          .chars()
          .next()
          .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | ')'))
      })
  }

  fn or_span(&self) -> Span {
    Span {
      start: self.pos,
      end: self.pos + 2,
    }
  }

  fn disjunction(&mut self, depth: usize) -> Result<Expr> {
    let mut children = vec![self.conjunction(depth)?];
    while self.is_or() {
      let span = self.or_span();
      self.pos += 2;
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
      children.push(self.unary(depth)?);
    }
    Ok(combine(children, true))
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
    if self.is_or() {
      return Err(QueryError {
        code: "syntax",
        span: self.or_span(),
      });
    }
    let predicate = if self.peek() == Some('"') {
      Predicate::Quote(self.quoted()?)
    } else {
      let first = self.bare()?;
      if let Some((key, _)) = first.split_once(':').filter(|(key, _)| known_key(key)) {
        self.pos = start + key.len() + 1;
        // a page of any expression can be asked for: `offset:` is not an operator
        if key != "offset" {
          self.count_operator(self.span_since(start))?;
        }
        if key == "live" {
          self.live_value()?
        } else {
          let value = if self.peek() == Some('"') {
            self.quoted()?
          } else {
            self.bare()?.to_owned()
          };
          field(key, value).map_err(|code| QueryError {
            code,
            span: self.span_since(start),
          })?
        }
      } else {
        let normalized = argus_text::normalize(first);
        if normalized.len() > MAX_BYTES || normalized.chars().count() > MAX_SCALARS {
          return Err(QueryError {
            code: "normalized_query_too_long",
            span: self.span_since(start),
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
    while self.peek().is_some_and(word_char) {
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

fn combine(mut children: Vec<Expr>, conjunction: bool) -> Expr {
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

fn known_key(key: &str) -> bool {
  matches!(
    key,
    "from"
      | "to"
      | "mention"
      | "reply"
      | "kind"
      | "t"
      | "since"
      | "until"
      | "has"
      | "site"
      | "include"
      | "language"
      | "nsfw"
      | "sentiment"
      | "domain"
      | "mode"
      | "sort"
      | "offset"
      | "live"
  )
}

fn field(key: &str, value: String) -> std::result::Result<Predicate, &'static str> {
  const INVALID: &str = "invalid_value";
  const INVALID_DATE: &str = "invalid_date";
  Ok(match key {
    "from" => Predicate::From(author(&value).ok_or(INVALID)?),
    "to" | "mention" => Predicate::Mention(reference(&value, true).ok_or(INVALID)?),
    "reply" => Predicate::Reply(reference(&value, false).ok_or(INVALID)?),
    "kind" if value.bytes().all(|c| c.is_ascii_digit()) => {
      Predicate::Kind(value.parse().map_err(|_| INVALID)?)
    }
    "t" => Predicate::Tag(value),
    // grammar 3: a JST day only; relative words (`今日`, `N日前`, ...) are a client's to resolve
    "since" => Predicate::Since(value.parse().map_err(|_| INVALID_DATE)?),
    "until" => Predicate::Until(value.parse().map_err(|_| INVALID_DATE)?),
    "has" => Predicate::Has(match value.as_str() {
      "image" => Media::Image,
      "video" => Media::Video,
      "url" => Media::Url,
      "zap" => return Err("unsupported_has_zap"),
      _ => return Err(INVALID),
    }),
    "site" => Predicate::Site(domain(&value).ok_or(INVALID)?),
    "include" => Predicate::Include(value),
    "language" => Predicate::Language(value),
    "nsfw" => Predicate::Nsfw(value),
    "sentiment" => Predicate::Sentiment(value),
    "domain" => Predicate::Domain(value),
    "mode" => Predicate::Mode(match value.as_str() {
      "keyword" => Mode::Keyword,
      "hybrid" | "semantic" => return Err("unsupported_mode"),
      _ => return Err(INVALID),
    }),
    "offset" if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) => {
      match value.parse::<u16>() {
        Ok(n) if n < MAX_RESULT_DEPTH => Predicate::Offset(n),
        _ => return Err(INVALID),
      }
    }
    "sort" => Predicate::Sort(match value.as_str() {
      "newest" => Sort::Newest,
      "relevance" => Sort::Relevance,
      _ => return Err(INVALID),
    }),
    _ => return Err(INVALID),
  })
}

fn author(value: &str) -> Option<Author> {
  if let Ok(key) = value.to_ascii_lowercase().parse() {
    return Some(Author::Pubkey(key));
  }
  if let Ok(Pointer::Npub(key)) = value.parse() {
    return Some(Author::Pubkey(key));
  }
  let (name, host) = value.split_once('@')?;
  if name.is_empty()
    || name.len() > 64
    || !name
      .bytes()
      .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.'))
  {
    return None;
  }
  Some(Author::Nip05(Nip05 {
    name: name.into(),
    domain: domain(host)?,
  }))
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
  match value.parse().ok()? {
    Pointer::Npub(key) if mention => Some(Reference::Pubkey(key)),
    Pointer::Note(id) | Pointer::Event { id, .. } => Some(Reference::Event(id)),
    _ => None,
  }
}
