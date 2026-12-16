//! A published generation, opened read-only like serve opens it, and the differences between two.
//!
//! The mirror keeps the last mirrored generation open. Its files stay mapped even after Panoptes
//! collects the directory, so the difference to any later generation can always be taken.

use std::{
  collections::{HashMap, HashSet},
  fs,
  os::unix::fs::MetadataExt,
  path::Path,
};

use anyhow::{Context, Result, ensure};
use argus_index::{CommitPayload, Fields};
use argus_nostr::{Event, EventId};
use tantivy::{
  DocAddress, DocId, DocSet, ReloadPolicy, Searcher, SegmentReader, TERMINATED, Term,
  index::SegmentId, schema::IndexRecordOption,
};

/// A stored document, ready to be mirrored.
pub(crate) struct Stored {
  pub event: Event,
  /// Bytes of the stored event JSON.
  pub bytes: usize,
  pub seq: u64,
  pub origin_seq: u64,
}

pub(crate) struct Generation {
  pub batch: u64,
  pub store_id: String,
  pub max_seq: u64,
  searcher: Searcher,
  inode: (u64, u64),
}

/// The device and inode of a generation directory: a store rebuilt under the same batch number has
/// another one.
pub(crate) fn inode(root: &Path, batch: u64) -> Result<(u64, u64)> {
  let info = fs::symlink_metadata(root.join(batch.to_string()))?;
  ensure!(info.is_dir(), "generation is not a directory");
  Ok((info.dev(), info.ino()))
}

impl Generation {
  pub fn open(fields: &Fields, root: &Path, batch: u64) -> Result<Self> {
    let inode = inode(root, batch)?;
    let index = fields.open_snapshot(root.join(batch.to_string()))?;
    let payload = CommitPayload::read(&index)?;
    ensure!(payload.batch == batch, "generation payload mismatch");
    let reader = index
      .reader_builder()
      .reload_policy(ReloadPolicy::Manual)
      .try_into()?;
    Ok(Self {
      batch,
      store_id: payload.store_id.unwrap_or_default(),
      max_seq: payload.max_seq,
      searcher: tantivy::IndexReader::searcher(&reader),
      inode,
    })
  }

  pub fn is_at(&self, batch: u64, inode: (u64, u64)) -> bool {
    self.batch == batch && self.inode == inode
  }

