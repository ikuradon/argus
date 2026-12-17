//! Small durable file operations.

use std::{
  fs::{self, File, OpenOptions},
  io::{self, Write},
  path::Path,
};

/// Write `root/name` whole: a temporary file, synced, renamed over it, and the directory synced.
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
