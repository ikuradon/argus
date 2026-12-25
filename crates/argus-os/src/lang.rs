//! The language of a post (`lang`, design §3): a script rule first, then CLD2.
//!
//! 1. `http(s)://` URLs and `nostr:` references are removed.
//! 2. Any kana is `ja`; any Hangul syllable is `ko`.
//! 3. Han without kana or Hangul, when Han characters are at least as many as the other letters,
//!    is `ja`, unless CLD2 reliably says Chinese and the text has at least [`MIN_ZH_HAN`] Han
//!    characters (short Han-only posts are mostly Japanese). Text that is mostly another script
//!    with a few Han characters goes on to CLD2.
//! 4. Otherwise CLD2's answer when it is reliable, an ISO 639-1 code (CLD2's legacy `iw` and `jw`
//!    become `he` and `jv`), and consistent with the scripts of the text (Cyrillic for `ru`, Latin
//!    letters for `en`, ...).
//! 5. Otherwise none (the field is absent).
//!
//! The caller passes the NFKC content (as indexed). Only text posts ([`LANG_KINDS`]) get a
//! language. A change of any rule or of the CLD2 build
//! changes [`LANG_VERSION`] and needs a mapping bump ([`crate::mapping::MAPPING_VERSION`]), so the
//! mirror rebuilds the index.

use cld2::{Format, Reliability, detect_language};

/// The version of the rule and the detector, kept in the event index `_meta`.
pub const LANG_VERSION: &str = "cld2-1.0.2-r1";
/// The kinds that get a language: the text posts. Profiles (0) and follow lists (3) get none.
pub const LANG_KINDS: [u16; 5] = [1, 20, 42, 1111, 30023];
/// Han characters a Han-only post needs before CLD2's `zh` is taken over `ja`.
pub const MIN_ZH_HAN: usize = 30;

/// The language of a post of `kind` with `content`, or None.
pub fn language(kind: u16, content: &str) -> Option<&'static str> {
  if !LANG_KINDS.contains(&kind) {
    return None;
  }
  let text = strip_references(content);
  let mut han = 0;
  let mut other = 0;
  let mut hangul = false;
  for c in text.chars() {
    if is_kana(c) {
      return Some("ja");
    }
    hangul |= ('\u{ac00}'..='\u{d7a3}').contains(&c);
    if is_han(c) {
      han += 1;
    } else if c.is_alphabetic() {
      other += 1;
    }
  }
  if hangul {
    return Some("ko");
  }
  if han > 0 && han >= other {
    let zh = han >= MIN_ZH_HAN && detect(&text) == Some("zh");
    return Some(if zh { "zh" } else { "ja" });
  }
  detect(&text).filter(|code| consistent(code, &text))
}

/// CLD2's reliable answer as an ISO 639-1 code (`zh-Hant` is `zh`), or None.
fn detect(text: &str) -> Option<&'static str> {
  let (lang, reliability) = detect_language(text, Format::Text);
  if reliability != Reliability::Reliable {
    return None;
  }
  let code = lang?.0;
  let code = match code.strip_suffix("-Hant").unwrap_or(code) {
    "iw" => "he",
    "jw" => "jv",
    code => code,
  };
  (code.len() == 2 && code.bytes().all(|c| c.is_ascii_lowercase()) && code != "un").then_some(code)
}

fn is_kana(c: char) -> bool {
  ('\u{3041}'..='\u{30ff}').contains(&c) || ('\u{ff66}'..='\u{ff9f}').contains(&c)
}

fn is_han(c: char) -> bool {
  matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3134f}')
}

