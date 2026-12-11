//! A local WebSocket fault injector. CLI writes and scans bypass it.
use std::{
  collections::{BTreeMap, BTreeSet},
  io::{self, Read, Write},
  net::{SocketAddr, TcpListener, TcpStream},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  thread::{self, JoinHandle},
  time::{Duration, Instant},
};

use argus_nostr::EventId;
use serde_json::{Value, json};
use tungstenite::{
  Message, WebSocket, accept, client,
  protocol::frame::{
    Frame as WireFrame,
    coding::{Data, OpCode},
  },
};

use super::{relay::idle, wait};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
  Request,
  Response,
}

pub use Direction::{Request, Response};

pub enum Action {
  Drop,
  Disconnect,
  Repeat,
  Fragment,
  Send(Value),
  Hold(Arc<AtomicBool>),
  /// Deliver an EVENT with `"content": null`, which no strict decoder accepts.
  Corrupt,
  /// Send a different request or response with the original subscription ID.
  Replace(fn(&Value) -> Value),
}

impl Action {
  fn label(&self) -> &'static str {
    match self {
      Self::Drop => "dropped",
      Self::Disconnect => "disconnected",
      Self::Repeat => "repeated",
      Self::Fragment => "fragmented",
      Self::Send(_) => "replaced",
      Self::Hold(_) => "held",
      Self::Corrupt => "corrupted",
      Self::Replace(_) => "replaced",
    }
  }
}

type MatchFrame = Box<dyn Fn(usize, &Value) -> bool + Send>;

struct Rule {
  direction: Direction,
  matches: MatchFrame,
  action: Action,
}

#[derive(Clone, Debug)]
pub struct Frame {
  pub connection: usize,
  pub direction: Direction,
  pub body: Value,
  pub action: &'static str,
  pub at: Instant,
  pub sending: Option<Instant>,
  pub sent: Option<Instant>,
  pub delivered: Option<Value>,
}

#[derive(Default)]
struct State {
  rules: Vec<Rule>,
  frames: Vec<Frame>,
  drop_live: bool,
  drop_pong: bool,
  /// Event ID in hex -> subscription ID prefixes it is corrupted on (all if empty).
  corrupt: BTreeMap<String, Vec<&'static str>>,
  replay: BTreeMap<usize, Vec<Value>>,
}

#[derive(Clone)]
struct Link {
  state: Arc<Mutex<State>>,
  cut: Arc<AtomicBool>,
  stop: Arc<AtomicBool>,
}

pub struct Proxy {
  pub addr: SocketAddr,
  link: Link,
  thread: Option<JoinHandle<()>>,
}

