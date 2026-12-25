//! The journal archive: every applied journal record, kept after meta.redb prunes it, so that an
//! events.redb copy can be brought forward to the present (`--restore-events`, plan §2.3).
//!
//! `state/journal-archive/<first batch, 20 digits>.jrnl` files, each a run of frames:
//! `magic(4) store(8) batch u64 LE, length u32 LE, zstd frame` (content checksum on). The frame holds
//! the record as JSON with only the operations events.redb applies (index operations, source and
//! spool positions). A new file starts each UTC day or above [`FILE_BYTES`].
//!
//! Before meta.redb prunes a record, the writer appends it here and syncs the file, so a pruned
//! record is always archived. A crash between the events.redb commit and the append leaves the
//! record in meta's journal, and the next open archives it before it prunes. A torn last frame
//! (a crash during the append) is cut off at open.

use std::{
  fs::{self, File, OpenOptions},
  io::{Read, Write},
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use argus_meta::BatchRecord;
use argus_rules::{MetaOp, Operation};
use sha2::{Digest, Sha256};

use crate::files::sync_dir;

pub const DIR: &str = "journal-archive";
const MAGIC: &[u8; 4] = b"AJR1";
const FRAME_HEADER: usize = 4 + 8 + 8 + 4;
const FILE_BYTES: u64 = 64 << 20;
const FRAME_LIMIT: u32 = 1 << 30;

fn store_tag(store_id: &str) -> [u8; 8] {
  Sha256::digest(store_id.as_bytes())[..8]
    .try_into()
    .expect("8 bytes")
}

fn file_name(first: u64) -> String {
  format!("{first:020}.jrnl")
}

/// The archive files of `dir`, ascending by their first batch.
fn files(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
  let mut files = Vec::new();
  let entries = match fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
    Err(error) => return Err(error.into()),
  };
  for entry in entries {
    let entry = entry?;
    let name = entry.file_name();
    let Some(first) = name
      .to_str()
      .and_then(|name| name.strip_suffix(".jrnl"))
      .and_then(|stem| stem.parse::<u64>().ok())
    else {
      continue;
    };
    files.push((first, entry.path()));
  }
  files.sort_unstable();
  Ok(files)
}

/// What an archived record keeps: what `store::apply_in` reads.
fn reduced(record: &BatchRecord) -> BatchRecord {
  BatchRecord {
    number: record.number,
    base_seq: record.base_seq,
    operations: record
      .operations
      .iter()
      .filter(|op| {
        matches!(
          op,
          Operation::Index(_)
            | Operation::Reaction(_)
            | Operation::Meta(
              MetaOp::Position { .. } | MetaOp::Spool { .. } | MetaOp::ScoreSpool { .. }
            )
        )
      })
      .cloned()
      .collect(),
  }
}

/// Read the frames of one file. `Ok` with the records and the byte length of the complete frames;
/// a torn or zeroed tail ends the read there.
fn read_file(path: &Path, tag: &[u8; 8]) -> Result<(Vec<BatchRecord>, u64)> {
  read_file_from(path, tag, 0)
}

/// [`read_file`] from byte `offset` (the end of a complete frame) on.
fn read_file_from(path: &Path, tag: &[u8; 8], offset: u64) -> Result<(Vec<BatchRecord>, u64)> {
  let mut file = File::open(path)?;
  std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))?;
  let mut bytes = Vec::new();
  file.read_to_end(&mut bytes)?;
  let (records, read) = read_frames(path, tag, &bytes)?;
  Ok((records, offset + read))
}

fn read_frames(path: &Path, tag: &[u8; 8], bytes: &[u8]) -> Result<(Vec<BatchRecord>, u64)> {
  let mut at = 0usize;
  let mut records = Vec::new();
  while bytes.len() - at >= FRAME_HEADER {
    let header = &bytes[at..at + FRAME_HEADER];
    if &header[..4] != MAGIC {
      break;
    }
    ensure!(
      &header[4..12] == tag,
      "journal archive {} belongs to another store",
      path.display()
    );
    let batch = u64::from_le_bytes(header[12..20].try_into().expect("8 bytes"));
    let len = u32::from_le_bytes(header[20..24].try_into().expect("4 bytes")) as usize;
    let end = at + FRAME_HEADER + len;
    if end > bytes.len() {
      break;
    }
    let Ok(json) = zstd::stream::decode_all(&bytes[at + FRAME_HEADER..end]) else {
      break;
    };
    let Ok(record) = serde_json::from_slice::<BatchRecord>(&json) else {
      break;
    };
    if record.number != batch {
      break;
    }
    if let Some(previous) = records.last().map(|r: &BatchRecord| r.number) {
      ensure!(
        previous + 1 == batch,
        "journal archive {} is not contiguous",
        path.display()
      );
    }
    records.push(record);
    at = end;
  }
  Ok((records, at as u64))
}

