//! Reaction counts in the store: each person once, whatever is read again; what is taken back, asked
//! to vanish or removed no longer counts; a restore replays them; and nothing of who reacted is in
//! any file.

use std::{collections::BTreeMap, num::NonZeroUsize, path::Path, time::Duration};

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_obs::Metrics;
use argus_panoptes::{Changes, Options, ReactionKey, Recovery, Startup, Writer, events_copy};
use argus_proto::{
  Judged, Reaction, ReactionKind, ReactionProgress, ReactionTarget, SourcedEvent, Verdict, Version,
  Via,
};
use argus_rules::{Denylist, reaction_step};

const NOW: u64 = 1_700_000_000;
const LIMIT: usize = 100;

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

fn metrics() -> Metrics {
  Metrics::new(["relay-a".into(), "relay-b".into()], []).unwrap()
}

fn key(byte: &str) -> ReactionKey {
  ReactionKey::parse(&byte.repeat(32)).unwrap()
}

fn source() -> argus_proto::SourceId {
  Sensitive::new("relay-a".into())
}

fn react(n: u64, by: u8, kind: ReactionKind, target: u64) -> Reaction {
  Reaction {
    id: id(n),
    by: author(by),
    created_at: NOW - 100,
    kind,
    target: ReactionTarget::Event(id(target)),
  }
}

const DONE: ReactionProgress = ReactionProgress {
  high: NOW,
  low: 0,
  done: true,
};

fn count(writer: &mut Writer, reactions: Vec<Reaction>, metrics: &Metrics) {
  writer
    .count_reactions(
      &source(),
      reactions,
      Some(DONE),
      &Denylist::default(),
      metrics,
    )
    .unwrap();
}

fn settle(writer: &mut Writer, metrics: &Metrics) {
  for _ in 0..100 {
    if !writer
      .settle_reactions(&[source()], LIMIT, 3, metrics)
      .unwrap()
    {
      return;
    }
  }
  panic!("settling does not end");
}

/// Likes, reposts, zaps, replies of post `n`.
fn steps(writer: &Writer, n: u64) -> [u32; 4] {
  let reader = argus_panoptes::store::Reader::of(&*writer.database()).unwrap();
  reader.stored(id(n)).unwrap().unwrap().steps
}

fn reply(n: u64, by: u8, to: u64) -> Judged {
  judged(
    n,
    by,
    1,
    NOW - 50,
    &[["e".into(), id(to).to_hex()]],
    "relay-a",
  )
}

fn total(metrics: &Metrics, result: &str) -> u64 {
  metrics
    .ingest_reactions_total
    .with_label_values(&[result])
    .get()
}

#[test]
fn steps_are_the_largest_reached() {
  for (count, step) in [
    (0, 0),
    (1, 1),
    (4, 3),
    (5, 5),
    (999, 500),
    (1000, 1000),
    (90_000, 20_000),
  ] {
    assert_eq!(reaction_step(count), step, "{count}");
  }
}

