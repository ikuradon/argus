//! `argus meta-migrate`: move a stopped store from metadata schema 1 to schema 2 (docs/history/schema2.md,
//! docs/operations.md).
//!
//! It takes the data directory lock, so no ingest runs meanwhile. The old file is opened read-only
//! and kept: it gets a second name (`meta-schema1-<unix>.redb`) and the new file then replaces
//! `meta.redb` by one rename, so at every moment `meta.redb` names a complete file of one schema.
//! The full metadata check (`meta-check`) then runs on the new file and records its result, so the
//! next start can take the fast clean open. The lock is held until that check and the final report
//! are done: no start can take the new file before its check.

use std::{
  fs,
  os::unix::fs::PermissionsExt,
  path::{Path, PathBuf},
  time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use argus_meta::MetaDb;

use crate::{
  meta_check::{self, Verdict, free_bytes, now_unix},
  publication::sync_dir,
};

/// What a run did.
#[derive(Debug, PartialEq)]
pub enum Migrated {
  /// The store was schema 1 and now is schema 2; the old file is kept at this path.
  Done { kept: PathBuf },
  /// The store already had schema 2. Nothing was changed.
  Current,
}

pub fn migrate_stopped_store(root: &Path) -> Result<Migrated> {
  let started = Instant::now();
  let meta = root.join("meta.redb");
  let lock = fs::OpenOptions::new()
    .read(true)
    .write(true)
    .truncate(false)
    .create(true)
    .open(root.join(".ingest.lock"))
    .context("open the data directory lock")?;
  lock
    .try_lock()
    .context("ingest is running: stop it before meta-migrate")?;
  let size = fs::metadata(&meta).context("meta.redb is missing")?.len();
  tracing::info!(phase = "meta_migrate_started", file_bytes = size);
  match MetaDb::schema_version(&meta) {
    Ok(Some(argus_meta::SCHEMA_VERSION)) => {
      tracing::info!(phase = "meta_migrate_finished", result = "current");
      tracing::info!("metadata already has the current schema");
      drop(lock);
      return Ok(Migrated::Current);
    }
    Ok(Some(argus_meta::legacy::SCHEMA_VERSION)) => (),
    Ok(version) => bail!("meta.redb has an unknown metadata schema {version:?}"),
    Err(argus_meta::Error::NeedsRepair) => bail!(
      "meta.redb was not closed cleanly: start and stop the previous release once, then migrate"
    ),
    Err(error) => return Err(error).context("read the metadata schema version"),
  }
  // The new file is at most about as large as the old one (it drops the stored kind 5 events).
  if free_bytes(root).is_some_and(|free| free < size) {
    bail!("not enough free disk space for the migrated metadata file ({size} bytes)");
  }
  let stage = tempfile::Builder::new()
    .prefix(".meta-migrate-")
    .tempdir_in(root)?;
  let staged = stage.path().join("meta.redb");
  let migration = argus_meta::migrate(&meta, &staged).context("migrate meta.redb")?;
  fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
  fs::File::open(&staged)?.sync_all()?;
  let kept = root.join(format!("meta-schema1-{}.redb", now_unix()));
  fs::hard_link(&meta, &kept).context("keep the schema 1 file")?;
  sync_dir(root)?;
  fs::rename(&staged, &meta).context("move the migrated file into place")?;
  sync_dir(root)?;
  drop(stage);
  let counts = &migration.counts;
  tracing::info!(
    phase = "meta_migrate_finished",
    result = "migrated",
    duration_ms = started.elapsed().as_millis() as u64,
    deletions = migration.deletions,
    id_tombstones = counts.id_tombstones,
    address_tombstones = counts.address_tombstones,
    kind5_rows = counts.kind5,
    kind5_receipts_moved = migration.kind5_receipts_moved,
    histories_done = counts.histories_done,
    file_bytes = fs::metadata(&meta)?.len()
  );
  crate::gate("meta_migrate_swapped");
  // Still under the lock taken above: the check is of the file this run put in place.
  let verdict = meta_check::check_held_store(root);
  ensure!(
    verdict == Verdict::Success,
    "meta.redb was migrated, but meta-check of it did not succeed ({verdict:?}); run \
     `argus meta-check` before starting ingest (the schema 1 file is kept)"
  );
  tracing::info!(kept = %kept.display(), "metadata migrated; the old file is kept");
  drop(lock);
  Ok(Migrated::Done { kept })
}
