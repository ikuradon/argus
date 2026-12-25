//! The private tables reactions are counted in (schema 3, design §5.2).
//!
//! | Table | Key → value |
//! |---|---|
//! | `react_state` | `"key"` → check value of the key; `"read:<source>"` → [`ReactionProgress`] JSON; `"replies"` → how far the replies among the stored events are read; `"settled"` → steps were set once, so the first reading of the past is over |
//! | `react_by_target` | target id + kind + person + reaction → () |
//! | `react_by_person` | person + reaction → day of it (Unix seconds) + kind + target id |
//! | `reply_by` | parent id + author (8 bytes) + reply (8 bytes) → () |
//! | `react_due` | id of a document whose counts changed since its steps were set → () |
//!
//! A person and a reaction are keyed hashes ([`crate::ReactionKey`]); the key is not here. Every
//! change comes from a journal record, so a replay makes the same tables. The counts are never
//! stored: they are the distinct persons of a target, read when the document is due. `reply_by`
//! holds no hashes: replies are stored posts, whose authors the store has anyway. It may name a
//! parent that is not stored (yet).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use argus_nostr::{Event, EventId, Pubkey};
use argus_proto::SourceId;
use argus_rules::{
  Keyed, ReactionKind, ReactionOp, ReactionProgress, Steps, reaction_step, thread_tags,
};
use redb::{ReadableTable, Table, TableDefinition, WriteTransaction};

use super::{
  Reader,
  encoding::{decode_event, event_head, id_of},
  optional_table,
};

pub(crate) const STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("react_state");
pub(crate) const BY_TARGET: TableDefinition<&[u8], ()> = TableDefinition::new("react_by_target");
pub(crate) const BY_PERSON: TableDefinition<&[u8], &[u8]> = TableDefinition::new("react_by_person");
pub(crate) const REPLY_BY: TableDefinition<&[u8], ()> = TableDefinition::new("reply_by");
pub(crate) const DUE: TableDefinition<&[u8], ()> = TableDefinition::new("react_due");

const KEY: &str = "key";
const REPLIES: &str = "replies";
const SETTLED: &str = "settled";
const READ: &str = "read:";
/// The kinds of stored events that can be a reply.
const REPLY_KINDS: [u16; 3] = [1, 42, 1111];

const TARGET_KEY: usize = 32 + 1 + 8 + 8;
const REPLY_KEY: usize = 32 + 8 + 8;

pub(crate) fn create_tables(tx: &WriteTransaction) -> Result<()> {
  tx.open_table(STATE)?;
  tx.open_table(BY_TARGET)?;
  tx.open_table(BY_PERSON)?;
  tx.open_table(REPLY_BY)?;
  tx.open_table(DUE)?;
  Ok(())
}

fn target_key(target: &EventId, kind: u8, person: &Keyed, reaction: &Keyed) -> [u8; TARGET_KEY] {
  let mut key = [0; TARGET_KEY];
  key[..32].copy_from_slice(target.as_bytes());
  key[32] = kind;
  key[33..41].copy_from_slice(person);
  key[41..].copy_from_slice(reaction);
  key
}

fn person_key(person: &Keyed, reaction: &Keyed) -> [u8; 16] {
  let mut key = [0; 16];
  key[..8].copy_from_slice(person);
  key[8..].copy_from_slice(reaction);
  key
}

fn reply_key(parent: &EventId, author: &Pubkey, reply: &EventId) -> [u8; REPLY_KEY] {
  let mut key = [0; REPLY_KEY];
  key[..32].copy_from_slice(parent.as_bytes());
  key[32..40].copy_from_slice(&author.as_bytes()[..8]);
  key[40..].copy_from_slice(&reply.as_bytes()[..8]);
  key
}

/// Day, kind and target of a `react_by_person` row.
fn decode_person(value: &[u8]) -> Result<(u64, u8, EventId)> {
  anyhow::ensure!(value.len() == 41, "react_by_person row does not decode");
  Ok((
    u64::from_be_bytes(value[..8].try_into().expect("8 bytes")),
    value[8],
    id_of(&value[9..])?,
  ))
}

