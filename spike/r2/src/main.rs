use std::{
  collections::BTreeMap,
  env, fmt, fs,
  io::{self, Read},
  num::NonZeroUsize,
  ops::Range,
  path::Path,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use argus_spike_tantivy::ReadOnly;
use lru::LruCache;
use serde::Serialize;
use serde_json::{Value, json};
use tantivy::{
  Index, ReloadPolicy, Searcher, TantivyDocument,
  collector::{Count, TopDocs},
  directory::{
    Directory, FileHandle, MmapDirectory, OwnedBytes, WatchCallback, WatchHandle, WritePtr,
    error::{DeleteError, OpenReadError, OpenWriteError},
  },
  doc,
  query::QueryParser,
  schema::{FAST, INDEXED, STORED, Schema, TEXT},
};
use tantivy_common::HasLen;

const CHUNK_BYTES: usize = 16 * 1024;
const CACHE_CHUNKS: usize = 1024;
const MAX_REQUEST_CHUNKS: usize = 64;
const MANIFEST: &str = "objects.json";
const QUESTIONS: [(&str, &str); 3] = [
  ("cjk", "東京"),
  ("ascii", "nostr823"),
  ("filtered", "ラーメン AND kind:42"),
];

#[derive(Debug, Default, Clone, Copy, Serialize)]
struct Requests {
  gets: usize,
  range_gets: usize,
  bytes: usize,
}

struct Remote {
  agent: ureq::Agent,
  base: String,
  lengths: BTreeMap<String, usize>,
  blocks: Mutex<LruCache<(String, usize), Arc<Vec<u8>>>>,
  requests: Mutex<Requests>,
}

fn fetch(
  agent: &ureq::Agent,
  base: &str,
  name: &str,
  range: Option<Range<usize>>,
  len: usize,
) -> Result<Vec<u8>> {
  let url = format!("{}/{name}", base.trim_end_matches('/'));
  let mut req = agent.get(url);
  if let Some(r) = &range {
    req = req.header("Range", format!("bytes={}-{}", r.start, r.end - 1));
  }
  let mut response = req.call()?;
  let cap = if let Some(r) = &range {
    ensure!(response.status() == 206, "expected HTTP 206");
    let expected = format!("bytes {}-{}/{len}", r.start, r.end - 1);
    ensure!(
      response
        .headers()
        .get("content-range")
        .and_then(|s| s.to_str().ok())
        == Some(&expected),
      "Content-Range mismatch"
    );
    r.len()
  } else {
    ensure!(response.status() == 200, "expected HTTP 200");
    if len == 0 { 4 * 1024 * 1024 } else { len }
  };
  let mut bytes = Vec::new();
  response
    .body_mut()
    .as_reader()
    .take(cap as u64 + 1)
    .read_to_end(&mut bytes)?;
  ensure!(
    if len == 0 {
      bytes.len() <= cap
    } else {
      bytes.len() == cap
    },
    "invalid response length"
  );
  Ok(bytes)
}

impl Remote {
  fn open(base: &str) -> Result<Self> {
    ensure!(
      base.starts_with("http://127.0.0.1:"),
      "expected loopback HTTP endpoint"
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
      .proxy(None)
      .max_redirects(0)
      .timeout_global(Some(Duration::from_secs(60)))
      .build()
      .into();
    let manifest = fetch(&agent, base, MANIFEST, None, 0)?;
    let lengths: BTreeMap<String, usize> = serde_json::from_slice(&manifest)?;
    ensure!(lengths.keys().all(|name| {
      !name.is_empty()
        && name
          .bytes()
          .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    }));
    Ok(Self {
      agent,
      base: base.into(),
      lengths,
      blocks: Mutex::new(LruCache::new(NonZeroUsize::new(CACHE_CHUNKS).unwrap())),
      requests: Mutex::new(Requests {
        gets: 1,
        range_gets: 0,
        bytes: manifest.len(),
      }),
    })
  }

  fn request(&self, name: &str, range: Option<Range<usize>>, size: usize) -> Result<Vec<u8>> {
    let mut stats = self.requests.lock().unwrap();
    stats.gets += 1;
    stats.range_gets += usize::from(range.is_some());
    let result = fetch(&self.agent, &self.base, name, range, size)?;
    stats.bytes += result.len();
    Ok(result)
  }

  fn blocks(&self, name: &str, indices: Range<usize>, size: usize) -> Result<Vec<Arc<Vec<u8>>>> {
    let mut blocks = self.blocks.lock().unwrap();
    let mut result = Vec::with_capacity(indices.len());
    let mut block = indices.start;
    while block < indices.end {
      let key = (name.to_owned(), block);
      if let Some(bytes) = blocks.get(&key) {
        result.push(bytes.clone());
        block += 1;
        continue;
      }
      let mut end = block + 1;
      while end < indices.end.min(block + MAX_REQUEST_CHUNKS)
        && !blocks.contains(&(name.to_owned(), end))
      {
        end += 1;
      }
      let start_byte = block * CHUNK_BYTES;
      let end_byte = size.min(end * CHUNK_BYTES);
      let bytes = self
        .request(name, Some(start_byte..end_byte), size)
        .with_context(|| format!("range GET at {start_byte}..{end_byte}"))?;
      for chunk in bytes.chunks(CHUNK_BYTES) {
        let bytes = Arc::new(chunk.to_vec());
        blocks.put((name.to_owned(), block), bytes.clone());
        result.push(bytes);
        block += 1;
      }
    }
    Ok(result)
  }

  fn take_stats(&self) -> Requests {
    std::mem::take(&mut *self.requests.lock().unwrap())
  }
}

impl fmt::Debug for Remote {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("Remote")
  }
}

#[derive(Debug)]
struct Handle {
  remote: Arc<Remote>,
  name: String,
  size: usize,
}

impl HasLen for Handle {
  fn len(&self) -> usize {
    self.size
  }
}

impl FileHandle for Handle {
  fn read_bytes(&self, r: Range<usize>) -> io::Result<OwnedBytes> {
    if r.is_empty() {
      return Ok(OwnedBytes::empty());
    }
    if r.end > self.size {
      return Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "range beyond length",
      ));
    }
    let mut data = Vec::with_capacity(r.len());
    let wanted = r.start / CHUNK_BYTES..(r.end - 1) / CHUNK_BYTES + 1;
    let blocks = self
      .remote
      .blocks(&self.name, wanted.clone(), self.size)
      .map_err(io::Error::other)?;
    for (block, bytes) in wanted.zip(blocks) {
      let start = block * CHUNK_BYTES;
      data.extend_from_slice(&bytes[r.start.saturating_sub(start)..bytes.len().min(r.end - start)]);
    }
    Ok(OwnedBytes::new(data))
  }
}

