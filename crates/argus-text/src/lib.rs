//! Text rules the document and the query side share: normalization, keyword values and links.

mod keys;
mod links;

pub use keys::{
  MAX_KEY_CHARS, MAX_URL_BYTES, fold_key, hashtags, host_key, readable_url, short_key, stored_url,
  url_key,
};
pub use links::{
  Features, Media, content_urls, extension, extract_features, http_url, image_extension,
};

use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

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

#[cfg(test)]
mod tests {
  /// `normalize`, `fold_key` and `is_cjk` read these Unicode tables. A new version can change how a
  /// character normalizes, lowercases or is classed, and then documents indexed before it miss
  /// queries that match them. A change here needs a rebuild of the index.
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
      ("unicode-script", unicode_script::UNICODE_VERSION),
      ("std char", widen(char::UNICODE_VERSION)),
    ];
    assert_eq!(
      versions,
      [
        ("unicode-normalization", (18, 0, 0)),
        ("unicode-script", (17, 0, 0)),
        ("std char", (18, 0, 0)),
      ],
      "a Unicode table changed: bump argus_os::mapping::MAPPING_VERSION (docs/operations.md §6.7), \
       then update this test"
    );
  }
}