impl Proxy {
  pub fn new(upstream: SocketAddr) -> Self {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let link = Link {
      state: Arc::default(),
      cut: Arc::default(),
      stop: Arc::default(),
    };
    let worker = link.clone();
    let thread = thread::spawn(move || {
      let mut sessions: Vec<JoinHandle<()>> = Vec::new();
      let mut connection = 0;
      while !worker.stop.load(Ordering::SeqCst) {
        match listener.accept() {
          Ok((stream, _)) => {
            if !worker.cut.load(Ordering::SeqCst) {
              connection += 1;
              let link = worker.clone();
              sessions.push(thread::spawn(move || {
                session(link, connection, stream, upstream);
              }));
            }
          }
          Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            thread::sleep(Duration::from_millis(2));
          }
          Err(error) => panic!("proxy accept: {error}"),
        }
        // Bound retained threads even during repeated reconnects.
        let mut i = 0;
        while i < sessions.len() {
          if sessions[i].is_finished() {
            sessions.swap_remove(i).join().unwrap();
          } else {
            i += 1;
          }
        }
      }
      for session in sessions {
        session.join().unwrap();
      }
    });
    Self {
      addr,
      link,
      thread: Some(thread),
    }
  }

  pub fn fault(
    &self,
    direction: Direction,
    matches: impl Fn(&Value) -> bool + Send + 'static,
    action: Action,
  ) {
    self.link.state.lock().unwrap().rules.push(Rule {
      direction,
      matches: Box::new(move |_, frame| matches(frame)),
      action,
    });
  }

  pub fn fault_reply(&self, request: &Frame, verb: &'static str, action: Action) {
    let connection = request.connection;
    let subscription = request.body[1].clone();
    self.link.state.lock().unwrap().rules.push(Rule {
      direction: Response,
      matches: Box::new(move |peer, frame| {
        peer == connection && frame[0] == verb && frame[1] == subscription
      }),
      action,
    });
  }

  pub fn hold_reply(&self, request: &Frame, verb: &'static str) -> Gate {
    let gate = Gate(Arc::default());
    self.fault_reply(request, verb, Action::Hold(gate.0.clone()));
    gate
  }

  pub fn hold(
    &self,
    direction: Direction,
    matches: impl Fn(&Value) -> bool + Send + 'static,
  ) -> Gate {
    let gate = Gate(Arc::default());
    self.fault(direction, matches, Action::Hold(gate.0.clone()));
    gate
  }

  pub fn drop_live(&self, enable: bool) {
    self.link.state.lock().unwrap().drop_live = enable;
  }

  pub fn replay(&self, frame: &Frame) {
    assert_eq!(frame.direction, Response);
    let body = frame
      .delivered
      .clone()
      .expect("previously transmitted frame");
    self.inject(frame.connection, body);
  }

  pub fn inject(&self, connection: usize, body: Value) {
    self
      .link
      .state
      .lock()
      .unwrap()
      .replay
      .entry(connection)
      .or_default()
      .push(body);
  }

  /// Deliver every EVENT for this ID with `"content": null`, as the production
  /// relay stored some events (the pinned strfry rejects them on import).
  pub fn corrupt(&self, id: EventId) {
    self.corrupt_on(id, &[]);
  }

  /// Like `corrupt`, but only on subscriptions whose ID starts with one of
  /// `prefixes`, so the same event stays valid for an exact-ID fetch.
  pub fn corrupt_on(&self, id: EventId, prefixes: &[&'static str]) {
    self
      .link
      .state
      .lock()
      .unwrap()
      .corrupt
      .insert(id.to_hex(), prefixes.to_vec());
  }

  pub fn drop_pong(&self) {
    self.link.state.lock().unwrap().drop_pong = true;
  }

  /// Discard the ingest route while writers and the admin CLI can still use strfry.
  pub fn cut(&self, enable: bool) {
    self.link.cut.store(enable, Ordering::SeqCst);
  }

  pub fn frames(&self) -> Vec<Frame> {
    self.link.state.lock().unwrap().frames.clone()
  }

  pub fn mark(&self) -> usize {
    self.link.state.lock().unwrap().frames.len()
  }

  pub fn seen(&self, after: usize, pred: impl Fn(&Frame) -> bool) -> Frame {
    wait("wire frame at proxy", || {
      self.link.state.lock().unwrap().frames[after..]
        .iter()
        .find(|f| pred(f))
        .cloned()
    })
  }
}

impl Drop for Proxy {
  fn drop(&mut self) {
    self.link.stop.store(true, Ordering::SeqCst);
    if let Some(thread) = self.thread.take() {
      let result = thread.join();
      if !thread::panicking() {
        result.unwrap();
      }
    }
  }
}

pub struct Gate(Arc<AtomicBool>);

impl Drop for Gate {
  fn drop(&mut self) {
    self.0.store(true, Ordering::SeqCst);
  }
}

type Pending = BTreeMap<String, (Arc<AtomicBool>, Vec<(usize, Value)>)>;

struct TransportEnd(Link, usize);

impl Drop for TransportEnd {
  fn drop(&mut self) {
    record(
      &self.0,
      self.1,
      Response,
      json!(["TRANSPORT-CLOSED"]),
      "closed",
    );
  }
}

// The WebSocket implementation queues an automatic Pong after returning a
// Ping. Flush that single pending write to a sink during the fault.
#[derive(Debug)]
struct ProxyStream {
  tcp: TcpStream,
  discard_write: bool,
}