#[derive(Debug, Clone)]
struct HttpDirectory(Arc<Remote>);

fn disabled() -> io::Error {
  io::Error::new(io::ErrorKind::PermissionDenied, "read-only")
}

impl Directory for HttpDirectory {
  fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
    let name = path.to_str().unwrap_or_default();
    let size = *self
      .0
      .lengths
      .get(name)
      .ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))?;
    Ok(Arc::new(Handle {
      remote: self.0.clone(),
      name: name.into(),
      size,
    }))
  }

  fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
    Ok(
      self
        .0
        .lengths
        .contains_key(path.to_str().unwrap_or_default()),
    )
  }
  fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
    let name = path.to_str().unwrap_or_default();
    let size = *self
      .0
      .lengths
      .get(name)
      .ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))?;
    self
      .0
      .request(name, None, size)
      .map_err(|e| OpenReadError::wrap_io_error(io::Error::other(e), path.into()))
  }
  fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
    Err(OpenWriteError::wrap_io_error(disabled(), path.into()))
  }
  fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
    Err(disabled())
  }
  fn sync_directory(&self) -> io::Result<()> {
    Err(disabled())
  }
  fn delete(&self, path: &Path) -> Result<(), DeleteError> {
    Err(DeleteError::IoError {
      filepath: path.into(),
      io_error: Arc::new(disabled()),
    })
  }
  fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
    Ok(WatchHandle::empty())
  }
}

