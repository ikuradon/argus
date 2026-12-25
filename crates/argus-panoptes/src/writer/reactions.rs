//! Counting reactions (design §5.2) on the writer's side: who a reaction is from is hashed here,
//! before anything is written, and never leaves this module otherwise. Totals only in the log and
//! the metrics.

use anyhow::{Context, Result, ensure};
use argus_meta::Snapshot;
use argus_nostr::{EventId, Pubkey};
use argus_obs::Metrics;
use argus_proto::{Judged, Reaction, ReactionProgress, ReactionTarget, SourceId, Verdict};
use argus_rules::{Denylist, IndexOp, Keyed, Operation, ReactionOp};
use sha2::{Digest, Sha256};

use super::Writer;
use crate::store::{Reader, reactions::ReactionState};

/// The secret the hashes of the private table are made with: 32 bytes, in a file outside the data
/// directory and the backups. Neither printed nor stored anywhere.
#[derive(Clone)]
pub struct ReactionKey([u8; 32]);

impl ReactionKey {
  /// The text of the file: 64 hexadecimal digits.
  pub fn parse(text: &str) -> Result<Self> {
    let mut key = [0; 32];
    ensure!(
      hex::decode_to_slice(text.trim(), &mut key).is_ok() && key != [0; 32],
      "the reaction secret must be 64 hexadecimal digits"
    );
    Ok(Self(key))
  }

  fn hash(&self, domain: u8, value: &[u8]) -> Keyed {
    hmac(&self.0, &[&[domain], value])[..8]
      .try_into()
      .expect("8 bytes")
  }

  fn person(&self, pubkey: Pubkey) -> Keyed {
    self.hash(b'p', pubkey.as_bytes())
  }

  fn reaction(&self, id: EventId) -> Keyed {
    self.hash(b'r', id.as_bytes())
  }

  /// Tells whether the table was made with this key.
  fn check(&self) -> Keyed {
    self.hash(b'c', b"argus reactions")
  }
}

/// HMAC-SHA256 (RFC 2104) with a key of at most one block.
fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
  let pad = |byte: u8| {
    let mut block = [byte; 64];
    for (block, key) in block.iter_mut().zip(key) {
      *block ^= key;
    }
    block
  };
  let mut inner = Sha256::new().chain_update(pad(0x36));
  for part in parts {
    inner.update(part);
  }
  Sha256::new()
    .chain_update(pad(0x5c))
    .chain_update(inner.finalize())
    .finalize()
    .into()
}

/// The day of a time. The exact time of a reaction would name it: whoever has a copy of the store
/// could look it up at a relay. Only "before the person vanished" needs it at all. It hides nobody
/// from who compares many rows, or the journal, with public reactions: such copies are private.
fn day(time: u64) -> u64 {
  time - time % 86_400
}

/// The most withdrawals one record takes.
const FORGET_CHUNK: usize = 1000;

impl Writer {
  /// Count reactions from now on, with `key`. A table made with another key is emptied and must be
  /// filled again. Authors who vanished or are denied are taken out, and so is what was taken back:
  /// both may have been recorded while nothing was counted.
  pub fn set_reaction_key(
    &mut self,
    key: ReactionKey,
    denylist: &Denylist,
    metrics: &Metrics,
  ) -> Result<()> {
    let state = self.reaction_state()?;
    if state.check != Some(key.check()) {
      tracing::info!(phase = "reactions_key_set", emptied = state.check.is_some());
      self.commit_reactions(vec![ReactionOp::Key { check: key.check() }], metrics)?;
    }
    let (reader, db) = (self.store.read()?, self.db.read()?);
    let mut back = Vec::new();
    if state.check == Some(key.check()) {
      for row in db.id_tombstones()? {
        let (id, signer, _) = row?;
        let (person, reaction) = (key.person(signer), key.reaction(id));
        if reader.reaction_counted(&person, &reaction)? {
          back.push(ReactionOp::Withdraw { person, reaction });
        }
      }
    }
    drop((reader, db));
    for chunk in back.chunks(FORGET_CHUNK) {
      self.commit_reactions(chunk.to_vec(), metrics)?;
    }
    self.reaction_key = Some(key);
    let gone: Vec<_> = self
      .vanished
      .iter()
      .map(|(&pubkey, &until)| (pubkey, until))
      .collect();
    self.forget_reactions(gone, metrics)?;
    self.forget_reactions(denylist.keys().map(|pubkey| (pubkey, u64::MAX)), metrics)
  }

