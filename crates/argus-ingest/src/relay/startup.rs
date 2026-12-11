use super::*;
use std::time::Instant;

const STARTUP_ID: &str = "kind5-startup";
pub(super) const LIVE_ID: &str = "live";

pub(super) struct StartupBarrier {
  waiting_history: usize,
  waiting_live: usize,
}

impl StartupBarrier {
  pub(super) fn new(sources: usize) -> Self {
    Self {
      waiting_history: sources,
      waiting_live: sources,
    }
  }
}

#[derive(Default)]
struct Arrival {
  history: bool,
  live: bool,
}

impl Arrival {
  fn history(&mut self, barrier: &Mutex<StartupBarrier>) {
    if !self.history {
      self.history = true;
      barrier.lock().unwrap().waiting_history -= 1;
    }
  }

  fn ready(&mut self, worker: &Worker, barrier: &Mutex<StartupBarrier>) {
    let mut barrier = barrier.lock().unwrap();
    if !self.live {
      self.live = true;
      barrier.waiting_live -= 1;
    }
    if barrier.waiting_history == 0 && barrier.waiting_live == 0 && !worker.runtime.startup_failed()
    {
      worker.runtime.0.bootstrapped.store(true, Ordering::Release);
    }
  }

  fn invalidate(&mut self, worker: &Worker, barrier: &Mutex<StartupBarrier>) {
    let mut barrier = barrier.lock().unwrap();
    if !worker.runtime.bootstrap_ready() {
      barrier.waiting_history += usize::from(self.history);
      barrier.waiting_live += usize::from(self.live);
    }
    *self = Self::default();
  }

  fn priority_input(&mut self, worker: &Worker, barrier: &Mutex<StartupBarrier>) {
    let mut barrier = barrier.lock().unwrap();
    if self.live && !worker.runtime.bootstrap_ready() {
      self.live = false;
      barrier.waiting_live += 1;
    }
  }
}

pub(super) struct Prepared {
  pub socket: Connection,
}

impl Worker {
  pub(super) fn prepare_bootstrap(&self, barrier: &Mutex<StartupBarrier>) -> Option<Prepared> {
    let mut arrival = Arrival::default();
    if !self.source.negentropy || self.bootstrap_status(false).ok()? {
      arrival.history(barrier);
      arrival.ready(self, barrier);
      while !self.runtime.bootstrap_ready() && !self.output.is_closed() {
        thread::sleep(POLL);
      }
      return None;
    }

    let startup = Sensitive::new(STARTUP_ID.into());
    let live = Sensitive::new(LIVE_ID.into());
    while !self.output.is_closed() {
      let Ok(mut socket) = self.source.relay.connect() else {
        thread::sleep(POLL);
        continue;
      };
      if self
        .source
        .relay
        .subscribe_kinds(&mut socket, &startup, &[5])
        .is_err()
      {
        thread::sleep(POLL);
        continue;
      }
      // Isolate only the subscription that is open in each phase.
      socket.isolate_events([startup.clone()]);
      if !self.await_eose(&mut socket, &startup) {
        thread::sleep(POLL);
        continue;
      }
      let worker = self.clone();
      let (done, history) = std::sync::mpsc::channel();
      let cancelled = Arc::new(AtomicBool::new(false));
      let sweep_cancelled = cancelled.clone();
      thread::spawn(move || {
        if worker.walk_history(&sweep_cancelled) {
          let _ = done.send(());
        }
      });

      if self
        .handoff(
          &mut socket,
          &startup,
          &live,
          barrier,
          &mut arrival,
          &history,
        )
        .is_ok()
      {
        if self.bootstrap_status(true).is_err() {
          return None;
        }
        return Some(Prepared { socket });
      }
      arrival.invalidate(self, barrier);
      drop(socket);
      // A success on the invalidated subscription cannot satisfy the
      // next fence. Avoid adding a second history sweep while it exits.
      cancelled.store(true, Ordering::Release);
      // A successful try_recv already drained the sole notification.
      let _ = history.recv();
      if self.runtime.bootstrap_ready() || self.runtime.startup_failed() {
        // The handoff had reached EOSE before the barrier opened.
        // Normal reconnect recovery owns failures after this point.
        return None;
      }
      thread::sleep(POLL);
    }
    None
  }