  /// Every live document with `seq > after`, in segment order. `known` segments are skipped: their
  /// documents were all in the generation those segments come from.
  pub fn added(
    &self,
    after: Option<u64>,
    known: Option<&HashSet<SegmentId>>,
  ) -> Result<Vec<DocAddress>> {
    let mut added = Vec::new();
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      if known.is_some_and(|known| known.contains(&segment.segment_id())) {
        continue;
      }
      let seq = segment.fast_fields().u64("seq")?;
      for doc in segment.doc_ids_alive() {
        let seq = seq.first(doc).context("missing sequence")?;
        if after.is_none_or(|after| seq > after) {
          added.push(DocAddress::new(ord as u32, doc));
        }
      }
    }
    Ok(added)
  }

  /// The live documents with `seq` above `after`, ascending by `seq`.
  pub fn by_seq(&self, after: u64) -> Result<Vec<(u64, DocAddress)>> {
    let mut documents = Vec::new();
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      let seq = segment.fast_fields().u64("seq")?;
      for doc in segment.doc_ids_alive() {
        let seq = seq.first(doc).context("missing sequence")?;
        if seq > after {
          documents.push((seq, DocAddress::new(ord as u32, doc)));
        }
      }
    }
    documents.sort_unstable_by_key(|&(seq, _)| seq);
    Ok(documents)
  }

  pub fn segment_ids(&self) -> HashSet<SegmentId> {
    self
      .searcher
      .segment_readers()
      .iter()
      .map(SegmentReader::segment_id)
      .collect()
  }

  /// The ids that are live in `self` and not in `next`: kind 5 and admin deletions, source
  /// removals, expiry purges and replaced events. A rewritten event is still present in `next` and
  /// is not one.
  ///
  /// Candidates are the documents no longer at the same address. A merge moves documents without
  /// changing their `seq` (unique per stored version), so a candidate whose `seq` is in a new
  /// segment is that same document. The rest are looked up by their id term in `next`.
  pub fn removed(&self, next: &Generation) -> Result<Vec<EventId>> {
    let after: HashMap<_, _> = next
      .searcher
      .segment_readers()
      .iter()
      .map(|segment| (segment.segment_id(), segment))
      .collect();
    let merged = self
      .searcher
      .segment_readers()
      .iter()
      .any(|segment| !after.contains_key(&segment.segment_id()));
    let moved = if merged {
      next.seqs_outside(&self.segment_ids())?
    } else {
      Vec::new()
    };
    let mut removed = Vec::new();
    for segment in self.searcher.segment_readers() {
      let kept = after.get(&segment.segment_id());
      if kept.is_some_and(|kept| kept.delete_opstamp() == segment.delete_opstamp()) {
        continue;
      }
      let seq = segment.fast_fields().u64("seq")?;
      let mut candidates = Vec::new();
      for doc in segment.doc_ids_alive() {
        let gone = match kept {
          Some(kept) => kept.is_deleted(doc),
          None => moved
            .binary_search(&seq.first(doc).context("missing sequence")?)
            .is_err(),
        };
        if gone {
          candidates.push(doc);
        }
      }
      ids(segment, &candidates, |_, id| {
        if next.locate(id)?.is_none() {
          removed.push(EventId::from_bytes(id));
        }
        Ok(())
      })?;
    }
    Ok(removed)
  }

  /// The sorted `seq` values of the live documents outside the `known` segments.
  fn seqs_outside(&self, known: &HashSet<SegmentId>) -> Result<Vec<u64>> {
    let mut seqs = Vec::new();
    for segment in self.searcher.segment_readers() {
      if known.contains(&segment.segment_id()) {
        continue;
      }
      let seq = segment.fast_fields().u64("seq")?;
      for doc in segment.doc_ids_alive() {
        seqs.push(seq.first(doc).context("missing sequence")?);
      }
    }
    seqs.sort_unstable();
    Ok(seqs)
  }

  /// The live document with this id, if any.
  pub fn locate(&self, id: [u8; 32]) -> Result<Option<DocAddress>> {
    let field = self.searcher.schema().get_field("id")?;
    let term = Term::from_field_bytes(field, &id);
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      let index = segment.inverted_index(field)?;
      let Some(mut docs) = index.read_postings(&term, IndexRecordOption::Basic)? else {
        continue;
      };
      while docs.doc() != TERMINATED {
        if !segment.is_deleted(docs.doc()) {
          return Ok(Some(DocAddress::new(ord as u32, docs.doc())));
        }
        docs.advance();
      }
    }
    Ok(None)
  }

  /// The ids of every live document, ascending as the id scan returns them.
  pub fn sorted_ids(&self) -> Result<Vec<[u8; 32]>> {
    let mut all = Vec::with_capacity(self.searcher.num_docs() as usize);
    for segment in self.searcher.segment_readers() {
      let docs: Vec<_> = segment.doc_ids_alive().collect();
      ids(segment, &docs, |_, id| {
        all.push(id);
        Ok(())
      })?;
    }
    all.sort_unstable();
    Ok(all)
  }

  pub fn stored(&self, fields: &Fields, address: DocAddress) -> Result<Stored> {
    let (event, bytes) = fields.stored_event_with_size(&self.searcher, address)?;
    let columns = self
      .searcher
      .segment_reader(address.segment_ord)
      .fast_fields();
    let value = |name| -> Result<u64> {
      columns
        .u64(name)?
        .first(address.doc_id)
        .context("missing sequence")
    };
    Ok(Stored {
      event,
      bytes,
      seq: value("seq")?,
      origin_seq: value("origin_seq")?,
    })
  }
}

/// Call `each` with the id of every document of `docs`, reading the id dictionary once.
fn ids(
  segment: &SegmentReader,
  docs: &[DocId],
  mut each: impl FnMut(DocId, [u8; 32]) -> Result<()>,
) -> Result<()> {
  if docs.is_empty() {
    return Ok(());
  }
  let column = segment
    .fast_fields()
    .bytes("id")?
    .context("missing id column")?;
  let mut ords = Vec::with_capacity(docs.len());
  for &doc in docs {
    ords.push((column.term_ords(doc).next().context("missing id")?, doc));
  }
  ords.sort_unstable();
  let sorted: Vec<_> = ords.iter().map(|(ord, _)| *ord).collect();
  let mut at = 0;
  let mut failure = None;
  let complete = column
    .dictionary()
    .sorted_ords_to_term_cb(&sorted, |term| {
      if failure.is_none() {
        failure = <[u8; 32]>::try_from(term)
          .context("invalid id")
          .and_then(|id| each(ords[at].1, id))
          .err();
      }
      at += 1;
    })?;
  if let Some(error) = failure {
    return Err(error);
  }
  ensure!(complete && at == ords.len(), "incomplete id dictionary");
  Ok(())
}
