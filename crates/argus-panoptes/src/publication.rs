use std::{
  collections::HashSet,
  fs::{self, File, OpenOptions},
  io::{self, Write},
  os::unix::{fs::PermissionsExt, net::UnixDatagram},
  path::Path,
  time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use argus_index::{CommitPayload, ReadOnly, required_files};
use tantivy::{
  Index, IndexReader,
  directory::{Directory, META_LOCK, MmapDirectory},
};

pub fn current(root: &Path) -> Result<Option<u64>> {
  match fs::read_to_string(root.join("CURRENT")) {
    Ok(contents) => Ok(Some(contents.trim().parse().context("invalid CURRENT")?)),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

pub(crate) fn publish(
  reader: &IndexReader,
  working: &Path,
  root: &Path,
  payload: &CommitPayload,
  signal: &Path,
) -> Result<()> {
  let previous = current(root)?;
  ensure!(
    previous.is_none_or(|g| g <= payload.batch),
    "working index is older than CURRENT"
  );
  let generation = payload.batch.to_string();
  let destination = root.join(&generation);
  let mut pinned_commit = None;
  if destination.exists() {
    verify(&destination, payload)?;
  } else {
    let mut retry_error = None;
    // Background merges may rewrite meta.json between reload and hard-link.
    'retry: for _ in 0..50 {
      reader.reload()?;
      let pinned = reader.searcher();
      let stage = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(root)
        .context("create snapshot staging directory")?;
      let staged_path = stage.path();
      // Searcher keeps mmaps open, but the writer GC uses the file
      // inventory of tracked SegmentMeta objects. Pin both.
      let lock = pinned.index().directory().acquire_lock(&META_LOCK)?;
      let tracked = pinned.index().load_metas()?;
      if let Err(error) = fs::hard_link(working.join("meta.json"), staged_path.join("meta.json"))
        .context("link working meta.json into snapshot staging directory")
      {
        retry_error = Some(retry_link(error)?);
        continue;
      }
      let staged = open(staged_path)?;
      let meta = staged.load_metas()?;
      let expected: HashSet<_> = meta
        .segments
        .iter()
        .map(|s| (s.id(), s.delete_opstamp()))
        .collect();
      let actual: HashSet<_> = pinned
        .segment_readers()
        .iter()
        .map(|s| (s.segment_id(), s.delete_opstamp()))
        .collect();
      let protected: HashSet<_> = tracked
        .segments
        .iter()
        .map(|s| (s.id(), s.delete_opstamp()))
        .collect();
      drop(lock);
      if expected != actual || expected != protected {
        continue;
      }
      ensure!(
        &CommitPayload::read(&staged)? == payload,
        "snapshot payload changed"
      );
      let mut components = required_files(&meta).peekable();
      let first_component = components.peek().cloned();
      for file in components {
        let to = staged_path.join(&file);
        if let Err(error) = fs::hard_link(working.join(file), &to)
          .context("link working segment into snapshot staging directory")
        {
          retry_error = Some(retry_link(error)?);
          continue 'retry;
        }
        File::open(to)?.sync_all()?;
      }
      set_meta_permissions(staged_path, first_component.as_deref())?;
      fs::set_permissions(staged_path, fs::metadata(root)?.permissions())?;
      sync_dir(staged_path)?;
      fs::rename(staged_path, &destination).context("rename staged snapshot generation")?;
      drop(tracked);
      pinned_commit = Some(pinned);
      break;
    }
    if pinned_commit.is_none() {
      if let Some(error) = retry_error {
        return Err(error).context("snapshot link retries exhausted");
      }
      bail!("could not pin the committed snapshot");
    }
  }
  if previous != Some(payload.batch) {
    sync_dir(root)?;
    if let Some(old) = previous {
      // Give readers the full grace period from retirement, even if
      // this generation was current for a long time.
      let old = File::open(root.join(old.to_string())).context("open previous snapshot")?;
      old.set_modified(SystemTime::now())?;
      old.sync_all()?;
    }
    crate::checkpoint("before_current");
    atomic_write(root, "CURRENT", format!("{generation}\n").as_bytes())?;
    crate::checkpoint("after_current");
    // A missed datagram is repaired by the receiver polling CURRENT.
    if UnixDatagram::unbound()
      .and_then(|socket| {
        socket.set_nonblocking(true)?;
        socket.send_to(generation.as_bytes(), signal)
      })
      .is_err()
    {
      tracing::debug!("snapshot notification unavailable");
    }
  }
  drop(pinned_commit);
  Ok(())
}

fn open(path: &Path) -> Result<Index> {
  Ok(Index::open(ReadOnly::new(MmapDirectory::open(path)?))?)
}

fn verify(path: &Path, payload: &CommitPayload) -> Result<()> {
  let index = open(path)?;
  ensure!(
    &CommitPayload::read(&index)? == payload,
    "published snapshot payload mismatch"
  );
  let meta = index.load_metas()?;
  let mut files = required_files(&meta).peekable();
  let first = files.peek().cloned();
  for file in files {
    ensure!(path.join(file).is_file(), "missing snapshot component");
  }
  set_meta_permissions(path, first.as_deref())?;
  Ok(())
}

fn retry_link(error: anyhow::Error) -> Result<anyhow::Error> {
  match error.downcast_ref::<io::Error>().map(io::Error::kind) {
    Some(io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists) => Ok(error),
    _ => Err(error),
  }
}

fn set_meta_permissions(root: &Path, first_component: Option<&Path>) -> Result<()> {
  let mode = first_component
    .map(|file| fs::metadata(root.join(file)).map(|m| m.permissions().mode() & 0o777))
    .transpose()?
    .unwrap_or(0o644);
  let meta =
    File::open(root.join("meta.json")).context("open snapshot metadata for synchronization")?;
  if meta.metadata()?.permissions().mode() & 0o777 != mode {
    meta
      .set_permissions(fs::Permissions::from_mode(mode))
      .context("set snapshot metadata read permissions")?;
  }
  meta.sync_all().context("sync snapshot meta.json")?;
  Ok(())
}

pub(crate) fn collect(root: &Path, retention: Duration, stop: &dyn Fn() -> bool) -> Result<()> {
  let active = current(root)?;
  let mut changed = false;
  for entry in fs::read_dir(root)? {
    if stop() {
      break;
    }
    let entry = entry?;
    if !entry.file_type()?.is_dir() {
      continue;
    }
    let name = entry.file_name();
    let generation = name.to_str().and_then(|s| s.parse::<u64>().ok());
    if name == ".staging"
      || name.as_encoded_bytes().starts_with(b".staging-")
      || generation.is_some_and(|g| active.is_some_and(|active| g < active))
        && entry.metadata()?.modified()?.elapsed().unwrap_or_default() >= retention
    {
      remove_dir(&entry.path())?;
      changed = true;
    }
  }
  if changed {
    sync_dir(root)?;
  }
  Ok(())
}

pub(crate) fn atomic_write(root: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
  let path = root.join(format!(".{name}.tmp"));
  let mut file = OpenOptions::new()
    .create(true)
    .truncate(true)
    .write(true)
    .open(&path)?;
  file.write_all(bytes)?;
  file.sync_all()?;
  fs::rename(path, root.join(name))?;
  sync_dir(root)
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
  File::open(path)?.sync_all()
}

fn remove_dir(path: &Path) -> io::Result<()> {
  match fs::remove_dir_all(path) {
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
    result => result,
  }
}