/// The first and the last possible key of `len` bytes that begins with `prefix`.
fn prefixed(prefix: &[u8], len: usize) -> (Vec<u8>, Vec<u8>) {
  let mut from = prefix.to_vec();
  let mut to = prefix.to_vec();
  from.resize(len, 0);
  to.resize(len, 0xff);
  (from, to)
}

/// The events `event` replies to, as `reply_to` has them, without itself.
fn parents(event: &Event) -> BTreeSet<EventId> {
  if !REPLY_KINDS.contains(&event.kind) {
    return BTreeSet::new();
  }
  thread_tags(event)
    .reply_to
    .iter()
    .filter_map(|term| term.expose().strip_prefix("e:")?.parse().ok())
    .filter(|id| *id != event.id)
    .collect()
}

pub(super) struct Tables<'tx> {
  state: Table<'tx, &'static str, &'static [u8]>,
  by_target: Table<'tx, &'static [u8], ()>,
  by_person: Table<'tx, &'static [u8], &'static [u8]>,
  reply_by: Table<'tx, &'static [u8], ()>,
  due: Table<'tx, &'static [u8], ()>,
  active: bool,
}

type Bytes<'tx> = Table<'tx, &'static [u8], &'static [u8]>;

impl<'tx> Tables<'tx> {
  pub fn open(tx: &'tx WriteTransaction) -> Result<Self> {
    let state = tx.open_table(STATE)?;
    let active = state.get(KEY)?.is_some();
    Ok(Self {
      state,
      by_target: tx.open_table(BY_TARGET)?,
      by_person: tx.open_table(BY_PERSON)?,
      reply_by: tx.open_table(REPLY_BY)?,
      due: tx.open_table(DUE)?,
      active,
    })
  }

  /// Whether reactions were ever counted here: from then on the replies are kept too.
  pub fn active(&self) -> bool {
    self.active
  }

  pub fn apply(&mut self, op: &ReactionOp, event: &Bytes, doc: &Bytes) -> Result<()> {
    match op {
      ReactionOp::Key { check } => self.key(check),
      ReactionOp::Count {
        target,
        kind,
        person,
        reaction,
        created_at,
      } => {
        if doc.get(target.as_bytes().as_slice())?.is_none() {
          return Ok(());
        }
        let kind = *kind as u8;
        let mut value = [0; 41];
        value[..8].copy_from_slice(&created_at.to_be_bytes());
        value[8] = kind;
        value[9..].copy_from_slice(target.as_bytes());
        self
          .by_person
          .insert(person_key(person, reaction).as_slice(), value.as_slice())?;
        self
          .by_target
          .insert(target_key(target, kind, person, reaction).as_slice(), ())?;
        self.due.insert(target.as_bytes().as_slice(), ())?;
        Ok(())
      }
      ReactionOp::Withdraw { person, reaction } => self.withdraw(&person_key(person, reaction)),
      ReactionOp::Forget { person, until } => {
        let (from, to) = prefixed(person, 16);
        let mut rows = Vec::new();
        for row in self.by_person.range(from.as_slice()..=to.as_slice())? {
          let (key, value) = row?;
          if decode_person(value.value())?.0 <= *until {
            rows.push(key.value().to_vec());
          }
        }
        for key in rows {
          self.withdraw(&key)?;
        }
        Ok(())
      }
      ReactionOp::Read { source, progress } => {
        self.state.insert(
          format!("{READ}{}", source.expose()).as_str(),
          serde_json::to_vec(progress)?.as_slice(),
        )?;
        Ok(())
      }
      ReactionOp::ScanReplies { events } => self.scan_replies(*events as usize, event, doc),
      ReactionOp::Settled { ids } => {
        for id in ids {
          self.due.remove(id.as_bytes().as_slice())?;
        }
        self.state.insert(SETTLED, [].as_slice())?;
        Ok(())
      }
    }
  }

  fn key(&mut self, check: &Keyed) -> Result<()> {
    if self
      .state
      .get(KEY)?
      .is_some_and(|stored| stored.value() == check)
    {
      return Ok(());
    }
    for row in self.by_target.iter()? {
      self.due.insert(&row?.0.value()[..32], ())?;
    }
    self.by_target.retain(|_, _| false)?;
    self.by_person.retain(|_, _| false)?;
    self
      .state
      .retain(|key, _| !key.starts_with(READ) && key != SETTLED)?;
    self.state.insert(KEY, check.as_slice())?;
    if self.state.get(REPLIES)?.is_none() {
      self.state.insert(REPLIES, [0; 33].as_slice())?;
    }
    self.active = true;
    Ok(())
  }

