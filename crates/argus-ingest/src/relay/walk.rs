//! The first fetch of a source's kind 5 history: newest first by `REQ {kinds:[5], until, limit}`, one durable cursor in `k5_history.low`.
//! Every later comparison (this re-check after a restart, the hourly, daily and monthly scans) is
//! a NEG against `k5_seen`. See docs/history/kind5-walk.md.
//!
//! The cursor `low` means: every kind 5 event the relay held newer than `low` (when it was walked)
//! has been sent to the writer before the cursor, so it commits with those rows or later. The next
//! page asks `until = low` (inclusive), because a page can end inside a second.

use super::*;
use argus_artemis::relay::Page;
use argus_nostr::VerificationError;
use secp256k1::{Secp256k1, VerifyOnly};
use std::time::Instant;

/// Local rows per window of the re-check of a walked range. Tests set
/// another bound with the `recheck_rows` option.
pub(super) const RECHECK_ROWS: usize = 200_000;
/// The re-check's last data window ends this far after now; the rest, up to `u64::MAX`, is a
/// window of its own. Nothing local is newer than now plus the future tolerance (later
/// events are refused), so a split of the data window halves real time, not 2^64 seconds.
const RECHECK_MARGIN: u64 = argus_proto::FUTURE_TOLERANCE_SECONDS;
/// Wait before the second attempt of a page, or of a history NEG that did not complete.
const RETRY: Duration = Duration::from_millis(250);
/// The longest wait between attempts: the wait doubles from `RETRY` up to this while the same
/// page, or the same history NEG, keeps failing.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// What the walk does after a page.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Next {
  /// An empty answer: nothing is left at or below the cursor, if the end COUNT agrees. (The other
  /// end is a `Second(0)` whose NEG completed: nothing is below second 0.)
  Done,
  /// Ask the next page at or below this second (the oldest of the page, which it may not have
  /// read in full).
  Page(u64),
  /// Every frame of the page is in the cursor's second, so paging cannot go below it (500 or more
  /// events in one second, or a relay that answers fewer than asked). Compare that second by NEG,
  /// then go on below it.
  Second(u64),
  /// No frame of the page is verified or confirmed, so nothing places it: no cursor. The page is
  /// asked again (fail closed).
  Unreadable,
}

/// The cursor rule. A page shorter than asked is never by itself the end: the relay may cap its
/// answers lower, so only an empty answer ends the walk.
pub(super) fn next(until: Option<u64>, frames: usize, oldest: Option<u64>) -> Next {
  if frames == 0 {
    return Next::Done;
  }
  match (oldest, until) {
    (None, _) => Next::Unreadable,
    (Some(oldest), Some(until)) if oldest >= until => Next::Second(until),
    (Some(oldest), _) => Next::Page(oldest),
  }
}

#[derive(Default)]
struct Totals {
  pages: u64,
  frames: u64,
  events: u64,
  duplicates: u64,
  malformed: u64,
  seconds: u64,
  unresolved: u64,
  refetched: u64,
  isolated: u64,
}

/// The frames of the last page that were accounted for, by ID, with the time that placed each:
/// the next page starts in its oldest second and reads some of them again.
#[derive(Default)]
struct Accounted {
  /// Verified events (from a page or a delivered exact-ID copy) and their `created_at`.
  verified: BTreeMap<EventId, u64>,
  /// IDs whose delivered exact-ID copy was bad too (isolated), with the copy's `created_at`
  /// where it could be read.
  bad: BTreeMap<EventId, Option<u64>>,
}

/// What one page is worth: every frame is accounted for, or unresolved.
#[derive(Default)]
struct Account {
  /// The times that may place the page: verified events' and confirmed bad copies'.
  oldest: Option<u64>,
  /// The oldest time of a delivered exact-ID copy that failed the ID check. It never
  /// places the page by itself: with no accounted time it only bounds the range NEG that must run
  /// before the cursor moves there, so a stored copy that never hashes to its ID cannot stall the
  /// walk.
  bound: Option<u64>,
  /// Verified page events sent to the writer.
  events: usize,
  /// Frames accounted for by the last page.
  duplicates: usize,
  /// Undecodable frames read (not duplicates).
  malformed: usize,
  /// Frames whose delivered exact-ID copy was verified and sent instead.
  refetched: usize,
  /// Frames whose delivered exact-ID copy was bad too: isolated, or judged.
  isolated: usize,
  /// Frames neither verified nor confirmed bad: no readable ID, no readable `created_at`, no
  /// exact-ID copy delivered (a claimed ID with nothing behind it included), a delivered copy that
  /// fails the ID check (it is not the event of the ID it claims), or a valid copy that
  /// is no kind 5.
  unresolved: usize,
  /// The frames of this page that were accounted for, for the next page.
  accounted: Accounted,
}

