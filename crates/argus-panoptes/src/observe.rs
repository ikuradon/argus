//! What a store holds, read from outside the process that writes it (tests and tools).
//!
//! A running ingest holds events.redb exclusively. What it committed is then the newest events copy
//! (opened read only) and the journal archive after it, which ingest appends to at every commit, as
//! `--restore-events` replays it. A stopped store is read from events.redb itself, read only.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use argus_meta::BatchRecord;
use argus_nostr::EventId;
use argus_rules::{IndexOp, IndexedEvent, MetaOp, Operation};
use redb::{ReadOnlyDatabase, ReadableDatabase};

use crate::{
  archive, events_copy,
  store::{self, CommitPayload, Reader},
};

/// A document: the event with its sources and judgement, its `seq` and `origin_seq`.
pub type Document = (IndexedEvent, u64, u64);

/// The scores of a document: its `ml` version and scores, and its embedding version.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scores {
  pub ml: Option<crate::store::encoding::Ml>,
  pub emb_v: Option<String>,
  /// The steps of its reaction counts.
  pub steps: argus_rules::Steps,
}

/// The store at one batch.
pub struct Observed {
  pub payload: CommitPayload,
  pub documents: BTreeMap<EventId, Document>,
  /// The scores of the documents that have any.
  pub scores: BTreeMap<EventId, Scores>,
}

fn read(db: &impl ReadableDatabase) -> Result<Observed> {
  let reader = Reader::of(db)?;
  let payload = reader.payload()?;
  let mut documents = BTreeMap::new();
  let mut scores = BTreeMap::new();
  for id in reader.sorted_ids()? {
    let id = EventId::from_bytes(id);
    let stored = reader.stored(id)?.context("a listed document is missing")?;
    if stored.ml.is_some() || stored.emb_v.is_some() || stored.steps != [0; 4] {
      scores.insert(
        id,
        Scores {
          ml: stored.ml,
          emb_v: stored.emb_v,
          steps: stored.steps,
        },
      );
    }
    documents.insert(id, (stored.indexed, stored.seq, stored.origin_seq));
  }
  Ok(Observed {
    payload,
    documents,
    scores,
  })
}

impl Observed {
  /// Apply journal records the way events.redb does.
  fn apply(&mut self, records: Vec<BatchRecord>) {
    for record in records {
      let mut seq = record.base_seq;
      for operation in record.operations {
        match operation {
          Operation::Index(op) => {
            seq += 1;
            match op {
              IndexOp::Put(doc) => {
                let origin = self
                  .documents
                  .get(&doc.event.id)
                  .map_or(seq, |(_, _, origin)| *origin);
                self.documents.insert(doc.event.id, (*doc, seq, origin));
              }
              IndexOp::Remove(id) => {
                self.documents.remove(&id);
                self.scores.remove(&id);
              }
              IndexOp::Steps { id, steps } => {
                self.payload.schema_version = store::SCHEMA_REACTIONS;
                let Some((_, stored_seq, _)) = self.documents.get_mut(&id) else {
                  continue;
                };
                if std::mem::replace(&mut self.scores.entry(id).or_default().steps, steps) != steps
                {
                  *stored_seq = seq;
                }
              }
              IndexOp::Annotate(record) => {
                self.payload.schema_version = self.payload.schema_version.max(store::SCHEMA_SCORES);
                let Some((_, stored_seq, _)) = self.documents.get_mut(&record.id) else {
                  continue;
                };
                let scores = self.scores.entry(record.id).or_default();
                let mut changed = false;
                if let Some(ml) = record.ml
                  && scores
                    .ml
                    .as_ref()
                    .is_none_or(|stored| stored.version != ml.v)
                {
                  scores.ml = Some(crate::store::encoding::Ml {
                    version: ml.v,
                    spam: ml.spam,
                    nsfw: ml.nsfw,
                  });
                  changed = true;
                }
                if let Some(emb) = record.emb
                  && scores.emb_v.as_ref() != Some(&emb.v)
                {
                  scores.emb_v = Some(emb.v);
                  changed = true;
                }
                if changed {
                  *stored_seq = seq;
                }
              }
            }
          }
          Operation::Meta(MetaOp::Position { source, position }) => {
            self.payload.positions.insert(source, position);
          }
          Operation::Meta(MetaOp::Spool { source, position }) => {
            self.payload.spool.insert(source, position);
          }
          Operation::Meta(MetaOp::ScoreSpool { position }) => {
            self.payload.score_spool = Some(position);
            self.payload.schema_version = self.payload.schema_version.max(store::SCHEMA_SCORES);
          }
          Operation::Reaction(_) => {
            self.payload.schema_version = store::SCHEMA_REACTIONS;
          }
          Operation::Meta(_) => {}
        }
      }
      self.payload.batch = record.number;
      self.payload.max_seq = seq;
    }
  }
}

