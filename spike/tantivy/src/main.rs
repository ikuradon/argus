use std::{
  collections::{HashMap, HashSet},
  env,
  fs::{self, File},
  io::{self, Write},
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use argus_spike_tantivy::ReadOnly;
use serde_json::json;
use tantivy::{
  Index, IndexMeta, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term,
  collector::{Count, TopDocs},
  directory::{
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle,
    WritePtr,
    error::{DeleteError, LockError, OpenReadError, OpenWriteError},
  },
  doc,
  index::SegmentComponent,
  merge_policy::NoMergePolicy,
  query::QueryParser,
  schema::{INDEXED, STORED, Schema, TEXT},
};

const GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(5);
const META: &str = "meta.json";
const DOCS: u64 = 64;
const GENERATIONS: u64 = 24;

#[derive(Clone, Debug)]
struct DelayedGc {
  inner: MmapDirectory,
  pending: Arc<Mutex<HashMap<PathBuf, Instant>>>,
}

impl Directory for DelayedGc {
  fn get_file_handle(&self, p: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
    self.inner.get_file_handle(p)
  }
  fn exists(&self, p: &Path) -> Result<bool, OpenReadError> {
    self.inner.exists(p)
  }
  fn atomic_read(&self, p: &Path) -> Result<Vec<u8>, OpenReadError> {
    self.inner.atomic_read(p)
  }
  fn atomic_write(&self, p: &Path, data: &[u8]) -> io::Result<()> {
    self.inner.atomic_write(p, data)
  }
  fn open_write(&self, p: &Path) -> Result<WritePtr, OpenWriteError> {
    self.inner.open_write(p)
  }
  fn sync_directory(&self) -> io::Result<()> {
    self.inner.sync_directory()
  }
  fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
    self.inner.acquire_lock(lock)
  }
  fn watch(&self, cb: WatchCallback) -> tantivy::Result<WatchHandle> {
    self.inner.watch(cb)
  }

  fn delete(&self, p: &Path) -> Result<(), DeleteError> {
    let mut pending = self.pending.lock().unwrap();
    if pending
      .entry(p.into())
      .or_insert_with(Instant::now)
      .elapsed()
      < GRACE
    {
      return Err(DeleteError::IoError {
        filepath: p.into(),
        io_error: Arc::new(io::Error::other("held for cross-process reader")),
      });
    }
    self.inner.delete(p)?;
    pending.remove(p);
    Ok(())
  }
}

fn index_at(root: &Path, delayed: bool) -> Result<Index> {
  let dir = MmapDirectory::open(root)?;
  let dir: Box<dyn Directory> = if delayed {
    Box::new(DelayedGc {
      inner: dir,
      pending: Default::default(),
    })
  } else {
    Box::new(dir)
  };
  if root.join(META).exists() {
    return Ok(Index::open(dir)?);
  }
  let mut schema = Schema::builder();
  schema.add_text_field("body", TEXT | STORED);
  schema.add_u64_field("id", INDEXED | STORED);
  Ok(Index::create(dir, schema.build(), Default::default())?)
}

fn required(meta: &IndexMeta) -> HashSet<PathBuf> {
  let core = [
    SegmentComponent::Postings,
    SegmentComponent::Positions,
    SegmentComponent::Terms,
    SegmentComponent::Store,
    SegmentComponent::FastFields,
    SegmentComponent::FieldNorms,
  ];
  let mut paths = HashSet::new();
  for segment in &meta.segments {
    paths.extend(core.iter().map(|c| segment.relative_path(c.clone())));
    if segment.has_deletes() {
      paths.insert(segment.relative_path(SegmentComponent::Delete));
    }
  }
  paths
}

fn generation(meta: &IndexMeta) -> Result<u64> {
  let payload: serde_json::Value =
    serde_json::from_str(meta.payload.as_deref().context("payload")?)?;
  payload["origin_seq"].as_u64().context("origin_seq")
}

fn check_files(index: &Index, meta: &IndexMeta) -> Result<()> {
  for name in required(meta) {
    ensure!(
      index.directory().validate_checksum(&name)?,
      "bad CRC: {name:?}"
    );
  }
  Ok(())
}

fn atomic_text(parent: &Path, name: &str, data: &str) -> Result<()> {
  let temporary = parent.join(format!(".{name}.tmp"));
  let mut f = File::create(&temporary)?;
  f.write_all(data.as_bytes())?;
  f.sync_all()?;
  fs::rename(temporary, parent.join(name))?;
  File::open(parent)?.sync_all()?;
  Ok(())
}

