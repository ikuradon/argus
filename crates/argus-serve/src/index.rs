//! What serve asks of the search index: OpenSearch through [`argus_os::Client`], or the in-memory
//! fake of the tests (`test_fixture::fake`), which matches words and quotes naively and is never
//! used to assert matching semantics (`os_container` does, against OpenSearch).

use std::time::Duration;

use argus_os::{
  Client, Error, FeedDoc, LeafId, LiveIndex, MirrorState, Percolation, Pit, SearchResponse,
  SourceState, TextLeaf,
};
use serde_json::Value;

#[derive(Clone)]
pub(crate) enum Index {
  Os(Client),
  #[cfg(test)]
  Fake(std::sync::Arc<crate::test_fixture::fake::Fake>),
}

macro_rules! dispatch {
  ($self:ident, $index:ident => $call:expr) => {
    match $self {
      Index::Os($index) => $call,
      #[cfg(test)]
      Index::Fake($index) => $call,
    }
  };
}

impl Index {
  pub async fn state(&self) -> Result<Option<MirrorState>, Error> {
    dispatch!(self, index => index.get_state().await)
  }

  pub async fn source(&self) -> Result<Option<SourceState>, Error> {
    dispatch!(self, index => index.get_source().await)
  }

  pub async fn alias_target(&self) -> Result<Option<String>, Error> {
    dispatch!(self, index => index.alias_target().await)
  }

  pub async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error> {
    dispatch!(self, target => target.mapping_version(index).await)
  }

  pub async fn search(&self, index: Option<&str>, body: &Value) -> Result<SearchResponse, Error> {
    dispatch!(self, target => target.search(index, body).await)
  }

  pub async fn aggregate(
    &self,
    index: &str,
    body: &Value,
  ) -> Result<argus_os::aggregate::Aggregation, Error> {
    dispatch!(self, target => target.aggregate(index, body).await)
  }

  pub async fn topics(
    &self,
    index: &str,
    body: &Value,
  ) -> Result<(Vec<argus_os::topics::Topic>, u64), Error> {
    dispatch!(self, target => target.topics(index, body).await)
  }

  pub async fn stats(
    &self,
    index: &str,
    body: &Value,
    period: argus_os::stats::Period,
    now: u64,
  ) -> Result<argus_os::stats::Count, Error> {
    dispatch!(self, target => target.stats(index, body, period, now).await)
  }

  pub async fn count(&self, index: &str, query: &Value) -> Result<u64, Error> {
    dispatch!(self, target => target.count(index, query).await)
  }

  pub async fn feed(&self, after: u64, upto: u64, size: usize) -> Result<Vec<FeedDoc>, Error> {
    dispatch!(self, index => index.feed(after, upto, size).await)
  }

  pub async fn aged(
    &self,
    ranges: &[(u64, u64)],
    max_seq: u64,
    after: Option<&(u64, argus_nostr::EventId)>,
    size: usize,
  ) -> Result<Vec<FeedDoc>, Error> {
    dispatch!(self, index => index.aged(ranges, max_seq, after, size).await)
  }

  pub async fn profiles(
    &self,
    after: u64,
    upto: u64,
    now: u64,
    size: usize,
    bot_word: bool,
  ) -> Result<Vec<argus_os::Profile>, Error> {
    dispatch!(self, index => index.profiles(after, upto, now, size, bot_word).await)
  }

  pub async fn open_pit(&self, index: &str, keep_alive: Duration) -> Result<Pit, Error> {
    dispatch!(self, target => target.open_pit(index, keep_alive).await)
  }

  pub async fn close_pit(&self, pit: &Pit) -> Result<(), Error> {
    dispatch!(self, index => index.close_pit(pit).await)
  }

  pub async fn find_empty_leaf<'a>(
    &self,
    leaves: &'a [TextLeaf],
  ) -> Result<Option<&'a TextLeaf>, Error> {
    dispatch!(self, index => index.find_empty_leaf(leaves).await)
  }

  pub async fn reset_live(&self) -> Result<LiveIndex, Error> {
    dispatch!(self, index => index.reset_live().await)
  }

  pub async fn put_leaves(&self, leaves: &[(LeafId, serde_json::Value)]) -> Result<(), Error> {
    dispatch!(self, index => index.put_leaves(leaves).await)
  }

  pub async fn delete_leaves(&self, ids: &[LeafId]) -> Result<(), Error> {
    dispatch!(self, index => index.delete_leaves(ids).await)
  }

  pub async fn percolate(
    &self,
    documents: &[Value],
    registered: usize,
    sentinel: &str,
  ) -> Result<Percolation, Error> {
    dispatch!(self, index => index.percolate(documents, registered, sentinel).await)
  }

  pub async fn percolates_running(&self) -> Result<usize, Error> {
    dispatch!(self, index => index.percolates_running().await)
  }
}
