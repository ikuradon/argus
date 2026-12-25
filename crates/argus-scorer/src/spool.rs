//! The score spool writer (design §5.3): `<20-digit counter>.jsonl`, written as `.tmp`, fsynced,
//! then renamed; rolled every `roll_records` records or `roll_millis`.
//!
//! Ingest reads the files in name order and, after it consumed a file whole, never reads a name at
//! or below it again. So a name must never go back: the counter is `max(last + 1, the highest
//! name present + 1, now in microseconds)`. The last counter is kept in `state.json`, and the clock
//! covers a lost scorer volume.

use std::{
  fs::{self, File, OpenOptions},
  io::{self, BufWriter, Write},
  path::{Path, PathBuf},
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argus_proto::ScoreRecord;

const TMP: &str = ".tmp";

pub struct SpoolWriter {
  directory: PathBuf,
  last: u64,
  open: Option<Open>,
  roll_records: usize,
  roll_after: Duration,
}

struct Open {
  counter: u64,
  file: BufWriter<File>,
  records: usize,
  since: Instant,
}

fn name(counter: u64) -> String {
  format!("{counter:020}.jsonl")
}

fn counter_of(name: &str) -> Option<u64> {
  let stem = name.strip_suffix(".jsonl")?;
  (stem.len() == 20 && stem.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| stem.parse().ok())
    .flatten()
}

fn now_micros() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_micros() as u64)
}

impl SpoolWriter {
  /// Opens the directory ingest created (the caller waits for it), deleting a `.tmp` left by a
  /// crash. `last` is the counter of `state.json`.
  pub fn open(
    directory: &Path,
    last: u64,
    roll_records: usize,
    roll_after: Duration,
  ) -> io::Result<Self> {
    let mut highest = last;
    for entry in fs::read_dir(directory)? {
      let name = entry?.file_name().into_string().unwrap_or_default();
      if name.ends_with(TMP) && counter_of(name.trim_end_matches(TMP)).is_some() {
        fs::remove_file(directory.join(&name))?;
      } else if let Some(counter) = counter_of(&name) {
        highest = highest.max(counter);
      }
    }
    Ok(Self {
      directory: directory.to_owned(),
      last: highest,
      open: None,
      roll_records,
      roll_after,
    })
  }

  /// The counter of the last published (or opened) file.
  pub fn last(&self) -> u64 {
    self.last
  }

  /// Append one record (opens a file when none is open).
  pub fn write(&mut self, record: &ScoreRecord) -> io::Result<()> {
    if self.open.is_none() {
      let counter = (self.last + 1).max(now_micros());
      let path = self.directory.join(format!("{}{TMP}", name(counter)));
      let file = OpenOptions::new().write(true).create_new(true).open(path)?;
      self.last = counter;
      self.open = Some(Open {
        counter,
        file: BufWriter::new(file),
        records: 0,
        since: Instant::now(),
      });
    }
    let open = self.open.as_mut().expect("opened above");
    let mut line = record.to_line();
    line.push(b'\n');
    open.file.write_all(&line)?;
    open.records += 1;
    if open.records >= self.roll_records {
      self.publish()?;
    }
    Ok(())
  }

  /// Publish the open file when it is old enough.
  pub fn tick(&mut self) -> io::Result<bool> {
    if self
      .open
      .as_ref()
      .is_some_and(|open| open.since.elapsed() >= self.roll_after)
    {
      self.publish()?;
      return Ok(true);
    }
    Ok(false)
  }

  /// fsync, rename to `.jsonl`, fsync the directory. Nothing open: nothing to do.
  pub fn publish(&mut self) -> io::Result<()> {
    let Some(open) = self.open.take() else {
      return Ok(());
    };
    let file = open.file.into_inner().map_err(|error| error.into_error())?;
    file.sync_all()?;
    drop(file);
    let published = name(open.counter);
    fs::rename(
      self.directory.join(format!("{published}{TMP}")),
      self.directory.join(&published),
    )?;
    File::open(&self.directory)?.sync_all()?;
    Ok(())
  }

  /// Unconsumed bytes: every published file (ingest deletes a file once consumed whole) and the
  /// open one.
  pub fn pending_bytes(&self) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(&self.directory)? {
      let entry = entry?;
      let name = entry.file_name().into_string().unwrap_or_default();
      if counter_of(&name).is_some() || name.ends_with(TMP) {
        bytes += entry.metadata()?.len();
      }
    }
    Ok(bytes)
  }
}

#[cfg(test)]
mod tests {
  use argus_nostr::EventId;
  use argus_proto::MlScore;

  use super::*;

  fn record(n: u8) -> ScoreRecord {
    ScoreRecord {
      id: EventId::from_bytes([n; 32]),
      ml: Some(MlScore {
        v: "laya-test".into(),
        spam: n,
        nsfw: 0,
      }),
      emb: None,
    }
  }

  #[test]
  fn files_roll_by_count_and_names_never_go_back() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(format!("{}{TMP}", name(5))), b"partial").unwrap();
    let far = u64::MAX / 10;
    fs::write(dir.path().join(name(far)), b"").unwrap();
    let mut writer = SpoolWriter::open(dir.path(), 3, 2, Duration::from_secs(60)).unwrap();
    assert!(!dir.path().join(format!("{}{TMP}", name(5))).exists());
    for n in 0..5 {
      writer.write(&record(n)).unwrap();
    }
    writer.publish().unwrap();
    let mut names: Vec<_> = fs::read_dir(dir.path())
      .unwrap()
      .map(|entry| entry.unwrap().file_name().into_string().unwrap())
      .collect();
    names.sort();
    assert_eq!(names.len(), 4, "{names:?}");
    assert_eq!(names[0], name(far));
    let lines: Vec<String> = names[1..]
      .iter()
      .flat_map(|name| {
        fs::read_to_string(dir.path().join(name))
          .unwrap()
          .lines()
          .map(str::to_owned)
          .collect::<Vec<_>>()
      })
      .collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(ScoreRecord::parse(lines[4].as_bytes()).unwrap(), record(4));
    assert_eq!(writer.last(), far + 3);
    // A later writer whose state was lost still goes above the clock.
    let again = SpoolWriter::open(dir.path(), 0, 2, Duration::from_secs(60)).unwrap();
    assert_eq!(again.last(), far + 3);
  }

  #[test]
  fn an_old_open_file_is_published_by_tick() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = SpoolWriter::open(dir.path(), 0, 1000, Duration::ZERO).unwrap();
    assert!(!writer.tick().unwrap(), "nothing open");
    writer.write(&record(1)).unwrap();
    assert!(writer.tick().unwrap());
    let published = name(writer.last());
    assert!(dir.path().join(&published).exists());
    assert!(writer.pending_bytes().unwrap() > 0);
    assert!(writer.last() >= now_micros() - 60_000_000);
  }
}