  fn withdraw(&mut self, key: &[u8]) -> Result<()> {
    let Some((_, kind, target)) = self
      .by_person
      .remove(key)?
      .map(|row| decode_person(row.value()))
      .transpose()?
    else {
      return Ok(());
    };
    let mut row = [0; TARGET_KEY];
    row[..32].copy_from_slice(target.as_bytes());
    row[32] = kind;
    row[33..].copy_from_slice(key);
    self.by_target.remove(row.as_slice())?;
    self.due.insert(target.as_bytes().as_slice(), ())?;
    Ok(())
  }

  fn scan_replies(&mut self, events: usize, event: &Bytes, doc: &Bytes) -> Result<()> {
    let (done, last) = match self.state.get(REPLIES)? {
      Some(row) => decode_scan(row.value())?,
      None => return Ok(()),
    };
    if done {
      return Ok(());
    }
    let mut last = last;
    let mut read = 0;
    // The first call begins at the zero id, which no event has: `>` skips nothing.
    let from = (
      std::ops::Bound::Excluded(last.as_bytes().as_slice().to_vec()),
      std::ops::Bound::Unbounded,
    );
    for row in event.range::<&[u8]>((from.0.as_ref().map(Vec::as_slice), from.1))? {
      let (key, value) = row?;
      last = id_of(key.value())?;
      if REPLY_KINDS.contains(&event_head(value.value())?.kind) {
        self.add_reply(&decode_event(last, value.value())?, doc)?;
      }
      read += 1;
      if read == events {
        break;
      }
    }
    let mut value = [0; 33];
    value[0] = u8::from(read < events);
    value[1..].copy_from_slice(last.as_bytes());
    self.state.insert(REPLIES, value.as_slice())?;
    Ok(())
  }

  fn add_reply(&mut self, event: &Event, doc: &Bytes) -> Result<()> {
    for parent in parents(event) {
      self
        .reply_by
        .insert(reply_key(&parent, &event.pubkey, &event.id).as_slice(), ())?;
      self.parent_due(&parent, doc)?;
    }
    Ok(())
  }

  fn parent_due(&mut self, parent: &EventId, doc: &Bytes) -> Result<()> {
    if doc.get(parent.as_bytes().as_slice())?.is_some() {
      self.due.insert(parent.as_bytes().as_slice(), ())?;
    }
    Ok(())
  }

  /// `event` became a document.
  pub fn stored(&mut self, event: &Event, doc: &Bytes) -> Result<()> {
    self.add_reply(event, doc)?;
    // Its replies may have come first.
    let (from, to) = prefixed(event.id.as_bytes(), REPLY_KEY);
    let replied = self
      .reply_by
      .range(from.as_slice()..=to.as_slice())?
      .next()
      .is_some();
    if replied {
      self.due.insert(event.id.as_bytes().as_slice(), ())?;
    }
    Ok(())
  }

  /// The document `id` goes: its reactions with it, and it counts no more as a reply.
  pub fn removed(&mut self, id: &EventId, kind: u16, event: &[u8], doc: &Bytes) -> Result<()> {
    let (from, to) = prefixed(id.as_bytes(), TARGET_KEY);
    let mut rows = Vec::new();
    for row in self.by_target.range(from.as_slice()..=to.as_slice())? {
      rows.push(row?.0.value().to_vec());
    }
    for row in rows {
      self.by_person.remove(&row[33..])?;
      self.by_target.remove(row.as_slice())?;
    }
    if REPLY_KINDS.contains(&kind) {
      let event = decode_event(*id, event)?;
      for parent in parents(&event) {
        self
          .reply_by
          .remove(reply_key(&parent, &event.pubkey, id).as_slice())?;
        self.parent_due(&parent, doc)?;
      }
    }
    self.due.remove(id.as_bytes().as_slice())?;
    Ok(())
  }
}

fn decode_scan(value: &[u8]) -> Result<(bool, EventId)> {
  anyhow::ensure!(value.len() == 33, "react_state row does not decode");
  Ok((value[0] != 0, id_of(&value[1..])?))
}

