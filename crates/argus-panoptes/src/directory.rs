use std::{
  io,
  path::{Path, PathBuf},
  sync::Arc,
};

use tantivy::directory::{
  Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle, WritePtr,
  error::{DeleteError, LockError, OpenDirectoryError, OpenReadError, OpenWriteError},
};

/// Tantivy synchronizes before replacing meta.json. Synchronize the rename as
/// well, including when a background merge writes it and retires old segments.
#[derive(Clone, Debug)]
pub(crate) struct WorkingDirectory {
  inner: MmapDirectory,
  path: PathBuf,
}

impl WorkingDirectory {
  pub fn open(path: &Path) -> Result<Self, OpenDirectoryError> {
    Ok(Self {
      inner: MmapDirectory::open(path)?,
      path: path.into(),
    })
  }
}

impl Directory for WorkingDirectory {
  fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
    self.inner.get_file_handle(path)
  }

  fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
    self.inner.exists(path)
  }

  fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
    self.inner.atomic_read(path)
  }

  fn delete(&self, path: &Path) -> Result<(), DeleteError> {
    self.inner.delete(path)
  }

  fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
    self.inner.open_write(path)
  }

  fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
    self.inner.atomic_write(path, data)?;
    // Also make registration of new components durable before Tantivy
    // creates them, so crash recovery can collect uncommitted files.
    if matches!(path.to_str(), Some("meta.json" | ".managed.json")) {
      crate::publication::sync_dir(&self.path)?;
    }
    Ok(())
  }

  fn sync_directory(&self) -> io::Result<()> {
    self.inner.sync_directory()
  }

  fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
    self.inner.acquire_lock(lock)
  }

  fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
    self.inner.watch(callback)
  }
}