/// The store of the data directory `root`, with its copies in `backup`: events.redb if no process
/// holds it, else the newest copy and the journal archive after it. `None` before the first commit
/// of a running ingest.
pub fn observe(root: &Path, backup: &Path) -> Result<Option<Observed>> {
  let path = root.join(store::FILE);
  match ReadOnlyDatabase::open(&path) {
    Ok(db) => return read(&db).map(Some),
    // Held by a running ingest: read its copy and archive below.
    Err(redb::DatabaseError::DatabaseAlreadyOpen) => {}
    // Not closed cleanly (a killed ingest): redb repairs it at the next open. Repair a scratch copy
    // so the file itself stays as the next ingest finds it.
    Err(_) if path.exists() => {
      let scratch = tempfile::NamedTempFile::new()?;
      std::fs::copy(&path, scratch.path())?;
      let db = redb::Database::create(scratch.path())?;
      return read(&db).map(Some);
    }
    Err(_) => {}
  }
  let copies = events_copy::copies(&backup.join(events_copy::DIR)).unwrap_or_default();
  let mut observed = match copies.last() {
    Some(copy) => read(&ReadOnlyDatabase::open(&copy.path)?)?,
    None => Observed {
      payload: CommitPayload::default(),
      documents: BTreeMap::new(),
      scores: BTreeMap::new(),
    },
  };
  let records = match &observed.payload.store_id {
    Some(store_id) => archive::records_after(root, store_id, observed.payload.batch)?,
    None => archive::records_of_any_store(root, 0)?,
  };
  if records.is_empty() && observed.payload.store_id.is_none() {
    return Ok(None);
  }
  observed.apply(records);
  Ok(Some(observed))
}

/// The store as it was at batch `batch`: the newest copy not past it and the journal archive after
/// that copy up to it. `None` when neither reaches it (not committed yet, or pruned).
pub fn observe_at(root: &Path, backup: &Path, batch: u64) -> Result<Option<Observed>> {
  let copies = events_copy::copies(&backup.join(events_copy::DIR)).unwrap_or_default();
  let mut observed = match copies
    .iter()
    .rev()
    .find(|copy| copy.manifest.batch <= batch)
  {
    Some(copy) => read(&ReadOnlyDatabase::open(&copy.path)?)?,
    None => Observed {
      payload: CommitPayload::default(),
      documents: BTreeMap::new(),
      scores: BTreeMap::new(),
    },
  };
  let records = match &observed.payload.store_id {
    Some(store_id) => archive::records_after(root, store_id, observed.payload.batch)?,
    None => archive::records_of_any_store(root, 0)?,
  };
  if records
    .first()
    .is_some_and(|record| record.number != observed.payload.batch + 1)
  {
    return Ok(None);
  }
  observed.apply(
    records
      .into_iter()
      .take_while(|record| record.number <= batch)
      .collect(),
  );
  Ok((observed.payload.batch == batch).then_some(observed))
}

/// Follows a running ingest batch by batch: the oldest copy kept, then the journal archive as it grows,
/// read once.
pub struct Follower {
  observed: Observed,
  tail: archive::Tail,
  pending: std::collections::VecDeque<BatchRecord>,
}

impl Follower {
  /// Start from the oldest copy in `backup` (or an empty store): the archive goes back to it.
  pub fn new(root: &Path, backup: &Path) -> Result<Self> {
    let copies = events_copy::copies(&backup.join(events_copy::DIR)).unwrap_or_default();
    let observed = match copies.first() {
      Some(copy) => read(&ReadOnlyDatabase::open(&copy.path)?)?,
      None => Observed {
        payload: CommitPayload::default(),
        documents: BTreeMap::new(),
        scores: BTreeMap::new(),
      },
    };
    let tail = archive::Tail::new(
      root,
      observed.payload.store_id.as_deref(),
      observed.payload.batch,
    );
    Ok(Self {
      observed,
      tail,
      pending: Default::default(),
    })
  }

  /// The store at batch `batch`: `Ok(None)` while the archive has not reached it yet. Batches go
  /// forward only.
  pub fn at(&mut self, batch: u64) -> Result<Option<&Observed>> {
    anyhow::ensure!(
      batch >= self.observed.payload.batch,
      "batch {batch} is behind the follower"
    );
    while self.observed.payload.batch < batch {
      if self.pending.is_empty() {
        self.pending.extend(self.tail.next()?);
        if self.pending.is_empty() {
          return Ok(None);
        }
      }
      let record = self.pending.pop_front().expect("not empty");
      self.observed.apply(vec![record]);
    }
    Ok(Some(&self.observed))
  }
}
