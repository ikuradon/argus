//! Index names and bodies.
//!
//! The event index is `argus-events-v{N}` behind the alias [`EVENTS_ALIAS`]; a rebuild creates the
//! next version and swaps the alias. The percolator index [`LIVE_INDEX`] has the same analysis and
//! fields plus a `query` percolator field, so a percolated document is analysed exactly like an
//! indexed one.

use serde_json::{Map, Value, json};

/// The alias searches and the mirror write through.
pub const EVENTS_ALIAS: &str = "argus-events";
/// The first concrete event index.
pub const EVENTS_INDEX: &str = "argus-events-v1";
/// The percolator index of live leaves (one stored query per distinct word/quote leaf).
pub const LIVE_INDEX: &str = "argus-live";
/// The index of the mirror state document.
pub const STATE_INDEX: &str = "argus-mirror-state";
/// The id of the mirror state document in [`STATE_INDEX`].
pub const STATE_DOC: &str = "state";
/// The id of the source document in [`STATE_INDEX`]: how far the store the mirror reads from is
/// ([`crate::SourceState`]). It has its own writer, so it is a document of its own.
pub const SOURCE_DOC: &str = "source";
/// The id of the `match_all` sentinel query in [`LIVE_INDEX`]. A percolate response without it
/// means the stored queries were lost (index deleted or recreated).
pub const SENTINEL: &str = "sentinel";

/// The version of the event index mapping and analysis, stored as `_meta.argus_mapping_version`
/// of each event index ([`crate::Client::mapping_version`]). Bump it whenever the event mapping or
/// its analysis changes: an index of another version must be rebuilt.
///
/// - 1: the first mapping (no `_meta`).
/// - 2: `content.uni` is indexed with positions (phrase queries on one-character CJK runs).
/// - 3: `content` is indexed as NFKC ([`crate::nfkc`]), so characters NFKC expands into several
///   CJK characters (`㋀`, `㍻`) no longer give backwards offsets that fail the document.
/// - 4: `_source` keeps the original event and what the store knows of it (`event`, `seq`,
///   `origin_seq`, `sources`, `judge`), and the judgement scores `spam`, `nsfw`, `ml` are mapped.
pub const MAPPING_VERSION: u32 = 4;
/// The `_meta` key of [`MAPPING_VERSION`].
pub const MAPPING_VERSION_KEY: &str = "argus_mapping_version";

/// The analyzers a text leaf is checked against for emptiness (`_analyze`): a leaf with no
/// `gram`, no `sym` and no `uni` token is the empty-word error.
pub const GRAM_QUERY_ANALYZER: &str = "gram";
pub const SYMBOL_ANALYZER: &str = "sym";
pub const UNI_ANALYZER: &str = "uni";

/// `argus-events-v{version}`.
pub fn events_index_name(version: u32) -> String {
  format!("argus-events-v{version}")
}

/// The version of an `argus-events-v{N}` name.
pub fn events_index_version(name: &str) -> Option<u32> {
  name.strip_prefix("argus-events-v")?.parse().ok()
}

/// The analysis settings of requirements-v2 §7.8 (`jk2/os/index.json`) with one change: `ja`
/// (Sudachi mode A) for scoring, `gram` (NFKC_CF, kana folding, punctuation split, ICU, CJK
/// bigrams) and `sym` (one token per symbol) for matching, FE0E/FE0F removed on both sides.
/// `gram` indexes bigrams only, as the query side does: with unigrams in the index a CJK run of two
/// or more characters takes one more position than in the query, so a leaf with anything after
/// such a run (`"今日は 寒い"`, `始めましたnostr`) never matched. A lone CJK character between other
/// tokens is still its own token on both sides. `uni` (each CJK character alone, non-CJK tokens as
/// in `gram`, with positions) matches a leaf that is one CJK character (`の`, `猫`) or has a CJK
/// run of one character next to other tokens (`2024年`, `iPhoneの`), which bigrams cannot.
const ANALYSIS: &str = include_str!("analysis.json");