fn publish(index: &Index, live: &Path, snapshots: &Path) -> Result<u64> {
  let reader = index
    .reader_builder()
    .reload_policy(ReloadPolicy::Manual)
    .try_into()?;
  let reader: tantivy::IndexReader = reader;
  let staged = snapshots.join(".staging");
  for _ in 0..50 {
    reader.reload()?;
    let pinned = reader.searcher();
    if staged.exists() {
      fs::remove_dir_all(&staged)?;
    }
    fs::create_dir(&staged)?;
    fs::hard_link(live.join(META), staged.join(META))?;
    let staged_index = Index::open(ReadOnly(MmapDirectory::open(&staged)?))?;
    let meta = staged_index.load_metas()?;
    let pinned_files: HashSet<_> = pinned
      .segment_readers()
      .iter()
      .map(|s| (s.segment_id(), s.delete_opstamp()))
      .collect();
    let staged_files: HashSet<_> = meta
      .segments
      .iter()
      .map(|s| (s.id(), s.delete_opstamp()))
      .collect();
    if pinned_files != staged_files {
      continue;
    }

    for path in required(&meta) {
      fs::hard_link(live.join(&path), staged.join(&path))?;
      File::open(staged.join(path))?.sync_all()?;
    }
    File::open(staged.join(META))?.sync_all()?;
    File::open(&staged)?.sync_all()?;
    let seq = generation(&meta)?;
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let final_name = format!("g{seq}-{timestamp}-{}", std::process::id());
    let final_path = snapshots.join(&final_name);
    fs::rename(&staged, &final_path)?;
    File::open(snapshots)?.sync_all()?;
    atomic_text(snapshots, "CURRENT", &final_name)?;
    drop(pinned);
    return Ok(seq);
  }
  bail!("could not pin a consistent metadata generation")
}

fn write_commit(writer: &mut IndexWriter, index: &Index, seq: u64) -> Result<()> {
  let schema = index.schema();
  let id = schema.get_field("id")?;
  let body = schema.get_field("body")?;
  if seq > 1 {
    writer.delete_term(Term::from_field_u64(id, (seq - 2) * DOCS));
  }
  for i in 0..DOCS {
    writer.add_document(doc!(id => (seq - 1) * DOCS + i, body => "alpha 東京"))?;
  }
  let mut commit = writer.prepare_commit()?;
  commit.set_payload(&json!({"origin_seq": seq}).to_string());
  commit.commit()?;
  Ok(())
}

fn verify_search(searcher: &Searcher, seq: u64) -> Result<()> {
  let index = searcher.index();
  let query =
    QueryParser::for_index(index, vec![index.schema().get_field("body")?]).parse_query("alpha")?;
  let (count, docs) = searcher.search(&query, &(Count, TopDocs::with_limit(1).order_by_score()))?;
  ensure!(
    count as u64 == seq * DOCS - (seq - 1),
    "wrong hit count for seq {seq}: {count}"
  );
  let _: TantivyDocument = searcher.doc(docs[0].1)?;
  Ok(())
}

fn reader_for(index: &Index) -> Result<tantivy::IndexReader> {
  Ok(
    index
      .reader_builder()
      .reload_policy(ReloadPolicy::Manual)
      .try_into()?,
  )
}

fn wait_file(path: &Path) -> Result<()> {
  let until = Instant::now() + Duration::from_secs(180);
  while !path.exists() {
    ensure!(Instant::now() < until, "timed out waiting for {path:?}");
    thread::sleep(POLL);
  }
  Ok(())
}

fn marker(root: &Path, name: &str) -> Result<()> {
  File::create(root.join(name))?;
  Ok(())
}

fn captured_meta(dir: &Path) -> Result<String> {
  Ok(fs::read_to_string(dir.join("CURRENT"))?)
}

