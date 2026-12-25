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
/// While the next version is filled the mirror goes on writing the searched index, with only the
/// top-level fields that index maps. So a new version adds fields under new names, or changes how a
/// field is analysed or stored; it does not give an existing name values the older mapping refuses.
///
/// - 1: the first mapping (no `_meta`).
/// - 2: `content.uni` is indexed with positions (phrase queries on one-character CJK runs).
/// - 3: `content` is indexed as NFKC ([`crate::nfkc`]), so characters NFKC expands into several
///   CJK characters (`㋀`, `㍻`) no longer give backwards offsets that fail the document.
/// - 4: `_source` keeps the original event and what the store knows of it (`event`, `seq`,
///   `origin_seq`, `sources`, `judge`), and the judgement scores `spam`, `nsfw`, `ml` are mapped.
/// - 5: `lang`, the post language ([`crate::lang`], version [`LANG_VERSION_KEY`]); a follow list
///   (kind 3) is a minimal document.
/// - 6: `emb`, the ruri-v3 vector of a post or profile ([`EMB_FIELD`], `knn_vector` of
///   [`EMB_DIMENSIONS`], Lucene HNSW with 8x compression, design §6.4), and `emb_v`, the embedding
///   version (kept in `_source`); `index.knn`.
/// - 7: the fields of [`crate::attributes`] (`host`, `hashtag`, `title`, `quote`, `emoji`, `client`,
///   `via`, `label`, `geohash`, `url`, `len`, `pow`, `images`), more values of `has` and `content`,
///   doc values on `pubkey` and `lang`, and fields nothing fills yet ([`RESERVED_FIELDS`]).
pub const MAPPING_VERSION: u32 = 7;
/// Mapped and kept in `_source`, but not filled: counts of reactions, zap amounts and labels by
/// others. A document gets them by a rewrite, as it gets scores, without a new mapping.
pub const RESERVED_FIELDS: [&str; 6] = ["likes", "reposts", "zaps", "replies", "sats", "labelled"];
/// The vector field of an event document (not in `_source`: a rebuild takes it from events.redb).
pub const EMB_FIELD: &str = "emb";
/// The dimensions of [`EMB_FIELD`]: ruri-v3-130m (design §6.5). Another model size is a mapping
/// bump; a vector of other dimensions is not indexed.
pub const EMB_DIMENSIONS: usize = 512;
/// The `_meta` key of [`MAPPING_VERSION`].
pub const MAPPING_VERSION_KEY: &str = "argus_mapping_version";
/// The `_meta` key of [`crate::lang::LANG_VERSION`]: the detector that filled `lang`. A detector
/// change is a mapping bump.
pub const LANG_VERSION_KEY: &str = "argus_lang_version";

/// The analyzers a text leaf is checked against for emptiness (`_analyze`): a leaf with no
/// `gram`, no `sym` and no `uni` token is the empty-word error.
pub const GRAM_QUERY_ANALYZER: &str = "gram";
pub const SYMBOL_ANALYZER: &str = "sym";
pub const UNI_ANALYZER: &str = "uni";

/// What the name of every concrete event index starts with.
pub const EVENTS_PREFIX: &str = "argus-events-v";

/// `argus-events-v{version}`.
pub fn events_index_name(version: u32) -> String {
  format!("{EVENTS_PREFIX}{version}")
}

