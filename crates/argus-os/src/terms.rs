//! The keyword terms of an event's tags and content, shared by the document and the query side.

use std::collections::BTreeSet;

use argus_nostr::{Event, Sensitive};
use argus_rules::thread_tags;
use argus_text::{Media, extract_features};
use sha2::{Digest, Sha256};

/// The keyword terms of an event's attribute fields, behind `t:`, `#x`, `to:`, `reply:`, `has:` and `site:`.
/// They are stored in the event index: a change of any of them needs a new mapping version.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DerivedTerms {
  /// `tag_key` of every tag with a one-letter name and a value, in tag order.
  pub tag: Vec<String>,
  pub root: BTreeSet<Sensitive<String>>,
  pub reply_to: BTreeSet<Sensitive<String>>,
  pub mention: BTreeSet<Sensitive<String>>,
  pub has: BTreeSet<Media>,
  pub site: BTreeSet<String>,
}

impl DerivedTerms {
  pub fn of(event: &Event) -> Self {
    let tag = event
      .tags
      .iter()
      .filter_map(|tag| match tag.as_slice() {
        [name, value, ..] => match name.as_bytes() {
          [name] => tag_key(char::from(*name), value),
          _ => None,
        },
        _ => None,
      })
      .collect();
    let thread = thread_tags(event);
    let features = extract_features(event.content.expose(), &event.tags);
    Self {
      tag,
      root: thread.root,
      reply_to: thread.reply_to,
      mention: thread.mention,
      has: features.media,
      site: features.sites,
    }
  }
}

/// The most bytes of a tag value kept as it is in a [`tag_key`].
pub const INLINE_TAG_BYTES: usize = 256;

/// The `tag` field term of a raw NIP-01 tag: `{name}:{value}`, or `#{name}:{sha256 hex}` for a
/// value longer than [`INLINE_TAG_BYTES`]. None for a name that is not an ASCII letter.
pub fn tag_key(name: char, value: &str) -> Option<String> {
  if !name.is_ascii_alphabetic() {
    return None;
  }
  Some(if value.len() <= INLINE_TAG_BYTES {
    format!("{name}:{value}")
  } else {
    // The prefix cannot be produced by an inline tag name.
    format!("#{name}:{}", hex::encode(Sha256::digest(value.as_bytes())))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn tag_keys_hash_a_value_over_the_inline_limit_in_bytes() {
    for (value, inline) in [
      ("a".repeat(INLINE_TAG_BYTES - 1), true),
      ("b".repeat(INLINE_TAG_BYTES), true),
      ("c".repeat(INLINE_TAG_BYTES + 1), false),
      ("d".repeat(65_531), false),
      ("é".repeat(INLINE_TAG_BYTES / 2), true),
      ("é".repeat(INLINE_TAG_BYTES / 2 + 1), false),
    ] {
      let key = tag_key('t', &value).unwrap();
      if inline {
        assert_eq!(key, format!("t:{value}"));
      } else {
        assert!(key.starts_with("#t:") && key.len() == 3 + 64, "{key}");
      }
      // The case of the name and of the value counts.
      assert_ne!(tag_key('T', &value).unwrap(), key);
    }
    assert_eq!(
      tag_key('t', &"c".repeat(INLINE_TAG_BYTES + 1)).unwrap(),
      "#t:a76381a76b5d3069cde3a22ac82239c9d65e8a510d6077f5de826c9d9cd094f3"
    );
    assert_ne!(tag_key('e', "AbCd"), tag_key('e', "abcd"));
    assert_eq!(tag_key('1', "x"), None);
  }
}
