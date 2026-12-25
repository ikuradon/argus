//! The fields of event index mapping 7, derived from the event alone, so that a live subscription
//! and a search see the same values. Every value made from user input is bounded here: one value
//! OpenSearch refuses would lose the whole document.

use std::collections::BTreeSet;

use argus_nostr::{Address, Event, EventId, Pointer};
use argus_query::geo::geohash;
use argus_text::{
  content_urls, extension, fold_key, hashtags, host_key, http_url, image_extension, short_key,
  url_key,
};
use serde_json::{Map, Value};

use crate::document::{nfkc, os_keyword};

/// The most values of one field; further ones are not indexed.
const MAX_VALUES: usize = 64;
/// The most values of `geohash`: a place has up to twelve prefixes.
const MAX_GEOHASHES: usize = 16 * argus_query::geo::MAX_GEOHASH;
/// Profiles: their content is JSON, so nothing is read from it but URLs.
const PROFILE: u16 = 0;

/// Distinct values in the order they came, at most [`MAX_VALUES`].
#[derive(Default)]
struct Values(Vec<String>);

impl Values {
  fn add(&mut self, value: String) {
    if self.0.len() < MAX_VALUES && !self.0.contains(&value) {
      self.0.push(value);
    }
  }
}

impl Extend<String> for Values {
  fn extend<T: IntoIterator<Item = String>>(&mut self, values: T) {
    for value in values {
      self.add(value);
    }
  }
}

/// The first value of each tag called `name`, with the tag.
fn tags<'a>(event: &'a Event, name: &'a str) -> impl Iterator<Item = (&'a str, &'a [String])> {
  event
    .tags
    .iter()
    .filter_map(move |tag| match tag.as_slice() {
      [found, value, ..] if found == name => Some((value.as_str(), tag.as_slice())),
      _ => None,
    })
}

/// The value of `key` in an `imeta` tag (NIP-92: `key value` in one string).
fn imeta<'a>(tag: &'a [String], key: &str) -> Option<&'a str> {
  tag[1..]
    .iter()
    .find_map(|entry| entry.strip_prefix(key)?.strip_prefix(' '))
}

/// The title of a post: the `title` tag, or `subject` (NIP-14). None for a profile.
pub fn title(event: &Event) -> Option<&str> {
  if event.kind == PROFILE {
    return None;
  }
  ["title", "subject"]
    .into_iter()
    .flat_map(|name| tags(event, name))
    .map(|(value, _)| value)
    .find(|value| !value.trim().is_empty())
}

/// The texts of an event that `content` holds, each once: the content, then of a post its title,
/// `summary` and `alt` tags, the `description` of a named feed and the `alt` of each `imeta`.
pub fn texts(event: &Event) -> Vec<&str> {
  let mut texts = vec![event.content.expose().as_str()];
  if event.kind == PROFILE {
    return texts;
  }
  let more = title(event)
    .into_iter()
    .chain(tags(event, "summary").map(|(value, _)| value))
    // some clients write what a feed is about only there
    .chain(
      tags(event, "description")
        .map(|(value, _)| value)
        .filter(|_| event.kind == argus_query::FEED_KIND),
    )
    .chain(tags(event, "alt").map(|(value, _)| value))
    .chain(tags(event, "imeta").filter_map(|(_, tag)| imeta(tag, "alt")));
  for text in more {
    if texts.len() < MAX_VALUES && !text.trim().is_empty() && !texts.contains(&text) {
      texts.push(text);
    }
  }
  if texts.len() > 1 && texts[0].is_empty() {
    texts.remove(0);
  }
  texts
}

/// [`texts`] as `content` is indexed: NFKC, one string or an array.
pub fn content(event: &Event) -> Value {
  let mut texts: Vec<Value> = texts(event)
    .into_iter()
    .map(|text| nfkc(text).into_owned().into())
    .collect();
  if texts.len() == 1 {
    texts.remove(0)
  } else {
    texts.into()
  }
}

/// The events and addresses an event quotes: `q` tags and `nostr:` references in a post's text.
fn quotes(event: &Event) -> Values {
  let mut quotes = Values::default();
  let id = |id: EventId| format!("e:{}", id.to_hex());
  let address = |address: Address| os_keyword(&format!("a:{}", address.to_wire()));
  for (value, _) in tags(event, "q") {
    if let Ok(found) = value.parse() {
      quotes.add(id(found));
    } else if let Ok(found) = value.parse() {
      quotes.add(address(found));
    }
  }
  if event.kind == PROFILE {
    return quotes;
  }
  let text = event.content.expose();
  for (at, _) in text.match_indices("nostr:n") {
    let reference = &text[at + "nostr:".len()..];
    let end = reference
      .find(|c: char| !c.is_ascii_alphanumeric())
      .unwrap_or(reference.len());
    match reference[..end].parse() {
      Ok(Pointer::Note(found) | Pointer::Event { id: found, .. }) => quotes.add(id(found)),
      Ok(Pointer::Address { address: found, .. }) => quotes.add(address(found)),
      _ => {}
    }
  }
  quotes
}

