use crate::{Event, EventId, JsonInputError, Pubkey, SearchTerm, decode_json};
use serde::{Deserialize, Serialize, de::Error as _};
use std::collections::BTreeMap;

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Filter {
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub ids: Option<Vec<EventId>>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub authors: Option<Vec<Pubkey>>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub kinds: Option<Vec<u16>>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub since: Option<u64>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub until: Option<u64>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub limit: Option<usize>,
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "present"
  )]
  pub search: Option<SearchTerm>,
  #[serde(flatten, deserialize_with = "deserialize_tags")]
  tags: BTreeMap<String, Vec<String>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
  de: D,
) -> Result<Option<T>, D::Error> {
  T::deserialize(de).map(Some)
}

fn tag_name(key: &str) -> Option<&str> {
  let name = key.strip_prefix('#')?;
  (name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic()).then_some(name)
}

fn deserialize_tags<'de, D: serde::Deserializer<'de>>(
  de: D,
) -> Result<BTreeMap<String, Vec<String>>, D::Error> {
  let extra = BTreeMap::<String, serde_json::Value>::deserialize(de)?;
  extra
    .into_iter()
    .filter(|(key, _)| tag_name(key).is_some())
    .map(|(key, value)| {
      serde_json::from_value(value)
        .map(|values| (key, values))
        .map_err(|_| D::Error::custom("invalid tag filter"))
    })
    .collect()
}

impl Filter {
  pub fn from_json(input: &[u8], max_bytes: usize) -> Result<Self, JsonInputError> {
    decode_json(input, max_bytes)
  }

  pub fn set_tag(&mut self, name: char, values: Vec<String>) -> bool {
    if !name.is_ascii_alphabetic() {
      return false;
    }
    self.tags.insert(format!("#{name}"), values);
    true
  }

  /// The same conditions with every list sorted and without repeats (equal filters written
  /// differently compare equal).
  pub fn normalized(&self) -> Self {
    fn tidy<T: Ord>(list: &mut Option<Vec<T>>) {
      if let Some(list) = list {
        list.sort();
        list.dedup();
      }
    }
    let mut filter = self.clone();
    tidy(&mut filter.ids);
    tidy(&mut filter.authors);
    tidy(&mut filter.kinds);
    for values in filter.tags.values_mut() {
      values.sort();
      values.dedup();
    }
    filter
  }

  pub fn tags(&self) -> impl Iterator<Item = (&str, &[String])> {
    self
      .tags
      .iter()
      .map(|(key, values)| (&key[1..], values.as_slice()))
  }

  /// The live predicate. The caller applies each filter's limit to stored results
  /// and handles search separately.
  pub fn matches(&self, event: &Event) -> bool {
    self.ids.as_ref().is_none_or(|v| v.contains(&event.id))
      && self
        .authors
        .as_ref()
        .is_none_or(|v| v.contains(&event.pubkey))
      && self.kinds.as_ref().is_none_or(|v| v.contains(&event.kind))
      && self.since.is_none_or(|ts| event.created_at >= ts)
      && self.until.is_none_or(|ts| event.created_at <= ts)
      && self.tags().all(|(name, values)| {
        event
          .tag_values(name)
          .any(|value| values.iter().any(|v| v == value))
      })
  }
}

impl std::fmt::Debug for Filter {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Filter")
      .field("limit", &self.limit)
      .finish_non_exhaustive()
  }
}
