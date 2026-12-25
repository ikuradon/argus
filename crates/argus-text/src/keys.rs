//! Keyword values that a document and a query must spell the same way (event index mapping 7): the
//! document side is `argus_os::document`, the query side `argus_query`. A change of any rule here
//! needs a new mapping version.

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

use crate::links::content_urls;

/// The most characters of a hashtag, client, protocol, label or emoji value; longer ones are not
/// indexed.
pub const MAX_KEY_CHARS: usize = 64;
/// A URL key is cut at this many bytes.
pub const MAX_URL_BYTES: usize = 512;

/// `value` trimmed, when it is not empty nor longer than [`MAX_KEY_CHARS`].
pub fn short_key(value: &str) -> Option<&str> {
  let value = value.trim();
  (!value.is_empty() && value.chars().nth(MAX_KEY_CHARS).is_none()).then_some(value)
}

/// [`short_key`] of `value` as NFKC in lower case: hashtags, client names and protocols.
pub fn fold_key(value: &str) -> Option<String> {
  let folded: String = value.nfkc().flat_map(char::to_lowercase).collect();
  short_key(&folded).map(str::to_owned)
}

/// The hashtags written in `text` ([`fold_key`] of each, in order, repeats kept): `#` or `＃` not
/// after a letter, a digit or `&`, outside a URL, and every letter, mark, digit and `_` after it. A
/// tag without a letter (`#1`) does not count.
pub fn hashtags(text: &str) -> Vec<String> {
  let mut tags = Vec::new();
  let mut at = 0;
  for (url, _) in content_urls(text) {
    inline(&text[at..url.start], &mut tags);
    at = url.end;
  }
  inline(&text[at..], &mut tags);
  tags
}

/// [`hashtags`] of a text without URLs.
fn inline(text: &str, tags: &mut Vec<String>) {
  let tag_char = |c: char| c.is_alphanumeric() || c == '_' || is_combining_mark(c);
  let mut before = None;
  let mut rest = text;
  while let Some(c) = rest.chars().next() {
    rest = &rest[c.len_utf8()..];
    if matches!(c, '#' | '＃') && !before.is_some_and(|b: char| b.is_alphanumeric() || b == '&') {
      let end = rest.find(|c| !tag_char(c)).unwrap_or(rest.len());
      let (tag, after) = rest.split_at(end);
      if tag.chars().any(char::is_alphabetic) {
        tags.extend(fold_key(tag));
      }
      if let Some(last) = tag.chars().next_back() {
        before = Some(last);
        rest = after;
        continue;
      }
    }
    before = Some(c);
  }
}

/// The longest host name of the DNS. The `url` crate takes longer ones, and a keyword of over 32,766
/// bytes would make OpenSearch refuse the whole post.
pub(crate) const MAX_HOST_BYTES: usize = 253;

/// The host of `url` as it is searched: without the dot of the root, `None` when no name can be
/// that long.
pub fn host_key(url: &Url) -> Option<&str> {
  let host = url.host_str()?.trim_end_matches('.');
  (1..=MAX_HOST_BYTES).contains(&host.len()).then_some(host)
}

/// A URL without scheme, user information, default port (80 and 443 with either scheme) and
/// fragment: `host[:port]/path[?query]`, spelled as the `url` crate does (host in lower case and
/// punycode, the rest percent-encoded, here with capital digits), cut at [`MAX_URL_BYTES`].
pub fn url_key(url: &Url) -> Option<String> {
  let mut key = host_key(url)?.to_owned();
  if let Some(port) = url.port().filter(|port| !matches!(port, 80 | 443)) {
    key.push_str(&format!(":{port}"));
  }
  key.push_str(if url.path().is_empty() {
    "/"
  } else {
    url.path()
  });
  if let Some(query) = url.query() {
    key.push('?');
    key.push_str(query);
  }
  key.truncate(key.floor_char_boundary(MAX_URL_BYTES));
  Some(capital_escapes(&key))
}

fn capital_escapes(key: &str) -> String {
  let mut left = 0;
  key
    .chars()
    .map(|c| {
      if c == '%' {
        left = 2;
      } else if left > 0 {
        left -= 1;
        return c.to_ascii_uppercase();
      }
      c
    })
    .collect()
}