/// The proof of work a post commits to (NIP-13): the target of its `nonce` tag, but no more than
/// the zero bits of its id. None without a target.
fn pow(event: &Event) -> Option<u8> {
  let target = tags(event, "nonce").find_map(|(_, tag)| tag.get(2)?.parse::<u32>().ok())?;
  let mut bits = 0;
  for byte in event.id.as_bytes() {
    bits += byte.leading_zeros();
    if *byte != 0 {
      break;
    }
  }
  Some(target.min(bits).min(i8::MAX as u32) as u8)
}

/// Every prefix of the places of an event: `g` tags, and `geo:` values of `i` and `I` tags.
fn places(event: &Event) -> BTreeSet<String> {
  let external = ["i", "I"]
    .into_iter()
    .flat_map(|name| tags(event, name))
    .filter_map(|(value, _)| value.strip_prefix("geo:"));
  let mut places = BTreeSet::new();
  for place in tags(event, "g")
    .map(|(value, _)| value)
    .chain(external)
    .filter_map(geohash)
  {
    if places.len() + place.len() > MAX_GEOHASHES {
      break;
    }
    places.extend((1..=place.len()).map(|length| place[..length].to_owned()));
  }
  places
}

/// Adds the fields of mapping 7 to a document that has those of mapping 6 (`has` included).
pub(crate) fn insert(event: &Event, doc: &mut Map<String, Value>) {
  let post = event.kind != PROFILE;
  let text = event.content.expose();
  let mut has = BTreeSet::new();
  let (mut urls, mut hosts, mut images) = (Values::default(), Values::default(), BTreeSet::new());
  let media =
    |url: &url::Url, has: &mut BTreeSet<&str>, images: &mut BTreeSet<String>| match extension(url)
      .as_deref()
    {
      Some("mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "wav") => {
        has.insert("audio");
      }
      Some(ext) if image_extension(ext) => {
        images.insert(url.as_str().to_owned());
      }
      _ => {}
    };
  let mut found: Vec<url::Url> = content_urls(text).filter_map(|(_, url)| url).collect();
  for url in &found {
    media(url, &mut has, &mut images);
  }
  for (_, tag) in tags(event, "imeta") {
    let mime = imeta(tag, "m").unwrap_or_default().to_ascii_lowercase();
    if mime.starts_with("audio/") {
      has.insert("audio");
    }
    if let Some(url) = imeta(tag, "url").and_then(http_url) {
      media(&url, &mut has, &mut images);
      if mime.starts_with("image/") {
        images.insert(url.as_str().to_owned());
      }
      found.push(url);
    }
  }
  found.extend(tags(event, "r").filter_map(|(value, _)| http_url(value)));
  for url in found {
    hosts.extend(host_key(&url).map(str::to_owned));
    urls.extend(url_key(&url));
  }

  let mut hashtag = Values::default();
  hashtag.extend(tags(event, "t").filter_map(|(value, _)| fold_key(value)));
  if post {
    hashtag.extend(hashtags(text));
  }
  let mut emoji = Values::default();
  emoji.extend(tags(event, "emoji").filter_map(|(name, _)| short_key(name).map(str::to_owned)));
  let mut client = Values::default();
  client.extend(tags(event, "client").filter_map(|(name, _)| fold_key(name)));
  let mut via = Values::default();
  via.extend(tags(event, "proxy").filter_map(|(_, tag)| fold_key(tag.get(2)?)));
  let mut label = Values::default();
  for (value, tag) in tags(event, "l") {
    // NIP-32: no namespace means `ugc`
    let namespace = tag.get(2).filter(|name| !name.is_empty());
    let namespace = namespace.map_or("ugc", String::as_str);
    label.extend(short_key(&format!("{namespace}/{value}")).map(str::to_owned));
    label.extend(short_key(value).map(str::to_owned));
  }

  if tags(event, "content-warning").next().is_some()
    || event.tags.iter().any(|tag| tag == &["content-warning"])
  {
    has.insert("cw");
  }
  if !emoji.0.is_empty() {
    has.insert("emoji");
  }
  if !hashtag.0.is_empty() {
    has.insert("hashtag");
  }
  if !has.is_empty() {
    let held = doc
      .entry("has")
      .or_insert_with(|| Value::Array(Vec::new()))
      .as_array_mut()
      .expect("has is an array");
    held.extend(has.into_iter().map(Value::from));
  }
  for (field, values) in [
    ("host", hosts),
    ("hashtag", hashtag),
    ("quote", quotes(event)),
    ("emoji", emoji),
    ("client", client),
    ("via", via),
    ("label", label),
    ("url", urls),
  ] {
    if !values.0.is_empty() {
      doc.insert(field.into(), values.0.into());
    }
  }
  let places = places(event);
  if !places.is_empty() {
    doc.insert("geohash".into(), places.into_iter().collect());
  }
  if let Some(title) = title(event) {
    doc.insert("title".into(), nfkc(title).into());
  }
  if let Some(bits) = pow(event) {
    doc.insert("pow".into(), bits.into());
  }
  if post {
    let length = i32::try_from(text.chars().count()).unwrap_or(i32::MAX);
    doc.insert("len".into(), length.into());
    doc.insert("images".into(), images.len().min(i8::MAX as usize).into());
  }
}

