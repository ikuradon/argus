//! What the mirror asks of OpenSearch: [`argus_os::Client`], or the in-memory fake of the tests.

use std::collections::BTreeSet;

use argus_os::{BulkItem, BulkOp, Client, Error, IdPage, IdScan, MirrorState, SourceState};

pub(crate) trait Target {
  async fn state(&self) -> Result<Option<MirrorState>, Error>;
  async fn put_state(&self, state: &MirrorState) -> Result<(), Error>;
  /// Write how far the store read from is (the newest generation seen).
  async fn put_source(&self, source: &SourceState) -> Result<(), Error>;
  /// How far the fill of a new index is, if one is under way.
  async fn fill(&self) -> Result<Option<MirrorState>, Error>;
  async fn put_fill(&self, fill: &MirrorState) -> Result<(), Error>;
  async fn delete_fill(&self) -> Result<(), Error>;
  /// What the index kept after the last swap held then, if one is kept.
  async fn previous(&self) -> Result<Option<MirrorState>, Error>;
  async fn put_previous(&self, previous: &MirrorState) -> Result<(), Error>;
  async fn delete_previous(&self) -> Result<(), Error>;
  /// The name of the event index with this uuid.
  async fn index_of(&self, uuid: &str) -> Result<Option<String>, Error>;
  /// The top-level fields `index` maps: it refuses a document with any other.
  async fn mapped_fields(&self, index: &str) -> Result<BTreeSet<String>, Error>;
  async fn alias_target(&self) -> Result<Option<String>, Error>;
  async fn index_uuid(&self, index: &str) -> Result<Option<String>, Error>;
  /// The mapping version `index` was created with; None if it records none.
  async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error>;
  async fn create_index(&self, index: &str) -> Result<String, Error>;
  async fn delete_index(&self, index: &str) -> Result<(), Error>;
  async fn swap_alias(&self, index: &str) -> Result<(), Error>;
  async fn refresh(&self, index: &str) -> Result<(), Error>;
  async fn set_refresh_interval(&self, index: &str, interval: &str) -> Result<(), Error>;
  async fn bulk(&self, index: &str, ops: &[BulkOp]) -> Result<Vec<BulkItem>, Error>;
  async fn ensure_state_index(&self) -> Result<(), Error>;
  /// A scan of the ids `index` holds now, with `seq` above `above_seq` if set.
  async fn start_id_scan(&self, index: &str, above_seq: Option<u64>) -> Result<IdScan, Error>;
  /// Up to `size` ids after where `scan` is, in no order; none is the end.
  async fn next_ids(&self, scan: &IdScan, size: usize) -> Result<IdPage, Error>;
  async fn end_id_scan(&self, scan: &IdScan) -> Result<(), Error>;
}

impl Target for Client {
  async fn state(&self) -> Result<Option<MirrorState>, Error> {
    self.get_state().await
  }

  async fn put_state(&self, state: &MirrorState) -> Result<(), Error> {
    Client::put_state(self, state).await
  }

  async fn put_source(&self, source: &SourceState) -> Result<(), Error> {
    Client::put_source(self, source).await
  }

  async fn fill(&self) -> Result<Option<MirrorState>, Error> {
    self.get_fill().await
  }

  async fn put_fill(&self, fill: &MirrorState) -> Result<(), Error> {
    Client::put_fill(self, fill).await
  }

  async fn delete_fill(&self) -> Result<(), Error> {
    Client::delete_fill(self).await
  }

  async fn previous(&self) -> Result<Option<MirrorState>, Error> {
    self.get_previous().await
  }

  async fn put_previous(&self, previous: &MirrorState) -> Result<(), Error> {
    Client::put_previous(self, previous).await
  }

  async fn delete_previous(&self) -> Result<(), Error> {
    Client::delete_previous(self).await
  }

  async fn index_of(&self, uuid: &str) -> Result<Option<String>, Error> {
    self.events_index_of(uuid).await
  }

  async fn mapped_fields(&self, index: &str) -> Result<BTreeSet<String>, Error> {
    Client::mapped_fields(self, index).await
  }

  async fn alias_target(&self) -> Result<Option<String>, Error> {
    Client::alias_target(self).await
  }

  async fn index_uuid(&self, index: &str) -> Result<Option<String>, Error> {
    Client::index_uuid(self, index).await
  }

  async fn mapping_version(&self, index: &str) -> Result<Option<u32>, Error> {
    Client::mapping_version(self, index).await
  }

  async fn create_index(&self, index: &str) -> Result<String, Error> {
    self.ensure_events_index(index).await
  }

  async fn delete_index(&self, index: &str) -> Result<(), Error> {
    Client::delete_index(self, index).await
  }

  async fn swap_alias(&self, index: &str) -> Result<(), Error> {
    Client::swap_alias(self, index).await
  }

  async fn refresh(&self, index: &str) -> Result<(), Error> {
    Client::refresh(self, index).await
  }

  async fn set_refresh_interval(&self, index: &str, interval: &str) -> Result<(), Error> {
    Client::set_refresh_interval(self, index, interval).await
  }

  async fn bulk(&self, index: &str, ops: &[BulkOp]) -> Result<Vec<BulkItem>, Error> {
    Client::bulk(self, index, ops).await
  }

  async fn ensure_state_index(&self) -> Result<(), Error> {
    Client::ensure_state_index(self).await
  }

  async fn start_id_scan(&self, index: &str, above_seq: Option<u64>) -> Result<IdScan, Error> {
    Client::start_id_scan(self, index, above_seq).await
  }

  async fn next_ids(&self, scan: &IdScan, size: usize) -> Result<IdPage, Error> {
    Client::next_ids(self, scan, size).await
  }

  async fn end_id_scan(&self, scan: &IdScan) -> Result<(), Error> {
    Client::end_id_scan(self, scan).await
  }
}