pub(crate) struct Archive {
  dir: PathBuf,
  tag: [u8; 8],
  /// The open newest file, its first batch, its length and its UTC day.
  file: Option<(File, u64, u64, u64)>,
  /// The last archived batch.
  last: u64,
}

impl Archive {
  /// Open the archive under `root` for a store at `batch`. With no complete frame, everything
  /// below the oldest journal record meta.redb still keeps (`kept`), and below the newest file's
  /// first batch, counts as archived (it is in the newest events copy or nowhere); a kept record
  /// at or below `batch` was applied but not archived, and the next append writes it.
  pub fn open(root: &Path, store_id: &str, batch: u64, kept: Option<u64>) -> Result<Self> {
    let dir = root.join(DIR);
    fs::create_dir_all(&dir)?;
    let tag = store_tag(store_id);
    let mut last = kept.map_or(batch, |kept| kept.saturating_sub(1).min(batch));
    let mut file = None;
    if let Some((first, path)) = files(&dir)?.pop() {
      let (records, good) = read_file(&path, &tag)?;
      let length = fs::metadata(&path)?.len();
      if good < length {
        tracing::warn!(
          phase = "journal_archive_tail_cut",
          bytes = length - good,
          "cutting off a torn tail of the journal archive"
        );
        let handle = OpenOptions::new().write(true).open(&path)?;
        handle.set_len(good)?;
        handle.sync_all()?;
      }
      if let Some(newest) = records.last() {
        ensure!(
          newest.number <= batch,
          "the journal archive is ahead of events.redb (batch {} > {batch})",
          newest.number
        );
        last = newest.number;
      } else {
        last = last.min(first.saturating_sub(1));
      }
      let handle = OpenOptions::new().append(true).open(&path)?;
      file = Some((handle, first, good, u64::MAX));
    }
    Ok(Self {
      dir,
      tag,
      file,
      last,
    })
  }

  pub fn last(&self) -> u64 {
    self.last
  }

  /// Append `records` (ascending, the first one right after [`Archive::last`] unless `gap`) and
  /// sync. `day` is the UTC day now.
  pub fn append(&mut self, records: &[BatchRecord], day: u64) -> Result<()> {
    let Some(first) = records.first() else {
      return Ok(());
    };
    let mut expected = first.number;
    // After a gap the records start a file of their own: a file is always contiguous.
    let mut gap = first.number != self.last + 1;
    for record in records {
      ensure!(record.number == expected, "journal records out of order");
      expected += 1;
      let json = serde_json::to_vec(&reduced(record))?;
      let frame = zstd::bulk::Compressor::new(3)
        .and_then(|mut compressor| {
          compressor.include_checksum(true)?;
          compressor.compress(&json)
        })
        .context("compress journal record")?;
      let len = u32::try_from(frame.len())
        .ok()
        .filter(|&len| len < FRAME_LIMIT)
        .context("journal record too large to archive")?;
      let roll = std::mem::take(&mut gap)
        || match &self.file {
          None => true,
          Some((_, _, length, opened)) => {
            *length >= FILE_BYTES || (*opened != u64::MAX && *opened != day)
          }
        };
      if roll {
        let path = self.dir.join(file_name(record.number));
        let handle = OpenOptions::new()
          .create_new(true)
          .append(true)
          .open(&path)
          .context("create journal archive file")?;
        sync_dir(&self.dir)?;
        self.file = Some((handle, record.number, 0, day));
      }
      let (handle, _, length, opened) = self.file.as_mut().expect("open archive file");
      if *opened == u64::MAX {
        *opened = day;
      }
      let mut out = Vec::with_capacity(FRAME_HEADER + frame.len());
      out.extend_from_slice(MAGIC);
      out.extend_from_slice(&self.tag);
      out.extend_from_slice(&record.number.to_le_bytes());
      out.extend_from_slice(&len.to_le_bytes());
      out.extend_from_slice(&frame);
      handle.write_all(&out)?;
      *length += out.len() as u64;
    }
    if let Some((handle, ..)) = &self.file {
      handle.sync_data()?;
    }
    self.last = expected - 1;
    Ok(())
  }

