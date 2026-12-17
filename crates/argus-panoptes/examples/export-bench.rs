//! Export a `meta.redb` that `schema2-bench` built, with the daily export's code, for the
//! measurements of docs/history/meta-export.md. The store id is the one of the data directory that the
//! export is then restored into.
//!
//! Usage: `export-bench <meta.redb> <backup dir> <store id>`.

use std::{fs, path::Path, time::Instant};

use argus_meta::MetaDb;
use argus_panoptes::{ExportJob, Outcome};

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

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let [_, meta, backup, store_id] = args.as_slice() else {
    panic!("usage: export-bench <meta.redb> <backup dir> <store id>");
  };
  let db = MetaDb::open(meta).expect("open");
  let started = Instant::now();
  let snapshot = db.read().expect("read");
  let snapshot_us = started.elapsed().as_micros();
  let day = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .expect("clock")
    .as_secs()
    / 86_400;
  let job = ExportJob::new(Path::new(backup), day, snapshot, store_id.clone(), 0);
  let started = Instant::now();
  let Outcome::Exported { manifest, .. } = job.run(&|| false).expect("export") else {
    panic!("nothing asked to stop");
  };
  println!(
    "export_s={:.1} snapshot_us={snapshot_us} bytes={} rows={} peak_rss_mb={}",
    started.elapsed().as_secs_f64(),
    manifest.size,
    manifest.rows.total(),
    peak_rss_mb()
  );
  println!("file={}", manifest.file);
}