fn analysis() -> Value {
  serde_json::from_str(ANALYSIS).expect("analysis.json is valid JSON")
}

/// The fields of an event document (see [`crate::document`]).
fn event_properties() -> Map<String, Value> {
  let keyword = || json!({"type": "keyword", "doc_values": false});
  let mut properties = Map::new();
  // `id` keeps doc values: the sort tiebreak, the index sort and the mirror's id scan.
  properties.insert("id".into(), json!({"type": "keyword"}));
  properties.insert("pubkey".into(), keyword());
  properties.insert("kind".into(), json!({"type": "integer"}));
  properties.insert("created_at".into(), json!({"type": "long"}));
  properties.insert("seq".into(), json!({"type": "long"}));
  properties.insert("origin_seq".into(), json!({"type": "long"}));
  properties.insert("expiration".into(), json!({"type": "long"}));
  // Kept in `_source` only: the signed event as received, the names of the sources that have it
  // and the judges' annotations (`{"version", "annotations"}`).
  properties.insert("event".into(), json!({"type": "object", "enabled": false}));
  properties.insert(
    "sources".into(),
    json!({"type": "keyword", "index": false, "doc_values": false}),
  );
  properties.insert("judge".into(), json!({"type": "object", "enabled": false}));
  // Scores of the asynchronous judge, 0-100; absent until the post is judged. `ml` names the
  // model version that gave them.
  properties.insert("spam".into(), json!({"type": "byte"}));
  properties.insert("nsfw".into(), json!({"type": "byte"}));
  properties.insert("ml".into(), json!({"type": "keyword"}));
  for field in ["tag", "reply_to", "root", "mention", "has", "site"] {
    properties.insert(field.into(), keyword());
  }
  properties.insert(
    "content".into(),
    json!({
      "type": "text",
      "analyzer": "ja",
      "fields": {
        "gram": {"type": "text", "analyzer": "gram"},
        "sym": {"type": "text", "analyzer": "sym"},
        "uni": {"type": "text", "analyzer": "uni", "norms": false}
      }
    }),
  );
  properties
}

/// The fields `_source` keeps: what is not analysed, so `content` and the keyword arrays are not
/// stored twice. A partial `_update` would therefore lose the analysed fields: every change is a
/// whole document.
pub const SOURCE_FIELDS: [&str; 8] = [
  "event",
  "seq",
  "origin_seq",
  "sources",
  "judge",
  "spam",
  "nsfw",
  "ml",
];

/// Settings and mappings of an event index (`PUT /argus-events-vN`). `_source` keeps the original
/// event and what the store knows of it ([`SOURCE_FIELDS`]).
pub fn events_index_body() -> Value {
  json!({
    "settings": {
      "number_of_shards": 1,
      "number_of_replicas": 0,
      "refresh_interval": "1s",
      "index.codec": "best_compression",
      "index.sort.field": ["created_at", "id"],
      "index.sort.order": ["desc", "asc"],
      "analysis": analysis()
    },
    "mappings": {
      "dynamic": "strict",
      "_source": {"includes": SOURCE_FIELDS},
      "_meta": {MAPPING_VERSION_KEY: MAPPING_VERSION},
      "properties": event_properties()
    }
  })
}