  pub fn reaction_state(&self) -> Result<ReactionState> {
    self.store.read()?.reaction_state()
  }

  fn commit_reactions(&mut self, operations: Vec<ReactionOp>, metrics: &Metrics) -> Result<()> {
    crate::with_commit_cause("reactions", None, || {
      self.commit_operations(
        operations.into_iter().map(Operation::Reaction).collect(),
        metrics,
      )
    })
  }

  /// Take out the reactions of these people up to the end of the day of a time.
  pub fn forget_reactions(
    &mut self,
    people: impl IntoIterator<Item = (Pubkey, u64)>,
    metrics: &Metrics,
  ) -> Result<()> {
    let Some(key) = &self.reaction_key else {
      return Ok(());
    };
    let reader = self.store.read()?;
    let mut operations = Vec::new();
    for (pubkey, until) in people {
      let person = key.person(pubkey);
      let until = day(until);
      if reader.person_counted(&person, until)? {
        operations.push(ReactionOp::Forget { person, until });
      }
    }
    drop(reader);
    while !operations.is_empty() {
      let rest = operations.split_off(operations.len().min(FORGET_CHUNK));
      let chunk = std::mem::replace(&mut operations, rest);
      self.commit_reactions(chunk, metrics)?;
    }
    Ok(())
  }

  /// The reactions the deletion requests among `events` take back.
  pub(super) fn withdrawn(&self, reader: &Reader, events: &[Judged]) -> Result<Vec<Operation>> {
    let Some(key) = &self.reaction_key else {
      return Ok(Vec::new());
    };
    let mut operations = Vec::new();
    for judged in events {
      let event = &judged.sourced.event;
      if event.kind != 5 || judged.verdict != Verdict::Accept {
        continue;
      }
      let person = key.person(event.pubkey);
      for id in event.tag_values("e").filter_map(|id| id.parse().ok()) {
        let reaction = key.reaction(id);
        if reader.reaction_counted(&person, &reaction)? {
          operations.push(Operation::Reaction(ReactionOp::Withdraw {
            person,
            reaction,
          }));
        }
      }
    }
    Ok(operations)
  }

  /// Count `reactions` read from `source`, and how far it is read, in one record.
  pub fn count_reactions(
    &mut self,
    source: &SourceId,
    reactions: Vec<Reaction>,
    progress: Option<ReactionProgress>,
    denylist: &Denylist,
    metrics: &Metrics,
  ) -> Result<()> {
    let key = self
      .reaction_key
      .as_ref()
      .context("reactions are not counted")?;
    let reader = self.store.read()?;
    let db = self.db.read()?;
    let mut operations = Vec::new();
    let mut totals = [0u64; 4];
    for reaction in reactions {
      let result = self.countable(key, &reader, &db, &reaction, denylist)?;
      totals[match &result {
        Ok(_) => 0,
        Err(reason) => *reason as usize,
      }] += 1;
      operations.extend(result.ok());
    }
    drop(reader);
    drop(db);
    if let Some(progress) = progress {
      operations.push(ReactionOp::Read {
        source: source.clone(),
        progress,
      });
    }
    self.commit_reactions(operations, metrics)?;
    for (label, count) in ["counted", "repeated", "no_post", "refused"]
      .into_iter()
      .zip(totals)
    {
      metrics
        .ingest_reactions_total
        .with_label_values(&[label])
        .inc_by(count);
    }
    Ok(())
  }

