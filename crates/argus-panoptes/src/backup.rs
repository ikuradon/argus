//! Restore of the metadata from an export (`export.rs` writes them).

use std::{
  fs::{self, File},
  io::{self, BufRead, BufReader, Read, Seek},
  os::unix::fs::PermissionsExt,
  path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use argus_meta::{Error, MetaDb};
use argus_rules::MetaOp;
use sha2::{Digest, Sha256};

use crate::{
  export::{self, EXPORT_VERSION, Manifest, RowCounts},
  files::sync_dir,
};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The lines of an export, and the manifest of a compressed one. A compressed export is read only
/// after its size and digest matched the manifest. A file named like one is checked as one whatever
/// its first bytes are, so a damaged one is refused for what is wrong with it.
fn open_export(path: &Path) -> Result<(Box<dyn BufRead>, Option<Manifest>)> {
  let mut file = File::open(path).context("cannot open metadata export")?;
  let mut magic = Vec::new();
  (&mut file).take(4).read_to_end(&mut magic)?;
  file.rewind()?;
  let manifest = export::manifest_path(path);
  if manifest.is_none() && magic != ZSTD_MAGIC {
    return Ok((Box::new(BufReader::new(file)), None));
  }
  let manifest = manifest
    .context("compressed metadata export has no manifest: its name does not end in .jsonl.zst")?;
  let manifest = match fs::read(manifest) {
    Err(error) if error.kind() == io::ErrorKind::NotFound => {
      bail!("compressed metadata export has no manifest, so it is incomplete")
    }
    result => result.context("cannot read the metadata export manifest")?,
  };
  let manifest: Manifest =
    serde_json::from_slice(&manifest).context("metadata export manifest is not readable")?;
  ensure!(
    manifest.format_version == EXPORT_VERSION,
    "metadata export manifest has format version {}, this release reads {EXPORT_VERSION}",
    manifest.format_version
  );
  ensure!(
    manifest.schema_version == argus_meta::SCHEMA_VERSION,
    "metadata export manifest has metadata schema version {}, this release reads {}",
    manifest.schema_version,
    argus_meta::SCHEMA_VERSION
  );
  // The digest and the rows are read through the same descriptor.
  ensure!(
    file.metadata()?.len() == manifest.size,
    "metadata export does not match its manifest: size"
  );
  let mut digest = Sha256::new();
  io::copy(&mut file, &mut digest)?;
  ensure!(
    export::hex(&digest.finalize()) == manifest.sha256,
    "metadata export does not match its manifest: sha256"
  );
  file.rewind()?;
  let lines = BufReader::new(zstd::stream::read::Decoder::new(file)?);
  Ok((Box::new(lines), Some(manifest)))
}

/// Restore into a sibling temporary database, then replace the destination
/// atomically once the entire JSONL and redb transaction have been verified.
pub(crate) fn initialize(
  root: &Path,
  identity: &str,
  batch: u64,
  backup: Option<&Path>,
  from_index: impl IntoIterator<Item = Result<MetaOp, Error>>,
) -> Result<()> {
  let stage = tempfile::Builder::new().prefix(".meta-").tempdir_in(root)?;
  let path = stage.path().join("meta.redb");
  let db = MetaDb::create(&path)?;
  fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
  if let Some(backup) = backup {
    let (lines, manifest) = open_export(backup)?;
    let mut lines = lines.lines();
    let header = lines
      .next()
      .transpose()?
      .context("metadata export is empty")?;
    let header: serde_json::Value =
      serde_json::from_str(&header).context("invalid export header")?;
    let saved_batch = header["batch"].as_u64().context("invalid export batch")?;
    let version = header["version"]
      .as_u64()
      .context("invalid export version")?;
    match &manifest {
      Some(manifest) => ensure!(
        version == EXPORT_VERSION
          && header["store_id"] == manifest.store_id.as_str()
          && saved_batch == manifest.batch,
        "metadata export header does not match its manifest"
      ),
      None => ensure!(
        version != EXPORT_VERSION,
        "a version {EXPORT_VERSION} export is restored from its compressed file with its manifest"
      ),
    }
    ensure!(
      (1..=EXPORT_VERSION).contains(&version)
        && header["store_id"] == identity
        && saved_batch <= batch,
      "metadata export does not match the working index"
    );
    let mut rows = 0;
    let mut counts = RowCounts::default();
    let mut footer = false;
    let restored = std::iter::from_fn(|| match lines.next() {
      None if footer => None,
      None => {
        footer = true;
        Some(vec![Err(Error::Encoding)])
      }
      Some(Ok(line)) if !footer => {
        if let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(&line)
          && fields.len() == 1
          && fields.get("rows").and_then(|v| v.as_u64()) == Some(rows)
        {
          footer = true;
          return lines.next().map(|_| vec![Err(Error::Encoding)]);
        }
        rows += 1;
        Some(match parse_row(&line, version) {
          Ok(ops) => {
            for op in &ops {
              counts.count(op);
            }
            ops.into_iter().map(Ok).collect()
          }
          Err(error) => vec![Err(error)],
        })
      }
      Some(_) => Some(vec![Err(Error::Encoding)]),
    })
    .flatten();
    db.initialize(identity, batch, restored.chain(from_index))?;
    // Still in the staging file, which is thrown away on a refusal.
    if let Some(manifest) = manifest {
      ensure!(
        counts == manifest.rows,
        "metadata export does not match its manifest: row counts"
      );
    }
    tracing::warn!(saved_batch, batch, "metadata restored from export");
  } else {
    db.initialize(identity, batch, from_index)?;
  }
  drop(db);
  let destination = root.join("meta.redb");
  if destination.try_exists()? {
    preserve_original(root, &destination)
      .context("preserve existing metadata before replacement")?;
  }
  // An export can predate completed reconcile windows even when the index
  // identity and generation remain the same after metadata replacement.
  let schedule = root.join("reconcile-schedule");
  if schedule.try_exists()? {
    crate::files::atomic_write(root, "reconcile-schedule-reset", b"1\n")?;
    fs::remove_dir_all(schedule).context("invalidate monthly progress")?;
    sync_dir(root)?;
  }
  fs::rename(path, destination)?;
  sync_dir(root)?;
  Ok(())
}

fn preserve_original(root: &Path, original: &Path) -> Result<()> {
  let timestamp = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)?
    .as_nanos();
  let mut temporary = tempfile::Builder::new()
    .prefix(&format!(".meta-rejected-{timestamp}-"))
    .suffix(".redb")
    .tempfile_in(root)?;
  std::io::copy(&mut File::open(original)?, &mut temporary)?;
  temporary.as_file().sync_all()?;
  let name = temporary
    .path()
    .file_name()
    .context("invalid metadata archive name")?;
  let destination = root.join(name.to_string_lossy().trim_start_matches('.'));
  temporary
    .persist_noclobber(destination)
    .map_err(|error| error.error)?;
  sync_dir(root)?;
  Ok(())
}

fn parse_row(line: &str, version: u64) -> Result<Vec<MetaOp>, Error> {
  if version == 1
    && let Ok(argus_meta::legacy::Row::Deletion { id, deletion }) = serde_json::from_str(line)
  {
    // A schema 1 row held the whole kind 5 event; schema 2 keeps who holds it. Its tombstones
    // are rows of the export of their own.
    return Ok(
      deletion
        .sources
        .into_iter()
        .map(|source| MetaOp::Kind5 {
          id,
          source,
          created_at: deletion.event.created_at,
          seen: true,
        })
        .collect(),
    );
  }
  let op = serde_json::from_str(line).map_err(|_| Error::Encoding)?;
  match &op {
    MetaOp::IdTombstone { .. } | MetaOp::AddressTombstone { .. } | MetaOp::Replacement { .. } => {
      Ok(vec![op])
    }
    MetaOp::Kind5 { seen: true, .. } | MetaOp::Vanish { .. } if version >= 2 => Ok(vec![op]),
    MetaOp::Exclusion {
      exclusion: Some(exclusion),
      ..
    } if !exclusion.reversible => Ok(vec![op]),
    _ => Err(Error::Encoding),
  }
}
