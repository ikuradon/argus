//! Graceful shutdown bookkeeping.
//!
//! On SIGTERM or SIGINT serve stops accepting, lets in-flight HTTP requests finish, closes every
//! WebSocket with close code 1001 (never a per-subscription CLOSED, like the D37 lifetime close, so
//! clients resubscribe on their own) and then leaves within a bound.
//!
//! Every accepted connection and every WebSocket session holds a [`Guard`]. The drain waits for the
//! count of live guards to reach zero.

use std::{
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};

use tokio::sync::{Notify, watch};

pub(crate) struct Drain {
  stop: watch::Sender<bool>,
  active: AtomicUsize,
  idle: Notify,
}

impl Default for Drain {
  fn default() -> Self {
    Self {
      stop: watch::channel(false).0,
      active: AtomicUsize::new(0),
      idle: Notify::new(),
    }
  }
}

pub(crate) struct Guard(Arc<Drain>);

impl Drop for Guard {
  fn drop(&mut self) {
    if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
      self.0.idle.notify_waiters();
    }
  }
}

impl Drain {
  /// Count a connection or session. The guard lives as long as the work does.
  pub(crate) fn guard(self: &Arc<Self>) -> Guard {
    self.active.fetch_add(1, Ordering::AcqRel);
    Guard(Arc::clone(self))
  }

  pub(crate) fn active(&self) -> usize {
    self.active.load(Ordering::Acquire)
  }

  pub(crate) fn stopping(&self) -> bool {
    *self.stop.borrow()
  }

  /// A receiver that reports `true` once shutdown has begun, immediately if it already has.
  pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
    self.stop.subscribe()
  }

  pub(crate) fn begin(&self) {
    self.stop.send_replace(true);
  }

  /// Wait until nothing is live. `false` when `bound` ran out first.
  pub(crate) async fn wait_idle(&self, bound: Duration) -> bool {
    let wait = async {
      loop {
        let notified = self.idle.notified();
        tokio::pin!(notified);
        // Register before the check so that a guard dropped in between is not missed.
        notified.as_mut().enable();
        if self.active() == 0 {
          return;
        }
        notified.await;
      }
    };
    tokio::time::timeout(bound, wait).await.is_ok()
  }
}

/// Resolve when the stop signal is `true`.
pub(crate) async fn stopped(receiver: &mut watch::Receiver<bool>) {
  let _ = receiver.wait_for(|stopped| *stopped).await;
}