  fn countable(
    &self,
    key: &ReactionKey,
    reader: &Reader,
    db: &Snapshot,
    reaction: &Reaction,
    denylist: &Denylist,
  ) -> Result<std::result::Result<ReactionOp, Skipped>> {
    let by = reaction.by;
    let person = key.person(by);
    let hashed = key.reaction(reaction.id);
    if reader.reaction_counted(&person, &hashed)? {
      return Ok(Err(Skipped::Repeated));
    }
    if denylist.contains(by)
      || self
        .vanished
        .get(&by)
        .is_some_and(|until| reaction.created_at <= *until)
      // Taken back: the request may have come first.
      || db.id_tombstone(reaction.id, by)?.is_some()
    {
      return Ok(Err(Skipped::Refused));
    }
    let target = match &reaction.target {
      ReactionTarget::Event(id) => Some(*id),
      ReactionTarget::Address(address) => db.replacement(address)?.map(|current| current.id),
    };
    let Some((target, author)) = target
      .map(|id| Ok::<_, anyhow::Error>(reader.summary(id)?.map(|row| (id, row.author))))
      .transpose()?
      .flatten()
    else {
      return Ok(Err(Skipped::NoPost));
    };
    if author == by {
      return Ok(Err(Skipped::Refused));
    }
    Ok(Ok(ReactionOp::Count {
      target,
      kind: reaction.kind,
      person,
      reaction: hashed,
      created_at: day(reaction.created_at),
    }))
  }

  /// One step of what follows the counting. First the replies among the events stored before, then,
  /// once the past of every source in `sources` was read (a source added later does not hold up the
  /// rest), the steps of up to `limit` documents whose
  /// counts changed: earlier, a post would be written again for every step it passes. Returns
  /// whether more is waiting.
  pub fn settle_reactions(
    &mut self,
    sources: &[SourceId],
    limit: usize,
    scan: u32,
    metrics: &Metrics,
  ) -> Result<bool> {
    if self.reaction_key.is_none() {
      return Ok(false);
    }
    let reader = self.store.read()?;
    let state = reader.reaction_state()?;
    metrics.ingest_reactions_due.set(state.due as i64);
    let unread = sources
      .iter()
      .filter(|source| !state.progress.get(source).is_some_and(|read| read.done))
      .count();
    metrics.ingest_reactions_past_unread.set(unread as i64);
    if !state.replies_read {
      drop(reader);
      self.commit_reactions(vec![ReactionOp::ScanReplies { events: scan }], metrics)?;
      return Ok(true);
    }
    if (unread > 0 && !state.settled) || state.due == 0 {
      return Ok(false);
    }
    let ids = reader.reactions_due(limit)?;
    let mut operations = Vec::new();
    for id in &ids {
      if let Some(row) = reader.doc(*id)? {
        let steps = reader.reaction_steps(id, &row.author)?;
        if steps != row.steps {
          operations.push(Operation::Index(IndexOp::Steps { id: *id, steps }));
        }
      }
    }
    drop(reader);
    let changed = operations.len() as u64;
    let more = ids.len() as u64 != state.due;
    operations.push(Operation::Reaction(ReactionOp::Settled { ids }));
    crate::with_commit_cause("reactions", None, || {
      self.commit_operations(operations, metrics)
    })?;
    metrics.ingest_reaction_steps_total.inc_by(changed);
    Ok(more)
  }
}

#[derive(Clone, Copy)]
enum Skipped {
  Repeated = 1,
  NoPost = 2,
  Refused = 3,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_hash_is_hmac_sha256_and_depends_on_the_key_and_the_domain() {
    // RFC 4231, test case 2.
    assert_eq!(
      hex::encode(hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"])),
      "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    let key = ReactionKey::parse(&format!("{}\n", "ab".repeat(32))).unwrap();
    let other = ReactionKey::parse(&"cd".repeat(32)).unwrap();
    let person = Pubkey::from_bytes([7; 32]);
    assert_ne!(key.person(person), other.person(person));
    assert_ne!(
      key.person(person),
      key.reaction(EventId::from_bytes([7; 32]))
    );
    assert_ne!(key.check(), other.check());
    for bad in ["", "ab", &"zz".repeat(32), &"00".repeat(32)] {
      let error = ReactionKey::parse(bad).err().unwrap().to_string();
      assert!(bad.is_empty() || !error.contains(bad), "never printed");
    }
  }
}