/// Whether `text` has a letter of the script `code` is written in. Languages not listed are
/// written in Latin letters; `ja`, `zh` and `ko` are decided by the script rule, never by CLD2.
fn consistent(code: &str, text: &str) -> bool {
  let has = |ranges: &[(char, char)]| {
    text
      .chars()
      .any(|c| ranges.iter().any(|&(low, high)| (low..=high).contains(&c)))
  };
  const CYRILLIC: &[(char, char)] = &[('\u{400}', '\u{52f}')];
  const LATIN: &[(char, char)] = &[
    ('A', 'Z'),
    ('a', 'z'),
    ('\u{c0}', '\u{d6}'),
    ('\u{d8}', '\u{f6}'),
    ('\u{f8}', '\u{24f}'),
    ('\u{1e00}', '\u{1eff}'),
  ];
  const ARABIC: &[(char, char)] = &[
    ('\u{600}', '\u{6ff}'),
    ('\u{750}', '\u{77f}'),
    ('\u{8a0}', '\u{8ff}'),
    ('\u{fb50}', '\u{fdff}'),
    ('\u{fe70}', '\u{feff}'),
  ];
  match code {
    "ja" | "zh" | "ko" => false,
    "sr" | "az" | "uz" => has(CYRILLIC) || has(LATIN),
    "ru" | "uk" | "bg" | "be" | "mk" | "kk" | "ky" | "mn" | "tg" | "tt" | "ba" | "cv" => {
      has(CYRILLIC)
    }
    "ku" => has(ARABIC) || has(LATIN),
    "ar" | "fa" | "ur" | "ps" | "sd" | "ug" => has(ARABIC),
    "el" => has(&[('\u{370}', '\u{3ff}'), ('\u{1f00}', '\u{1fff}')]),
    "he" | "yi" => has(&[('\u{590}', '\u{5ff}')]),
    "hy" => has(&[('\u{530}', '\u{58f}')]),
    "dv" => has(&[('\u{780}', '\u{7bf}')]),
    "hi" | "mr" | "ne" | "sa" => has(&[('\u{900}', '\u{97f}')]),
    "bn" | "as" => has(&[('\u{980}', '\u{9ff}')]),
    "pa" => has(&[('\u{a00}', '\u{a7f}')]),
    "gu" => has(&[('\u{a80}', '\u{aff}')]),
    "or" => has(&[('\u{b00}', '\u{b7f}')]),
    "ta" => has(&[('\u{b80}', '\u{bff}')]),
    "te" => has(&[('\u{c00}', '\u{c7f}')]),
    "kn" => has(&[('\u{c80}', '\u{cff}')]),
    "ml" => has(&[('\u{d00}', '\u{d7f}')]),
    "si" => has(&[('\u{d80}', '\u{dff}')]),
    "th" => has(&[('\u{e00}', '\u{e7f}')]),
    "lo" => has(&[('\u{e80}', '\u{eff}')]),
    "bo" | "dz" => has(&[('\u{f00}', '\u{fff}')]),
    "my" => has(&[('\u{1000}', '\u{109f}')]),
    "ka" => has(&[('\u{10a0}', '\u{10ff}')]),
    "am" | "ti" => has(&[('\u{1200}', '\u{137f}')]),
    "iu" => has(&[('\u{1400}', '\u{167f}')]),
    "km" => has(&[('\u{1780}', '\u{17ff}')]),
    _ => has(LATIN),
  }
}

