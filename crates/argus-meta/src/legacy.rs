//! Schema 1, read only: what `meta-migrate` and the restore of an old export need to know of it.
//! Schema 1 kept every kind 5 event whole (`deletion`, JSON), its tombstones under JSON keys, a
//! receipt per kind 5 event and source, and a `kind5_bootstrap` marker per source.

use std::collections::BTreeSet;

use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::SourceId;
use redb::TableDefinition;
use serde::Deserialize;

pub const SCHEMA_VERSION: u64 = 1;

type Raw = TableDefinition<'static, &'static [u8], &'static [u8]>;

pub(crate) const ID_TOMBSTONE: Raw = TableDefinition::new("id_tombstone");
pub(crate) const ADDRESS_TOMBSTONE: Raw = TableDefinition::new("address_tombstone");
pub(crate) const DELETION: Raw = TableDefinition::new("deletion");
pub(crate) const BOOTSTRAP: Raw = TableDefinition::new("kind5_bootstrap");

/// A schema 1 `id_tombstone` key.
pub(crate) type IdKey = (EventId, Pubkey);
/// A schema 1 `address_tombstone` key.
pub(crate) type AddressKey = (Address, Pubkey);

/// The part of a stored schema 1 deletion (or of a `Deletion` row of a schema 1 export) that
/// schema 2 keeps: when it was created and which sources hold it. The tags, the content and the
/// signature are skipped without being built; the tombstones already hold their effect.
#[derive(Deserialize)]
pub struct DeletionHead {
  pub event: EventHead,
  pub sources: BTreeSet<SourceId>,
}

#[derive(Deserialize)]
pub struct EventHead {
  pub created_at: u64,
}

/// A schema 1 export row that schema 2 no longer has.
#[derive(Deserialize)]
pub enum Row {
  Deletion { id: EventId, deletion: DeletionHead },
}