impl Worker {
  /// Walk the kind 5 history of this source from its cursor down to the oldest event, after a
  /// NEG re-check of what an earlier run already walked. Returns true when the whole history was
  /// read and is committed; false when it was stopped (a stop request, the writer gone, or
  /// `cancelled` because the startup subscription was lost). A stop is never done and never
  /// absence: the cursor stays where its rows are.
  pub(super) fn walk_history(&self, cancelled: &AtomicBool) -> bool {
    let relay = self.source.relay.history_scan();
    let stopped =
      || self.output.is_closed() || cancelled.load(Ordering::Acquire) || relay.stopping();
    let Ok(low) = self.history_cursor() else {
      return false;
    };
    if let Some(low) = low
      && !self.recheck_walked(low, cancelled)
    {
      return false;
    }
    let limit = relay.fetch_limit();
    let mut until = low;
    // What the last page that moved the cursor accounted for.
    let mut previous = Accounted::default();
    let secp = Secp256k1::verification_only();
    let mut totals = Totals::default();
    // Attempts of the current page that did not complete; 0 once the walk moves on.
    let mut attempt = 0;
    loop {
      if stopped() {
        return false;
      }
      let started = Instant::now();
      // Before the request, as the exact-ID fetch of a reconciliation reads it.
      let acquired = self.now();
      let page = match relay.history_page(until, limit) {
        Ok(page) => page,
        Err(QueryError::Shutdown) => return false,
        Err(error) => {
          if !self.retry(until, page_reason(error), &mut attempt, &stopped) {
            return false;
          }
          continue;
        }
      };
      // The events budget counts what the relay sent: every frame, decodable or not.
      for _ in 0..page.frames {
        if relay.admit_event().is_err() {
          return false;
        }
      }
      let frames = page.frames;
      let Some(account) = self.account(
        page,
        &previous,
        &secp,
        acquired,
        until,
        &relay,
        &mut attempt,
        &stopped,
      ) else {
        return false;
      };
      let oldest = account.oldest;
      // With no accounted time, a delivered copy that failed the ID check bounds the page.
      // The page then has an unresolved frame, so its range is compared by NEG before the
      // cursor moves (or, at the cursor's second, that second is): the time is never trusted alone.
      let step = next(until, frames, oldest.or(account.bound));
      if step == Next::Done
        && let Err(reason) = self.confirm_end(until, &relay)
      {
        if reason == "shutdown" || !self.retry(until, reason, &mut attempt, &stopped) {
          return false;
        }
        continue;
      }
      let after = match step {
        Next::Done => None,
        Next::Page(oldest) if account.unresolved > 0 => {
          // Where an unresolved frame's event lies is unknown, and it may be above `oldest`:
          // moving the cursor there could skip it for good. Compare `[oldest, until]` with
          // `k5_seen` by NEG first: the relay's own ID set finds the real event by set
          // difference, and its exact-ID fetch decides it. The NEG returns only once complete.
          if !self.reconcile_unresolved(oldest, until, account.unresolved, cancelled) {
            return false;
          }
          totals.unresolved += 1;
          Some(oldest)
        }
        Next::Page(oldest) => Some(oldest),
        Next::Second(second) => {
          // An unresolved frame here lies at or below the cursor's second: this NEG compares
          // that second and the next page reads below it.
          if !self.reconcile_second(second, cancelled) {
            return false;
          }
          totals.seconds += 1;
          // Second 0 compared by NEG is the walk's other end: nothing lies below
          // it, and the NEG of `[0, 0]` is complete where an end COUNT `until: 0` would count the
          // very events it compared.
          second.checked_sub(1)
        }
        Next::Unreadable => {
          // Fail closed: no verified or confirmed frame says where the page is in time, so
          // nothing moves. The same warn line and metric on every attempt,
          // with backoff.
          if !self.retry(until, "page_unreadable", &mut attempt, &stopped) {
            return false;
          }
          continue;
        }
      };
      attempt = 0;
      // The next page reads the oldest second again, unless this page compared it by NEG.
      previous = match step {
        Next::Second(_) => Accounted::default(),
        _ => account.accounted,
      };
      totals.pages += 1;
      totals.frames += frames as u64;
      totals.events += account.events as u64;
      totals.duplicates += account.duplicates as u64;
      totals.malformed += account.malformed as u64;
      totals.refetched += account.refetched as u64;
      totals.isolated += account.isolated as u64;
      tracing::info!(
        phase = "history_progress",
        source = self.name(),
        until,
        oldest,
        next = after,
        step = match step {
          Next::Done => "done",
          Next::Page(_) => "page",
          Next::Second(_) => "second",
          Next::Unreadable => unreachable!(),
        },
        frames,
        events = account.events,
        duplicates = account.duplicates,
        malformed = account.malformed,
        refetched = account.refetched,
        isolated = account.isolated,
        unresolved = account.unresolved,
        ms = started.elapsed().as_millis() as u64
      );
      let Some(low) = after else {
        // Every row sent is committed before the history counts as read.
        let Ok(generation) = self.flush() else {
          return false;
        };
        tracing::info!(
          phase = "kind5_bootstrap_finished",
          source = self.name(),
          since = 0,
          generation,
          pages = totals.pages,
          frames = totals.frames,
          events = totals.events,
          duplicates = totals.duplicates,
          malformed = totals.malformed,
          seconds = totals.seconds,
          unresolved = totals.unresolved,
          refetched = totals.refetched,
          isolated = totals.isolated
        );
        return !cancelled.load(Ordering::Acquire);
      };
      if self
        .send(SourceMessage::History {
          source: self.source.relay.id.clone(),
          low,
        })
        .is_err()
      {
        return false;
      }
      until = Some(low);
    }
  }

