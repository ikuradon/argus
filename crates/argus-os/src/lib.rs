//! OpenSearch as the search core (requirements-v2 §7.8, K).
//!
//! - [`mapping`]: index names and the settings/mapping bodies of the event index, its alias, the
//!   percolator index for live subscriptions and the mirror state index.
//! - [`document`]: the OpenSearch document of an event. Its keyword fields are the [`terms`]
//!   the query side uses too.
//! - [`attributes`]: the fields of mapping 7 and the texts of an event.
//! - [`translate`]: a parsed query, its context and the NIP-01 wire filter to an OpenSearch query;
//!   sorts and `search_after` keys; the percolator leaf query and leaf ids.
//! - [`aggregate`], [`topics`], [`stats`]: counts for the WebUI and the public statistics.
//! - [`client`]: a thin async HTTP/1.1 client for the calls the mirror and serve make.
//!
//! The crate holds the matching rules of the OpenSearch path in one place: the search path and the
//! live (percolator) path both use [`translate::leaf_query`].

pub mod aggregate;
pub mod attributes;
pub mod clean;
pub mod client;
pub mod document;
pub mod eval;
pub mod lang;
pub mod mapping;
mod scan;
pub mod semantic;
pub mod stats;
pub mod terms;
pub mod topics;
pub mod translate;
pub mod window;

pub use client::{
  BulkItem, BulkOp, BulkOutcome, Client, Config, Credentials, Error, FeedDoc, LiveIndex,
  MirrorState, Percolation, Pit, Profile, SearchHit, SearchResponse, SelectHit, SourceState,
};
pub use document::{
  DocumentError, Embedding, Scores, document, match_document, nfkc, percolate_document,
  scored_document,
};
pub use scan::{IdPage, IdScan};
pub use translate::{
  Bots, Context, FOLLOW_KIND, FRESHNESS_HALF_LIFE, FRESHNESS_WEIGHT, HIDDEN_KINDS, LeafId,
  LeafKind, NO_BOTS, NO_FOLLOWING, People, PubkeySet, SimilarPost, Sort, SortKey, TextLeaf,
  TranslateError, Translation, fresh_query, leaf_id, leaf_id_near, leaf_query, matched_spans,
  named, near_query, predicate_query, prefix_query, proximity_query, search_body, text_leaf,
  title_query, translate, wire_filter,
};