/// The text with `http(s)://` URLs and `nostr:` references (each up to the next whitespace)
/// replaced by a space. A prefix counts only at the start of a word. One pass over the text.
fn strip_references(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut copied = 0;
  let mut i = 0;
  let mut previous: Option<char> = None;
  while let Some(c) = text[i..].chars().next() {
    let start = matches!(c, 'h' | 'n')
      && !previous.is_some_and(|p| p.is_ascii_alphanumeric())
      && ["https://", "http://", "nostr:"]
        .iter()
        .any(|prefix| text[i..].starts_with(prefix));
    if start {
      out.push_str(&text[copied..i]);
      out.push(' ');
      // Skip to the whitespace after the reference (or the end); it is copied with the next run.
      i = text[i..]
        .find(char::is_whitespace)
        .map_or(text.len(), |n| i + n);
      copied = i;
      previous = None;
    } else {
      previous = Some(c);
      i += c.len_utf8();
    }
  }
  out.push_str(&text[copied..]);
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Rule vectors (design §10): kana, Hangul, Han short and long, Latin, script consistency,
  /// emoji-only and URL-only posts.
  #[test]
  fn the_script_rule_comes_before_cld2() {
    let english = "The quick brown fox jumps over the lazy dog while the sun is shining brightly \
      and everyone in the village is enjoying a quiet afternoon by the river.";
    let russian = "Сегодня отличная погода, и мы пошли гулять в парк вместе с друзьями и собакой, \
      а потом пили чай дома.";
    let chinese =
      "我们今天在公园里散步，天气非常好，大家都很开心，然后一起去吃了晚饭，聊了很多有趣的事情。";
    assert!(chinese.chars().filter(|&c| is_han(c)).count() >= MIN_ZH_HAN);
    let hebrew = "היום מזג האוויר נעים מאוד ואנחנו הולכים לטייל בפארק עם החברים שלנו ועם הכלב, \
      ואחר כך נשתה קפה בבית ונדבר על הספרים שקראנו השבוע.";
    let javanese = "Basa Jawa iku basa ibu saka wong Jawa sing manggon ing tlatah tengah lan \
      wetan pulo Jawa. Saliyané iku basa Jawa uga dipigunakaké déning para panutur ing \
      tlatah liya, lan akèh wong sing isih nganggo basa iki saben dina.";
    for (kind, text, expected) in [
      (1, "おはよう", Some("ja")),
      (1, "ｵﾊﾖｳ", Some("ja")),
      (1, "今日は Nostr の話 https://example.org/a", Some("ja")),
      (1, english, Some("en")),
      (20, english, Some("en")),
      (42, english, Some("en")),
      (1111, english, Some("en")),
      (30023, english, Some("en")),
      (1, russian, Some("ru")),
      (1, "안녕하세요 반갑습니다", Some("ko")),
      // Han only: short posts are Japanese, a long reliable Chinese post is Chinese.
      (1, "草", Some("ja")),
      (1, "今日晴天", Some("ja")),
      (1, chinese, Some("zh")),
      // Han with kana is always Japanese; kana before Hangul.
      (1, &format!("{chinese}です"), Some("ja")),
      (1, "안녕하세요 こんにちは", Some("ja")),
      // Mostly another script with a few Han characters: CLD2 decides.
      (1, &format!("{english} 寿司"), Some("en")),
      (1, &format!("{russian} 東京"), Some("ru")),
      // Han at least as many as the other letters: the Han rule.
      (1, "東京大阪 GM", Some("ja")),
      // CLD2's legacy codes are ISO 639-1.
      (1, hebrew, Some("he")),
      (1, javanese, Some("jv")),
      // No letters, too little text, or only references: no language.
      (1, "", None),
      (1, "🍣🍣🍣 !!!", None),
      (1, "123 456", None),
      (
        1,
        "https://example.org/a/very/long/path/with/words/in/it nostr:npub1abcdef",
        None,
      ),
      (1, "ok", None),
      // Profiles and follow lists get none.
      (0, english, None),
      (3, english, None),
      (7, english, None),
    ] {
      assert_eq!(language(kind, text), expected, "{kind} {text:?}");
    }
  }

  #[test]
  fn a_language_needs_its_script() {
    assert!(consistent("en", "hello"));
    assert!(!consistent("en", "привет"));
    assert!(consistent("ru", "привет"));
    assert!(!consistent("ru", "privet"));
    assert!(consistent("sr", "zdravo") && consistent("sr", "здраво"));
    assert!(consistent("el", "καλημέρα") && !consistent("el", "kalimera"));
    assert!(consistent("ar", "مرحبا") && !consistent("ar", "marhaba"));
    assert!(consistent("th", "สวัสดี") && !consistent("th", "sawasdee"));
    assert!(consistent("de", "Grüße") && consistent("vi", "Việt"));
    for code in ["ja", "zh", "ko"] {
      assert!(!consistent(code, "日本語 한국어 中文"));
    }
  }

  #[test]
  fn references_are_removed_at_word_starts_only() {
    assert_eq!(strip_references("a https://x.org/b c"), "a   c");
    assert_eq!(strip_references("nostr:npub1x"), " ");
    assert_eq!(strip_references("見てhttps://x.org/b"), "見て ");
    // `http://` inside a word is part of the word
    assert_eq!(strip_references("xhttp://a b"), "xhttp://a b");
    assert_eq!(strip_references("no links"), "no links");
    assert_eq!(
      strip_references("a\u{3000}nostr:x\u{3000}b"),
      "a\u{3000} \u{3000}b"
    );
  }

  /// A maximal post of short references is one linear pass (it was quadratic).
  #[test]
  fn many_references_are_linear() {
    let text = "http://a nostr:x ".repeat(4_000);
    let started = std::time::Instant::now();
    let stripped = strip_references(&text);
    assert_eq!(stripped.trim(), "");
    assert_eq!(language(1, &text), None);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
  }

  /// The version names the pinned detector: a change of the `cld2` pin must change it (and the
  /// mapping version).
  #[test]
  fn the_version_names_the_pinned_detector() {
    let lock = include_str!("../../../Cargo.lock");
    let pinned = lock
      .split("[[package]]")
      .find(|package| package.contains("name = \"cld2\"\n"))
      .and_then(|package| package.split("version = \"").nth(1))
      .and_then(|rest| rest.split('"').next())
      .unwrap();
    assert!(LANG_VERSION.starts_with(&format!("cld2-{pinned}-")));
    assert_eq!(
      (crate::mapping::MAPPING_VERSION, LANG_VERSION),
      (7, "cld2-1.0.2-r1")
    );
  }
}