  fn history_cursor(&self) -> Result<Option<u64>> {
    let (reply, receive) = oneshot::channel();
    self.send(SourceMessage::HistoryCursor {
      source: self.source.relay.id.clone(),
      reply,
    })?;
    Ok(receive.blocking_recv()?)
  }

  /// An empty page ends the walk only if the relay also counts no kind 5 at or below the cursor:
  /// a relay that answers every REQ with a bare EOSE must not open
  /// the fence. One `COUNT {kinds:[5], until}` (no `until` when there is no cursor yet), and only
  /// an exact zero agrees: an approximate or limited count is no proof, as in an
  /// ordinary reconciliation window.
  fn confirm_end(&self, until: Option<u64>, relay: &Relay) -> Result<(), &'static str> {
    match relay.history_count(until) {
      Ok(count) if count.limited == Some(true) || count.approximate == Some(true) => {
        Err("history_count_approximate")
      }
      Ok(count) if count.count == 0 => Ok(()),
      Ok(_) => Err("history_count_nonzero"),
      Err(QueryError::Shutdown) => Err("shutdown"),
      Err(QueryError::Timeout) => Err("history_count_timeout"),
      Err(_) => Err("history_count_failed"),
    }
  }

  fn kind5_windows(&self, since: u64, until: u64) -> Result<Vec<Window>> {
    let (reply, receive) = oneshot::channel();
    self.send(SourceMessage::Kind5Windows {
      source: self.source.relay.id.clone(),
      since,
      until,
      rows: self.runtime.0.options.recheck_rows,
      reply,
    })?;
    Ok(receive.blocking_recv()?)
  }

  /// `exact_id`: the copy is the relay's answer to a request for this exact ID, not a page frame.
  fn send_history_event(
    &self,
    event: Event,
    acquired: u64,
    exact_id: bool,
    relay: &Relay,
  ) -> Result<()> {
    self.send_before(
      SourceMessage::Event(SourcedEvent {
        version: Version,
        event,
        source_id: self.source.relay.id.clone(),
        received_at: self.now(),
        acquisition_started_at: Some(acquired),
        via: Via::Catchup,
        exact_id,
      }),
      relay,
    )
  }

  /// The kind 5 events the relay may have received for the walked range while this process was
  /// not listening (a restart or a lost subscription before the fence opened): compare
  /// `[low, ∞)` with `k5_seen` by NEG, in windows cut from the local rows, before the walk goes on.
  /// The cost is the walked range, never a window tree. The windows hold about
  /// `recheck_rows` local rows each and end at now plus a margin; the rest of time is the last
  /// window.
  fn recheck_walked(&self, low: u64, cancelled: &AtomicBool) -> bool {
    let range = Window {
      since: low,
      until: u64::MAX,
    };
    let edge = self.now().saturating_add(RECHECK_MARGIN).max(low);
    let Ok(mut windows) = self.kind5_windows(low, edge) else {
      return false;
    };
    if edge < u64::MAX {
      windows.push(Window {
        since: edge + 1,
        until: u64::MAX,
      });
    }
    tracing::info!(
      phase = "history_recheck_started",
      source = self.name(),
      since = low,
      windows = windows.len()
    );
    // `scan` takes windows from the end: the newest first.
    if !self.reconcile_history(range, windows, cancelled) {
      return false;
    }
    tracing::info!(
      phase = "history_rechecked",
      source = self.name(),
      since = low
    );
    true
  }

  /// A page that held unresolved frames: compare `[oldest, until]` by NEG before the cursor moves. Before the first cursor the range ends at
  /// `u64::MAX`, cut at now plus the margin as in the re-check, so a split halves real time.
  fn reconcile_unresolved(
    &self,
    oldest: u64,
    until: Option<u64>,
    unresolved: usize,
    cancelled: &AtomicBool,
  ) -> bool {
    let range = Window {
      since: oldest,
      until: until.unwrap_or(u64::MAX),
    };
    let mut windows = vec![range];
    if until.is_none() {
      let edge = self.now().saturating_add(RECHECK_MARGIN).max(oldest);
      if edge < u64::MAX {
        // `scan` takes windows from the end: the newest first.
        windows = vec![
          Window {
            since: oldest,
            until: edge,
          },
          Window {
            since: edge + 1,
            until: u64::MAX,
          },
        ];
      }
    }
    tracing::warn!(
      phase = "history_page_unresolved",
      source = self.name(),
      since = range.since,
      until = range.until,
      unresolved
    );
    self.reconcile_history(range, windows, cancelled)
  }

  /// A second the pages cannot get below: compare it by NEG, which has no page limit.
  fn reconcile_second(&self, second: u64, cancelled: &AtomicBool) -> bool {
    let window = Window {
      since: second,
      until: second,
    };
    self.reconcile_history(window, vec![window], cancelled)
  }

  /// Compare kind 5 windows of the history with `k5_seen` by NEG (COUNT, NEG, exact-ID fetch, the
  /// absence rules of every other scan) until every window is complete. False when stopped.
  fn reconcile_history(&self, range: Window, windows: Vec<Window>, cancelled: &AtomicBool) -> bool {
    let mut remaining: Vec<_> = windows.into_iter().map(|window| (5, window)).collect();
    // Passes that left windows incomplete; the wait between them backs off as a page's does.
    let mut attempt = 0;
    loop {
      if self.output.is_closed()
        || cancelled.load(Ordering::Acquire)
        || self.source.relay.stopping()
      {
        return false;
      }
      let run = self.runtime.allocate_run();
      let report = self.scan(run, "bootstrap", range, None, remaining, Some(cancelled));
      if cancelled.load(Ordering::Acquire) || self.source.relay.stopping() {
        return false;
      }
      report.log(self, run);
      remaining = report.remaining;
      if remaining.is_empty() {
        return true;
      }
      // An incomplete window (`ids_missing` of a relay that lists an ID in NEG but does not
      // deliver it, say) can last: back off from 250 ms to 30 s, with a warn line and a count on
      // every retry. Each window also logs `window_incomplete`.
      let wait = backoff(&mut attempt);
      self
        .runtime
        .0
        .metrics
        .sync_incomplete_total
        .with_label_values(&[self.name(), "history_neg_incomplete"])
        .inc();
      self.runtime.dirty();
      tracing::warn!(
        phase = "history_neg_retry",
        source = self.name(),
        since = range.since,
        until = range.until,
        windows = remaining.len(),
        attempt,
        retry_ms = wait.as_millis() as u64
      );
      if !self.wait(wait, &|| {
        self.output.is_closed() || cancelled.load(Ordering::Acquire)
      }) {
        return false;
      }
    }
  }

  /// The page at `until` did not complete: count it (`argus_sync_incomplete_total`), log
  /// `history_page_failed` and wait before the next attempt, doubling the wait from `RETRY` up to
  /// `RETRY_MAX` while the same page keeps failing. False if a stop came meanwhile.
  fn retry(
    &self,
    until: Option<u64>,
    reason: &'static str,
    attempt: &mut u32,
    stopped: &dyn Fn() -> bool,
  ) -> bool {
    let wait = backoff(attempt);
    self
      .runtime
      .0
      .metrics
      .sync_incomplete_total
      .with_label_values(&[self.name(), reason])
      .inc();
    self.runtime.dirty();
    tracing::warn!(
      phase = "history_page_failed",
      source = self.name(),
      until,
      reason,
      attempt = *attempt,
      retry_ms = wait.as_millis() as u64
    );
    self.wait(wait, stopped)
  }

  /// Account for every frame of a page, sending what is verified to the
  /// writer. A frame is accounted for in exactly these cases:
  /// - it is a verified event (ID and signature), from the page or from its delivered exact-ID
  ///   copy;
  /// - the relay's delivered exact-ID copy is malformed: isolated as before;
  /// - the relay's delivered exact-ID copy hashes to the requested ID and its signature fails: it
  ///   is handed to the judge, which records `Invalid` for this source;
  /// - the last page accounted for it: a duplicate.
  ///
  /// Every other frame is unresolved: its time never places the page and nothing is recorded for
  /// it. That includes a delivered exact-ID copy that does not hash to the requested ID:
  /// it proves nothing about the stored event. Its `created_at` is kept only as a fallback bound
  /// (`Account::bound`, the oldest such time): when no accounted frame gives the page a time, the
  /// walk takes the bound as the page's place, and because the page then has an unresolved frame,
  /// the range `[bound, until]` (or the cursor's second, when the bound is not below it) is
  /// compared by NEG before the cursor moves. A bound newer than the real event leaves the event
  /// below the cursor for the next page; an older one puts it inside the NEG range. The exact-ID
  /// fetch goes through `fetch_positive`, as a reconciliation's does, and a failed fetch is retried
  /// (`history_page_failed`, reasons `malformed_fetch_*`) before the cursor moves. `None` when
  /// stopped.
  #[allow(clippy::too_many_arguments)]
  fn account(
    &self,
    page: Page,
    previous: &Accounted,
    secp: &Secp256k1<VerifyOnly>,
    acquired: u64,
    until: Option<u64>,
    relay: &Relay,
    attempt: &mut u32,
    stopped: &dyn Fn() -> bool,
  ) -> Option<Account> {
    let mut account = Account {
      unresolved: page.untimed + page.anonymous,
      malformed: page.untimed + page.anonymous,
      ..Account::default()
    };
    let mut times = Vec::new();
    let mut bound = None;
    // IDs to fetch by exact ID: page frames that are not verified and not yet accounted for.
    let mut suspects = BTreeSet::new();
    // Those of them that did not decode, and how many of these end isolated.
    let mut undecoded = BTreeSet::new();
    let mut recorded = 0;
    for event in page.events {
      if let Some(&at) = previous.verified.get(&event.id) {
        account.duplicates += 1;
        account.accounted.verified.insert(event.id, at);
        times.push(at);
      } else if event.verify(secp).is_ok() {
        account.events += 1;
        account
          .accounted
          .verified
          .insert(event.id, event.created_at);
        times.push(event.created_at);
        if self
          .send_history_event(event, acquired, false, relay)
          .is_err()
        {
          return None;
        }
      } else if let Some(&at) = previous.bad.get(&event.id) {
        account.duplicates += 1;
        account.accounted.bad.insert(event.id, at);
        times.extend(at);
      } else {
        suspects.insert(event.id);
      }
    }
    for id in page.malformed {
      if let Some(&at) = previous.verified.get(&id) {
        account.duplicates += 1;
        account.accounted.verified.insert(id, at);
        times.push(at);
      } else if let Some(&at) = previous.bad.get(&id) {
        account.duplicates += 1;
        account.accounted.bad.insert(id, at);
        times.extend(at);
      } else {
        account.malformed += 1;
        suspects.insert(id);
        undecoded.insert(id);
      }
    }
    let ids: Vec<_> = suspects.into_iter().collect();
    for chunk in ids.chunks(relay.fetch_limit()) {
      let (response, fetched_at) = loop {
        if stopped() {
          return None;
        }
        // Before the request, as the exact-ID fetch of a reconciliation reads it.
        let fetched_at = self.now();
        match relay.fetch_positive(chunk) {
          Ok(response) => break (response, fetched_at),
          Err(QueryError::Shutdown) => return None,
          Err(error) => {
            if !self.retry(until, malformed_fetch_reason(error), attempt, stopped) {
              return None;
            }
          }
        }
      };
      // Every requested ID the relay delivered no copy of stays unresolved.
      let mut left: BTreeSet<_> = chunk.iter().copied().collect();
      for event in response.events {
        left.remove(&event.id);
        let verified = event.verify(secp);
        if matches!(verified, Err(VerificationError::Id)) {
          // Delivered, but its content does not hash to the requested ID: no proof the stored copy
          // is bad. Unresolved: nothing is sent or recorded, and its time only
          // bounds the range NEG, whose exact-ID fetch decides the ID.
          account.unresolved += 1;
          bound = Some(bound.map_or(event.created_at, |at: u64| at.min(event.created_at)));
        } else if verified.is_err() {
          // Bad too: the relay's own copy hashes to the ID and its signature fails. The judge
          // records `Invalid` for this source.
          account.isolated += 1;
          account
            .accounted
            .bad
            .insert(event.id, Some(event.created_at));
          times.push(event.created_at);
          if relay.admit_event().is_err()
            || self
              .send_history_event(event, fetched_at, true, relay)
              .is_err()
          {
            return None;
          }
        } else if event.kind == 5 {
          account.refetched += 1;
          account
            .accounted
            .verified
            .insert(event.id, event.created_at);
          times.push(event.created_at);
          if relay.admit_event().is_err()
            || self
              .send_history_event(event, fetched_at, true, relay)
              .is_err()
          {
            return None;
          }
        } else {
          // A valid event of another kind behind a page frame: it says nothing about the history.
          account.unresolved += 1;
        }
      }
      // Malformed copies: isolated, counted where they are recorded.
      let mut isolate = Vec::new();
      for id in response.malformed {
        left.remove(&id);
        let at = response.malformed_at.get(&id).copied();
        account.isolated += 1;
        account.accounted.bad.insert(id, at);
        times.extend(at);
        recorded += usize::from(undecoded.contains(&id));
        isolate.push(id);
      }
      account.unresolved += left.len();
      if self.record_malformed(isolate, relay).is_err() {
        return None;
      }
    }
    // Undecodable frames are counted once each read; an isolated ID is counted where it is
    // recorded.
    let counted = account.malformed - recorded;
    if counted > 0 {
      self.count_malformed(MalformedStage::Reconcile, counted);
    }
    account.oldest = times.into_iter().min();
    account.bound = bound;
    Some(account)
  }

  /// Wait before another attempt; false if a stop came meanwhile.
  fn wait(&self, wait: Duration, stopped: &dyn Fn() -> bool) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
      if stopped() || self.source.relay.stopping() {
        return false;
      }
      thread::sleep(POLL);
    }
    true
  }
}