/// The version of an `argus-events-v{N}` name.
pub fn events_index_version(name: &str) -> Option<u32> {
  name.strip_prefix(EVENTS_PREFIX)?.parse().ok()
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
  // Doc values where values are counted (the top authors, languages, sites, tags, clients).
  let counted = || json!({"type": "keyword"});
  properties.insert("pubkey".into(), counted());
  properties.insert("kind".into(), json!({"type": "integer"}));
  properties.insert("created_at".into(), json!({"type": "long"}));
  properties.insert("seq".into(), json!({"type": "long"}));
  properties.insert("origin_seq".into(), json!({"type": "long"}));
  properties.insert("expiration".into(), json!({"type": "long"}));
  // ISO 639-1 of a text post; absent when unknown.
  properties.insert("lang".into(), counted());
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
  // The embedding version of a post or profile (present also when its cleaned text was empty and
  // it has no vector), and the vector. Lucene 8x (4-bit scalar quantization with rescoring from
  // the full-precision vectors on disk): the Lucene engine handles `index.sort` (the faiss engine
  // loses its neighbours in unmerged sorted segments, design §6.3), and the method is pinned
  // (`m`, `ef_construction`) so a default change is never a silent rebuild.
  properties.insert("emb_v".into(), json!({"type": "keyword"}));
  properties.insert(
    EMB_FIELD.into(),
    json!({
      "type": "knn_vector",
      "dimension": EMB_DIMENSIONS,
      "space_type": "innerproduct",
      "compression_level": "8x",
      "method": {
        "name": "hnsw",
        "engine": "lucene",
        "parameters": {"m": 16, "ef_construction": 128}
      }
    }),
  );
  for field in ["tag", "reply_to", "root", "mention", "has", "site"] {
    properties.insert(field.into(), keyword());
  }
  for field in ["quote", "via", "label", "geohash", "url"] {
    properties.insert(field.into(), keyword());
  }
  for field in ["host", "hashtag", "emoji", "client", "labelled"] {
    properties.insert(field.into(), counted());
  }
  for field in ["len", "likes", "reposts", "zaps", "replies"] {
    properties.insert(field.into(), json!({"type": "integer"}));
  }
  properties.insert("sats".into(), json!({"type": "long"}));
  properties.insert("pow".into(), json!({"type": "byte"}));
  properties.insert("images".into(), json!({"type": "byte"}));
  for field in ["content", "title"] {
    properties.insert(
      field.into(),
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
  }
  properties
}

/// The fields `_source` keeps: what is not analysed, so `content` and the keyword arrays are not
/// stored twice. A partial `_update` would therefore lose the analysed fields: every change is a
/// whole document.
pub const SOURCE_FIELDS: [&str; 15] = [
  "event",
  "seq",
  "origin_seq",
  "sources",
  "judge",
  "spam",
  "nsfw",
  "ml",
  "emb_v",
  "likes",
  "reposts",
  "zaps",
  "replies",
  "sats",
  "labelled",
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
      "index.knn": true,
      "analysis": analysis()
    },
    "mappings": {
      "dynamic": "strict",
      "_source": {"includes": SOURCE_FIELDS},
      "_meta": {
        MAPPING_VERSION_KEY: MAPPING_VERSION,
        LANG_VERSION_KEY: crate::lang::LANG_VERSION
      },
      "properties": event_properties()
    }
  })
}

/// Settings and mappings of the percolator index (`PUT /argus-live`): the `content` and `title`
/// subfields of the event index with its analysis, so a percolated document is analysed like an indexed one,
/// plus `query` (the stored leaf query) and `leaf` (its [`crate::LeafId`], the paging key of large
/// percolate results). Percolated documents carry only these two, and stored leaf queries use only
/// their `gram`, `sym` and `uni`, so the fields themselves get the `whitespace` analyzer instead of
/// Sudachi (which made large documents slow).
pub fn live_index_body() -> Value {
  let mut properties = Map::new();
  for field in ["content", "title"] {
    let mut text = event_properties()[field].clone();
    text["analyzer"] = json!("whitespace");
    properties.insert(field.into(), text);
  }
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

  fn properties_of(body: &Value) -> &Map<String, Value> {
    body["mappings"]["properties"].as_object().unwrap()
  }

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
    assert_eq!(
      events["mappings"]["_meta"][LANG_VERSION_KEY],
      crate::lang::LANG_VERSION
    );
    assert_eq!(properties_of(&events)["lang"], json!({"type": "keyword"}));
    for field in ["tag", "site", "quote", "label", "url", "geohash"] {
      assert_eq!(properties[field]["doc_values"], false, "{field}");
    }
    for field in ["pubkey", "host", "hashtag", "emoji", "client"] {
      assert!(properties[field].get("doc_values").is_none(), "{field}");
    }
    for field in RESERVED_FIELDS {
      assert!(properties.contains_key(field) && SOURCE_FIELDS.contains(&field));
    }
    assert_eq!(properties["id"], json!({"type": "keyword"}));
    assert_eq!(
      events["mappings"]["_source"],
      json!({"includes": SOURCE_FIELDS})
    );
    assert_eq!(settings["index.knn"], true);
    assert_eq!(properties["emb_v"]["type"], "keyword");
    let emb = &properties[EMB_FIELD];
    assert_eq!(emb["type"], "knn_vector");
    assert_eq!(emb["dimension"], EMB_DIMENSIONS);
    assert_eq!(emb["compression_level"], "8x");
    assert_eq!(emb["method"]["engine"], "lucene");
    assert!(emb.get("mode").is_none(), "deprecated since 3.9");
    // Never kept twice: a rebuild takes the vector from events.redb.
    assert!(!SOURCE_FIELDS.contains(&EMB_FIELD));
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
    // Only the texts, with the same subfields; the fields themselves are not analysed by Sudachi.
    assert_eq!(
      live.keys().collect::<Vec<_>>(),
      ["content", "leaf", "query", "title"]
    );
    for field in ["content", "title"] {
      assert_eq!(live[field]["fields"], properties[field]["fields"]);
      assert_eq!(live[field]["analyzer"], "whitespace");
    }
    assert_eq!(events_index_version(&events_index_name(7)), Some(7));
    assert_eq!(events_index_version(EVENTS_INDEX), Some(1));
    assert_eq!(events_index_version("argus-events"), None);
  }
}
