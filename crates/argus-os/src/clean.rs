//! Text cleaning before embedding (design §5.7, rule R3): the embedding input only. Keyword
//! search, `fields()`, CLD2 and Laya keep the raw text.
//!
//! R3, in this order (each pass on the result of the one before, as measured in
//! a study that is not published): drop `nostr:` references, drop URLs, drop hashtags with their
//! word; then collapse whitespace. The measured regexes, ported by hand:
//! - `nostr:(?:npub|nsec|note|nevent|nprofile|naddr|nrelay)1[0-9a-z]+`, case-insensitive;
//! - `https?://\S+`, case-insensitive;
//! - `(?<![\w&])#([^\s#!-/:-@\[-^`{-~　、。！？「」（）]+)`, plus the full-width `＃` (untested in the
//!   study, added as a guess).
//!
//! A change of any rule is a new [`CLEAN_RULE`]: it is part of the ruri version, so the backlog lane
//! embeds again.

/// The rule id in the ruri version string (`clean:<rule id>`).
pub const CLEAN_RULE: &str = "r3";

const NOSTR_PREFIXES: [&str; 7] = [
  "nprofile", "nevent", "nrelay", "naddr", "npub", "nsec", "note",
];

/// R3 of `text`, whitespace collapsed and trimmed; empty when nothing is left.
pub fn clean(text: &str) -> String {
  let text = drop_nostr(text);
  let text = drop_urls(&text);
  let text = drop_hashtags(&text);
  collapse(&text)
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
  text
    .get(..prefix.len())
    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// The length of a `nostr:` reference at the start of `text`, if one is there.
fn nostr_reference(text: &str) -> Option<usize> {
  if !starts_with_ignore_case(text, "nostr:") {
    return None;
  }
  let rest = &text[6..];
  // Alternation order of the regex: the first prefix that leads to a match wins; `n…1` then
  // needs at least one [0-9a-z] (any case) after the `1`.
  for prefix in NOSTR_PREFIXES {
    if starts_with_ignore_case(rest, prefix) && rest[prefix.len()..].starts_with('1') {
      let body = &rest[prefix.len() + 1..];
      let run = body
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric())
        .count();
      if run > 0 {
        return Some(6 + prefix.len() + 1 + run);
      }
    }
  }
  None
}

fn drop_nostr(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut rest = text;
  while let Some(position) = find_ignore_case(rest, "nostr:") {
    out.push_str(&rest[..position]);
    let candidate = &rest[position..];
    match nostr_reference(candidate) {
      Some(length) => {
        out.push(' ');
        rest = &candidate[length..];
      }
      None => {
        out.push_str(&candidate[..1]);
        rest = &candidate[1..];
      }
    }
  }
  out.push_str(rest);
  out
}

fn find_ignore_case(text: &str, needle: &str) -> Option<usize> {
  let bytes = text.as_bytes();
  let needle = needle.as_bytes();
  (0..bytes.len().saturating_sub(needle.len() - 1))
    .find(|&start| bytes[start..start + needle.len()].eq_ignore_ascii_case(needle))
}

fn drop_urls(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut rest = text;
  loop {
    let http = find_ignore_case(rest, "http");
    let Some(position) = http else { break };
    let candidate = &rest[position..];
    let scheme = if starts_with_ignore_case(candidate, "https://") {
      8
    } else if starts_with_ignore_case(candidate, "http://") {
      7
    } else {
      0
    };
    let body = candidate[scheme..]
      .char_indices()
      .find(|(_, c)| c.is_whitespace())
      .map_or(candidate.len() - scheme, |(index, _)| index);
    out.push_str(&rest[..position]);
    if scheme > 0 && body > 0 {
      out.push(' ');
      rest = &candidate[scheme + body..];
    } else {
      out.push_str(&candidate[..1]);
      rest = &candidate[1..];
    }
  }
  out.push_str(rest);
  out
}

fn is_hash(c: char) -> bool {
  c == '#' || c == '＃'
}

/// `\w` of Python's `re` (Unicode): alphanumeric or `_`.
fn is_word(c: char) -> bool {
  c.is_alphanumeric() || c == '_'
}

/// A character that may be part of a hashtag's word.
fn is_tag_char(c: char) -> bool {
  !(c.is_whitespace()
    || is_hash(c)
    || matches!(c, '!'..='/' | ':'..='@' | '['..='^' | '`' | '{'..='~')
    || matches!(
      c,
      '\u{3000}' | '、' | '。' | '！' | '？' | '「' | '」' | '（' | '）'
    ))
}