/// Count one more attempt that did not complete and return the wait before the next: `RETRY`,
/// doubling with each attempt, at most `RETRY_MAX`.
fn backoff(attempt: &mut u32) -> Duration {
  *attempt += 1;
  RETRY
    .saturating_mul(1 << (*attempt - 1).min(16))
    .min(RETRY_MAX)
}

fn malformed_fetch_reason(error: QueryError) -> &'static str {
  match error {
    QueryError::Timeout | QueryError::Subscription => "malformed_fetch_timeout",
    _ => "malformed_fetch_failed",
  }
}

fn page_reason(error: QueryError) -> &'static str {
  match error {
    QueryError::Timeout | QueryError::Subscription => "page_timeout",
    QueryError::Limit | QueryError::Capacity => "page_limit",
    QueryError::Closed => "page_closed",
    QueryError::Disconnected => "page_disconnected",
    QueryError::Protocol(_) => "page_protocol",
    QueryError::Unconfirmed => "page_unconfirmed",
    QueryError::Shutdown => "shutdown",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::collections::BTreeSet;

  #[test]
  fn an_empty_page_ends_the_walk_and_nothing_else_does() {
    assert_eq!(next(None, 0, None), Next::Done, "an empty relay");
    assert_eq!(next(Some(7), 0, None), Next::Done);
    // A short page is never by itself the end: it moves the cursor like a full one.
    assert_eq!(next(None, 3, Some(40)), Next::Page(40));
    assert_eq!(next(Some(50), 1, Some(40)), Next::Page(40));
    // A page all in the cursor's second makes no progress, short or full.
    assert_eq!(next(Some(40), 500, Some(40)), Next::Second(40));
    assert_eq!(next(Some(40), 2, Some(40)), Next::Second(40));
    // The first page has no cursor, so it always moves.
    assert_eq!(next(None, 500, Some(40)), Next::Page(40));
    // Frames whose `created_at` nobody could read give no cursor.
    assert_eq!(next(Some(40), 2, None), Next::Unreadable);
    assert_eq!(next(None, 2, None), Next::Unreadable);
  }

  /// The walk against a model relay that answers `REQ {kinds:[5], until, limit}` with the newest
  /// `min(limit, cap)` events at or before `until`, and a one-second NEG that returns every event
  /// of that second. Returns the events read and the number of page requests.
  fn simulate(relay: &[(u64, u32)], limit: usize, cap: usize) -> (BTreeSet<(u64, u32)>, usize) {
    let mut sorted = relay.to_vec();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    let mut seen = BTreeSet::new();
    let mut until = None;
    let mut requests = 0;
    loop {
      requests += 1;
      assert!(requests < 100_000, "the walk did not end");
      let page: Vec<_> = sorted
        .iter()
        .filter(|(created_at, _)| until.is_none_or(|until| *created_at <= until))
        .take(limit.min(cap))
        .copied()
        .collect();
      seen.extend(&page);
      let oldest = page.iter().map(|(created_at, _)| *created_at).min();
      match next(until, page.len(), oldest) {
        Next::Done => return (seen, requests),
        Next::Page(cursor) => until = Some(cursor),
        Next::Second(second) => {
          seen.extend(
            sorted
              .iter()
              .filter(|(created_at, _)| *created_at == second),
          );
          match second.checked_sub(1) {
            Some(below) => until = Some(below),
            None => return (seen, requests),
          }
        }
        Next::Unreadable => unreachable!("every model event has a created_at"),
      }
    }
  }

  #[test]
  // The cursor rule: bursts of 501 and 1,200 events in one second,
  // a relay that caps pages below the requested limit, a burst in second 0, and seconds holding
  // exactly a page.
  fn the_cursor_rule_reads_every_event() {
    let mut relay = Vec::new();
    let mut n = 0;
    let mut add = |relay: &mut Vec<(u64, u32)>, second: u64, count: usize| {
      for _ in 0..count {
        relay.push((second, n));
        n += 1;
      }
    };
    add(&mut relay, 0, 700);
    for second in (1..3000).step_by(7) {
      add(&mut relay, second, 3);
    }
    add(&mut relay, 1500, 501);
    add(&mut relay, 2500, 1200);
    add(&mut relay, 2600, 500);
    add(&mut relay, 2601, 499);
    add(&mut relay, 2602, 1);
    let all: BTreeSet<_> = relay.iter().copied().collect();
    for (limit, cap) in [(500, 500), (500, 100), (500, 1), (100, 500), (500, 499)] {
      let (seen, _) = simulate(&relay, limit, cap);
      assert_eq!(seen, all, "limit {limit}, cap {cap}");
    }
    assert_eq!(
      simulate(&[], 500, 500),
      (BTreeSet::new(), 1),
      "an empty relay"
    );
  }
}
