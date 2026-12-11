use std::{
  fs::{self, File},
  io::{self, BufReader, Seek, SeekFrom},
  path::{Component, Path, PathBuf},
};

use argus_proto::{SourceId, SourcedEvent, SpoolPosition, SpoolReadError, Via};

pub struct Spool {
  pub id: SourceId,
  pub directory: PathBuf,
}

pub struct SpoolBatch {
  pub position: SpoolPosition,
  pub events: Vec<SourcedEvent>,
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

impl Spool {
  pub fn pending(&self) -> io::Result<usize> {
    Ok(self.files()?.len())
  }

  fn files(&self) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(&self.directory)? {
      let entry = entry?;
      if let Ok(name) = entry.file_name().into_string()
        && published(&name)
        && entry.file_type()?.is_file()
      {
        files.push(name);
      }
    }
    files.sort_unstable();
    Ok(files)
  }

  /// The caller must advance the position only after its batch commits.
  pub fn read(
    &self,
    resume: Option<&SpoolPosition>,
    limit: usize,
    max_bytes: usize,
  ) -> io::Result<Option<SpoolBatch>> {
    let (file, offset) = if let Some(position) = resume.filter(|p| !p.complete) {
      if !published(&position.file) {
        return Err(io::Error::other("invalid committed spool filename"));
      }
      (position.file.clone(), position.offset)
    } else if let Some(name) = self.files()?.into_iter().next() {
      (name, 0)
    } else {
      return Ok(None);
    };

    let path = self.directory.join(&file);
    if !fs::symlink_metadata(&path)?.is_file() {
      return Err(io::Error::other("spool entry is not a regular file"));
    }
    let input = File::open(path)?;
    let length = input.metadata()?.len();
    if offset == 0 {
      // The producer may be between rename and directory sync.
      input.sync_all()?;
      sync(&self.directory)?;
    }
    if offset > length {
      return Err(io::Error::other("committed spool file was truncated"));
    }
    let mut reader = BufReader::new(input);
    reader.seek(SeekFrom::Start(offset))?;
    let mut events = Vec::new();
    let mut rejected = 0;
    for _ in 0..limit {
      match SourcedEvent::read_spool_record(&mut reader, max_bytes) {
        Ok(Some(mut event)) => {
          if event.via != Via::RelayBackfill {
            event.via = Via::Spool;
          }
          // A spooled copy is never an exact-ID reply this process received: it cannot make
          // the judge record `Invalid` for any source.
          event.exact_id = false;
          events.push(event);
        }
        Ok(None) => break,
        Err(SpoolReadError::Json(_)) => rejected += 1,
        Err(SpoolReadError::Read) => return Err(io::Error::other("cannot read spool")),
      }
    }
    let offset = reader.stream_position()?;
    Ok(Some(SpoolBatch {
      position: SpoolPosition {
        file,
        offset,
        complete: offset == length,
      },
      events,
      rejected,
    }))
  }

  /// Delete only the exact completed file from the committed payload.
  pub fn acknowledge(&self, position: &SpoolPosition) -> io::Result<()> {
    if position.complete {
      if !published(&position.file) {
        return Err(io::Error::other("invalid committed spool filename"));
      }
      match fs::remove_file(self.directory.join(&position.file)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
      }
      sync(&self.directory)?;
    }
    Ok(())
  }
}

/// Use data_dir as the durable anchor. An existing child may have been
/// created by a producer which has not yet synchronized its parent.
pub fn ensure_directory(data_dir: &Path, directory: &Path) -> io::Result<PathBuf> {
  let data_dir =
    resolve_directory(data_dir).map_err(|error| directory_error("resolve", data_dir, error))?;
  let directory =
    resolve_directory(directory).map_err(|error| directory_error("resolve", directory, error))?;
  if !directory.starts_with(&data_dir) {
    return Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      format!(
        "spool directory {} is outside data directory {}",
        directory.display(),
        data_dir.display(),
      ),
    ));
  }
  fs::create_dir_all(&directory).map_err(|error| directory_error("create", &directory, error))?;
  for parent in directory
    .ancestors()
    .skip(1)
    .take_while(|parent| parent.starts_with(&data_dir))
  {
    sync(parent)?;
  }
  Ok(directory)
}

/// Resolve the existing prefix before allowing mkdir, including symlinks
/// which point outside data_dir. A dangling symlink is an error.
fn resolve_directory(path: &Path) -> io::Result<PathBuf> {
  let mut prefix = path;
  let mut missing = Vec::new();
  let mut resolved = loop {
    let entry = if prefix.as_os_str().is_empty() {
      Path::new(".")
    } else {
      prefix
    };
    match fs::symlink_metadata(entry) {
      Ok(_) => break entry.canonicalize()?,
      Err(error) if error.kind() == io::ErrorKind::NotFound => {
        let Some(parent) = prefix.parent() else {
          return Err(error);
        };
        missing.push(prefix.components().next_back().unwrap());
        prefix = parent;
      }
      Err(error) => return Err(error),
    }
  };
  let mut normalized = false;
  for component in missing.into_iter().rev() {
    match component {
      Component::ParentDir => {
        resolved.pop();
        normalized = true;
      }
      Component::Normal(name) => resolved.push(name),
      _ => unreachable!("a missing suffix has no root or prefix"),
    }
  }
  if normalized {
    // Collapsing a missing path before ".." may expose an existing symlink.
    resolve_directory(&resolved)
  } else {
    Ok(resolved)
  }
}

fn sync(directory: &Path) -> io::Result<()> {
  File::open(directory)
    .and_then(|file| file.sync_all())
    .map_err(|error| directory_error("sync", directory, error))
}

fn directory_error(operation: &str, directory: &Path, error: io::Error) -> io::Error {
  io::Error::new(
    error.kind(),
    format!(
      "cannot {operation} directory {}: {error}",
      directory.display()
    ),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
  use argus_proto::Version;

  #[test]
  // A spool record that says it is an exact-ID reply is read as one that is not, whatever
  // its lane, so no spool file can make the judge record `Invalid` for a source.
  fn a_spooled_record_is_never_an_exact_id_reply() {
    let directory = std::env::temp_dir().join(format!("argus-spool-exact-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let mut lines = String::new();
    for via in [Via::RelayBackfill, Via::Live] {
      let record = SourcedEvent {
        version: Version,
        event: Event {
          id: EventId::from_bytes([1; 32]),
          pubkey: Pubkey::from_bytes([2; 32]),
          created_at: 42,
          kind: 1,
          tags: vec![],
          content: Sensitive::new(String::new()),
          sig: Signature::from_bytes([3; 64]),
        },
        source_id: SourceId::new("relay".into()),
        received_at: 50,
        acquisition_started_at: None,
        via,
        exact_id: true,
      };
      lines.push_str(&serde_json::to_string(&record).unwrap());
      lines.push('\n');
    }
    fs::write(directory.join("a.jsonl"), lines).unwrap();
    let spool = Spool {
      id: SourceId::new("local-spool".into()),
      directory: directory.clone(),
    };
    let batch = spool.read(None, 10, 1 << 20).unwrap().unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert_eq!(batch.events.len(), 2);
    assert!(batch.events.iter().all(|event| !event.exact_id));
    assert_eq!(batch.events[0].via, Via::RelayBackfill);
    assert_eq!(batch.events[1].via, Via::Spool);
  }
}