fn build(dir: &Path, n: usize) -> Result<()> {
  fs::create_dir_all(dir)?;
  ensure!(
    fs::read_dir(dir)?.next().is_none(),
    "index directory must be empty"
  );
  let mut schema = Schema::builder();
  let body = schema.add_text_field("body", TEXT | STORED);
  let kind = schema.add_u64_field("kind", INDEXED | FAST);
  let id = schema.add_u64_field("id", STORED);
  let index = Index::create_in_dir(dir, schema.build())?;
  let mut writer = index.writer_with_num_threads(1, 100_000_000)?;
  let topics = [
    "東京",
    "ラーメン",
    "nostr823",
    "電車",
    "サーバー",
    "lindera",
    "雪",
  ];
  for i in 0..n {
    let signature = (i as u64).wrapping_mul(0x9E3779B97F4A7C15);
    let text = format!(
      "{} {:016x} 今日は {} {:016x}",
      topics[i % topics.len()],
      signature,
      topics[(i / 101) % topics.len()],
      signature.rotate_left(23)
    );
    writer.add_document(
      doc!(body => text, kind => if i % 19 == 0 { 42u64 } else { 1u64 },
            id => i as u64),
    )?;
  }
  writer.commit()?;
  let ids = index.searchable_segment_ids()?;
  if ids.len() > 1 {
    writer.merge(&ids).wait()?;
  }
  writer.wait_merging_threads()?;
  let mut lengths = BTreeMap::new();
  for p in index
    .load_metas()?
    .list_segment_files()
    .into_iter()
    .chain(["meta.json".into()])
  {
    if let Ok(stat) = fs::metadata(dir.join(&p)) {
      lengths.insert(p.to_string_lossy().into_owned(), stat.len());
    }
  }
  fs::write(dir.join(MANIFEST), serde_json::to_vec(&lengths)?)?;
  Ok(())
}

struct Upstream {
  url: String,
  agent: ureq::Agent,
  previous: BTreeMap<String, u64>,
}

impl Upstream {
  fn scrape(&mut self) -> Result<BTreeMap<String, u64>> {
    let mut response = self.agent.get(&self.url).call()?;
    let content = response.body_mut().read_to_string()?;
    let mut counters = BTreeMap::new();
    for line in content
      .lines()
      .filter(|line| line.starts_with("rclone_http_status_code{"))
    {
      let (labels, value) = line.split_once("} ").context("invalid HTTP metrics")?;
      let label = |key: &str| -> Result<&str> {
        labels
          .split_once(key)
          .and_then(|(_, s)| s.split('"').next())
          .context("HTTP metric label")
      };
      let method = label("method=\"")?;
      let status = label("code=\"")?;
      ensure!(
        method.bytes().all(|b| b.is_ascii_uppercase())
          && status.bytes().all(|b| b.is_ascii_digit())
      );
      *counters.entry(format!("{method}_{status}")).or_insert(0) += value.parse::<u64>()?;
    }
    let differences = counters
      .iter()
      .map(|(k, n)| {
        Ok((
          k.to_owned(),
          n.checked_sub(self.previous.get(k).copied().unwrap_or_default())
            .context("rclone counter reset")?,
        ))
      })
      .collect::<Result<BTreeMap<_, _>>>()?;
    self.previous = counters;
    Ok(differences.into_iter().filter(|(_, n)| *n > 0).collect())
  }
}

fn phase(storage: &Remote, t: Instant, upstream: &mut Option<Upstream>) -> Result<Value> {
  let ms = t.elapsed().as_secs_f64() * 1000.0;
  let mut result = json!({"ms":ms,"http":storage.take_stats()});
  if let Some(upstream) = upstream {
    let requests = upstream.scrape()?;
    result["upstream_http_round_trips"] = json!(requests.values().sum::<u64>());
    result["upstream_http_by_method_status"] = json!(requests);
  }
  Ok(result)
}

