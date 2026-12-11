use super::*;
use std::{fs::File, io::Write, os::unix::fs::MetadataExt, path::Path};

use anyhow::{Context, ensure};
use argus_proto::SpoolPosition;
use sha2::{Digest, Sha256};

const PREFIX: &str = ":handoff:";
const MIN_RECORD_BYTES: u64 = 4096;
const REPLAY_BYTES: u64 = 2 * 1024 * 1024;
const REPLAY_EVENTS: usize = 128;

pub(super) fn identity(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> String {
  let mut hash = Sha256::new();
  for part in parts {
    let part = part.as_ref();
    hash.update((part.len() as u64).to_be_bytes());
    hash.update(part);
  }
  format!("{:x}", hash.finalize())
}

#[derive(Default)]
pub(super) struct Staging {
  used: u64,
}

pub(super) struct Queue {
  dir: PathBuf,
  key: SourceId,
  next: u64,
  used: u64,
}

fn seq(path: &Path) -> Option<u64> {
  path
    .file_name()?
    .to_str()?
    .strip_suffix(".json")?
    .parse()
    .ok()
}

fn entries(dir: &Path) -> Result<Vec<(u64, PathBuf, u64)>> {
  let mut entries = Vec::new();
  for entry in fs::read_dir(dir)? {
    let entry = entry?;
    let path = entry.path();
    ensure!(
      entry.file_type()?.is_file(),
      "invalid startup staging entry"
    );
    if let Some(number) = seq(&path) {
      entries.push((number, path, entry.metadata()?.len().max(MIN_RECORD_BYTES)));
    } else if entry.file_name().to_string_lossy().starts_with(".tmp") {
      fs::remove_file(path)?;
    } else {
      return Err(anyhow!("invalid startup staging filename"));
    }
  }
  entries.sort_unstable_by_key(|(number, ..)| *number);
  Ok(entries)
}

impl Staging {
  pub(super) fn initialize(root: &Path, active: &BTreeSet<String>) -> Result<Self> {
    let mut used: u64 = 0;
    for entry in fs::read_dir(root)? {
      let entry = entry?;
      ensure!(
        entry.file_type()?.is_dir(),
        "invalid startup staging directory"
      );
      let bytes = entries(&entry.path())?
        .iter()
        .map(|(_, _, bytes)| bytes)
        .sum::<u64>();
      used = used
        .checked_add(bytes)
        .context("startup staging size overflow")?;
      let name = entry.file_name();
      if bytes > 0 && !active.contains(name.to_string_lossy().as_ref()) {
        tracing::warn!(phase = "startup_staging_inactive", queue = %name.to_string_lossy(), bytes);
      }
    }
    Ok(Self { used })
  }

  pub(super) fn open(
    &mut self,
    root: &Path,
    route: &str,
    store: &str,
    positions: &BTreeMap<SourceId, SpoolPosition>,
  ) -> Result<Queue> {
    let name = identity([store, route]);
    let dir = root.join(&name);
    argus_artemis::spool::ensure_directory(root, &dir)?;
    let key = Sensitive::new(format!("{PREFIX}{name}"));
    let committed = positions
      .get(&key)
      .and_then(|position| seq(Path::new(&position.file)))
      .unwrap_or(0);
    let mut next = committed;
    let mut used = 0;
    for (number, path, bytes) in entries(&dir)? {
      next = next.max(number);
      if number <= committed {
        fs::remove_file(path)?;
        self.used -= bytes;
      } else {
        used += bytes;
      }
    }
    File::open(&dir)?.sync_all()?;
    Ok(Queue {
      dir,
      key,
      next,
      used,
    })
  }
}

impl Worker {
  pub(super) fn stage_event(&self, event: Event, received_at: u64) -> Result<()> {
    let event = SourcedEvent {
      version: Version,
      event,
      source_id: self.source.relay.id.clone(),
      received_at,
      acquisition_started_at: Some(received_at),
      via: Via::Live,
      exact_id: false,
    };
    let data = serde_json::to_vec(&event)?;
    let bytes = (data.len() as u64).max(MIN_RECORD_BYTES);
    let mut queue = self.source.staging.lock().unwrap();
    let queue = queue.as_mut().context("startup staging unavailable")?;
    let mut global = self.runtime.0.staging.lock().unwrap();
    let options = &self.runtime.0.options;
    if queue.used.saturating_add(bytes) > options.startup_source_bytes
      || global.used.saturating_add(bytes) > options.startup_total_bytes
    {
      self.staging_error("capacity");
      return Err(anyhow!("startup staging capacity exhausted"));
    }
    let next = queue
      .next
      .checked_add(1)
      .context("startup staging sequence overflow")?;
    let mut file = tempfile::NamedTempFile::new_in(&queue.dir)?;
    file.write_all(&data)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(queue.dir.join(format!("{next:020}.json")))?;
    File::open(&queue.dir)?.sync_all()?;
    queue.next = next;
    queue.used += bytes;
    global.used += bytes;
    Ok(())
  }

  pub(super) fn staging_error(&self, reason: &'static str) {
    if !self.runtime.startup_failed() {
      tracing::error!(
        phase = "startup_staging_blocked",
        source = self.name(),
        reason
      );
      self.runtime.0.startup_failed.store(true, Ordering::Release);
    }
  }

  /// A drain that failed blocks the startup, unless it ended because of a stop request: then it
  /// is only stopped. Every staged event not yet committed keeps its file and committed
  /// position, and the next start drains it.
  pub(super) fn drain_failed(&self) {
    if !self.source.relay.stopping() {
      self.staging_error("drain");
    }
  }

  pub(super) fn drain_staging(&self) -> Result<()> {
    let mut queue = self.source.staging.lock().unwrap();
    let Some(queue) = queue.as_mut() else {
      return Ok(());
    };
    let limit = self.runtime.0.staging_batch_events.min(REPLAY_EVENTS);
    let entries = entries(&queue.dir)?;
    let mut from = 0;
    while from < entries.len() {
      let mut through = from;
      let mut bytes = 0u64;
      let mut events = Vec::new();
      let mut retired = None;
      let mut position = None;
      for (_, path, size) in entries[from..].iter().take(limit) {
        if through > from && bytes.saturating_add(*size) > REPLAY_BYTES {
          break;
        }
        let file = File::open(path)?;
        let offset = file.metadata()?.len();
        let event: SourcedEvent = serde_json::from_reader(file)?;
        ensure!(
          event.source_id == self.source.relay.id && event.via == Via::Live,
          "invalid staged relay event"
        );
        let name = path.file_name().unwrap().to_str().unwrap();
        if self.source.relay.kinds.contains(&event.event.kind) {
          self.source.relay.admit_event()?;
          events.push(event);
        } else {
          let directory = match &retired {
            Some(directory) => directory,
            None => {
              let root = &self.runtime.0.root;
              let directory = root
                .join("startup-staging-retired")
                .join(queue.dir.file_name().unwrap());
              retired.insert(argus_artemis::spool::ensure_directory(root, &directory)?)
            }
          };
          preserve_excluded(path, &directory.join(name))?;
        }
        position = Some(SpoolPosition {
          file: name.to_owned(),
          offset,
          complete: true,
        });
        bytes += size;
        through += 1;
      }
      if let Some(directory) = retired {
        File::open(directory)?.sync_all()?;
      }
      let (reply, receive) = oneshot::channel();
      self.send(SourceMessage::StagedLive {
        events,
        key: queue.key.clone(),
        position: position.expect("nonempty staging batch"),
        reply,
      })?;
      receive.blocking_recv()?;
      for (_, path, _) in &entries[from..through] {
        fs::remove_file(path)?;
      }
      File::open(&queue.dir)?.sync_all()?;
      queue.used -= bytes;
      self.runtime.0.staging.lock().unwrap().used -= bytes;
      from = through;
    }
    Ok(())
  }
}

fn preserve_excluded(path: &Path, retired: &Path) -> Result<()> {
  match fs::hard_link(path, retired) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
      let original = path.metadata()?;
      let archived = retired.symlink_metadata()?;
      ensure!(
        archived.is_file() && (archived.dev(), archived.ino()) == (original.dev(), original.ino()),
        "conflicting retired staging record"
      );
      Ok(())
    }
    Err(error) => Err(error.into()),
  }
}
