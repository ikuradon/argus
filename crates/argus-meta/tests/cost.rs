//! P12 (docs/history/schema2.md): the cost of a reconciliation window must not grow with the store again.
//! The local kind 5 set of one 15-minute window is read from a store that holds 1,000,000 kind 5
//! events of the same source. Schema 1 decoded every stored deletion for it (5.1 s per million in
//! the review's prototype, minutes on the production host); schema 2 reads the window's range. The bound is
//! generous (a debug build on a loaded machine), and still far below a scan of the store.

use std::time::{Duration, Instant};

use argus_meta::MetaDb;
use argus_nostr::EventId;
use argus_proto::SourceId;
use argus_rules::MetaOp;

const STORED: u64 = 1_000_000;
/// Events inside the window: as dense as the prototype's 15-minute window (10,812).
const IN_WINDOW: u64 = 10_000;
const SINCE: u64 = 1_700_000_000;
const UNTIL: u64 = SINCE + 899;
const BOUND: Duration = Duration::from_secs(1);

fn id(n: u64) -> EventId {
  // Spread like real IDs, so rows of one second are not stored in creation order.
  let mut bytes = [0; 32];
  bytes[..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
  bytes[8..16].copy_from_slice(&n.to_be_bytes());
  EventId::from_bytes(bytes)
}

fn created_at(n: u64) -> u64 {
  if n < IN_WINDOW {
    SINCE + n % 900
  } else if n.is_multiple_of(2) {
    // Before the window: three years back.
    SINCE - 1 - (n * 97) % 94_000_000
  } else {
    // After it, up to a year.
    UNTIL + 1 + (n * 89) % 31_000_000
  }
}

#[test]
fn a_kind5_window_costs_the_window_not_the_store() {
  let dir = tempfile::tempdir().unwrap();
  let db = MetaDb::create(dir.path().join("meta.redb")).unwrap();
  let source = SourceId::new("yabu-me".into());
  let other = SourceId::new("other".into());
  db.initialize(
    "cost",
    1,
    (0..STORED)
      .map(|n| MetaOp::Kind5 {
        id: id(n),
        source: source.clone(),
        created_at: created_at(n),
        seen: true,
      })
      // Another source's rows in the same seconds are not part of the window.
      .chain((0..IN_WINDOW).map(|n| MetaOp::Kind5 {
        id: id(STORED + n),
        source: other.clone(),
        created_at: created_at(n),
        seen: true,
      }))
      .map(Ok),
  )
  .unwrap();
  let read = db.read().unwrap();
  assert_eq!(read.counts().unwrap().kind5, STORED + IN_WINDOW);
  let mut best = Duration::MAX;
  for _ in 0..3 {
    let started = Instant::now();
    let window = read
      .kind5_window(&source, SINCE, UNTIL, &|| false)
      .unwrap()
      .unwrap();
    best = best.min(started.elapsed());
    assert_eq!(window.len() as u64, IN_WINDOW);
    assert!(window.iter().all(|(at, _, _)| (SINCE..=UNTIL).contains(at)));
  }
  eprintln!("kind 5 window of {IN_WINDOW} over {STORED} stored: {best:?}");
  assert!(best < BOUND, "a window read took {best:?}");
}
