//! The score spool: what `argus scorer` writes for ingest to journal (design §5.3).
//!
//! Files `<name>.jsonl` (letters, digits, `-` and `_`; the scorer names them by a 20-digit counter),
//! one [`ScoreRecord`] per line, published by a rename, so a file ingest sees is complete. They are
//! read in name order. The position is committed in events.redb with the annotations
//! (`CommitPayload::score_spool`); a file is deleted only after the commit that consumed it whole.
//! A line that does not parse, or is longer than [`MAX_SCORE_LINE_BYTES`], is counted and skipped.

use std::{
  fs::{self, File},
  io::{self, BufRead, BufReader, Seek, SeekFrom},
  path::{Path, PathBuf},
};

use argus_proto::{
  ScoreRecord, SpoolPosition,
  score::{MAX_SCORE_LINE_BYTES, ScoreParseError},
};

pub struct ScoreSpool {
  pub directory: PathBuf,
}

pub struct ScoreChunk {
  pub position: SpoolPosition,
  pub records: Vec<ScoreRecord>,
  pub rejected: usize,
}

fn published(name: &str) -> bool {
  name.strip_suffix(".jsonl").is_some_and(|stem| {
    !stem.is_empty()
      && stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
  })
}

/// One line of at most `limit` bytes without its newline: `Ok(None)` at the end, `Err(())` inside
/// for a longer line (read to its end and dropped).
fn line(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<Result<Vec<u8>, ()>>> {
  let mut out = Vec::new();
  let mut long = false;
  let mut any = false;
  loop {
    let buffer = reader.fill_buf()?;
    if buffer.is_empty() {
      return Ok(any.then_some(if long { Err(()) } else { Ok(out) }));
    }
    any = true;
    let (take, done) = match buffer.iter().position(|&b| b == b'\n') {
      Some(at) => (at, true),
      None => (buffer.len(), false),
    };
    if !long {
      if out.len() + take > limit {
        long = true;
        out = Vec::new();
      } else {
        out.extend_from_slice(&buffer[..take]);
      }
    }
    reader.consume(take + usize::from(done));
    if done {
      return Ok(Some(if long { Err(()) } else { Ok(out) }));
    }
  }
}

impl ScoreSpool {
  /// The published files, in name order, with their sizes.
  fn files(&self) -> io::Result<Vec<(String, u64)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(&self.directory)? {
      let entry = entry?;
      if let Ok(name) = entry.file_name().into_string()
        && published(&name)
      {
        let meta = entry.metadata()?;
        if meta.is_file() {
          files.push((name, meta.len()));
        }
      }
    }
    files.sort_unstable();
    Ok(files)
  }

  /// Bytes not consumed yet: every published file, less what `position` has read of its file.
  pub fn pending_bytes(&self, position: Option<&SpoolPosition>) -> io::Result<u64> {
    let mut bytes = 0u64;
    for (name, len) in self.files()? {
      let read = position
        .filter(|position| position.file == name)
        .map_or(0, |position| {
          if position.complete {
            len
          } else {
            position.offset.min(len)
          }
        });
      bytes += len - read;
    }
    Ok(bytes)
  }

  /// Up to `limit` records after `resume`. The caller commits the position with them, then calls
  /// [`ScoreSpool::acknowledge`].
  pub fn read(
    &self,
    resume: Option<&SpoolPosition>,
    limit: usize,
  ) -> io::Result<Option<ScoreChunk>> {
    let (file, offset) = if let Some(position) = resume.filter(|p| !p.complete) {
      if !published(&position.file) {
        return Err(io::Error::other("invalid committed score spool filename"));
      }
      (position.file.clone(), position.offset)
    } else {
      // The committed file may still be there (a stop between commit and delete): skip it. Any
      // other file is read, also one named below it (a scorer whose counter went back): applying
      // a record twice changes nothing.
      let done = resume.filter(|p| p.complete).map(|p| p.file.as_str());
      match self
        .files()?
        .into_iter()
        .find(|(name, _)| done.is_none_or(|done| name.as_str() != done))
      {
        Some((name, _)) => (name, 0),
        None => return Ok(None),
      }
    };
    let path = self.directory.join(&file);
    if !fs::symlink_metadata(&path)?.is_file() {
      return Err(io::Error::other("score spool entry is not a regular file"));
    }
    let input = File::open(&path)?;
    let length = input.metadata()?.len();
    if offset == 0 {
      // The scorer may be between its rename and its directory sync.
      input.sync_all()?;
      File::open(&self.directory)?.sync_all()?;
    }
    if offset > length {
      return Err(io::Error::other("committed score spool file was truncated"));
    }
    let mut reader = BufReader::new(input);
    reader.seek(SeekFrom::Start(offset))?;
    let mut records = Vec::new();
    let mut rejected = 0;
    while records.len() + rejected < limit {
      match line(&mut reader, MAX_SCORE_LINE_BYTES)? {
        None => break,
        Some(Ok(bytes)) if bytes.iter().all(u8::is_ascii_whitespace) => (),
        Some(Ok(bytes)) => match ScoreRecord::parse(&bytes) {
          Ok(record) => records.push(record),
          Err(ScoreParseError::Json | ScoreParseError::Invalid(_)) => rejected += 1,
        },
        Some(Err(())) => rejected += 1,
      }
    }
    let offset = reader.stream_position()?;
    Ok(Some(ScoreChunk {
      position: SpoolPosition {
        file,
        offset,
        complete: offset == length,
      },
      records,
      rejected,
    }))
  }

  /// Delete the file of a committed position once it is consumed whole.
  pub fn acknowledge(&self, position: &SpoolPosition) -> io::Result<()> {
    if position.complete {
      if !published(&position.file) {
        return Err(io::Error::other("invalid committed score spool filename"));
      }
      match fs::remove_file(self.directory.join(&position.file)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
      }
      File::open(&self.directory)?.sync_all()?;
    }
    Ok(())
  }

  pub fn new(directory: &Path) -> Self {
    Self {
      directory: directory.to_owned(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_nostr::EventId;
  use argus_proto::MlScore;

  fn record(n: u8) -> ScoreRecord {
    ScoreRecord {
      id: EventId::from_bytes([n; 32]),
      ml: Some(MlScore {
        v: "laya-t".into(),
        spam: n,
        nsfw: 0,
      }),
      emb: None,
    }
  }

  fn write(dir: &Path, name: &str, lines: &[Vec<u8>]) {
    let mut bytes = Vec::new();
    for line in lines {
      bytes.extend_from_slice(line);
      bytes.push(b'\n');
    }
    fs::write(dir.join(name), bytes).unwrap();
  }

  #[test]
  fn reads_in_name_order_resumes_and_skips_bad_lines() {
    let dir = tempfile::tempdir().unwrap();
    let spool = ScoreSpool::new(dir.path());
    write(
      dir.path(),
      "00000000000000000002.jsonl",
      &[record(3).to_line()],
    );
    write(
      dir.path(),
      "00000000000000000001.jsonl",
      &[
        record(1).to_line(),
        b"not json".to_vec(),
        vec![b'x'; MAX_SCORE_LINE_BYTES + 1],
        b"   ".to_vec(),
        record(2).to_line(),
      ],
    );
    fs::write(dir.path().join("00000000000000000003.jsonl.tmp"), b"{}\n").unwrap();
    let total = spool.pending_bytes(None).unwrap();
    assert!(total > 0);
    let first = spool.read(None, 2).unwrap().unwrap();
    assert_eq!(first.records, vec![record(1)]);
    assert_eq!(first.rejected, 1);
    assert!(!first.position.complete);
    assert!(spool.pending_bytes(Some(&first.position)).unwrap() < total);
    let second = spool.read(Some(&first.position), 10).unwrap().unwrap();
    assert_eq!(second.records, vec![record(2)]);
    assert_eq!(second.rejected, 1);
    assert!(second.position.complete);
    assert_eq!(second.position.file, "00000000000000000001.jsonl");
    // Committed whole but not deleted yet: the next read takes the next file.
    let third = spool.read(Some(&second.position), 10).unwrap().unwrap();
    assert_eq!(third.position.file, "00000000000000000002.jsonl");
    assert_eq!(third.records, vec![record(3)]);
    spool.acknowledge(&second.position).unwrap();
    spool.acknowledge(&third.position).unwrap();
    assert!(spool.read(Some(&third.position), 10).unwrap().is_none());
    assert_eq!(spool.pending_bytes(Some(&third.position)).unwrap(), 0);
  }

  #[test]
  fn a_file_named_below_the_committed_one_is_still_read() {
    let dir = tempfile::tempdir().unwrap();
    let spool = ScoreSpool::new(dir.path());
    write(
      dir.path(),
      "00000000000000000005.jsonl",
      &[record(5).to_line()],
    );
    write(
      dir.path(),
      "00000000000000000004.jsonl",
      &[record(4).to_line()],
    );
    let done = SpoolPosition {
      file: "00000000000000000005.jsonl".into(),
      offset: 0,
      complete: true,
    };
    let chunk = spool.read(Some(&done), 10).unwrap().unwrap();
    assert_eq!(chunk.position.file, "00000000000000000004.jsonl");
    assert_eq!(chunk.records, vec![record(4)]);
  }

  #[test]
  fn a_last_line_without_newline_counts() {
    let dir = tempfile::tempdir().unwrap();
    let spool = ScoreSpool::new(dir.path());
    fs::write(dir.path().join("a.jsonl"), record(9).to_line()).unwrap();
    let chunk = spool.read(None, 10).unwrap().unwrap();
    assert_eq!(chunk.records, vec![record(9)]);
    assert!(chunk.position.complete);
  }
}