fn run_query(searcher: &Searcher, parser: &QueryParser, input: &str) -> Result<usize> {
  let query = parser.parse_query(input)?;
  let collector = (Count, TopDocs::with_limit(10).order_by_score());
  let (count, hits) = searcher.search(&query, &collector)?;
  ensure!(count > 0);
  for (_, address) in hits {
    let _: TantivyDocument = searcher.doc(address)?;
  }
  Ok(count)
}

fn local_baseline(path: &Path) -> Result<Value> {
  let mut out = vec![];
  for repeat in 1..=2 {
    for (tag, input) in QUESTIONS {
      let t = Instant::now();
      let index = Index::open(ReadOnly(MmapDirectory::open(path)?))?;
      let reader: tantivy::IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
      let searcher = reader.searcher();
      let startup_ms = t.elapsed().as_secs_f64() * 1000.0;
      let parser = QueryParser::for_index(&index, vec![index.schema().get_field("body")?]);
      let t = Instant::now();
      let hits = run_query(&searcher, &parser, input)?;
      out.push(json!({"repeat":repeat,"query":tag,"startup_ms":startup_ms,
                "first_query_ms":t.elapsed().as_secs_f64()*1000.0,"hits":hits}));
    }
  }
  Ok(json!(out))
}

fn bench(base: &str, metrics: Option<&str>) -> Result<Value> {
  let mut upstream = metrics
    .map(|metrics| -> Result<Upstream> {
      ensure!(metrics.starts_with("http://127.0.0.1:"));
      let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();
      let mut upstream = Upstream {
        url: metrics.into(),
        agent,
        previous: BTreeMap::new(),
      };
      ensure!(
        !upstream.scrape()?.is_empty(),
        "rclone HTTP Prometheus metrics missing"
      );
      Ok(upstream)
    })
    .transpose()?;
  let mut out = vec![];
  for (tag, input) in QUESTIONS {
    let t = Instant::now();
    let storage = Arc::new(Remote::open(base)?);
    let index = Index::open(ReadOnly(HttpDirectory(storage.clone())))?;
    let reader: tantivy::IndexReader = index
      .reader_builder()
      .reload_policy(ReloadPolicy::Manual)
      .try_into()?;
    let searcher = reader.searcher();
    let startup = phase(&storage, t, &mut upstream)?;
    let parser = QueryParser::for_index(&index, vec![index.schema().get_field("body")?]);
    let mut samples = vec![];
    let mut reference = None;
    for temperature in ["cold_query", "warm_query", "warm_query", "warm_query"] {
      let t = Instant::now();
      let count = run_query(&searcher, &parser, input)?;
      ensure!(*reference.get_or_insert(count) == count);
      let mut result = phase(&storage, t, &mut upstream)?;
      result["phase"] = json!(temperature);
      result["hits"] = json!(count);
      samples.push(result);
    }
    out.push(
      json!({"query":tag, "documents": searcher.num_docs(), "startup":startup, "samples":samples}),
    );
  }
  Ok(
    json!({"tantivy":"0.27.0","chunk_bytes":CHUNK_BYTES,"cache_chunks":CACHE_CHUNKS,
        "max_range_bytes":CHUNK_BYTES * MAX_REQUEST_CHUNKS,"queries":out}),
  )
}

fn main() -> Result<()> {
  let args: Vec<_> = env::args().collect();
  match args.get(1).map(String::as_str) {
    Some("build") => build(Path::new(&args[2]), args[3].parse().context("doc count")?),
    Some("bench") => {
      println!("{}", bench(&args[2], args.get(3).map(String::as_str))?);
      Ok(())
    }
    Some("local") => {
      println!("{}", local_baseline(Path::new(&args[2]))?);
      Ok(())
    }
    _ => anyhow::bail!("expected build <directory> <docs>, bench <base URL>, or local <directory>"),
  }
}