#[cfg(test)]
mod tests {
  use argus_nostr::{Pubkey, Sensitive, Signature};
  use serde_json::json;

  use super::*;

  fn event(kind: u16, tags: &[&[&str]], content: &str) -> Event {
    Event {
      id: EventId::from_bytes([
        0, 0x0f, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1,
      ]),
      pubkey: Pubkey::from_bytes([2; 32]),
      kind,
      created_at: 7,
      tags: tags
        .iter()
        .map(|tag| tag.iter().map(|v| (*v).to_owned()).collect())
        .collect(),
      content: Sensitive::new(content.into()),
      sig: Signature::from_bytes([0; 64]),
    }
  }

  fn fields(kind: u16, tags: &[&[&str]], content: &str) -> Value {
    crate::match_document(&event(kind, tags, content), 1).unwrap()
  }

  #[test]
  fn text_fields_and_counts() {
    let doc = fields(
      1,
      &[
        &["title", " "],
        &["subject", "件名㍻"],
        &["summary", "まとめ"],
        &["alt", "まとめ"],
        &["imeta", "url https://a.example/1.png", "alt 猫の写真"],
        &["imeta", "url https://a.example/x", "m image/webp"],
        &["imeta", "url https://a.example/y", "m audio/mpeg"],
      ],
      "👍🏽 ㍻ https://a.example/1.png",
    );
    assert_eq!(
      doc["content"],
      json!([
        "👍🏽 平成 https://a.example/1.png",
        "件名平成",
        "まとめ",
        "猫の写真"
      ])
    );
    assert_eq!(doc["title"], "件名平成");
    // characters as signed, before NFKC
    assert_eq!(doc["len"], 28);
    assert_eq!(doc["images"], 2);
    assert_eq!(doc["has"], json!(["image", "url", "audio"]));
    assert_eq!(doc["host"], json!(["a.example"]));
    assert_eq!(
      doc["url"],
      json!(["a.example/1.png", "a.example/x", "a.example/y"])
    );
    // a picture with only a description
    let doc = fields(20, &[&["alt", "海"]], "");
    assert_eq!(
      (&doc["content"], &doc["len"], &doc["images"]),
      (&json!("海"), &json!(0), &json!(0))
    );
    assert_eq!(fields(1, &[], "")["content"], "");
    // the description of a named feed, and of nothing else
    let tags: &[&[&str]] = &[&["title", "猫"], &["description", "猫の投稿"]];
    let feed = fields(31890, tags, "");
    assert_eq!(feed["content"], json!(["猫", "猫の投稿"]));
    assert_eq!(fields(30023, tags, "")["content"], json!("猫"));
  }

  #[test]
  fn tag_fields() {
    let doc = fields(
      1,
      &[
        &["t", "Ｎｏｓｔｒ"],
        &["t", ""],
        &["emoji", "Neko", "https://a.example/n.png"],
        &["client", " Ｍy App ", "31990:x"],
        &["proxy", "https://b.example/1", "ActivityPub"],
        &["L", "ISO-639-1"],
        &["l", "ja", "ISO-639-1"],
        &["l", "note"],
        &["content-warning"],
        &["r", "https://User@c.example:443/p#x"],
        &["nonce", "1", "10"],
      ],
      "#nostr #猫",
    );
    assert_eq!(doc["hashtag"], json!(["nostr", "猫"]));
    assert_eq!(doc["emoji"], json!(["Neko"]));
    assert_eq!(doc["client"], json!(["my app"]));
    assert_eq!(doc["via"], json!(["activitypub"]));
    assert_eq!(
      doc["label"],
      json!(["ISO-639-1/ja", "ja", "ugc/note", "note"])
    );
    assert_eq!(doc["has"], json!(["cw", "emoji", "hashtag"]));
    assert_eq!(doc["url"], json!(["c.example/p"]));
    // the id has 12 zero bits
    assert_eq!(doc["pow"], 10);
    assert_eq!(fields(1, &[&["nonce", "1", "30"]], "")["pow"], 12);
    assert!(fields(1, &[&["nonce", "1"]], "").get("pow").is_none());
  }