fn drop_hashtags(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut previous: Option<char> = None;
  let mut chars = text.char_indices().peekable();
  while let Some((index, c)) = chars.next() {
    let starts = is_hash(c) && !previous.is_some_and(|p| is_word(p) || p == '&');
    if starts {
      let word: usize = text[index + c.len_utf8()..]
        .chars()
        .take_while(|&c| is_tag_char(c))
        .map(char::len_utf8)
        .sum();
      if word > 0 {
        out.push(' ');
        let end = index + c.len_utf8() + word;
        while chars.peek().is_some_and(|&(next, _)| next < end) {
          previous = chars.next().map(|(_, c)| c);
        }
        continue;
      }
    }
    out.push(c);
    previous = Some(c);
  }
  out
}

fn collapse(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The embedding text of a profile (kind 0 content, design §5.7): the cleaned `display_name`
/// (else `name`), a newline, then the cleaned `about`. None for invalid JSON (no vector); an empty
/// string when nothing is left (a vector-less `emb_v`). No pubkey, NIP-05, website, picture or
/// lightning address is read.
pub fn profile_text(content: &str) -> Option<String> {
  let value: serde_json::Value = serde_json::from_str(content).ok()?;
  let object = value.as_object()?;
  let field = |key: &str| {
    object
      .get(key)
      .and_then(serde_json::Value::as_str)
      .map(clean)
      .filter(|text| !text.is_empty())
  };
  let name = field("display_name").or_else(|| field("name"));
  let about = field("about");
  Some(match (name, about) {
    (Some(name), Some(about)) => format!("{name}\n{about}"),
    (Some(name), None) => name,
    (None, Some(about)) => about,
    (None, None) => String::new(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn nostr_references_of_every_form_go() {
    for reference in [
      "nostr:npub1abc0",
      "nostr:note1xyz",
      "nostr:nevent1qq",
      "nostr:nprofile1qq",
      "nostr:naddr1qq",
      "NOSTR:NPUB1ABC",
    ] {
      assert_eq!(clean(&format!("a {reference} b")), "a b", "{reference}");
    }
    assert_eq!(clean("nostr:npub1"), "nostr:npub1", "needs a body");
    assert_eq!(clean("nostr:foo1abc"), "nostr:foo1abc");
    assert_eq!(clean("見てnostr:note1abc。"), "見て 。");
  }

  #[test]
  fn urls_of_every_form_go() {
    assert_eq!(clean("see https://example.com/a.png now"), "see now");
    assert_eq!(clean("HTTP://X.Y/z?q=1#f"), "");
    assert_eq!(clean("画像https://e.com/x.jpg\nです"), "画像 です");
    assert_eq!(clean("http:// alone"), "http:// alone");
    assert_eq!(clean("httpx://a"), "httpx://a");
  }

  #[test]
  fn hashtags_go_with_their_word_at_start_middle_and_end() {
    assert_eq!(clean("#nostr hello"), "hello");
    assert_eq!(clean("hello #nostr world"), "hello world");
    assert_eq!(clean("hello #日本語タグ"), "hello");
    assert_eq!(clean("full width ＃タグ end"), "full width end");
    assert_eq!(
      clean("tag#inside word"),
      "tag#inside word",
      "after a word char"
    );
    assert_eq!(clean("&#123;"), "&#123;", "after &");
    assert_eq!(clean("#タグ、続き"), "、続き");
    assert_eq!(clean("# alone"), "# alone");
    assert_eq!(clean("#a#b"), "#b", "the second # follows a word char");
    assert_eq!(clean("#foo_bar-baz"), "-baz");
  }

  #[test]
  fn shortcodes_stay_and_empty_results_are_empty() {
    assert_eq!(clean("hi :wave: there"), "hi :wave: there");
    assert_eq!(clean("https://a.b #tag nostr:npub1xx"), "");
    assert_eq!(clean("  \n\t "), "");
  }

  #[test]
  fn profile_input_takes_names_and_about_only() {
    let content = r#"{"display_name":"表示名","name":"name","about":"自己紹介 https://e.com #tag","nip05":"a@b.c","website":"https://w.x","picture":"https://p.q/r.png","lud16":"a@b.c"}"#;
    assert_eq!(profile_text(content).unwrap(), "表示名\n自己紹介");
    assert_eq!(
      profile_text(r#"{"name":"only name"}"#).unwrap(),
      "only name"
    );
    assert_eq!(
      profile_text(r#"{"display_name":"","name":"n","about":"a"}"#).unwrap(),
      "n\na"
    );
    assert_eq!(profile_text(r#"{"picture":"https://p.q"}"#).unwrap(), "");
    assert_eq!(profile_text("not json"), None);
    assert_eq!(profile_text("[1]"), None);
  }
}
