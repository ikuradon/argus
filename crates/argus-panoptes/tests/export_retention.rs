//! Which export generations are kept (D49): 7 newest, and 4 older ones that were the first of their
//! ISO week. Real exports on chosen days, so week boundaries and gaps are exact.

use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path};

use argus_meta::MetaDb;
use argus_nostr::{EventId, Pubkey};
use argus_panoptes::{ExportJob, GenerationKind, Manifest, Outcome};
use argus_rules::MetaOp;

/// A Monday (UNIX day 0 was a Thursday).
const MONDAY: u64 = 4 + 7 * 2_900;

fn store(dir: &Path, rows: u8) -> MetaDb {
  let db = MetaDb::create(dir.join(format!("meta-{rows}.redb"))).unwrap();
  db.initialize(
    "store-a",
    0,
    (0..rows).map(|n| {
      Ok(MetaOp::IdTombstone {
        id: EventId::from_bytes([n; 32]),
        signer: Pubkey::from_bytes([n; 32]),
        created_at: n.into(),
      })
    }),
  )
  .unwrap();
  db
}

fn export(backup: &Path, day: u64, db: &MetaDb, store: &str) -> Manifest {
  let job = ExportJob::new(backup, day, db.read().unwrap(), store.into(), 0);
  match job.run(&|| false).unwrap() {
    Outcome::Exported {
      manifest,
      retention,
    } => {
      assert!(retention.is_none(), "{retention:?}");
      *manifest
    }
    Outcome::Stopped => panic!("nothing asked to stop"),
  }
}

fn names(dir: &Path) -> Vec<String> {
  let mut names: Vec<String> = fs::read_dir(dir)
    .unwrap()
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .collect();
  names.sort();
  names
}

/// The days after [`MONDAY`] that have a generation, each checked to be a complete pair.
fn kept(dir: &Path) -> Vec<u64> {
  let mut files = BTreeMap::<u64, Vec<String>>::new();
  for name in names(dir) {
    let day: u64 = name
      .split('-')
      .nth(1)
      .and_then(|day| day.parse().ok())
      .unwrap_or_else(|| panic!("unexpected file {name}"));
    files.entry(day - MONDAY).or_default().push(name);
  }
  for names in files.values() {
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names[0].ends_with(".jsonl.zst"), "{names:?}");
    assert!(names[1].ends_with(".manifest.json"), "{names:?}");
  }
  files.into_keys().collect()
}

#[test]
fn the_first_of_each_week_stays_as_weekly_across_gaps() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let db = store(root.path(), 3);
  // Week 0 whole; week 1 starts on its Wednesday; week 2 has none; week 3 only its Sunday; week 4
  // whole; week 5 two days.
  let days = (0..7).chain([9, 10, 27]).chain(28..35).chain([35, 36]);
  let weekly: Vec<u64> = days
    .filter(|&day| {
      export(&backup, MONDAY + day, &db, "store-a").generation_kind == GenerationKind::Weekly
    })
    .collect();
  assert_eq!(weekly, [0, 9, 27, 28, 35]);
  // 30..=36 are the seven newest; 28, 27, 9 and 0 are the four newest weekly ones before them.
  assert_eq!(kept(&backup), [0, 9, 27, 28, 30, 31, 32, 33, 34, 35, 36]);

  for day in 42..48 {
    export(&backup, MONDAY + day, &db, "store-a");
  }
  // 36 is the oldest of the seven newest. 35 joined the weekly ones, so 0 left.
  assert_eq!(kept(&backup), [9, 27, 28, 35, 36, 42, 43, 44, 45, 46, 47]);
  export(&backup, MONDAY + 48, &db, "store-a");
  // 36 was a daily one and leaves with the daily window.
  assert_eq!(kept(&backup), [9, 27, 28, 35, 42, 43, 44, 45, 46, 47, 48]);
}

#[test]
fn a_day_exported_again_replaces_its_generation_once_the_new_one_is_complete() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let first = export(&backup, MONDAY, &store(root.path(), 3), "store-a");
  let second = export(&backup, MONDAY, &store(root.path(), 4), "store-a");
  assert_ne!(first.file, second.file);
  assert_eq!(second.generation_kind, GenerationKind::Weekly);
  assert_eq!(second.rows.id_tombstone, 4);
  assert_eq!(
    names(&backup),
    [second.file.clone(), manifest_name(&second)]
  );
  // The same bytes again keep the same names.
  let again = export(&backup, MONDAY, &store(root.path(), 5), "store-a");
  let same = {
    let db = MetaDb::open(root.path().join("meta-5.redb")).unwrap();
    export(&backup, MONDAY, &db, "store-a")
  };
  assert_eq!(again.file, same.file);
  assert_eq!(names(&backup), [same.file.clone(), manifest_name(&same)]);
}

