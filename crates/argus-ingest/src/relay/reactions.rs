//! The lane of reactions, reposts and zaps (kinds 7, 6, 16 and 9735), while they are counted.
//!
//! Argus does not store them, so they stay out of the subscription, the NEG windows and the
//! positions of the indexed kinds. What is new is read every minute with an overlap, and the last
//! days again at each start and once a day, for a reaction that came before its post. Between
//! those the past is walked newest first, one page at a time; how far it got is committed with the
//! counts, so a restart goes on from there. Counting is idempotent.

use std::{
  collections::BTreeSet,
  thread,
  time::{Duration, Instant},
};

use anyhow::Result;
use argus_artemis::SourceMessage;
use argus_nostr::EventId;
use argus_proto::{FUTURE_TOLERANCE_SECONDS, ReactionProgress};
use secp256k1::{Secp256k1, VerifyOnly};
use tokio::sync::oneshot;

use super::{POLL, Worker};
use crate::reactions::{KINDS, reaction};

pub(super) const POLL_SECONDS: u64 = 60;
/// Between two pages of the past.
pub(super) const PAST_PAGE_MILLIS: u64 = 1000;
/// A reaction may reach the source this long after its `created_at`.
const OVERLAP_SECONDS: u64 = 600;
/// What is read again each day.
const REREAD_SECONDS: u64 = 3 * 86_400;
const REREAD_EVERY: Duration = Duration::from_secs(86_400);
const RETRY: Duration = Duration::from_secs(60);

impl Worker {
  pub(super) fn read_reactions(&self) {
    let options = &self.runtime.0.options;
    let poll = Duration::from_secs(options.reactions_poll_seconds);
    let past = Duration::from_millis(options.reactions_past_page_millis);
    let secp = Secp256k1::verification_only();
    let Ok(mut progress) = self.reaction_progress() else {
      return;
    };
    let mut reread_at = Instant::now();
    let mut poll_at = Instant::now();
    while !self.output.is_closed() && !self.source.relay.stopping() {
      let now = Instant::now();
      let recent = now >= poll_at;
      let (result, wait) = if recent {
        let reread = now >= reread_at;
        let result = self.recent_reactions(reread, &mut progress, &secp);
        if result.is_ok() {
          poll_at = Instant::now() + poll;
          if reread {
            reread_at = Instant::now() + REREAD_EVERY;
          }
        }
        (result, Duration::ZERO)
      } else if progress.done {
        (Ok(()), poll_at - now)
      } else {
        (self.past_reactions(&mut progress, &secp), past)
      };
      let wait = match result {
        Ok(()) => wait,
        Err(error) => {
          tracing::warn!(
            phase = "reactions_read_failed",
            source = self.name(),
            error = %format_args!("{error:#}")
          );
          if recent {
            // The past goes on meanwhile.
            poll_at = Instant::now() + RETRY.min(poll);
            Duration::ZERO
          } else {
            RETRY.min(poll)
          }
        }
      };
      let until = Instant::now() + wait;
      while Instant::now() < until && !self.output.is_closed() && !self.source.relay.stopping() {
        thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
      }
    }
  }

  /// Where the last run stopped. The past begins now on the first one.
  fn reaction_progress(&self) -> Result<ReactionProgress> {
    let (reply, answer) = oneshot::channel();
    self.send(SourceMessage::ReactionCursor {
      source: self.source.relay.id.clone(),
      reply,
    })?;
    let now = self.now();
    Ok(answer.blocking_recv()?.unwrap_or(ReactionProgress {
      high: now,
      low: now,
      done: false,
    }))
  }

  fn recent_reactions(
    &self,
    reread: bool,
    progress: &mut ReactionProgress,
    secp: &Secp256k1<VerifyOnly>,
  ) -> Result<()> {
    let now = self.now();
    let mut since = progress.high.min(now).saturating_sub(OVERLAP_SECONDS);
    if reread {
      since = since.min(now.saturating_sub(REREAD_SECONDS));
    }
    let mut until = None;
    let mut last = BTreeSet::new();
    while let Some(next) = self.reaction_page(since, until, &mut last, None, secp)? {
      until = Some(next);
      if next < since {
        break;
      }
    }
    progress.high = now;
    self.send(SourceMessage::Reactions {
      source: self.source.relay.id.clone(),
      reactions: Vec::new(),
      progress: Some(*progress),
    })
  }

  fn past_reactions(
    &self,
    progress: &mut ReactionProgress,
    secp: &Secp256k1<VerifyOnly>,
  ) -> Result<()> {
    let mut last = BTreeSet::new();
    let until = progress.low;
    let next = self.reaction_page(0, Some(until), &mut last, Some(progress), secp)?;
    if next.is_none() {
      tracing::info!(phase = "reactions_past_read", source = self.name());
    }
    Ok(())
  }

  /// Send the reactions of one page, and where to go on below it: none after the last page.
  /// `last` holds the page before, to tell a repeated second from a new one.
  fn reaction_page(
    &self,
    since: u64,
    until: Option<u64>,
    last: &mut BTreeSet<EventId>,
    walk: Option<&mut ReactionProgress>,
    secp: &Secp256k1<VerifyOnly>,
  ) -> Result<Option<u64>> {
    let limit = self.source.relay.fetch_limit();
    let page = self
      .source
      .relay
      .page_between(KINDS.to_vec(), since, until, limit)?;
    let next = page.next(until, limit)?;
    if page.unreadable() > 0 {
      tracing::warn!(
        phase = "reactions_unreadable",
        source = self.name(),
        count = page.unreadable()
      );
    }
    let latest = self.now().saturating_add(FUTURE_TOLERANCE_SECONDS);
    let ids: BTreeSet<_> = page.events.iter().map(|event| event.id).collect();
    let reactions = page
      .events
      .iter()
      .filter(|event| !last.contains(&event.id))
      .filter_map(|event| reaction(event, latest, secp))
      .collect();
    *last = ids;
    let progress = walk.map(|progress| {
      match next {
        Some(next) => progress.low = next,
        None => progress.done = true,
      }
      *progress
    });
    self.send(SourceMessage::Reactions {
      source: self.source.relay.id.clone(),
      reactions,
      progress,
    })?;
    Ok(next)
  }
}
