//! Documents built on threads of their own, as bulk batches.
//!
//! Reading stored events and deriving their documents is the mirror's CPU work; it stays off the
//! thread that sends the requests. Each builder takes ranges of documents (by seq) and reads them
//! in a read transaction of its own; a document no longer at its seq (put again or removed since)
//! is skipped, because the change feed brings its newer version or its removal.

use std::{
  collections::BTreeSet,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
};

use anyhow::Result;
use argus_nostr::EventId;
use argus_os::{BulkOp, Embedding, Scores, scored_document};
use argus_panoptes::store::Reader;
use redb::Database;
use tokio::sync::mpsc::Sender;

use crate::metrics::Metrics;

/// Documents a builder takes at a time.
pub(crate) const RANGE: usize = 256;
/// What a document adds to a bulk request beside the stored event, which it carries twice: as
/// `content` and the derived fields, and as the original in `_source`.
const DOCUMENT_OVERHEAD: usize = 512;
/// What a vector adds to a bulk request: a component in JSON is its shortest f32 decimal and a
/// comma, at most about 14 bytes.
const VECTOR_BYTES_PER_DIMENSION: usize = 14;

pub(crate) struct Work {
  pub db: Arc<Database>,
  pub metrics: Arc<Metrics>,
  pub documents: Vec<(u64, EventId)>,
  /// The first document no builder has taken.
  pub next: AtomicUsize,
  /// A batch is handed over when it holds about this much or this many operations.
  pub batch_bytes: usize,
  pub batch_ops: usize,
  /// The only fields the index written to takes (an index of another mapping); None is all.
  pub fields: Option<Arc<BTreeSet<String>>>,
}

impl Work {
  /// Build batches until the documents are used up or nobody receives any more.
  pub fn build(&self, batches: &Sender<Vec<BulkOp>>) -> Result<()> {
    let mut batch = Vec::new();
    let mut bytes = 0;
    loop {
      let from = self.next.fetch_add(RANGE, Ordering::Relaxed);
      if from >= self.documents.len() {
        break;
      }
      let to = self.documents.len().min(from + RANGE);
      let reader = Reader::of(&*self.db)?;
      for &(seq, id) in &self.documents[from..to] {
        let Some(stored) = reader.stored_at(id, seq)? else {
          continue;
        };
        let scores = stored.ml.as_ref().map(|ml| Scores {
          version: &ml.version,
          spam: ml.spam,
          nsfw: ml.nsfw,
        });
        // The int8 row of events.redb, as floats (design §5.5: `v ≈ q × s`).
        let vector: Option<Vec<f32>> = match &stored.emb_v {
          Some(_) => reader.vector(id)?.map(|row| {
            row
              .values
              .iter()
              .map(|&value| f32::from(value) * row.scale)
              .collect()
          }),
          None => None,
        };
        let embedding = stored.emb_v.as_deref().map(|version| Embedding {
          version,
          vector: vector.as_deref(),
        });
        match scored_document(
          &stored.indexed,
          stored.seq,
          stored.origin_seq,
          scores,
          embedding,
          stored.steps,
        ) {
          Ok(mut document) => {
            if let (Some(fields), Some(document)) = (&self.fields, document.as_object_mut()) {
              document.retain(|field, _| fields.contains(field));
            }
            bytes += 2 * stored.bytes
              + DOCUMENT_OVERHEAD
              + vector
                .as_ref()
                .map_or(0, |vector| vector.len() * VECTOR_BYTES_PER_DIMENSION);
            batch.push(BulkOp::Index {
              id,
              version: stored.seq,
              document,
            });
          }
          Err(error) => self.metrics.reject(&id.to_hex(), &error.to_string()),
        }
        if batch.len() >= self.batch_ops || bytes >= self.batch_bytes {
          if batches.blocking_send(std::mem::take(&mut batch)).is_err() {
            return Ok(());
          }
          bytes = 0;
        }
      }
      drop(reader);
    }
    if !batch.is_empty() {
      // Nobody receives: the step failed and says why.
      let _ = batches.blocking_send(batch);
    }
    Ok(())
  }
}