/// Settings and mappings of the percolator index (`PUT /argus-live`): the `content` subfields of
/// the event index with its analysis, so a percolated document is analysed like an indexed one,
/// plus `query` (the stored leaf query) and `leaf` (its [`crate::LeafId`], the paging key of large
/// percolate results). Percolated documents carry only `content`, and stored leaf queries use only
/// `content.gram`, `content.sym` and `content.uni`, so `content` itself gets the `whitespace`
/// analyzer instead of Sudachi (which made large documents slow).
pub fn live_index_body() -> Value {
  let mut properties = Map::new();
  let mut content = event_properties()["content"].clone();
  // `event_properties` has more than `content`; only `content` is taken.
  content["analyzer"] = json!("whitespace");
  properties.insert("content".into(), content);
  properties.insert("query".into(), json!({"type": "percolator"}));
  properties.insert("leaf".into(), json!({"type": "keyword"}));
  json!({
    "settings": {
      "number_of_shards": 1,
      "number_of_replicas": 0,
      "analysis": analysis()
    },
    "mappings": {
      "dynamic": "strict",
      "properties": properties
    }
  })
}

/// Settings and mappings of the mirror state index.
pub fn state_index_body() -> Value {
  json!({
    "settings": {"number_of_shards": 1, "number_of_replicas": 0},
    "mappings": {
      "dynamic": "strict",
      "properties": {
        "store_id": {"type": "keyword"},
        "index_uuid": {"type": "keyword"},
        "generation": {"type": "long"},
        "max_seq": {"type": "long"},
        "source_max_seq": {"type": "long"},
        "updated_at": {"type": "long"}
      }
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bodies_follow_the_plan() {
    let events = events_index_body();
    assert_eq!(
      events["mappings"]["_meta"][MAPPING_VERSION_KEY],
      MAPPING_VERSION
    );
    let settings = &events["settings"];
    assert_eq!(settings["index.sort.field"], json!(["created_at", "id"]));
    assert_eq!(settings["index.sort.order"], json!(["desc", "asc"]));
    assert_eq!(settings["refresh_interval"], "1s");
    assert_eq!(settings["index.codec"], "best_compression");
    let properties = events["mappings"]["properties"].as_object().unwrap();
    for absent in ["t", "lang", "host"] {
      assert!(!properties.contains_key(absent), "{absent}");
    }
    assert_eq!(properties["id"], json!({"type": "keyword"}));
    assert_eq!(
      events["mappings"]["_source"],
      json!({"includes": ["event", "seq", "origin_seq", "sources", "judge", "spam", "nsfw", "ml"]})
    );
    for field in SOURCE_FIELDS {
      assert!(properties.contains_key(field), "{field}");
    }
    // Neither analysed nor kept twice.
    assert!(!SOURCE_FIELDS.contains(&"content"));
    assert_eq!(properties["event"]["enabled"], false);
    assert_eq!(properties["judge"]["enabled"], false);
    assert_eq!(properties["sources"]["index"], false);
    for score in ["spam", "nsfw"] {
      assert_eq!(properties[score]["type"], "byte");
    }
    assert_eq!(properties["ml"]["type"], "keyword");
    let state = state_index_body();
    assert_eq!(state["mappings"]["dynamic"], "strict");
    assert_eq!(
      state["mappings"]["properties"]["source_max_seq"]["type"],
      "long"
    );
    let analysis = &settings["analysis"];
    for analyzer in ["ja", "uni", GRAM_QUERY_ANALYZER, SYMBOL_ANALYZER] {
      assert!(analysis["analyzer"][analyzer].is_object(), "{analyzer}");
    }
    assert!(analysis.get("normalizer").is_none());
    let live = live_index_body();
    assert_eq!(live["settings"]["analysis"], *analysis);
    let live = live["mappings"]["properties"].as_object().unwrap();
    assert_eq!(live["query"]["type"], "percolator");
    // Only content, with the same subfields; content itself is not analysed by Sudachi.
    assert_eq!(
      live.keys().collect::<Vec<_>>(),
      ["content", "leaf", "query"]
    );
    assert_eq!(live["content"]["fields"], properties["content"]["fields"]);
    assert_eq!(live["content"]["analyzer"], "whitespace");
    assert_eq!(events_index_version(&events_index_name(7)), Some(7));
    assert_eq!(events_index_version(EVENTS_INDEX), Some(1));
    assert_eq!(events_index_version("argus-events"), None);
  }
}
