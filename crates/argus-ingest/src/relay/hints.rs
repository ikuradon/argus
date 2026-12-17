//! A bounded, expiring, in-memory memory of IDs whose live or startup frame
//! could not be decoded, or whose copy from a lane other than an exact-ID reply
//! the judge rejected for its ID or signature (docs/history/invalid-rule.md).
//!
//! The hint is never a durable record and never excludes an event from
//! anything. Its only job is to tell the hourly pass that a relay-listed ID
//! missing from the store is probably the event it already failed to decode,
//! so the pass does not reconnect the live worker every hour for it. The pass
//! still fetches a hinted ID by exact ID: a valid result is ingested, and a
//! malformed one, or one with a bad signature, writes the durable record.

use std::collections::BTreeMap;

use argus_nostr::EventId;

/// Hinted IDs per source and process. Past the cap a new ID is not hinted and
/// the hourly pass treats it as an ordinary live gap (a reconnect).
pub(super) const CAPACITY: usize = 1024;
/// A hint lives 26 hours: the daily pass, 24 hours apart, fetches the ID by exact ID again before
/// it lapses, and a rejection there renews it. The two hours of slack keep the watchdog
/// from reconnecting once a day for a copy that is bad for good; a daily pass later than that, or a
/// restart (hints are lost), can still cost one reconnect.
pub(super) const TTL: u64 = 26 * 3_600;

#[derive(Default)]
pub(super) struct LiveHints {
  expires: BTreeMap<EventId, u64>,
}

impl LiveHints {
  /// Remember `id` until `now + TTL`. Returns false when it was not stored
  /// because the set is full of unexpired hints.
  pub(super) fn note(&mut self, id: EventId, now: u64) -> bool {
    if let Some(until) = self.expires.get_mut(&id) {
      *until = now + TTL;
      return true;
    }
    if self.expires.len() >= CAPACITY {
      self.expires.retain(|_, until| *until > now);
    }
    if self.expires.len() >= CAPACITY {
      return false;
    }
    self.expires.insert(id, now + TTL);
    true
  }

  pub(super) fn contains(&self, id: &EventId, now: u64) -> bool {
    self.expires.get(id).is_some_and(|until| *until > now)
  }

  pub(super) fn forget(&mut self, ids: &[EventId]) {
    for id in ids {
      self.expires.remove(id);
    }
  }

  #[cfg(test)]
  fn len(&self) -> usize {
    self.expires.len()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn id(n: u32) -> EventId {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    EventId::from_bytes(bytes)
  }

  #[test]
  fn a_hint_expires_after_the_ttl() {
    let mut hints = LiveHints::default();
    assert!(hints.note(id(1), 100));
    assert!(hints.contains(&id(1), 100 + TTL - 1));
    assert!(!hints.contains(&id(1), 100 + TTL));
  }

  #[test]
  fn past_the_cap_a_new_id_is_not_hinted_until_old_ones_expire() {
    let mut hints = LiveHints::default();
    for n in 0..CAPACITY as u32 {
      assert!(hints.note(id(n), 100));
    }
    assert_eq!(hints.len(), CAPACITY);
    let extra = id(CAPACITY as u32);
    assert!(!hints.note(extra, 101), "full: the new id is not hinted");
    assert!(!hints.contains(&extra, 101));
    assert!(hints.contains(&id(0), 101), "stored hints are kept");
    assert!(
      hints.note(id(0), 101),
      "a stored id can be refreshed when full"
    );
    assert!(hints.note(extra, 100 + TTL), "expired hints make room");
    // Only the refreshed id and the new one survive the expiry.
    assert_eq!(hints.len(), 2);
    assert!(hints.contains(&extra, 100 + TTL));
    assert!(hints.contains(&id(0), 100 + TTL));
    assert!(!hints.contains(&id(1), 100 + TTL));
  }

  #[test]
  fn forget_drops_a_hint() {
    let mut hints = LiveHints::default();
    hints.note(id(1), 0);
    hints.forget(&[id(1)]);
    assert!(!hints.contains(&id(1), 0));
  }
}
