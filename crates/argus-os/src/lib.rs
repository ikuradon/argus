//! OpenSearch as the search core (requirements-v2 §7.8, K).
//!
//! - [`mapping`]: index names and the settings/mapping bodies of the event index, its alias, the
//!   percolator index for live subscriptions and the mirror state index.
//! - [`document`]: the OpenSearch document of an event. Keyword fields are derived with the same
//!   functions as the tantivy document (`argus_index`), so both stores agree on every attribute.
//! - [`translate`]: a parsed query, its context and the NIP-01 wire filter to an OpenSearch query;
//!   sorts and `search_after` keys; the percolator leaf query and leaf ids.
//! - [`client`]: a thin async HTTP/1.1 client for the calls the mirror and serve make.
//!
//! The crate holds the matching rules of the OpenSearch path in one place: the search path and the
//! live (percolator) path both use [`translate::leaf_query`].

pub mod client;
pub mod document;
pub mod eval;
pub mod mapping;
mod scan;
pub mod translate;

pub use client::{
  BulkItem, BulkOp, BulkOutcome, Client, Config, Error, FeedDoc, LiveIndex, MirrorState,
  Percolation, Pit, SearchHit, SearchResponse, SourceState,
};
pub use document::{DocumentError, document, match_document, nfkc, percolate_document};
pub use scan::{IdPage, IdScan};
pub use translate::{
  Context, LeafId, Sort, SortKey, TextLeaf, TranslateError, Translation, leaf_id, leaf_query,
  predicate_query, search_body, translate, wire_filter,
};
