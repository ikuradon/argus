use std::collections::BTreeMap;

use anyhow::Result;
use argus_meta::Snapshot;
use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::{Judged, Verdict};
use argus_rules::{Denylist, Input, State};

use crate::{store::Reader, writer::POLL_ROWS};

pub(crate) struct View<'a> {
  pub store: &'a Reader,
  pub db: Snapshot,
  pub vanished: &'a BTreeMap<Pubkey, u64>,
}

impl View<'_> {
  pub fn for_events(&self, events: &[Judged], now: u64) -> Result<State> {
    let mut state = State::default();
    for judged in events {
      let event = &judged.sourced.event;
      let id = event.id;
      if let Some(exclusion) = self.db.exclusion(id)? {
        state.exclusions.insert(id, exclusion);
      }
      if judged.verdict != Verdict::Accept {
        self.load_doc(&mut state, id)?;
        continue;
      }
      if let Some(cutoff) = self.vanished.get(&event.pubkey) {
        state.vanished.insert(event.pubkey, *cutoff);
      }
      let source = &judged.sourced.source_id;
      if let Some(removal) = self.db.removal(id, source, now)? {
        state.removals.insert((id, source.clone()), removal);
      }
      if event.kind == 5 {
        // Whether this source already holds it: one lookup, in `(source, created_at, id)` order.
        if self.db.kind5(source, event.created_at, id)?.is_some() {
          state.kind5.insert((source.clone(), id), event.created_at);
        }
        for target in event.tag_values("e").filter_map(|value| value.parse().ok()) {
          self.load_summary(&mut state, target, Some(event.pubkey))?;
        }
        for address in event
          .tag_values("a")
          .filter_map(|value| value.parse::<Address>().ok())
        {
          if address.pubkey() == event.pubkey {
            self.load_replacement(&mut state, &address)?;
          }
        }
      } else {
        self.load_doc(&mut state, id)?;
        if let Some(cutoff) = self.db.id_tombstone(id, event.pubkey)? {
          state.id_tombstones.insert((id, event.pubkey), cutoff);
        }
        if let Some(address) = event.address() {
          self.load_replacement(&mut state, &address)?;
          if let Some(cutoff) = self.db.address_tombstone(&address, event.pubkey)? {
            state
              .address_tombstones
              .insert((address, event.pubkey), cutoff);
          }
        }
      }
    }
    Ok(state)
  }

  fn load_doc(&self, state: &mut State, id: EventId) -> Result<()> {
    if let std::collections::btree_map::Entry::Vacant(entry) = state.documents.entry(id)
      && let Some(doc) = self.store.indexed(id)?
    {
      entry.insert(doc);
    }
    Ok(())
  }

  /// Load the summary of a document that the rules may remove but never rewrite, from its
  /// columns: a deletion request may name thousands of large documents. With `by`, only if that
  /// author wrote it: the rules write a tombstone without the document, and remove no other
  /// author's.
  fn load_summary(&self, state: &mut State, id: EventId, by: Option<Pubkey>) -> Result<()> {
    if let std::collections::btree_map::Entry::Vacant(entry) = state.summaries.entry(id)
      && let Some(summary) = self.store.summary(id)?
      && by.is_none_or(|author| summary.author == author)
    {
      entry.insert(summary);
    }
    Ok(())
  }

  fn load_replacement(&self, state: &mut State, address: &Address) -> Result<()> {
    if let Some(winner) = self.db.replacement(address)? {
      state.replacements.insert(address.clone(), winner);
      self.load_summary(state, winner.id, None)?;
      if let Some(exclusion) = self.db.exclusion(winner.id)? {
        state.exclusions.insert(winner.id, exclusion);
      }
    }
    Ok(())
  }

  pub fn maintenance(
    &self,
    denylist: &Denylist,
    version: u64,
    now: u64,
    limit: usize,
    stop: &dyn Fn() -> bool,
  ) -> Result<Option<(State, Vec<Input<'static>>)>> {
    let mut state = State::default();
    let mut actions = Vec::new();
    // Rows of the three scans below since the first one.
    let mut rows = 0usize;
    let mut stopped = || {
      rows += 1;
      (rows - 1).is_multiple_of(POLL_ROWS) && stop()
    };
    let mut full = false;
    let mut interrupted = false;
    let mut expired = Vec::new();
    self.store.expired(now, |id| {
      if stopped() {
        interrupted = true;
        return Ok(false);
      }
      expired.push(id);
      Ok(expired.len() < limit)
    })?;
    if interrupted {
      return Ok(None);
    }
    for id in expired {
      let document = self
        .store
        .indexed(id)?
        .ok_or_else(|| anyhow::anyhow!("by_expiry row without its document"))?;
      state.documents.insert(id, document);
      actions.push(Input::Expire(id));
    }
    if actions.len() == limit {
      return Ok(Some((state, actions)));
    }
    for author in denylist.keys() {
      let mut denied = Vec::new();
      self.store.by_author(&author, |id| {
        if stopped() {
          interrupted = true;
          return Ok(false);
        }
        if !state.documents.contains_key(&id) && !denied.contains(&id) {
          denied.push(id);
          full = actions.len() + denied.len() == limit;
        }
        Ok(!full)
      })?;
      if interrupted {
        return Ok(None);
      }
      for id in denied {
        let document = self
          .store
          .indexed(id)?
          .ok_or_else(|| anyhow::anyhow!("by_author row without its document"))?;
        state.documents.insert(id, document);
        actions.push(Input::Deny {
          id,
          judge_version: version,
        });
      }
      if full {
        return Ok(Some((state, actions)));
      }
    }
    for entry in self.db.denied_authors()? {
      if stopped() {
        return Ok(None);
      }
      let (id, pubkey): (EventId, Pubkey) = entry?;
      if !denylist.contains(pubkey)
        && let Some(exclusion) = self.db.exclusion(id)?
      {
        state.exclusions.insert(id, exclusion);
        actions.push(Input::Allow(id));
        if actions.len() == limit {
          break;
        }
      }
    }
    Ok(Some((state, actions)))
  }
}