  #[test]
  fn places_at_every_length_up_to_twelve() {
    let doc = fields(
      1,
      &[
        &["g", "XN76"],
        &["i", "geo:u4p"],
        &["i", "isbn:1"],
        &["g", "tokyo"],
      ],
      "",
    );
    assert_eq!(
      doc["geohash"],
      json!(["u", "u4", "u4p", "x", "xn", "xn7", "xn76"])
    );
    let exact = fields(1, &[&["g", "xn76urx4dzxybcd"]], "");
    let cells = exact["geohash"].as_array().unwrap();
    assert_eq!(cells.len(), 12);
    assert_eq!(cells[11], "xn76urx4dzxy");
  }

  #[test]
  fn quotes_from_tags_and_text() {
    let id = "ab".repeat(32);
    let key = "cd".repeat(32);
    let address = format!("30023:{key}:x");
    let encode = |hrp: &str, data: &[u8]| {
      bech32::encode::<bech32::Bech32>(bech32::Hrp::parse(hrp).unwrap(), data).unwrap()
    };
    let note = encode("note", &[3; 32]);
    let mut naddr = vec![0, 1, b'y', 2, 32];
    naddr.extend([0xcd; 32]);
    naddr.extend([3, 4, 0, 0, 0x75, 0x47]);
    let text = format!(
      "nostr:{note}。nostr:{} nostr:npub1x {note}",
      encode("naddr", &naddr)
    );
    let doc = fields(1, &[&["q", &id], &["q", &address], &["q", "x"]], &text);
    assert_eq!(
      doc["quote"],
      json!([
        format!("e:{id}"),
        format!("a:{address}"),
        format!("e:{}", "03".repeat(32)),
        format!("a:30023:{key}:y"),
      ])
    );
  }

  /// A profile's content is JSON: no length, inline tags or title come from it.
  #[test]
  fn profiles_keep_to_their_tags_and_urls() {
    let doc = fields(
      0,
      &[&["alt", "profile"], &["t", "a"]],
      r##"{"about":"I like #cats","website":"https://a.example/me"}"##,
    );
    assert!(doc["content"].is_string());
    assert_eq!(doc["hashtag"], json!(["a"]));
    assert_eq!(doc["url"], json!(["a.example/me"]));
    for absent in ["len", "images", "title"] {
      assert!(doc.get(absent).is_none(), "{absent}");
    }
  }

  #[test]
  fn values_are_bounded() {
    let many: Vec<Vec<String>> = (0..200)
      .flat_map(|i| {
        [
          vec!["t".into(), format!("tag{i}")],
          vec![
            "q".into(),
            format!("30023:{}:{i}{}", "ab".repeat(32), "d".repeat(40_000)),
          ],
          vec!["g".into(), format!("xn{:010}", i)],
          vec![
            "r".into(),
            format!("https://{i}.example/{}", "p".repeat(2_000)),
          ],
          vec!["l".into(), format!("{i}"), "n".repeat(80)],
          vec!["alt".into(), format!("text {i}")],
        ]
      })
      .collect();
    let long = format!("https://{}.example.com/x", "a".repeat(40_000));
    let mut input = event(1, &[], &format!("{}{long}", "#x ".repeat(1_000)));
    input.tags = many;
    input.tags.insert(0, vec!["r".into(), long.clone()]);
    input
      .tags
      .insert(0, vec!["imeta".into(), format!("url {long}")]);
    let doc = crate::match_document(&input, 1).unwrap();
    for field in ["hashtag", "quote", "url", "host", "label", "content"] {
      let values = doc[field].as_array().unwrap();
      assert_eq!(values.len(), MAX_VALUES, "{field}");
      if field != "content" {
        assert!(values.iter().all(|v| v.as_str().unwrap().len() <= 512));
      }
    }
    assert!(doc.get("site").is_none(), "a host no DNS name can have");
    let places = doc["geohash"].as_array().unwrap().len();
    assert!((100..=MAX_GEOHASHES).contains(&places));
  }
}
