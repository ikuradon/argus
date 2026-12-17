//! OpenSearch bench helper (on a copy of an index generation). Prints counts, timings and request bodies
//! only; `show` prints one event's content to the terminal for local reading and is never used to
//! write files.
//!
//! ostool bodies <snapshots> <queries.jsonl> <now> <limit>   JSONL: query string + exact OS bodies
//! ostool topauthor <snapshots>                               most frequent pubkey (hex)
//! ostool fields <generation dir>                             TSV: component, field, bytes
//! ostool publish <snapshots> <gens> <events> <interval_ms> <keep>
//! ostool oracle <snapshots> <queries.jsonl> <now> <outdir> <id>...
//! ostool show <snapshots> <hex id>

use std::{
  collections::{BTreeMap, HashMap},
  fs,
  io::Write,
  os::unix::fs::PermissionsExt,
  path::{Path, PathBuf},
  time::{Duration, Instant, SystemTime},
};

use argus_index::{CommitPayload, Fields, IndexDocument};
use argus_nostr::{Event, EventId, Filter, Pubkey, Sensitive, Signature};
use argus_os::{Context, Sort};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::{Value, json};
use tantivy::{
  DocAddress, Index, Searcher, Term, collector::TopDocs, merge_policy::NoMergePolicy,
  query::TermQuery, schema::IndexRecordOption,
};
use unicode_normalization::UnicodeNormalization;

fn current(root: &Path) -> u64 {
  fs::read_to_string(root.join("CURRENT"))
    .unwrap()
    .trim()
    .parse()
    .unwrap()
}

fn open(root: &Path) -> (Fields, Index, Searcher, CommitPayload) {
  let fields = Fields::default();
  let index = fields
    .open_snapshot(root.join(current(root).to_string()))
    .unwrap();
  let payload = CommitPayload::read(&index).unwrap();
  let searcher = index.reader().unwrap().searcher();
  (fields, index, searcher, payload)
}

fn alive(searcher: &Searcher) -> impl Iterator<Item = DocAddress> + '_ {
  searcher
    .segment_readers()
    .iter()
    .enumerate()
    .flat_map(|(ord, segment)| {
      (0..segment.max_doc())
        .filter(|doc| !segment.is_deleted(*doc))
        .map(move |doc| DocAddress::new(ord as u32, doc))
    })
}

fn top_author(searcher: &Searcher) -> String {
  let mut counts: HashMap<Vec<u8>, u64> = HashMap::new();
  for segment in searcher.segment_readers() {
    let column = segment.fast_fields().bytes("pubkey").unwrap().unwrap();
    let mut per_ord: HashMap<u64, u64> = HashMap::new();
    for doc in 0..segment.max_doc() {
      if segment.is_deleted(doc) {
        continue;
      }
      for ord in column.term_ords(doc) {
        *per_ord.entry(ord).or_default() += 1;
      }
    }
    for (ord, n) in per_ord {
      let mut bytes = Vec::new();
      column.ord_to_bytes(ord, &mut bytes).unwrap();
      *counts.entry(bytes).or_default() += n;
    }
  }
  let (key, _) = counts.into_iter().max_by_key(|(_, n)| *n).unwrap();
  key.iter().map(|b| format!("{b:02x}")).collect()
}

/// The query string a user would type for a queries.jsonl line.
fn query_string(q: &Value, author: &str) -> String {
  let leaf = |l: &Value| -> String {
    if let Some(w) = l.get("w") {
      w.as_str().unwrap().to_string()
    } else {
      format!("\"{}\"", l["p"].as_str().unwrap())
    }
  };
  let mut parts: Vec<String> = Vec::new();
  if q.get("author").is_some() {
    parts.push(format!("from:{author}"));
  }
  for l in q["all"].as_array().into_iter().flatten() {
    parts.push(leaf(l));
  }
  if let Some(any) = q.get("any").and_then(Value::as_array) {
    let any: Vec<_> = any.iter().map(leaf).collect();
    parts.push(if parts.is_empty() {
      any.join(" OR ")
    } else {
      format!("({})", any.join(" OR "))
    });
  }
  for l in q.get("not").and_then(Value::as_array).into_iter().flatten() {
    parts.push(format!("-{}", leaf(l)));
  }
  if let Some(k) = q.get("kind") {
    parts.push(format!("kind:{k}"));
  }
  parts.join(" ")
}