impl Read for ProxyStream {
  fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
    self.tcp.read(buffer)
  }
}

impl Write for ProxyStream {
  fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
    if self.discard_write {
      assert_eq!(
        buffer.first(),
        Some(&0x8a),
        "discarded frame must be a Pong"
      );
      Ok(buffer.len())
    } else {
      self.tcp.write(buffer)
    }
  }

  fn flush(&mut self) -> io::Result<()> {
    self.tcp.flush()
  }
}

impl ProxyStream {
  fn new(tcp: TcpStream) -> Self {
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_nodelay(true).unwrap();
    Self {
      tcp,
      discard_write: false,
    }
  }
}

fn session(link: Link, connection: usize, stream: TcpStream, upstream: SocketAddr) {
  let _closed = TransportEnd(link.clone(), connection);
  let Ok(upstream_tcp) = TcpStream::connect_timeout(&upstream, Duration::from_secs(1)) else {
    return;
  };
  let (Ok(mut downstream), Ok((mut relay, _))) = (
    accept(ProxyStream::new(stream)),
    client(format!("ws://{upstream}"), ProxyStream::new(upstream_tcp)),
  ) else {
    return;
  };
  for socket in [&downstream, &relay] {
    socket
      .get_ref()
      .tcp
      .set_read_timeout(Some(Duration::from_millis(2)))
      .unwrap();
  }
  let mut live = BTreeSet::new();
  let mut to_relay = Pending::new();
  let mut to_client = Pending::new();
  let mut fragment = false;
  while !link.stop.load(Ordering::SeqCst) && !link.cut.load(Ordering::SeqCst) {
    if fragment {
      if downstream
        .send(Message::Frame(WireFrame::message(
          b" ".as_slice(),
          OpCode::Data(Data::Continue),
          false,
        )))
        .is_err()
      {
        return;
      }
      record(
        &link,
        connection,
        Response,
        json!(["FRAGMENT"]),
        "fragmented",
      );
    }
    let replay = link
      .state
      .lock()
      .unwrap()
      .replay
      .remove(&connection)
      .unwrap_or_default();
    for body in replay {
      let index = record_at(
        &link,
        connection,
        Response,
        body.clone(),
        "replayed",
        Instant::now(),
      );
      if !transmit(&link, &mut downstream, index, body, false) {
        return;
      }
    }
    for direction in [Request, Response] {
      if fragment && direction == Response {
        continue;
      }
      let (from, to, pending) = match direction {
        Request => (&mut downstream, &mut relay, &mut to_relay),
        Response => (&mut relay, &mut downstream, &mut to_client),
      };
      let released: Vec<_> = pending
        .iter()
        .filter(|(_, (gate, _))| gate.load(Ordering::SeqCst))
        .map(|(id, _)| id.clone())
        .collect();
      for id in released {
        let (_, frames) = pending.remove(&id).unwrap();
        if !transmit_batch(&link, to, frames) {
          return;
        }
      }
      for _ in 0..64 {
        let frame: Value = match from.read() {
          Ok(Message::Text(text)) => match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => return,
          },
          Ok(Message::Ping(payload)) => {
            let blocked = direction == Request && link.state.lock().unwrap().drop_pong;
            from.get_mut().discard_write = blocked;
            let flushed = from.flush();
            from.get_mut().discard_write = false;
            if flushed.is_err() {
              return;
            }
            record(
              &link,
              connection,
              direction,
              json!(["PING", payload.len()]),
              if blocked { "pong_blocked" } else { "pong_sent" },
            );
            continue;
          }
          Ok(Message::Pong(_)) => continue,
          Err(ref error) if idle(error) => break,
          _ => return,
        };
        let at = Instant::now();
        let subscription = frame[1].as_str().unwrap_or_default();
        if let Some((_, queued)) = pending.get_mut(subscription) {
          let index = record_at(&link, connection, direction, frame.clone(), "queued", at);
          queued.push((index, frame));
          continue;
        }
        let action = {
          let mut state = link.state.lock().unwrap();
          if direction == Request && frame[0] == "REQ" {
            live.remove(subscription);
            if frame[2]["limit"] == 0 {
              live.insert(subscription.to_owned());
            }
          } else if direction == Request && frame[0] == "CLOSE" {
            live.remove(subscription);
          }
          if direction == Response
            && state.drop_live
            && frame[0] == "EVENT"
            && live.contains(subscription)
          {
            Some(Action::Drop)
          } else if direction == Response
            && frame[0] == "EVENT"
            && frame[2]["id"].as_str().is_some_and(|id| {
              state.corrupt.get(id).is_some_and(|prefixes| {
                prefixes.is_empty()
                  || prefixes
                    .iter()
                    .any(|prefix| subscription.starts_with(prefix))
              })
            })
          {
            Some(Action::Corrupt)
          } else {
            state
              .rules
              .iter()
              .position(|rule| rule.direction == direction && (rule.matches)(connection, &frame))
              .map(|index| state.rules.remove(index).action)
          }
        };
        let label = action.as_ref().map_or("forwarded", Action::label);
        let index = record_at(&link, connection, direction, frame.clone(), label, at);
        let sent = match action {
          Some(Action::Drop) => true,
          Some(Action::Disconnect) => {
            link.cut.store(true, Ordering::SeqCst);
            false
          }
          Some(Action::Repeat) => transmit(&link, to, index, frame, true),
          Some(Action::Fragment) => {
            assert_eq!(direction, Response);
            fragment = true;
            to.send(Message::Frame(WireFrame::message(
              b"[".as_slice(),
              OpCode::Data(Data::Text),
              false,
            )))
            .is_ok()
          }
          Some(Action::Corrupt) => {
            let mut body = frame;
            body[2]["content"] = Value::Null;
            transmit(&link, to, index, body, false)
          }
          Some(Action::Replace(change)) => transmit(&link, to, index, change(&frame), false),
          Some(Action::Send(body)) => transmit(&link, to, index, body, false),
          Some(Action::Hold(gate)) => {
            pending.insert(subscription.into(), (gate, vec![(index, frame)]));
            true
          }
          None => transmit(&link, to, index, frame, false),
        };
        if !sent {
          return;
        }
        if fragment && direction == Response {
          break;
        }
      }
    }
  }
}

