//! Documents built on threads of their own, as bulk batches.
//!
//! Reading stored events and deriving their documents is the mirror's CPU work; it stays off the
//! thread that sends the requests. Each builder takes ranges of documents (by seq) and reads them
//! in a read transaction of its own; a document no longer at its seq (put again or removed since)
//! is skipped, because the change feed brings its newer version or its removal.

use std::sync::{
  Arc,
  atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use argus_nostr::EventId;
use argus_os::{BulkOp, document};
use argus_panoptes::store::Reader;
use redb::Database;
use tokio::sync::mpsc::Sender;

use crate::metrics::Metrics;

/// Documents a builder takes at a time.
pub(crate) const RANGE: usize = 256;
/// What a document adds to a bulk request beside the stored event, which it carries twice: as
/// `content` and the derived fields, and as the original in `_source`.
const DOCUMENT_OVERHEAD: usize = 512;

pub(crate) struct Work {
  pub db: Arc<Database>,
  pub metrics: Arc<Metrics>,
  pub documents: Vec<(u64, EventId)>,
  /// The first document no builder has taken.
  pub next: AtomicUsize,
  /// A batch is handed over when it holds about this much or this many operations.
  pub batch_bytes: usize,
  pub batch_ops: usize,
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
        match document(&stored.indexed, stored.seq, stored.origin_seq) {
          Ok(document) => {
            bytes += 2 * stored.bytes + DOCUMENT_OVERHEAD;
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