fn queries(path: &str) -> Vec<Value> {
  fs::read_to_string(path)
    .unwrap()
    .lines()
    .filter(|l| !l.trim().is_empty())
    .map(|l| serde_json::from_str(l).unwrap())
    .collect()
}

fn bodies(root: &Path, file: &str, now: u64, limit: usize) {
  let (_, _, searcher, payload) = open(root);
  let author = top_author(&searcher);
  let keys = BTreeMap::new();
  let context = Context {
    now,
    evaluated: now,
    keys: &keys,
  };
  let size = (2 * limit).max(20);
  let mut out = std::io::stdout().lock();
  for q in queries(file) {
    let text = query_string(&q, &author);
    let parsed = argus_query::parse(&text).unwrap();
    let translation =
      argus_os::translate(&parsed, &Filter::default(), &context, Some(payload.max_seq)).unwrap();
    for (mode, sort) in [("new", Sort::Newest), ("rel", Sort::Relevance)] {
      let body = argus_os::search_body(&translation, sort, size, None, None);
      let line = json!({
        "id": q["id"], "mode": mode, "q": text, "body": body,
        "count_body": {"query": translation.query},
        "leaves": translation.leaves.iter().map(|l| &l.text).collect::<Vec<_>>(),
      });
      writeln!(out, "{line}").unwrap();
    }
  }
}

fn field_sizes(dir: &Path) {
  let fields = Fields::default();
  let index = fields.open_snapshot(dir).unwrap();
  let searcher = index.reader().unwrap().searcher();
  let usage = searcher.space_usage().unwrap();
  let mut totals: BTreeMap<(String, String), u64> = BTreeMap::new();
  let mut add = |component: &str, field: &str, bytes: u64| {
    *totals
      .entry((component.to_string(), field.to_string()))
      .or_default() += bytes;
  };
  for segment in usage.segments() {
    for (name, per) in [
      ("termdict", segment.termdict()),
      ("postings", segment.postings()),
      ("positions", segment.positions()),
      ("fast", segment.fast_fields()),
      ("fieldnorm", segment.fieldnorms()),
    ] {
      for f in per.fields() {
        add(name, f.field_name(), f.total().get_bytes());
      }
    }
    add("store", "(data)", segment.store().data_usage().get_bytes());
    add(
      "store",
      "(offsets)",
      segment.store().offsets_usage().get_bytes(),
    );
    add("deletes", "-", segment.deletes().get_bytes());
  }
  println!("component\tfield\tbytes");
  for ((c, f), b) in &totals {
    println!("{c}\t{f}\t{b}");
  }
  println!("total\t-\t{}", usage.total().get_bytes());
  // Uncompressed share of each stored field (sampled), to split the compressed store.
  let mut stored: BTreeMap<String, u64> = BTreeMap::new();
  let mut n = 0u64;
  for (i, addr) in alive(&searcher).enumerate() {
    if i % 97 != 0 {
      continue;
    }
    n += 1;
    let doc: tantivy::TantivyDocument = searcher.doc(addr).unwrap();
    for (field, value) in doc.field_values() {
      let name = fields.schema.get_field_name(field).to_string();
      let v = serde_json::to_vec(&tantivy::schema::OwnedValue::from(value)).unwrap();
      *stored.entry(name).or_default() += v.len() as u64;
    }
  }
  for (f, b) in stored {
    println!("stored_sample_json\t{f}\t{b}");
  }
  println!("stored_sample_docs\t-\t{n}");
}

fn secret() -> Keypair {
  let secp = Secp256k1::new();
  Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([0x5a; 32]).unwrap())
}

fn resign(base: &Event, key: &Keypair, created_at: u64) -> Event {
  let secp = Secp256k1::new();
  let mut event = Event {
    id: EventId::from_bytes([0; 32]),
    pubkey: Pubkey::from_bytes(key.x_only_public_key().0.serialize()),
    sig: Signature::from_bytes([0; 64]),
    created_at,
    kind: base.kind,
    tags: base.tags.clone(),
    content: base.content.clone(),
  };
  event.id = event.compute_id();
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), key)
      .to_byte_array(),
  );
  event
}

