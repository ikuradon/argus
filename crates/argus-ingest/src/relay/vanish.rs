//! The lane of requests to vanish (NIP-62, kind 62).
//!
//! They are few and Argus does not store them, so they stay out of the subscription, the NEG
//! windows and the positions of the indexed kinds. Every relay source is read in full at each
//! start and then once a day, newest first, and its newest page every few minutes in between. So a
//! request of the past needs no backfill of its own, and one that a restore of the metadata lost is
//! found again; the writer ignores what it has recorded already.

use std::{
  collections::BTreeSet,
  thread,
  time::{Duration, Instant},
};

use anyhow::Result;
use argus_artemis::SourceMessage;
use argus_nostr::EventId;
use argus_proto::Via;
use argus_rules::VANISH_KIND;

use super::{POLL, Worker};

pub(super) const POLL_SECONDS: u64 = 300;
const FULL_READ: Duration = Duration::from_secs(86_400);
const RETRY: Duration = Duration::from_secs(60);

impl Worker {
  pub(super) fn read_vanish_requests(&self) {
    let poll = Duration::from_secs(self.runtime.0.options.vanish_poll_seconds);
    // What was sent since the last full read: only what is new is sent again.
    let mut sent = BTreeSet::new();
    let mut full_at = Instant::now();
    while !self.output.is_closed() && !self.source.relay.stopping() {
      let full = Instant::now() >= full_at;
      if full {
        sent.clear();
      }
      let wait = match self.vanish_pages(full, &mut sent) {
        Ok(()) => {
          if full {
            full_at = Instant::now() + FULL_READ;
          }
          poll
        }
        Err(error) => {
          tracing::warn!(
            phase = "vanish_read_failed",
            source = self.name(),
            full,
            error = %format_args!("{error:#}")
          );
          RETRY.min(poll)
        }
      };
      let until = Instant::now() + wait;
      while Instant::now() < until && !self.output.is_closed() && !self.source.relay.stopping() {
        thread::sleep(POLL);
      }
    }
  }

  /// Send every request the relay holds, or those of its newest page.
  fn vanish_pages(&self, full: bool, sent: &mut BTreeSet<EventId>) -> Result<()> {
    let limit = self.source.relay.fetch_limit();
    let mut until = None;
    let mut unreadable = 0;
    loop {
      let acquired = self.now();
      let page = self.source.relay.page_of(vec![VANISH_KIND], until, limit)?;
      unreadable += page.unreadable();
      let next = page.next(until, limit);
      for event in page.events {
        if sent.insert(event.id) {
          self.emit(event, acquired, Via::RelayBackfill)?;
        }
      }
      if !full {
        return Ok(());
      }
      until = next?;
      if until.is_none() {
        break;
      }
    }
    if unreadable > 0 {
      tracing::warn!(
        phase = "vanish_requests_unreadable",
        source = self.name(),
        count = unreadable
      );
    }
    self.send(SourceMessage::VanishRead {
      source: self.source.relay.id.clone(),
    })
  }
}