  /// Delete the files all of whose records are at or below `through` (the batch of the older
  /// events copy kept). The newest file stays.
  pub fn prune(&mut self, through: u64) -> Result<()> {
    let files = files(&self.dir)?;
    for pair in files.windows(2) {
      let ((_, path), (next, _)) = (&pair[0], &pair[1]);
      if next.saturating_sub(1) <= through {
        fs::remove_file(path)?;
      }
    }
    sync_dir(&self.dir)?;
    Ok(())
  }

  pub fn bytes(&self) -> Result<u64> {
    let mut bytes = 0;
    for (_, path) in files(&self.dir)? {
      bytes += fs::metadata(path)?.len();
    }
    Ok(bytes)
  }
}

/// The archived records after `batch`, ascending and contiguous from `batch + 1`, for a restore.
pub(crate) fn records_after(root: &Path, store_id: &str, batch: u64) -> Result<Vec<BatchRecord>> {
  records_tagged(root, &store_tag(store_id), batch)
}

/// Tests: the archived records after `batch` of whatever store the archive is of.
pub(crate) fn records_of_any_store(root: &Path, batch: u64) -> Result<Vec<BatchRecord>> {
  let Some((_, first)) = files(&root.join(DIR))?.into_iter().next() else {
    return Ok(Vec::new());
  };
  let mut header = [0; 12];
  fs::File::open(first)?.read_exact(&mut header)?;
  records_tagged(root, header[4..12].try_into()?, batch)
}

/// Reads the archive forward from where it stopped: what a long-running reader (a test that
/// follows a live ingest batch by batch) uses instead of reading every file again.
pub(crate) struct Tail {
  root: PathBuf,
  tag: Option<[u8; 8]>,
  /// The file being read (its first batch) and the end of its last complete frame.
  at: Option<(u64, u64)>,
  /// The last batch returned.
  last: u64,
}

impl Tail {
  /// Records after `batch` of the store `store_id` (`None`: the store of the first file).
  pub(crate) fn new(root: &Path, store_id: Option<&str>, batch: u64) -> Self {
    Self {
      root: root.to_path_buf(),
      tag: store_id.map(store_tag),
      at: None,
      last: batch,
    }
  }

  /// The records appended since the last call, in order.
  pub(crate) fn next(&mut self) -> Result<Vec<BatchRecord>> {
    let files = files(&self.root.join(DIR))?;
    let tag = match self.tag {
      Some(tag) => tag,
      None => {
        let Some((_, first)) = files.first() else {
          return Ok(Vec::new());
        };
        let mut header = [0; 12];
        File::open(first)?.read_exact(&mut header)?;
        *self.tag.insert(header[4..12].try_into()?)
      }
    };
    let mut out = Vec::new();
    for (n, (first, path)) in files.iter().enumerate() {
      let offset = match self.at {
        Some((current, offset)) if current == *first => offset,
        Some((current, _)) if current > *first => continue,
        // A file entirely at or below the last batch is not needed.
        _ if files
          .get(n + 1)
          .is_some_and(|(next, _)| *next <= self.last + 1) =>
        {
          continue;
        }
        _ => 0,
      };
      let (records, end) = read_file_from(path, &tag, offset)?;
      self.at = Some((*first, end));
      for record in records {
        if record.number <= self.last {
          continue;
        }
        ensure!(
          record.number == self.last + 1,
          "the journal archive has a gap: batch {} follows {}",
          record.number,
          self.last
        );
        self.last = record.number;
        out.push(record);
      }
    }
    Ok(out)
  }
}