fn transmit_batch(
  link: &Link,
  to: &mut WebSocket<ProxyStream>,
  frames: Vec<(usize, Value)>,
) -> bool {
  let sending = Instant::now();
  {
    let mut state = link.state.lock().unwrap();
    for (index, _) in &frames {
      state.frames[*index].sending = Some(sending);
    }
  }
  for (_, body) in &frames {
    if to.write(Message::text(body.to_string())).is_err() {
      return false;
    }
  }
  if to.flush().is_err() {
    return false;
  }
  let now = Instant::now();
  let mut state = link.state.lock().unwrap();
  for (index, body) in frames {
    state.frames[index].sent = Some(now);
    state.frames[index].delivered = Some(body);
  }
  true
}

fn transmit(
  link: &Link,
  to: &mut WebSocket<ProxyStream>,
  index: usize,
  body: Value,
  repeat: bool,
) -> bool {
  let payload = Message::text(body.to_string());
  link.state.lock().unwrap().frames[index].sending = Some(Instant::now());
  if to.send(payload.clone()).is_err() || (repeat && to.send(payload).is_err()) {
    return false;
  }
  let mut state = link.state.lock().unwrap();
  state.frames[index].sent = Some(Instant::now());
  state.frames[index].delivered = Some(body);
  true
}

fn record(link: &Link, connection: usize, direction: Direction, body: Value, action: &'static str) {
  record_at(link, connection, direction, body, action, Instant::now());
}

fn record_at(
  link: &Link,
  connection: usize,
  direction: Direction,
  body: Value,
  action: &'static str,
  at: Instant,
) -> usize {
  let mut state = link.state.lock().unwrap();
  let index = state.frames.len();
  state.frames.push(Frame {
    connection,
    direction,
    body,
    action,
    at,
    sending: None,
    sent: None,
    delivered: None,
  });
  index
}
