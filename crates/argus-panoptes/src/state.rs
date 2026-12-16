use anyhow::{Result, ensure};
use argus_index::Fields;
use argus_meta::Snapshot;
use argus_nostr::{Address, EventId, Pubkey};
use argus_proto::{Judged, Verdict};
use argus_rules::{Denylist, Input, State};
use tantivy::{
  DocAddress, Searcher, Term, collector::DocSetCollector, query::TermQuery,
  schema::IndexRecordOption,
};

use crate::writer::POLL_ROWS;

pub(crate) fn id_term(fields: &Fields, id: EventId) -> Term {
  Term::from_field_bytes(fields.id, id.as_bytes())
}

pub(crate) fn locate(
  searcher: &Searcher,
  fields: &Fields,
  id: EventId,
) -> Result<Option<DocAddress>> {
  let hits = addresses(searcher, id_term(fields, id))?;
  ensure!(hits.len() <= 1, "duplicate index document");
  Ok(hits.into_iter().next())
}

fn addresses(
  searcher: &Searcher,
  term: Term,
) -> tantivy::Result<impl ExactSizeIterator<Item = DocAddress>> {
  Ok(
    searcher
      .search(
        &TermQuery::new(term, IndexRecordOption::Basic),
        &DocSetCollector,
      )?
      .into_iter(),
  )
}

pub(crate) struct View<'a> {
  pub fields: &'a Fields,
  pub searcher: &'a Searcher,
  pub db: Snapshot,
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
      && let Some(doc) = locate(self.searcher, self.fields, id)?
    {
      entry.insert(self.fields.stored_indexed_event(self.searcher, doc)?);
    }
    Ok(())
  }

  /// Load the summary of a document that the rules may remove but never rewrite, from its
  /// columns: a deletion request may name thousands of large documents. With `by`, only if that
  /// author wrote it: the rules write a tombstone without the document, and remove no other
  /// author's.
  fn load_summary(&self, state: &mut State, id: EventId, by: Option<Pubkey>) -> Result<()> {
    if let std::collections::btree_map::Entry::Vacant(entry) = state.summaries.entry(id)
      && let Some(doc) = locate(self.searcher, self.fields, id)?
    {
      let summary = self.fields.summary(self.searcher, doc)?;
      if by.is_none_or(|author| summary.author == author) {
        entry.insert(summary);
      }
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
    for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
      let expiration = segment.fast_fields().u64("expiration")?;
      if expiration.min_value() > now {
        continue;
      }
      for doc in segment.doc_ids_alive() {
        if stopped() {
          return Ok(None);
        }
        if expiration.first(doc).is_some_and(|time| time <= now) {
          let address = DocAddress::new(ord as u32, doc);
          let document = self.fields.stored_indexed_event(self.searcher, address)?;
          let id = document.event.id;
          state.documents.insert(id, document);
          actions.push(Input::Expire(id));
          if actions.len() == limit {
            return Ok(Some((state, actions)));
          }
        }
      }
    }
    for author in denylist.keys() {
      for doc in addresses(
        self.searcher,
        Term::from_field_bytes(self.fields.pubkey, author.as_bytes()),
      )? {
        if stopped() {
          return Ok(None);
        }
        let document = self.fields.stored_indexed_event(self.searcher, doc)?;
        let id = document.event.id;
        if let std::collections::btree_map::Entry::Vacant(entry) = state.documents.entry(id) {
          entry.insert(document);
          actions.push(Input::Deny {
            id,
            judge_version: version,
          });
          if actions.len() == limit {
            return Ok(Some((state, actions)));
          }
        }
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