fn open_snapshot(root: &Path, name: &str) -> Result<(u64, Searcher)> {
  ensure!(name.starts_with('g') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
  let path = root.join(name);
  let index = Index::open(ReadOnly(MmapDirectory::open(&path)?))?;
  let meta = index.load_metas()?;
  check_files(&index, &meta)?;
  let searcher = reader_for(&index)?.searcher();
  let seq = generation(&meta)?;
  verify_search(&searcher, seq)?;
  Ok((seq, searcher))
}

fn inject(root: &Path, snapshots: &Path, name: &str, corrupt: bool) -> Result<()> {
  let valid = captured_meta(snapshots)?;
  let from = snapshots.join(&valid);
  let bad = snapshots.join(name);
  fs::create_dir(&bad)?;
  fs::hard_link(from.join(META), bad.join(META))?;
  if corrupt {
    let mut changed = false;
    for entry in fs::read_dir(&from)? {
      let entry = entry?;
      if entry.path().extension().is_some_and(|ext| ext == "store") && !changed {
        let mut bytes = fs::read(entry.path())?;
        bytes[0] ^= 1;
        fs::write(bad.join(entry.file_name()), bytes)?;
        changed = true;
      } else if entry.file_name() != META {
        fs::hard_link(entry.path(), bad.join(entry.file_name()))?;
      }
    }
    ensure!(changed);
  }
  atomic_text(snapshots, "CURRENT", name)?;
  wait_file(&root.join(format!("ack/ack-{name}")))?;
  atomic_text(snapshots, "CURRENT", &valid)?;
  fs::remove_dir_all(bad)?;
  Ok(())
}

fn writer(root: &Path, mode: &str) -> Result<()> {
  let live = root.join("live");
  let snapshots = root.join("snapshots");
  fs::create_dir_all(&live)?;
  fs::create_dir_all(&snapshots)?;
  let index = index_at(&live, mode == "shared")?;
  if mode == "recover" {
    let seq = publish(&index, &live, &snapshots)?;
    ensure!(seq == GENERATIONS + 1);
    println!("{}", json!({"republished_seq": seq}));
    return Ok(());
  }

  let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
  writer.set_merge_policy(Box::new(NoMergePolicy));
  if mode == "crash" {
    write_commit(&mut writer, &index, GENERATIONS + 1)?;
    marker(root, "durable")?;
    loop {
      thread::sleep(Duration::from_secs(1));
    }
  }
  write_commit(&mut writer, &index, 1)?;
  let shared = mode == "shared";
  if !shared {
    publish(&index, &live, &snapshots)?;
  }
  marker(root, "ready")?;
  wait_file(&root.join("ack/reading"))?;
  let first_snapshot = if shared {
    String::new()
  } else {
    captured_meta(&snapshots)?
  };
  let first_files = required(&index.load_metas()?);
  let mut removed = 0;
  let mut reopened_after_writer_gc = false;
  for seq in 2..=GENERATIONS {
    write_commit(&mut writer, &index, seq)?;
    if seq % 4 == 0 {
      let old = required(&index.load_metas()?);
      let ids = index.searchable_segment_ids()?;
      let merge = writer.merge(&ids);
      if !shared {
        ensure!(publish(&index, &live, &snapshots)? == seq);
      }
      merge.wait()?;
      ensure!(index.searchable_segment_ids()?.len() == 1);
      ensure!(generation(&index.load_metas()?)? == seq);
      if shared {
        ensure!(old.iter().all(|p| live.join(p).exists()));
      }
    } else if !shared {
      ensure!(publish(&index, &live, &snapshots)? == seq);
    }
    if seq == 4 && !shared {
      writer.garbage_collect_files().wait()?;
      ensure!(
        first_files.iter().any(|p| !live.join(p).exists()),
        "writer GC did not remove any first-generation files"
      );
      ensure!(open_snapshot(&snapshots, &first_snapshot)?.0 == 1);
      reopened_after_writer_gc = true;
      inject(root, &snapshots, "g-incomplete", false)?;
      inject(root, &snapshots, "g-corrupt", true)?;
      fs::remove_dir_all(snapshots.join(&first_snapshot))?;
      marker(root, "unlinked")?;
    }
    thread::sleep(Duration::from_millis(15));
  }
  if shared {
    thread::sleep(GRACE + Duration::from_millis(100));
    removed = writer.garbage_collect_files().wait()?.deleted_files.len();
    ensure!(removed > 0, "delayed writer GC removed nothing");
  } else {
    let current = captured_meta(&snapshots)?;
    for entry in fs::read_dir(&snapshots)? {
      let entry = entry?;
      if entry.file_type()?.is_dir() && entry.file_name() != current.as_str() {
        fs::remove_dir_all(entry.path())?;
        removed += 1;
      }
    }
  }
  marker(root, "written")?;
  println!(
    "{}",
    json!({"committed": GENERATIONS, "explicit_merges": GENERATIONS/4,
        "collected": removed, "reopened_snapshot_after_writer_gc": reopened_after_writer_gc,
        "gc_grace_ms": if shared { GRACE.as_millis() } else { 0 }})
  );
  Ok(())
}

fn serve(root: &Path, ack: &Path, shared: bool) -> Result<()> {
  wait_file(&root.join("ready"))?;
  let live = root.join("live");
  let snapshots = root.join("snapshots");
  let plain = Index::open_in_dir(&live)?;
  ensure!(
    reader_for(&plain).is_err(),
    "ordinary directory unexpectedly opened RO reader"
  );
  let initial_name = if shared {
    String::new()
  } else {
    captured_meta(&snapshots)?
  };
  let initial = if shared {
    let index = Index::open(ReadOnly(MmapDirectory::open(&live)?))?;
    (1, reader_for(&index)?.searcher())
  } else {
    open_snapshot(&snapshots, &initial_name)?
  };
  verify_search(&initial.1, 1)?;
  let mut current = initial.clone();
  marker(ack, "reading")?;
  let mut seen = HashSet::from([1]);
  let mut rejected = HashSet::new();
  let mut reload_errors = 0;
  let mut shared_loading = 0;
  let mut post_unlink = false;
  let mut searches = 0;
  let start = Instant::now();
  let until = start + Duration::from_secs(180);
  loop {
    ensure!(Instant::now() < until, "serve timed out");
    if shared {
      // Freeze meta bytes for this attempt so payload and reader use the same commit.
      let result = (|| -> Result<(u64, Searcher)> {
        let frozen = FrozenMeta::open(&live)?;
        thread::sleep(Duration::from_millis(25)); // model an opener straddling a merge
        let idx = Index::open(ReadOnly(frozen))?;
        let seq = generation(&idx.load_metas()?)?;
        let searcher = reader_for(&idx)?.searcher();
        verify_search(&searcher, seq)?;
        Ok((seq, searcher))
      })();
      shared_loading += 1;
      match result {
        Ok(next) => current = next,
        Err(_) => reload_errors += 1,
      }
    } else {
      let name = captured_meta(&snapshots)?;
      match open_snapshot(&snapshots, &name) {
        Ok(next) => current = next,
        Err(_) => {
          verify_search(&current.1, current.0)?;
          if matches!(name.as_str(), "g-incomplete" | "g-corrupt") {
            marker(ack, &format!("ack-{name}"))?;
            rejected.insert(name);
          } else {
            // Stale CURRENT reads can race cleanup. Preserve the open generation.
            reload_errors += 1;
          }
        }
      }
      if root.join("unlinked").exists() && !post_unlink {
        ensure!(!snapshots.join(&initial_name).exists());
        verify_search(&initial.1, 1)?;
        post_unlink = true;
      }
    }
    verify_search(&current.1, current.0)?;
    searches += 1;
    seen.insert(current.0);
    if root.join("written").exists() && current.0 >= GENERATIONS {
      if shared || current.0 == GENERATIONS + 1 {
        break;
      }
    }
    if root.join("killed").exists() && !root.join("recovered").exists() {
      ensure!(current.0 == GENERATIONS);
      marker(ack, "old-current-after-kill")?;
    }
    thread::sleep(POLL);
  }
  if shared {
    ensure!(reload_errors == 0);
  } else {
    ensure!(rejected.len() == 2 && post_unlink);
  }
  println!(
    "{}",
    json!({"ordinary_ro_reader_failed": true, "generations_seen": seen.len(),
        "searches": searches, "rejected_invalid": rejected.len(), "final_seq": current.0,
        "old_searcher_worked_after_unlink": post_unlink, "shared_reload_attempts": shared_loading,
        "reload_errors": reload_errors, "elapsed_ms": start.elapsed().as_millis()})
  );
  Ok(())
}

#[derive(Clone, Debug)]
struct FrozenMeta {
  inner: MmapDirectory,
  bytes: Arc<Vec<u8>>,
}

impl FrozenMeta {
  fn open(path: &Path) -> Result<Self> {
    let inner = MmapDirectory::open(path)?;
    let bytes = Arc::new(inner.atomic_read(Path::new(META))?);
    Ok(Self { inner, bytes })
  }
}
impl Directory for FrozenMeta {
  fn get_file_handle(&self, p: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
    self.inner.get_file_handle(p)
  }
  fn exists(&self, p: &Path) -> Result<bool, OpenReadError> {
    self.inner.exists(p)
  }
  fn atomic_read(&self, p: &Path) -> Result<Vec<u8>, OpenReadError> {
    if p == Path::new(META) {
      Ok((*self.bytes).clone())
    } else {
      self.inner.atomic_read(p)
    }
  }
  fn atomic_write(&self, p: &Path, data: &[u8]) -> io::Result<()> {
    self.inner.atomic_write(p, data)
  }
  fn open_write(&self, p: &Path) -> Result<WritePtr, OpenWriteError> {
    self.inner.open_write(p)
  }
  fn delete(&self, p: &Path) -> Result<(), DeleteError> {
    self.inner.delete(p)
  }
  fn sync_directory(&self) -> io::Result<()> {
    self.inner.sync_directory()
  }
  fn watch(&self, cb: WatchCallback) -> tantivy::Result<WatchHandle> {
    self.inner.watch(cb)
  }
}

fn main() -> Result<()> {
  let args: Vec<_> = env::args().collect();
  let root = Path::new(&args[2]);
  match args[1].as_str() {
    "snapshot" | "shared" | "crash" | "recover" => writer(root, &args[1]),
    "serve" => serve(root, Path::new(&args[3]), args[4] == "shared"),
    _ => bail!("unknown command"),
  }
}