/// Where the counting is. Totals only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReactionState {
  /// The check value of the key; none if reactions were never counted.
  pub check: Option<Keyed>,
  pub progress: BTreeMap<SourceId, ReactionProgress>,
  /// The replies among the events stored before the counting began are read.
  pub replies_read: bool,
  /// Steps were set since the key: the past of the sources of then is read.
  pub settled: bool,
  /// Documents whose counts changed since their steps were set.
  pub due: u64,
}

impl Reader {
  pub(crate) fn reaction_state(&self) -> Result<ReactionState> {
    use redb::ReadableTableMetadata;
    let mut state = ReactionState::default();
    let Some(table) = optional_table(&self.tx, STATE)? else {
      return Ok(state);
    };
    for row in table.iter()? {
      let (key, value) = row?;
      if let Some(source) = key.value().strip_prefix(READ) {
        state.progress.insert(
          argus_nostr::Sensitive::new(source.to_owned()),
          serde_json::from_slice(value.value()).context("react_state row does not decode")?,
        );
      } else if key.value() == KEY {
        state.check = Some(value.value().try_into().context("reaction key check")?);
      } else if key.value() == REPLIES {
        state.replies_read = decode_scan(value.value())?.0;
      } else if key.value() == SETTLED {
        state.settled = true;
      }
    }
    state.due = optional_table(&self.tx, DUE)?.map_or(Ok(0), |table| table.len())?;
    Ok(state)
  }

  /// Whether this reaction is counted.
  pub(crate) fn reaction_counted(&self, person: &Keyed, reaction: &Keyed) -> Result<bool> {
    let Some(table) = optional_table(&self.tx, BY_PERSON)? else {
      return Ok(false);
    };
    Ok(
      table
        .get(person_key(person, reaction).as_slice())?
        .is_some(),
    )
  }

  /// Whether any reaction of `person` created up to `until` is counted.
  pub(crate) fn person_counted(&self, person: &Keyed, until: u64) -> Result<bool> {
    let Some(table) = optional_table(&self.tx, BY_PERSON)? else {
      return Ok(false);
    };
    let (from, to) = prefixed(person, 16);
    for row in table.range(from.as_slice()..=to.as_slice())? {
      if decode_person(row?.1.value())?.0 <= until {
        return Ok(true);
      }
    }
    Ok(false)
  }

  /// At most `limit` documents whose counts changed.
  pub(crate) fn reactions_due(&self, limit: usize) -> Result<Vec<EventId>> {
    let Some(table) = optional_table(&self.tx, DUE)? else {
      return Ok(Vec::new());
    };
    table
      .iter()?
      .take(limit)
      .map(|row| Ok(id_of(row?.0.value())?))
      .collect()
  }

  /// The steps the counts of `target`, a post of `author`, have reached. Its author does not count
  /// as a replier (nor as a reactor: [`crate::Writer::count_reactions`]).
  pub(crate) fn reaction_steps(&self, target: &EventId, author: &Pubkey) -> Result<Steps> {
    let mut counts = [0u64; 4];
    if let Some(table) = optional_table(&self.tx, BY_TARGET)? {
      let (from, to) = prefixed(target.as_bytes(), TARGET_KEY);
      // Kind and person: the rows of one person are next to each other.
      let mut last = None;
      for row in table.range(from.as_slice()..=to.as_slice())? {
        let key = row?.0;
        let person: [u8; 9] = key.value()[32..41].try_into().expect("9 bytes");
        if last.replace(person) != Some(person) {
          let kind = usize::from(person[0]);
          anyhow::ensure!(
            kind <= ReactionKind::Zap as usize,
            "react_by_target row does not decode"
          );
          counts[kind] += 1;
        }
      }
    }
    if let Some(table) = optional_table(&self.tx, REPLY_BY)? {
      let (from, to) = prefixed(target.as_bytes(), REPLY_KEY);
      let mut last = None;
      for row in table.range(from.as_slice()..=to.as_slice())? {
        let key = row?.0;
        let by: [u8; 8] = key.value()[32..40].try_into().expect("8 bytes");
        if by != author.as_bytes()[..8] && last.replace(by) != Some(by) {
          counts[3] += 1;
        }
      }
    }
    Ok(counts.map(reaction_step))
  }
}
