//! Requests to vanish (NIP-62) in the store: everything of the author up to the time goes, stays
//! out from every source, and is still out after a restart and a restore.

use std::{collections::BTreeMap, num::NonZeroUsize, path::Path, time::Duration};

use argus_meta::MetaDb;
use argus_nostr::{Address, Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, Recovery, Startup, Writer, events_copy, newest_export};
use argus_proto::{ExclusionReason, Judged, SourcedEvent, Verdict, Version, Via};
use argus_rules::Denylist;

const NOW: u64 = 1_700_000_000;
const CUTOFF: u64 = NOW - 500;

fn id(n: u64) -> EventId {
  let mut bytes = [7; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  EventId::from_bytes(bytes)
}

fn author(n: u8) -> Pubkey {
  Pubkey::from_bytes([n; 32])
}

fn judged(n: u64, by: u8, kind: u16, at: u64, tags: &[[String; 2]], from: &str) -> Judged {
  Judged {
    sourced: SourcedEvent {
      version: Version,
      event: Event {
        id: id(n),
        pubkey: author(by),
        created_at: at,
        kind,
        tags: tags.iter().map(|tag| tag.to_vec()).collect(),
        content: Sensitive::new(format!("note {n}")),
        sig: Signature::from_bytes([0; 64]),
      },
      source_id: Sensitive::new(from.into()),
      received_at: NOW,
      acquisition_started_at: Some(NOW),
      via: Via::Live,
      exact_id: false,
    },
    verdict: Verdict::Accept,
    annotations: Default::default(),
    judge_version: 1,
  }
}

fn open(root: &Path, recovery: Recovery<'_>, metrics: &Metrics) -> Box<Writer> {
  let Startup::Ready(writer) = Writer::open(
    Options {
      root: root.join("data"),
      backup: root.join("backup"),
    },
    recovery,
    metrics,
  )
  .unwrap() else {
    panic!("the writer entered safe mode");
  };
  writer
}

fn commit(writer: &mut Writer, events: Vec<Judged>, metrics: &Metrics) {
  let changes = Changes {
    events,
    ..Changes::default()
  };
  writer.commit(changes, NOW, metrics).unwrap();
}

fn request(writer: &mut Writer, by: u8, at: u64, events: Vec<Judged>, metrics: &Metrics) {
  let changes = Changes {
    events,
    vanish: BTreeMap::from([(author(by), at)]),
    ..Changes::default()
  };
  writer.commit(changes, NOW, metrics).unwrap();
}

/// Maintenance passes of `limit` until nothing waits; how many.
fn maintain(writer: &mut Writer, limit: usize, metrics: &Metrics) -> usize {
  let list = Denylist::default();
  let limit = NonZeroUsize::new(limit).unwrap();
  for pass in 1..100 {
    let more = writer
      .maintain(&list, 1, NOW, limit, &|| false, metrics)
      .unwrap();
    if !more && !writer.vanish_pending() {
      return pass;
    }
  }
  panic!("maintenance does not end");
}

fn stored(writer: &Writer) -> Vec<u64> {
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  (0..64)
    .filter(|&n| reader.contains(id(n)).unwrap())
    .collect()
}

fn metrics() -> Metrics {
  Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap()
}

/// Author 1: posts 0..10 (one second apart, up to the cutoff at 9), one after it (10), a profile
/// (11), a follow list (12), an article (13). Author 2: posts 20..25.
fn seed(writer: &mut Writer, metrics: &Metrics) {
  let d = ["d".to_owned(), "x".to_owned()];
  let mut events: Vec<_> = (0..10)
    .map(|n| judged(n, 1, 1, CUTOFF - 9 + n, &[], "relay-a"))
    .collect();
  events.extend([
    judged(10, 1, 1, CUTOFF + 1, &[], "relay-a"),
    judged(11, 1, 0, CUTOFF - 1, &[], "relay-a"),
    judged(12, 1, 3, CUTOFF - 1, &[], "relay-a"),
    judged(13, 1, 30023, CUTOFF - 1, &[d], "relay-a"),
  ]);
  events.extend((20..25).map(|n| judged(n, 2, 1, CUTOFF - 5, &[], "relay-a")));
  commit(writer, events, metrics);
}

const LEFT: [u64; 6] = [10, 20, 21, 22, 23, 24];

#[test]
fn everything_up_to_the_time_goes_and_stays_out() {
  let root = tempfile::tempdir().unwrap();
  let metrics = metrics();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  seed(&mut writer, &metrics);
  // Deletions of both authors before it: their tombstones.
  let e = |n| ["e".to_owned(), id(n).to_hex()];
  let a = ["a".to_owned(), format!("30023:{}:y", author(1).to_hex())];
  commit(
    &mut writer,
    vec![
      judged(40, 1, 5, CUTOFF - 2000, &[e(50), a.clone()], "relay-a"),
      judged(44, 1, 5, CUTOFF - 1, &[e(54)], "relay-a"),
      judged(41, 1, 5, CUTOFF + 5, &[e(51)], "relay-a"),
      judged(42, 2, 5, CUTOFF - 1, &[e(52)], "relay-a"),
    ],
    &metrics,
  );

  let requests = BTreeMap::from([(author(1), CUTOFF), (author(9), CUTOFF)]);
  let plan = writer.vanish_plan(&requests, &|| false).unwrap().unwrap();
  assert_eq!((plan.events, plan.authors, plan.largest), (13, 1, 13));
  assert_eq!(stored(&writer).len(), 19, "counting removes nothing");

  // An event that came with the request, of the same batch, is refused already.
  let same_batch = judged(14, 1, 1, CUTOFF - 3, &[], "relay-b");
  request(&mut writer, 1, CUTOFF, vec![same_batch], &metrics);
  assert!(writer.vanish_pending());
  assert_eq!(stored(&writer).len(), 19);
  assert!(maintain(&mut writer, 4, &metrics) >= 4, "in limited steps");
  assert_eq!(stored(&writer), LEFT);
  assert_eq!(metrics.ingest_vanish_removed_total.get(), 13);

  // The mirror is told of each removal.
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  let page = reader.page(0, 10_000, usize::MAX).unwrap().unwrap();
  assert_eq!(page.deletes.len(), 13);
  drop(reader);

  // From any source, known or new, and an earlier request changes nothing.
  request(&mut writer, 1, CUTOFF - 100, vec![], &metrics);
  commit(
    &mut writer,
    vec![
      judged(3, 1, 1, CUTOFF - 6, &[], "relay-b"),
      judged(11, 1, 0, CUTOFF - 1, &[], "relay-b"),
      judged(30, 1, 1, CUTOFF, &[], "relay-b"),
      judged(31, 1, 0, CUTOFF - 200, &[], "relay-b"),
      // A deletion from before: its ID is recorded, its target is not.
      judged(43, 1, 5, CUTOFF - 1, &[e(53)], "relay-b"),
      judged(10, 1, 1, CUTOFF + 1, &[], "relay-b"),
      // A profile made after it counts, though it is the only version now.
      judged(32, 1, 0, CUTOFF + 9, &[], "relay-b"),
    ],
    &metrics,
  );
  let mut left = LEFT.to_vec();
  left.push(32);
  assert_eq!(stored(&writer), left);
  writer.close().unwrap();

  let db = MetaDb::open(root.path().join("data/meta.redb")).unwrap();
  let meta = db.read().unwrap();
  assert_eq!(
    meta.vanished().unwrap(),
    BTreeMap::from([(author(1), (CUTOFF, true))])
  );
  for n in [0, 3, 11, 13, 14, 30, 31] {
    let exclusion = meta.exclusion(id(n)).unwrap().unwrap();
    assert_eq!(exclusion.reason, ExclusionReason::Tombstoned, "{n}");
    assert!(!exclusion.reversible);
  }
  // What named the author up to then is dropped; the later deletion and the other author's stay, and
  // so does one so close that its target may be dated after the request.
  let mut tombstones: Vec<_> = meta
    .id_tombstones()
    .unwrap()
    .map(|row| row.unwrap())
    .collect();
  tombstones.sort_unstable();
  let mut expected = vec![
    (id(51), author(1), CUTOFF + 5),
    (id(52), author(2), CUTOFF - 1),
    (id(54), author(1), CUTOFF - 1),
  ];
  expected.sort_unstable();
  assert_eq!(tombstones, expected);
  assert_eq!(meta.address_tombstones().unwrap().count(), 0);
  let article: Address = format!("30023:{}:x", author(1).to_hex()).parse().unwrap();
  assert!(meta.replacement(&article).unwrap().is_none());
  let source = Sensitive::new("relay-b".into());
  assert!(meta.kind5(&source, CUTOFF - 1, id(43)).unwrap().is_some());
}

#[test]
fn a_stop_halfway_and_every_restore_keep_it() {
  let root = tempfile::tempdir().unwrap();
  let metrics = metrics();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  seed(&mut writer, &metrics);
  let copy = writer.start_events_copy(|| false).unwrap();
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(copy.finish(&metrics).is_some());

  // The request is durable, the removals stop halfway.
  request(&mut writer, 1, CUTOFF, vec![], &metrics);
  let one = NonZeroUsize::new(5).unwrap();
  let list = Denylist::default();
  assert!(
    writer
      .maintain(&list, 1, NOW, one, &|| false, &metrics)
      .unwrap()
  );
  assert_eq!(stored(&writer).len(), 14);
  writer.close().unwrap();
  let mut writer = open(root.path(), Recovery::Normal, &metrics);
  assert!(writer.vanish_pending());
  maintain(&mut writer, 1000, &metrics);
  assert_eq!(stored(&writer), LEFT);
  assert!(writer.backup(NOW / 86_400, &|| false, &metrics));
  writer.close().unwrap();

  // An older copy of the events holds the posts; the journal archive removes them again.
  let data = root.path().join("data");
  std::fs::remove_file(data.join("events.redb")).unwrap();
  let copies = events_copy::copies(&root.path().join("backup/events")).unwrap();
  let writer = open(
    root.path(),
    Recovery::RestoreEvents(&copies[0].path),
    &metrics,
  );
  assert_eq!(stored(&writer), LEFT);
  writer.close().unwrap();

  // The metadata from its export: the time is in it.
  assert!(newest_export(&root.path().join("backup")).is_some());
  let export = std::fs::read_dir(root.path().join("backup"))
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .find(|path| path.to_string_lossy().ends_with(".jsonl.zst"))
    .unwrap();
  std::fs::write(data.join("meta.redb"), b"damaged").unwrap();
  let mut writer = open(root.path(), Recovery::Restore(&export), &metrics);
  commit(
    &mut writer,
    vec![judged(5, 1, 1, CUTOFF - 4, &[], "relay-b")],
    &metrics,
  );
  maintain(&mut writer, 1000, &metrics);
  assert_eq!(stored(&writer), LEFT);
  writer.close().unwrap();
}
