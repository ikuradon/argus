//! `state.json` in the scorer's own volume: the new lane's cursor and the spool counter.

use std::{
  fs::{self, File},
  io::{self, Write},
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
  /// The store the cursor belongs to (`CommitPayload::store_id`, from the mirror state).
  pub store_id: Option<String>,
  /// The new lane has scored every post with `origin_seq <= cursor`.
  pub cursor: u64,
  /// The counter of the last spool file.
  pub spool_counter: u64,
}

pub struct StateFile {
  path: PathBuf,
}

impl StateFile {
  pub fn new(directory: &Path) -> Self {
    Self {
      path: directory.join("state.json"),
    }
  }

  /// The saved state; the default when there is none. An unreadable file is an error, not a reset.
  pub fn load(&self) -> io::Result<State> {
    match fs::read(&self.path) {
      Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
      Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::default()),
      Err(error) => Err(error),
    }
  }

  /// Atomic: a `.tmp` beside it, fsynced, renamed, the directory fsynced.
  pub fn save(&self, state: &State) -> io::Result<()> {
    let tmp = self.path.with_extension("json.tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(state).map_err(io::Error::other)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &self.path)?;
    if let Some(parent) = self.path.parent() {
      File::open(parent)?.sync_all()?;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn state_round_trips_and_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let file = StateFile::new(dir.path());
    assert_eq!(file.load().unwrap(), State::default());
    let state = State {
      store_id: Some("s".into()),
      cursor: 42,
      spool_counter: 7,
    };
    file.save(&state).unwrap();
    assert_eq!(file.load().unwrap(), state);
    fs::write(dir.path().join("state.json"), b"{").unwrap();
    assert!(file.load().is_err());
  }
}
