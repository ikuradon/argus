//! Schema 2 at review scale (docs/history/schema2.md, measurements). Synthetic kind 5 events with about
//! 2.1 `e` targets each go through the real write path minus events.redb and signatures: the redb
//! reads of the writer's `View::for_events`, `argus_rules::Batch`, the receipt the writer adds,
//! `MetaDb::record` and `prune_through`, one durable commit per batch. `MetaDb` sizes its cache
//! from the container memory, so run it under a memory limit to see the cache the server would
//! use, e.g. `systemd-run --user --scope -p MemoryMax=1G -p MemorySwapMax=0 ...`.
//!
//! Then: the local set of one 15-minute kind 5 window (`Snapshot::kind5_window`), tombstone lookups
//! as post admission does them (`Snapshot::id_tombstone`, half hits, half misses), and the daily
//! export (`Snapshot::export`, the rows `backup.rs` writes).
//!
//! Usage: `schema2-bench <dir> <deletions> [batch]`, or `schema2-bench migrate <schema 1 file>
//! <new file>` to time `argus_meta::migrate` (the core of `argus meta-migrate`).

use std::{
  fs::{self, File},
  io::{BufWriter, Write},
  path::Path,
  time::Instant,
};

use argus_meta::{BatchRecord, MetaDb};
use argus_nostr::{Event, EventId};
use argus_proto::{Annotations, Judged, SourceId, SourcedEvent, Verdict, Version, Via};
use argus_rules::{Batch, Input, MetaOp, Operation, State};

const START: u64 = 1_640_000_000;

/// splitmix64.
struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = self.0;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
  }

  fn bytes32(&mut self) -> [u8; 32] {
    let mut out = [0; 32];
    for chunk in out.chunks_mut(8) {
      chunk.copy_from_slice(&self.next().to_le_bytes());
    }
    out
  }
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One kind 5 event with 1 to 4 `e` targets: 35 %, 35 %, 15 %, 15 %, so 2.1 on average.
fn deletion(rng: &mut Rng, index: u64, authors: &[[u8; 32]]) -> Event {
  let targets = match rng.next() % 20 {
    0..7 => 1,
    7..14 => 2,
    14..17 => 3,
    _ => 4,
  };
  let id = rng.bytes32();
  let signer = authors[(rng.next() % authors.len() as u64) as usize];
  let tags: Vec<Vec<String>> = (0..targets)
    .map(|_| vec!["e".into(), hex(&rng.bytes32())])
    .chain([vec!["k".into(), "7".into()]])
    .collect();
  serde_json::from_value(serde_json::json!({
    "id": hex(&id),
    "pubkey": hex(&signer),
    // About 12 deletions per second of history.
    "created_at": START + index / 12,
    "kind": 5,
    "tags": tags,
    "content": "",
    "sig": hex(&[id, signer].concat()),
  }))
  .expect("synthetic event")
}

fn judged(event: Event, source: &SourceId) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      received_at: event.created_at,
      acquisition_started_at: Some(event.created_at),
      event,
      source_id: source.clone(),
      via: Via::RelayBackfill,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Annotations::new(),
    judge_version: 1,
  }
}

fn peak_rss_mb() -> u64 {
  fs::read_to_string("/proc/self/status")
    .ok()
    .and_then(|status| {
      status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().trim_end_matches(" kB").parse::<u64>().ok())
    })
    .map_or(0, |kb| kb >> 10)
}

fn migrate(from: &Path, to: &Path) {
  let started = Instant::now();
  let migration = argus_meta::migrate(from, to).expect("migrate");
  println!(
    "migrate_s={:.1} old_mb={} new_mb={} deletions={} kind5_rows={} id_tombstones={} receipts_moved={} peak_rss_mb={}",
    started.elapsed().as_secs_f64(),
    fs::metadata(from).expect("stat").len() >> 20,
    fs::metadata(to).expect("stat").len() >> 20,
    migration.deletions,
    migration.counts.kind5,
    migration.counts.id_tombstones,
    migration.kind5_receipts_moved,
    peak_rss_mb()
  );
}