fn manifest_name(manifest: &Manifest) -> String {
  manifest.file.replace(".jsonl.zst", ".manifest.json")
}

#[test]
fn another_stores_generations_are_neither_replaced_nor_its_week() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let db = store(root.path(), 3);
  let old = export(&backup, MONDAY, &db, "store-a");
  // A store started again in an empty data directory, on the same day and on the next.
  let fresh = export(&backup, MONDAY, &store(root.path(), 4), "store-b");
  assert!(names(&backup).contains(&old.file));
  assert_eq!(fresh.generation_kind, GenerationKind::Weekly);
  let next = export(&backup, MONDAY + 1, &db, "store-a");
  assert_eq!(next.generation_kind, GenerationKind::Daily);
}

#[test]
fn a_stopped_export_leaves_nothing_and_the_next_one_clears_what_a_kill_left() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let db = store(root.path(), 3);
  let before = export(&backup, MONDAY, &db, "store-a");
  let complete = names(&backup);
  let job = ExportJob::new(&backup, MONDAY + 1, db.read().unwrap(), "store-a".into(), 0);
  assert!(matches!(job.run(&|| true).unwrap(), Outcome::Stopped));
  assert_eq!(names(&backup), complete);

  // A temporary file, a data file without a manifest and a manifest without its data.
  for name in [
    ".export-abc123.tmp",
    "meta-0000020000-0123456789ab.jsonl.zst",
    "meta-0000020001-0123456789ab.manifest.json",
  ] {
    fs::write(backup.join(name), b"x").unwrap();
  }
  let after = export(&backup, MONDAY + 1, &db, "store-a");
  let mut expected = vec![
    before.file.clone(),
    manifest_name(&before),
    after.file.clone(),
    manifest_name(&after),
  ];
  expected.sort();
  assert_eq!(names(&backup), expected);
}

#[test]
fn the_export_a_restore_read_stays_until_a_later_run() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let source = export(&backup, MONDAY, &store(root.path(), 3), "store-a");
  let db = store(root.path(), 4);
  // The run after the restore has committed one more batch.
  let job = ExportJob::new(&backup, MONDAY, db.read().unwrap(), "store-a".into(), 1)
    .keeping(Some(&backup.join(&source.file)));
  let Outcome::Exported { manifest, .. } = job.run(&|| false).unwrap() else {
    panic!("nothing asked to stop");
  };
  assert_eq!(names(&backup).len(), 4);
  assert!(backup.join(&source.file).is_file());
  assert!(backup.join(manifest_name(&source)).is_file());
  // The next day's run keeps one generation of each day.
  export(&backup, MONDAY + 1, &db, "store-a");
  assert_eq!(kept(&backup), [0, 1]);
  assert!(backup.join(&manifest.file).is_file());
}

#[test]
fn the_generation_just_written_stays_when_the_clock_went_back() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let db = store(root.path(), 3);
  for day in 20..28 {
    export(&backup, MONDAY + day, &db, "store-a");
  }
  // The same week as day 14 to 20, so not its first: only being new keeps it.
  export(&backup, MONDAY + 15, &db, "store-a");
  export(&backup, MONDAY + 16, &db, "store-a");
  let days = kept(&backup);
  assert!(days.contains(&16), "{days:?}");
}

/// A file an operator left under a generation's name, which ingest may not open.
#[test]
fn a_manifest_that_cannot_be_read_neither_stops_the_export_nor_is_removed() {
  let root = tempfile::tempdir().unwrap();
  let backup = root.path().join("backup");
  let db = store(root.path(), 3);
  let first = export(&backup, MONDAY, &db, "store-a");
  let manifest = backup.join(first.file.replace(".jsonl.zst", ".manifest.json"));
  fs::set_permissions(&manifest, fs::Permissions::from_mode(0o000)).unwrap();
  for day in 1..14 {
    export(&backup, MONDAY + day, &db, "store-a");
  }
  assert!(manifest.is_file() && backup.join(&first.file).is_file());
}