fn unix() -> f64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .unwrap()
    .as_secs_f64()
}

/// New generations made of the copy's newest events (by seq), re-signed with a bench key so they
/// are new events, each with a fresh seq after the copy's max_seq.
fn publish(root: &Path, gens: u64, per: u64, interval: Duration, keep: u64) {
  let (fields, _, searcher, payload) = open(root);
  let base_batch = payload.batch;
  let need = (gens * per) as usize;
  let mut newest: Vec<(u64, DocAddress)> = Vec::new();
  for (ord, segment) in searcher.segment_readers().iter().enumerate() {
    let seq = segment.fast_fields().u64("seq").unwrap();
    for doc in 0..segment.max_doc() {
      if !segment.is_deleted(doc) {
        newest.push((seq.first(doc).unwrap(), DocAddress::new(ord as u32, doc)));
      }
    }
  }
  newest.sort_unstable_by_key(|(s, _)| std::cmp::Reverse(*s));
  newest.truncate(need);
  newest.reverse();
  let mut source = Vec::with_capacity(need);
  for (_, addr) in &newest {
    source.push(fields.stored_indexed_event(&searcher, *addr).unwrap());
  }
  drop(searcher);
  let key = secret();
  let mut seq = payload.max_seq;
  let mut batch = current(root);
  let mut made: Vec<u64> = Vec::new();
  let mut next = Instant::now();
  for g in 0..gens {
    next += interval;
    let started = Instant::now();
    let prev = root.join(batch.to_string());
    let new_batch = batch + 1;
    let target = root.join(new_batch.to_string());
    assert!(
      std::process::Command::new("cp")
        .arg("-al")
        .arg(&prev)
        .arg(&target)
        .status()
        .unwrap()
        .success()
    );
    for lock in [".tantivy-writer.lock", ".tantivy-meta.lock"] {
      let _ = fs::remove_file(target.join(lock));
    }
    let index = Index::open_in_dir(&target).unwrap();
    fields.register(&index).unwrap();
    let mut writer = index
      .writer_with_num_threads::<IndexDocument>(1, 50_000_000)
      .unwrap();
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let created = unix() as u64;
    let mut ids = Vec::new();
    for i in 0..per {
      let mut input = source[(g * per + i) as usize].clone();
      input.event = resign(&input.event, &key, created);
      seq += 1;
      ids.push(input.event.id.to_hex());
      writer
        .add_document(fields.document(&input, seq, seq).unwrap())
        .unwrap();
    }
    let new_payload = CommitPayload {
      batch: new_batch,
      max_seq: seq,
      ..payload.clone()
    };
    let mut commit = writer.prepare_commit().unwrap();
    commit.set_payload(&serde_json::to_string(&new_payload).unwrap());
    commit.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    for file in ["meta.json", ".managed.json"] {
      fs::set_permissions(target.join(file), fs::Permissions::from_mode(0o644)).unwrap();
    }
    for lock in [".tantivy-writer.lock", ".tantivy-meta.lock"] {
      let _ = fs::remove_file(target.join(lock));
    }
    // Panoptes dates the retired generation's directory at publication.
    let tmp = root.join("CURRENT.tmp");
    fs::write(&tmp, format!("{new_batch}\n")).unwrap();
    fs::rename(&tmp, root.join("CURRENT")).unwrap();
    let published = unix();
    fs::File::open(&prev)
      .unwrap()
      .set_modified(SystemTime::now())
      .unwrap();
    made.push(new_batch);
    while made.len() as u64 > keep {
      let old = made.remove(0);
      if old != base_batch {
        fs::remove_dir_all(root.join(old.to_string())).unwrap();
      }
    }
    println!(
      "{}",
      json!({"batch": new_batch, "max_seq": seq, "events": per, "published": published,
             "build_ms": started.elapsed().as_secs_f64() * 1000.0, "created_at": created,
             "ids": ids})
    );
    batch = new_batch;
    std::thread::sleep(next.saturating_duration_since(Instant::now()));
  }
}