fn records_tagged(root: &Path, tag: &[u8; 8], batch: u64) -> Result<Vec<BatchRecord>> {
  let mut out: Vec<BatchRecord> = Vec::new();
  let files = files(&root.join(DIR))?;
  for (n, (first, path)) in files.iter().enumerate() {
    // A file entirely at or below `batch` is not needed.
    if files.get(n + 1).is_some_and(|(next, _)| *next <= batch + 1) {
      continue;
    }
    let (records, _) = read_file(path, tag)?;
    ensure!(
      records.first().is_none_or(|r| r.number == *first),
      "journal archive {} does not start at its name",
      path.display()
    );
    for record in records {
      if record.number <= batch {
        continue;
      }
      let expected = out.last().map_or(batch + 1, |r| r.number + 1);
      if record.number != expected {
        bail!(
          "the journal archive has a gap: batch {} follows {}; restore a newer copy",
          record.number,
          expected - 1
        );
      }
      out.push(record);
    }
  }
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_rules::IndexOp;

  fn record(number: u64) -> BatchRecord {
    BatchRecord {
      number,
      base_seq: number - 1,
      operations: vec![
        Operation::Index(IndexOp::Remove(argus_nostr::EventId::from_bytes(
          [number as u8; 32],
        ))),
        Operation::Meta(MetaOp::Bootstrap {
          source: argus_nostr::Sensitive::new("s".into()),
        }),
      ],
    }
  }

  #[test]
  fn records_survive_a_torn_tail_and_files_roll_and_prune() {
    let root = tempfile::tempdir().unwrap();
    let mut archive = Archive::open(root.path(), "store", 0, None).unwrap();
    archive.append(&[record(1), record(2)], 10).unwrap();
    archive.append(&[record(3)], 11).unwrap();
    archive.append(&[record(4)], 11).unwrap();
    assert_eq!(archive.last(), 4);
    let back = records_after(root.path(), "store", 1).unwrap();
    assert_eq!(back.iter().map(|r| r.number).collect::<Vec<_>>(), [2, 3, 4]);
    // Only the operations events.redb applies are kept.
    assert!(back.iter().all(|r| r.operations.len() == 1));
    // A torn frame at the end is cut at open.
    let newest = files(&root.path().join(DIR)).unwrap().pop().unwrap().1;
    OpenOptions::new()
      .append(true)
      .open(&newest)
      .unwrap()
      .write_all(b"AJR1partial")
      .unwrap();
    drop(archive);
    let mut archive = Archive::open(root.path(), "store", 4, None).unwrap();
    assert_eq!(archive.last(), 4);
    archive.append(&[record(5)], 11).unwrap();
    assert_eq!(records_after(root.path(), "store", 0).unwrap().len(), 5);
    // Another store's archive is refused.
    assert!(records_after(root.path(), "other", 0).is_err());
    // Record 5 went on in the file of the same day; the first file holds only records up to 2.
    archive.prune(2).unwrap();
    assert_eq!(files(&root.path().join(DIR)).unwrap().len(), 1);
    assert_eq!(records_after(root.path(), "store", 2).unwrap().len(), 3);
    archive.prune(5).unwrap();
    assert_eq!(files(&root.path().join(DIR)).unwrap().len(), 1);
  }

  #[test]
  fn records_applied_but_not_archived_before_a_crash_are_archived_at_open() {
    // No archive file yet (the first commits of a store): meta.redb still keeps
    // records 4 and 5, which events.redb applied.
    let root = tempfile::tempdir().unwrap();
    let archive = Archive::open(root.path(), "store", 5, Some(4)).unwrap();
    assert_eq!(archive.last(), 3);
    // Kept records only above the store's batch are not applied yet: all up to it counts.
    let archive = Archive::open(root.path(), "store", 5, Some(7)).unwrap();
    assert_eq!(archive.last(), 5);
    drop(archive);
    // A new day's file made just before the crash, with no frame yet.
    let mut archive = Archive::open(root.path(), "store", 0, None).unwrap();
    archive.append(&[record(1), record(2)], 1).unwrap();
    drop(archive);
    File::create(root.path().join(DIR).join(file_name(3))).unwrap();
    let mut archive = Archive::open(root.path(), "store", 3, None).unwrap();
    assert_eq!(archive.last(), 2);
    archive.append(&[record(3)], 2).unwrap();
    assert_eq!(records_after(root.path(), "store", 0).unwrap().len(), 3);
  }

  #[test]
  fn a_gap_is_reported_on_restore() {
    let root = tempfile::tempdir().unwrap();
    let mut archive = Archive::open(root.path(), "store", 0, None).unwrap();
    archive.append(&[record(1)], 1).unwrap();
    archive.append(&[record(3)], 2).unwrap();
    let Err(error) = records_after(root.path(), "store", 0) else {
      panic!("a gap was not reported");
    };
    assert!(error.to_string().contains("gap"), "{error}");
    assert_eq!(records_after(root.path(), "store", 2).unwrap().len(), 1);
  }
}