fn main() {
  let args: Vec<String> = std::env::args().collect();
  if let [_, mode, from, to] = args.as_slice()
    && mode == "migrate"
  {
    return migrate(Path::new(from), Path::new(to));
  }
  let [_, dir, deletions, rest @ ..] = args.as_slice() else {
    panic!("usage: schema2-bench <dir> <deletions> [batch]");
  };
  let deletions: u64 = deletions.parse().expect("deletions");
  let batch: u64 = rest
    .first()
    .map_or(1_000, |batch| batch.parse().expect("batch"));
  let dir = Path::new(dir);
  let path = dir.join("meta.redb");
  let db = MetaDb::create(&path).expect("create");
  let source = SourceId::new("yabu".into());
  let mut rng = Rng(7);
  let authors: Vec<_> = (0..50_000).map(|_| rng.bytes32()).collect();
  println!(
    "cache_bytes={} memory_limit_bytes={:?}",
    argus_meta::cache_bytes(),
    argus_meta::memory_limit()
  );

  let started = Instant::now();
  let mut mark = Instant::now();
  let (mut done, mut number, mut targets) = (0, 0, 0u64);
  let mut probes = Vec::new();
  while done < deletions {
    let events: Vec<Judged> = (done..(done + batch).min(deletions))
      .map(|index| judged(deletion(&mut rng, index, &authors), &source))
      .collect();
    // The redb reads of `View::for_events` for an accepted kind 5 (events.redb left out: no target
    // is indexed here).
    let snapshot = db.read().expect("read");
    let mut state = State::default();
    let now = START + done / 12;
    for judged in &events {
      let event = &judged.sourced.event;
      if let Some(exclusion) = snapshot.exclusion(event.id).expect("exclusion") {
        state.exclusions.insert(event.id, exclusion);
      }
      if let Some(removal) = snapshot.removal(event.id, &source, now).expect("removal") {
        state.removals.insert((event.id, source.clone()), removal);
      }
      if snapshot
        .kind5(&source, event.created_at, event.id)
        .expect("kind5")
        .is_some()
      {
        state
          .kind5
          .insert((source.clone(), event.id), event.created_at);
      }
    }
    drop(snapshot);
    let mut operations = {
      let mut batch = Batch::new(&state);
      for judged in &events {
        batch.apply(Input::Judged(judged), now);
      }
      batch.into_operations()
    };
    for operation in &operations {
      if let Operation::Meta(MetaOp::IdTombstone { id, signer, .. }) = operation {
        targets += 1;
        if probes.len() < 1_000_000 && targets % 8 == 0 {
          probes.push((*id, *signer));
        }
      }
    }
    // The receipt the writer adds for every accepted event that did not come from the spool.
    for judged in &events {
      let event = &judged.sourced.event;
      operations.push(Operation::Meta(MetaOp::Receipt {
        id: event.id,
        source: source.clone(),
        kind: event.kind,
        created_at: event.created_at,
        acquisition_started_at: judged.sourced.acquisition_started_at,
        relay_backfill: true,
      }));
    }
    number += 1;
    db.record(&BatchRecord {
      number,
      base_seq: 0,
      operations,
    })
    .expect("record");
    db.prune_through(number).expect("prune");
    let before = done;
    done += events.len() as u64;
    if done / 100_000 != before / 100_000 || done == deletions {
      let window = done - (before / 100_000) * 100_000;
      println!(
        "deletions={done} elapsed_s={:.1} rate_per_s={:.0} overall_per_s={:.0} file_mb={} rss_mb={}",
        started.elapsed().as_secs_f64(),
        window as f64 / mark.elapsed().as_secs_f64(),
        done as f64 / started.elapsed().as_secs_f64(),
        fs::metadata(&path).expect("stat").len() >> 20,
        peak_rss_mb()
      );
      mark = Instant::now();
    }
  }
  let total = started.elapsed();

  let snapshot = db.read().expect("read");
  let counts = snapshot.counts().expect("counts");
  // The kind 5 local set of one 15-minute window in the middle of the history.
  let since = START + deletions / 24;
  let mut windows = Vec::new();
  let mut hits = 0;
  for _ in 0..3 {
    let read = Instant::now();
    let items = snapshot
      .kind5_window(&source, since, since + 899, &|| false)
      .expect("window")
      .expect("not stopped");
    windows.push(read.elapsed().as_secs_f64() * 1e3);
    hits = items.len();
  }
  // Post admission: one tombstone lookup by (id, author); half hit, half miss.
  let lookups = Instant::now();
  let mut found = 0;
  for (index, (id, signer)) in probes.iter().enumerate() {
    let id = if index % 2 == 1 {
      let mut bytes = *id.as_bytes();
      bytes[0] ^= 0xff;
      EventId::from_bytes(bytes)
    } else {
      *id
    };
    found += u64::from(snapshot.id_tombstone(id, *signer).expect("get").is_some());
  }
  let lookup_us = lookups.elapsed().as_secs_f64() * 1e6 / probes.len().max(1) as f64;
  // The daily export: the rows `backup.rs` writes, one JSON object per line.
  let export = dir.join("meta-export.jsonl");
  let exporting = Instant::now();
  let mut rows = 0u64;
  {
    let mut out = BufWriter::new(File::create(&export).expect("export"));
    snapshot
      .export(|op| {
        serde_json::to_writer(&mut out, &op)?;
        out.write_all(b"\n")?;
        rows += 1;
        Ok(())
      })
      .expect("export");
    out.flush().expect("flush");
  }
  let export_s = exporting.elapsed().as_secs_f64();
  let file = fs::metadata(&path).expect("stat").len();
  println!(
    "total_s={:.1} average_per_s={:.0} file_mb={} bytes_per_deletion={:.0} id_tombstones={} kind5_rows={} targets={targets}",
    total.as_secs_f64(),
    deletions as f64 / total.as_secs_f64(),
    file >> 20,
    file as f64 / deletions as f64,
    counts.id_tombstones,
    counts.kind5
  );
  println!(
    "window_ms={windows:.2?} window_hits={hits} lookups={} found={found} lookup_us={lookup_us:.2}",
    probes.len()
  );
  println!(
    "export_rows={rows} export_mb={} export_s={export_s:.1} peak_rss_mb={}",
    fs::metadata(&export).expect("stat").len() >> 20,
    peak_rss_mb()
  );
}