/// Folded text for the substring oracle: NFKC, lowercase, katakana to hiragana, no variation
/// selectors, whitespace runs as one space.
fn fold(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut space = false;
  for c in text.nfkc().flat_map(char::to_lowercase) {
    if c == '\u{fe0e}' || c == '\u{fe0f}' {
      continue;
    }
    if c.is_whitespace() {
      if !space && !out.is_empty() {
        out.push(' ');
      }
      space = true;
      continue;
    }
    space = false;
    let c = match c {
      '\u{30a1}'..='\u{30f6}' => char::from_u32(c as u32 - 0x60).unwrap(),
      _ => c,
    };
    out.push(c);
  }
  out
}

/// Folded-substring match sets (AND of `all`, OR of `any`, minus `not`, kind) of the listed
/// queries over every alive, unexpired document; one file of hex ids per query.
fn oracle(root: &Path, file: &str, now: u64, outdir: &Path, ids: &[String]) {
  let (fields, _, searcher, _) = open(root);
  let author = top_author(&searcher);
  let leaves = |q: &Value, k: &str| -> Vec<String> {
    q.get(k)
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .map(|l| fold(l.get("w").or(l.get("p")).unwrap().as_str().unwrap()))
      .collect()
  };
  let qs: Vec<_> = queries(file)
    .into_iter()
    .filter(|q| ids.iter().any(|i| i == q["id"].as_str().unwrap()))
    .map(|q| {
      (
        q["id"].as_str().unwrap().to_string(),
        leaves(&q, "all"),
        leaves(&q, "any"),
        leaves(&q, "not"),
        q.get("kind").and_then(Value::as_u64),
        q.get("author").is_some(),
      )
    })
    .collect();
  fs::create_dir_all(outdir).unwrap();
  let mut files: Vec<_> = qs
    .iter()
    .map(|q| {
      std::io::BufWriter::new(fs::File::create(outdir.join(format!("{}.oracle", q.0))).unwrap())
    })
    .collect();
  for addr in alive(&searcher) {
    let event = fields.stored_event(&searcher, addr).unwrap();
    if event.tags.iter().any(|t| {
      t.first().is_some_and(|n| n == "expiration")
        && t
          .get(1)
          .and_then(|v| v.parse::<u64>().ok())
          .is_some_and(|e| e <= now)
    }) {
      continue;
    }
    let text = fold(event.content.expose());
    let pk = event.pubkey.to_hex();
    for (i, (_, all, any, not, kind, by_author)) in qs.iter().enumerate() {
      if kind.is_some_and(|k| k != u64::from(event.kind)) || (*by_author && pk != author) {
        continue;
      }
      if all.iter().all(|l| text.contains(l.as_str()))
        && (any.is_empty() || any.iter().any(|l| text.contains(l.as_str())))
        && !not.iter().any(|l| text.contains(l.as_str()))
      {
        writeln!(files[i], "{}", event.id.to_hex()).unwrap();
      }
    }
  }
}

fn show(root: &Path, id: &str) {
  let (fields, _, searcher, _) = open(root);
  let id: EventId = id.parse().unwrap();
  let query = TermQuery::new(
    Term::from_field_bytes(fields.id, id.as_bytes()),
    IndexRecordOption::Basic,
  );
  for (_, addr) in searcher
    .search(&query, &TopDocs::with_limit(1).order_by_score())
    .unwrap()
  {
    let e = fields.stored_event(&searcher, addr).unwrap();
    println!(
      "kind={} created_at={}\n{}",
      e.kind,
      e.created_at,
      e.content.expose()
    );
  }
}

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let root = PathBuf::from(&args[2]);
  match args[1].as_str() {
    "bodies" => bodies(
      &root,
      &args[3],
      args[4].parse().unwrap(),
      args[5].parse().unwrap(),
    ),
    "topauthor" => println!("{}", top_author(&open(&root).2)),
    "fields" => field_sizes(&root),
    "publish" => publish(
      &root,
      args[3].parse().unwrap(),
      args[4].parse().unwrap(),
      Duration::from_millis(args[5].parse().unwrap()),
      args[6].parse().unwrap(),
    ),
    "oracle" => oracle(
      &root,
      &args[3],
      args[4].parse().unwrap(),
      Path::new(&args[5]),
      &args[6..],
    ),
    "show" => show(&root, &args[3]),
    other => panic!("unknown command {other}"),
  }
  let _ = Sensitive::new(());
}
