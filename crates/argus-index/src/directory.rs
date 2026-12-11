use std::{fmt::Debug, io, path::Path, sync::Arc};
use tantivy::directory::{
  Directory, DirectoryLock, FileHandle, Lock, META_LOCK, WatchCallback, WatchHandle, WritePtr,
  error::{DeleteError, LockError, OpenReadError, OpenWriteError},
};

/// The caller must ensure file lifetimes independently of Tantivy's meta lock.
#[derive(Clone, Debug)]
pub struct ReadOnly<D>(D);

impl<D> ReadOnly<D> {
  pub fn new(directory: D) -> Self {
    Self(directory)
  }
}

fn denied() -> io::Error {
  io::Error::new(io::ErrorKind::PermissionDenied, "read-only index")
}

impl<D: Directory + Clone> Directory for ReadOnly<D> {
  fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
    self.0.get_file_handle(path)
  }

  fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
    self.0.exists(path)
  }

  fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
    self.0.atomic_read(path)
  }

  fn delete(&self, path: &Path) -> Result<(), DeleteError> {
    Err(DeleteError::IoError {
      filepath: path.into(),
      io_error: Arc::new(denied()),
    })
  }

  fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
    Err(OpenWriteError::wrap_io_error(denied(), path.into()))
  }

  fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
    Err(denied())
  }

  fn sync_directory(&self) -> io::Result<()> {
    Err(denied())
  }

  fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
    if lock.filepath == META_LOCK.filepath {
      Ok(DirectoryLock::from(Box::new(())))
    } else {
      Err(LockError::IoError(Arc::new(denied())))
    }
  }

  fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
    Ok(WatchHandle::empty())
  }
}