#[test]
fn each_person_counts_once_and_can_take_it_back() {
  use ReactionKind::{Like, Repost, Zap};
  let (dir, metrics) = (tempfile::tempdir().unwrap(), metrics());
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  // Replies from before the counting: two people, one of them twice, and the author.
  commit(
    &mut writer,
    vec![
      judged(0, 1, 1, NOW - 99, &[], "relay-a"),
      judged(1, 1, 1, NOW - 98, &[], "relay-a"),
      reply(2, 2, 0),
      reply(3, 2, 0),
      reply(4, 3, 0),
      reply(5, 1, 0),
    ],
    &metrics,
  );
  let schema = writer.payload().schema_version;
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  assert_eq!((schema, writer.payload().schema_version), (1, 3));

  // Nothing is written while the past is being read.
  let first = vec![
    react(100, 2, Like, 0),
    react(101, 2, Like, 0),
    react(102, 3, Like, 0),
  ];
  writer
    .count_reactions(
      &source(),
      first.clone(),
      Some(ReactionProgress {
        done: false,
        ..DONE
      }),
      &Denylist::default(),
      &metrics,
    )
    .unwrap();
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0), [0; 4]);
  assert!(writer.reaction_state().unwrap().replies_read);

  // The same page again, with more: a zap, a repost, one to a missing post, one of the author.
  let mut again = first;
  again.extend([
    react(103, 2, Zap, 0),
    react(104, 4, Repost, 0),
    react(105, 4, Like, 40),
    react(106, 1, Like, 0),
  ]);
  count(&mut writer, again, &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0), [2, 1, 1, 2]);
  assert_eq!(steps(&writer, 1), [0; 4]);
  assert_eq!(
    ["counted", "repeated", "no_post", "refused"].map(|result| total(&metrics, result)),
    [5, 3, 1, 1]
  );
  let seq = writer.payload().max_seq;
  settle(&mut writer, &metrics);
  assert_eq!(
    writer.payload().max_seq,
    seq,
    "an unchanged count rewrites nothing"
  );

  // One of two likes of a person taken back leaves the person counted; by another it does nothing.
  let delete = |n, by, target| {
    judged(
      n,
      by,
      5,
      NOW - 1,
      &[["e".into(), id(target).to_hex()]],
      "relay-a",
    )
  };
  commit(
    &mut writer,
    vec![delete(50, 2, 100), delete(51, 3, 101)],
    &metrics,
  );
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 2);
  commit(&mut writer, vec![delete(52, 2, 101)], &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 1);
  // Read again after it was taken back: it stays out.
  count(&mut writer, vec![react(100, 2, Like, 0)], &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 1);

  // A reply that is deleted, and one that comes before its post.
  commit(
    &mut writer,
    vec![delete(53, 3, 4), reply(6, 5, 7)],
    &metrics,
  );
  commit(
    &mut writer,
    vec![judged(7, 1, 1, NOW - 60, &[], "relay-a")],
    &metrics,
  );
  settle(&mut writer, &metrics);
  assert_eq!((steps(&writer, 0)[3], steps(&writer, 7)[3]), (1, 1));

  // A person who vanishes takes every reaction and reply along.
  let changes = Changes {
    vanish: BTreeMap::from([(author(2), NOW)]),
    ..Changes::default()
  };
  writer.commit(changes, NOW, &metrics).unwrap();
  maintain(&mut writer, LIMIT, &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0), [1, 1, 0, 0]);
  count(&mut writer, vec![react(107, 2, Zap, 0)], &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0), [1, 1, 0, 0]);

  // Another source of the same post keeps its steps; a removal and a return start again.
  commit(
    &mut writer,
    vec![judged(0, 1, 1, NOW - 99, &[], "relay-b")],
    &metrics,
  );
  assert_eq!(steps(&writer, 0), [1, 1, 0, 0]);
  commit(&mut writer, vec![delete(54, 1, 0)], &metrics);
  count(&mut writer, vec![react(108, 6, Like, 0)], &metrics);
  assert_eq!(total(&metrics, "no_post"), 2);
}

#[test]
fn another_key_counts_again_and_a_denied_person_goes() {
  let (dir, metrics) = (tempfile::tempdir().unwrap(), metrics());
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![judged(0, 1, 1, NOW - 99, &[], "relay-a")],
    &metrics,
  );
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  let likes = || {
    vec![
      react(100, 2, ReactionKind::Like, 0),
      react(101, 3, ReactionKind::Like, 0),
    ]
  };
  count(&mut writer, likes(), &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 2);
  // The same key after a restart keeps everything.
  writer.close().unwrap();
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  assert_eq!(writer.reaction_state().unwrap().progress.len(), 1);
  let list = Denylist::parse(
    format!(
      r#"{{"source":"test","pubkeys":["{}"]}}"#,
      author(3).to_hex()
    )
    .as_bytes(),
  )
  .unwrap();
  writer
    .forget_reactions(list.keys().map(|pubkey| (pubkey, u64::MAX)), &metrics)
    .unwrap();
  writer
    .count_reactions(&source(), likes(), None, &list, &metrics)
    .unwrap();
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 1);

  writer.set_reaction_key(key("cd"), &list, &metrics).unwrap();
  let state = writer.reaction_state().unwrap();
  assert!(state.progress.is_empty() && state.replies_read && state.due == 1);
  writer
    .count_reactions(&source(), likes(), Some(DONE), &list, &metrics)
    .unwrap();
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 1);
}