  fn handoff(
    &self,
    socket: &mut Connection,
    startup: &Sensitive<String>,
    live: &Sensitive<String>,
    barrier: &Mutex<StartupBarrier>,
    arrival: &mut Arrival,
    history: &std::sync::mpsc::Receiver<()>,
  ) -> Result<(), QueryError> {
    let timeout = Duration::from_secs(self.source.relay.timeout);
    let mut eose_deadline = None;
    let mut live_open = false;
    while !self.output.is_closed() {
      if arrival.live && self.runtime.bootstrap_ready() {
        return Ok(());
      }
      if !arrival.history && history.try_recv().is_ok() {
        arrival.history(barrier);
      }
      if eose_deadline.is_none() && !live_open && barrier.lock().unwrap().waiting_history == 0 {
        self.source.relay.subscribe(socket, live)?;
        socket.isolate_events([startup.clone(), live.clone()]);
        eose_deadline = Some(Instant::now() + timeout);
      }
      match socket.read_until(eose_deadline.unwrap_or_else(|| Instant::now() + timeout))? {
        Some(Incoming::Malformed(frame)) => self.drop_malformed(frame.id),
        Some(Incoming::Nostr(RelayMessage::Closed(id, _)))
          if id == *live || !live_open && id == *startup =>
        {
          return Err(QueryError::Closed);
        }
        Some(Incoming::Nostr(RelayMessage::Eose(id))) if id == *live && eose_deadline.is_some() => {
          socket.send(argus_nostr::ClientMessage::Close(startup.clone()))?;
          socket.isolate_events([live.clone()]);
          live_open = true;
          eose_deadline = None;
          self.flush().map_err(|_| QueryError::Disconnected)?;
          arrival.ready(self, barrier);
        }
        Some(Incoming::Nostr(RelayMessage::Event(id, event)))
          if event.kind == 5 && (id == *startup || id == *live) =>
        {
          arrival.priority_input(self, barrier);
          self
            .emit(event, self.now(), Via::Catchup)
            .map_err(|_| QueryError::Disconnected)?;
          if live_open {
            self.flush().map_err(|_| QueryError::Disconnected)?;
            arrival.ready(self, barrier);
          }
        }
        Some(Incoming::Nostr(RelayMessage::Event(id, event)))
          if id == *live && self.source.relay.kinds.contains(&event.kind) =>
        {
          let received_at = self.now();
          let guard = barrier.lock().unwrap();
          if self.runtime.bootstrap_ready() {
            drop(guard);
            self.drain_staging().map_err(|_| {
              self.drain_failed();
              QueryError::Disconnected
            })?;
            self
              .emit(event, received_at, Via::Live)
              .map_err(|_| QueryError::Disconnected)?;
          } else if self.stage_event(event, received_at).is_err() {
            self.staging_error("write");
            return Err(QueryError::Capacity);
          }
        }
        _ => (),
      }
    }
    Err(QueryError::Disconnected)
  }

  pub(super) fn await_eose(&self, socket: &mut Connection, id: &Sensitive<String>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(self.source.relay.timeout);
    let startup = id.expose() == STARTUP_ID;
    loop {
      match socket.read_until(deadline) {
        Ok(Some(Incoming::Nostr(RelayMessage::Eose(reply)))) if reply == *id => {
          return true;
        }
        Ok(Some(Incoming::Nostr(RelayMessage::Event(reply, event))))
          if reply == *id
            && self.source.relay.kinds.contains(&event.kind)
            && (!startup || event.kind == 5) =>
        {
          let via = if startup { Via::Catchup } else { Via::Live };
          if self.emit(event, self.now(), via).is_err() {
            return false;
          }
        }
        Ok(Some(Incoming::Malformed(frame))) => self.drop_malformed(frame.id),
        Ok(Some(Incoming::Nostr(RelayMessage::Closed(reply, _)))) if reply == *id => {
          return false;
        }
        Err(_) => return false,
        _ => (),
      }
    }
  }
}