/// An [`url_key`] with its letters and digits outside ASCII as people write them (`/wiki/猫`).
pub fn readable_url(key: &str) -> String {
  let bytes = key.as_bytes();
  let escaped = |at: usize| {
    let digits = key
      .get(at + 1..at + 3)
      .filter(|_| bytes.get(at) == Some(&b'%'))?;
    digits
      .bytes()
      .all(|c| c.is_ascii_hexdigit())
      .then(|| u8::from_str_radix(digits, 16).ok())?
  };
  let mut out = String::with_capacity(key.len());
  let mut at = 0;
  while let Some(c) = key[at..].chars().next() {
    let decoded = escaped(at)
      .filter(|first| *first >= 0xc2)
      .and_then(|first| {
        let length = match first {
          ..0xe0 => 2,
          0xe0..0xf0 => 3,
          _ => 4,
        };
        let sequence: Option<Vec<u8>> = (0..length).map(|i| escaped(at + 3 * i)).collect();
        let sequence = sequence?;
        let c = std::str::from_utf8(&sequence).ok()?.chars().next()?;
        c.is_alphanumeric().then_some((c, 3 * length))
      });
    let (c, length) = decoded.unwrap_or((c, c.len_utf8()));
    out.push(c);
    at += length;
  }
  out
}

/// The [`url_key`] of a [`readable_url`].
pub fn stored_url(readable: &str) -> String {
  let mut key = String::with_capacity(readable.len());
  for c in readable.chars() {
    if c.is_ascii() {
      key.push(c);
    } else {
      for byte in c.encode_utf8(&mut [0; 4]).bytes() {
        key.push_str(&format!("%{byte:02X}"));
      }
    }
  }
  key
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn inline_hashtags() {
    for (text, expected) in [
      ("#Nostr and ＃ＮＯＳＴＲ", &["nostr", "nostr"][..]),
      ("『#nostr』 #nostr… (#a_b)", &["nostr", "nostr", "a_b"]),
      ("猫#犬 a#b 1#c &#39; &#x27;", &[]),
      ("、#犬。#ズンダモン！", &["犬", "ズンダモン"]),
      ("#ｶﾞｷﾞ #が", &["ガギ", "が"]),
      ("#123 #１２ #123a #_ #\u{fe0f}\u{20e3}", &["123a"]),
      (
        "https://example.com/#top #x https://example.com/a#b",
        &["x"],
      ),
      ("##two #a#b # c #", &["two", "a"]),
      ("#日本語タグ\n#two", &["日本語タグ", "two"]),
      ("#🍣 #寿司🍣", &["寿司"]),
    ] {
      assert_eq!(hashtags(text), expected, "{text}");
    }
    assert!(hashtags(&format!("#{}", "a".repeat(65))).is_empty());
    assert_eq!(hashtags(&format!("#{}", "a".repeat(64))).len(), 1);
  }

  #[test]
  fn keys_are_folded_and_bounded() {
    assert_eq!(fold_key(" Ｍｙ App "), Some("my app".into()));
    assert_eq!(fold_key("  "), None);
    assert_eq!(fold_key(&"x".repeat(65)), None);
    assert_eq!(short_key(" ISO/ja "), Some("ISO/ja"));
  }

  #[test]
  fn url_keys() {
    for (url, key) in [
      ("https://Example.com", "example.com/"),
      ("http://user:pw@example.com:80/A?b=1#c", "example.com/A?b=1"),
      ("https://example.com:8080/a b", "example.com:8080/a%20b"),
      ("https://例え.jp/猫", "xn--r8jz45g.jp/%E7%8C%AB"),
      ("https://例え.jp/%e7%8c%ab", "xn--r8jz45g.jp/%E7%8C%AB"),
      ("http://example.com.:443/a", "example.com/a"),
    ] {
      assert_eq!(url_key(&Url::parse(url).unwrap()).as_deref(), Some(key));
    }
    let long = format!("https://example.com/{}", "a".repeat(600));
    assert_eq!(
      url_key(&Url::parse(&long).unwrap()).unwrap().len(),
      MAX_URL_BYTES
    );
    let long = format!("https://{}.example.com/x", "a".repeat(40_000));
    assert_eq!(url_key(&Url::parse(&long).unwrap()), None);
  }

  #[test]
  fn readable_urls() {
    for (key, readable) in [
      (
        "a.example/%E7%8C%AB%20x%E3%80%80",
        "a.example/猫%20x%E3%80%80",
      ),
      ("a.example/%E7%8C", "a.example/%E7%8C"),
      ("a.example/%E7%8C%", "a.example/%E7%8C%"),
      ("a.example/%FF%C3%A9%F0%A0%AE%B7", "a.example/%FFé𠮷"),
      ("a.example/%25E7", "a.example/%25E7"),
    ] {
      assert_eq!(readable_url(key), readable);
      assert_eq!(stored_url(readable), key);
    }
  }
}