#[test]
fn a_restore_replays_the_counts_and_no_file_names_who_reacted() {
  let (dir, metrics) = (tempfile::tempdir().unwrap(), metrics());
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![judged(0, 1, 1, NOW - 99, &[], "relay-a")],
    &metrics,
  );
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  count(
    &mut writer,
    vec![react(100, 200, ReactionKind::Like, 0)],
    &metrics,
  );
  settle(&mut writer, &metrics);
  let copy = writer.start_events_copy(|| false).unwrap();
  while !copy.is_finished() {
    std::thread::sleep(Duration::from_millis(10));
  }
  copy.finish(&metrics);
  // After the copy: only the archive has these.
  count(
    &mut writer,
    (0..4)
      .map(|n| react(101 + n, 201 + n as u8, ReactionKind::Like, 0))
      .collect(),
    &metrics,
  );
  commit(&mut writer, vec![reply(1, 9, 0)], &metrics);
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0), [5, 0, 0, 1]);
  let payload = writer.payload().clone();
  let state = writer.reaction_state().unwrap();
  writer.close().unwrap();

  let copies = events_copy::copies(&dir.path().join("backup").join(events_copy::DIR)).unwrap();
  let manifest = copies.last().unwrap().path.with_extension("json");
  let mut writer = open(dir.path(), Recovery::RestoreEvents(&manifest), &metrics);
  assert_eq!(writer.payload().max_seq, payload.max_seq);
  assert_eq!(writer.reaction_state().unwrap(), state);
  assert_eq!(steps(&writer, 0), [5, 0, 0, 1]);
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  count(
    &mut writer,
    vec![react(100, 200, ReactionKind::Like, 0)],
    &metrics,
  );
  settle(&mut writer, &metrics);
  assert_eq!(
    steps(&writer, 0),
    [5, 0, 0, 1],
    "still known by the same key"
  );
  writer.close().unwrap();

  let mut files = vec![dir.path().to_owned()];
  let mut read = 0;
  while let Some(path) = files.pop() {
    if path.is_dir() {
      files.extend(
        std::fs::read_dir(path)
          .unwrap()
          .map(|entry| entry.unwrap().path()),
      );
      continue;
    }
    let bytes = std::fs::read(&path).unwrap();
    read += 1;
    for person in 200..=204 {
      assert!(
        !bytes.windows(32).any(|part| part == [person; 32]),
        "{}",
        path.display()
      );
    }
    for reaction in 100..=104 {
      assert!(
        !bytes
          .windows(32)
          .any(|part| part == id(reaction).as_bytes())
      );
    }
    assert!(
      !bytes.windows(32).any(|part| part == [0xab; 32]),
      "the secret"
    );
  }
  assert!(read > 3);
}

#[test]
fn what_was_taken_back_while_off_goes_and_a_later_source_does_not_wait() {
  let (dir, metrics) = (tempfile::tempdir().unwrap(), metrics());
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![judged(0, 1, 1, NOW - 99, &[], "relay-a")],
    &metrics,
  );
  let enable = |writer: &mut Writer| {
    writer
      .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
      .unwrap();
  };
  enable(&mut writer);
  let like = |n, by| react(n, by, ReactionKind::Like, 0);
  count(
    &mut writer,
    vec![like(100, 2), like(101, 3), like(102, 4)],
    &metrics,
  );
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 3);
  assert!(writer.reaction_state().unwrap().settled);
  writer.close().unwrap();

  // Counting is off: a like is taken back, and a person vanishes.
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  let back = judged(
    50,
    2,
    5,
    NOW - 1,
    &[["e".into(), id(100).to_hex()]],
    "relay-a",
  );
  commit(&mut writer, vec![back], &metrics);
  let changes = Changes {
    vanish: BTreeMap::from([(author(3), NOW)]),
    ..Changes::default()
  };
  writer.commit(changes, NOW, &metrics).unwrap();
  maintain(&mut writer, LIMIT, &metrics);
  writer.close().unwrap();

  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  enable(&mut writer);
  // relay-b is new: its past is unread, and the counts of relay-a go on.
  let both = [source(), Sensitive::new("relay-b".into())];
  while writer.settle_reactions(&both, LIMIT, 3, &metrics).unwrap() {}
  assert_eq!(steps(&writer, 0)[0], 1);
}

#[test]
fn a_vanished_day_counts_whole() {
  let (dir, metrics) = (tempfile::tempdir().unwrap(), metrics());
  let mut writer = open(dir.path(), Recovery::Normal, &metrics);
  commit(
    &mut writer,
    vec![judged(0, 1, 1, NOW - 99, &[], "relay-a")],
    &metrics,
  );
  writer
    .set_reaction_key(key("ab"), &Denylist::default(), &metrics)
    .unwrap();
  let midnight = NOW - NOW % 86_400;
  let like = |n, by, created_at| Reaction {
    created_at,
    ..react(n, by, ReactionKind::Like, 0)
  };
  count(
    &mut writer,
    vec![
      like(100, 2, midnight + 1),
      like(101, 3, midnight + 86_399),
      like(102, 4, midnight + 86_400),
    ],
    &metrics,
  );
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 3);
  // Only the day is known, so what follows on the same day goes too; the next day stays.
  writer
    .forget_reactions([2, 3, 4].map(|by| (author(by), midnight + 2)), &metrics)
    .unwrap();
  settle(&mut writer, &metrics);
  assert_eq!(steps(&writer, 0)[0], 1);
}
