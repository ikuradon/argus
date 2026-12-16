//! Documents built on threads of their own, as bulk batches.
//!
//! Reading stored events and deriving their documents is the mirror's CPU work; it stays off the
//! thread that sends the requests. Each builder takes ranges of consecutive documents, which the
//! doc store reads in order.

use std::sync::{
  Arc,
  atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use argus_index::Fields;
use argus_os::{BulkOp, document};
use tantivy::DocAddress;
use tokio::sync::mpsc::Sender;

use crate::{generation::Generation, metrics::Metrics};

/// Consecutive documents a builder takes at a time.
pub(crate) const RANGE: usize = 256;
/// What a document adds to a bulk request beside the stored event.
const DOCUMENT_OVERHEAD: usize = 512;

pub(crate) struct Work {
  pub generation: Arc<Generation>,
  pub fields: Fields,
  pub metrics: Arc<Metrics>,
  pub documents: Vec<DocAddress>,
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
      for &address in &self.documents[from..to] {
        let stored = self.generation.stored(&self.fields, address)?;
        let id = stored.event.id;
        match document(&stored.event, stored.seq, stored.origin_seq) {
          Ok(document) => {
            bytes += stored.bytes + DOCUMENT_OVERHEAD;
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
    }
    if !batch.is_empty() {
      // Nobody receives: the step failed and says why.
      let _ = batches.blocking_send(batch);
    }
    Ok(())
  }
}
