use std::{
  io::{BufRead, BufReader, Write},
  os::unix::net::{UnixListener, UnixStream},
  sync::mpsc,
};

use anyhow::Context;
use serde_json::{Value, json};

use super::*;

pub(super) fn start(runtime: Runtime, output: SourceSender) -> Result<()> {
  let Some(path) = std::env::var_os("ARGUS_TEST_RELAY_CONTROL") else {
    return Ok(());
  };
  let listener = UnixListener::bind(path).context("bind relay test listener")?;
  thread::spawn(move || {
    let mut held = BTreeMap::new();
    for socket in listener.incoming() {
      let Ok(socket) = socket else {
        break;
      };
      let _ = serve(&runtime, &output, &mut held, socket);
    }
  });
  Ok(())
}

fn serve(
  runtime: &Runtime,
  output: &SourceSender,
  held: &mut BTreeMap<u64, mpsc::Sender<()>>,
  mut socket: UnixStream,
) -> Result<()> {
  socket.set_read_timeout(Some(Duration::from_secs(5)))?;
  let mut line = String::new();
  BufReader::new(&socket).read_line(&mut line)?;
  let reply = match serde_json::from_str(&line)
    .context("control JSON")
    .and_then(|input| dispatch(runtime, output, held, input))
  {
    Ok(reply) => reply,
    Err(err) => json!({"ok":false, "error": err.to_string()}),
  };
  writeln!(socket, "{reply}")?;
  Ok(())
}

fn dispatch(
  runtime: &Runtime,
  output: &SourceSender,
  held: &mut BTreeMap<u64, mpsc::Sender<()>>,
  input: Value,
) -> Result<Value> {
  let op = input["op"].as_str().context("op")?;
  let make_worker = || -> Result<Worker> {
    let name = Sensitive::new(input["source"].as_str().context("source")?.to_owned());
    let source = runtime
      .0
      .sources
      .get(&name)
      .context("source not configured")?;
    Ok(Worker {
      runtime: runtime.clone(),
      source: source.clone(),
      output: output.clone(),
    })
  };
  let number = |key: &str| input[key].as_u64().with_context(|| key.to_owned());
  let window = || -> Result<Window> {
    let window = Window {
      since: number("since")?,
      until: number("until")?,
    };
    anyhow::ensure!(window.since <= window.until, "invalid window");
    Ok(window)
  };
  match op {
    "advance" | "advance_calendar" => {
      let seconds = number("seconds")?;
      if op == "advance_calendar" {
        runtime
          .0
          .clock
          .calendar
          .fetch_add(seconds, Ordering::AcqRel);
      } else {
        runtime
          .0
          .clock
          .manual
          .as_ref()
          .context("manual clock unavailable")?
          .fetch_add(seconds, Ordering::AcqRel);
        runtime
          .0
          .clock
          .logical_heartbeat
          .fetch_add(seconds, Ordering::AcqRel);
      }
      runtime.check_deadlines();
      runtime.schedule(output);
      Ok(json!({"ok":true, "now":runtime.now()}))
    }
    "barrier" => {
      runtime.check_deadlines();
      runtime.schedule(output);
      // The clock and relay sockets are driven by separate workers.
      thread::sleep(POLL * 2);
      let (reply, receive) = oneshot::channel();
      output
        .blocking_send(SourceMessage::Flush(reply))
        .context("writer stopped")?;
      receive.blocking_recv()?;
      Ok(json!({"ok":true}))
    }
    "reconcile" => {
      let worker = make_worker()?;
      let window = window()?;
      let run = runtime.allocate_run();
      thread::spawn(move || {
        worker.reconcile(run, "manual", window, None, &worker.source.relay.kinds);
      });
      Ok(json!({"ok":true, "run":run}))
    }
    "snapshot" => {
      let worker = make_worker()?;
      let kind = input["kind"].as_u64().map(u16::try_from).transpose()?;
      let snapshot = worker.snapshot(window()?, kind)?;
      Ok(json!({"ok":true, "snapshot":snapshot}))
    }
    "fetch_held" => {
      let worker = make_worker()?;
      let ids: Vec<EventId> = serde_json::from_value(input["ids"].clone())?;
      let (release, wait) = mpsc::channel();
      let ticket = runtime.allocate_run();
      held.insert(ticket, release);
      thread::spawn(move || {
        let acquired_at = worker.now();
        if let Ok(events) = worker.source.relay.fetch(ids) {
          tracing::info!(phase = "acquisition_held", ticket, acquired_at);
          if wait.recv().is_err() {
            return;
          }
          for event in events {
            if worker
              .emit_exact(&worker.source.relay, event, acquired_at, Via::Catchup)
              .is_err()
            {
              return;
            }
          }
          if worker.flush().is_ok() {
            tracing::info!(phase = "acquisition_consumed", ticket);
          }
        }
      });
      Ok(json!({"ok":true, "ticket":ticket}))
    }
    "release_acquisition" => {
      held
        .remove(&number("ticket")?)
        .context("unknown ticket")?
        .send(())?;
      Ok(json!({"ok":true}))
    }
    "hold_writer" | "release_writer" => {
      let hold = op == "hold_writer";
      runtime.0.held_writer.store(hold, Ordering::Release);
      if hold {
        // Allow a writer already in its drain loop to finish the current batch.
        thread::sleep(POLL * 3);
      }
      Ok(json!({"ok":true, "held":hold}))
    }
    "hold_approvals" | "release_approvals" => {
      let hold = op == "hold_approvals";
      runtime.0.held_approvals.store(hold, Ordering::Release);
      Ok(json!({"ok":true, "held":hold}))
    }
    "poll_approvals" => {
      runtime.poll_approvals(output);
      Ok(json!({"ok":true}))
    }
    "arm_checkpoint" => {
      argus_panoptes::arm_checkpoint(
        input["phase"].as_str().context("phase")?.to_owned(),
        input["cause"].as_str().context("cause")?.to_owned(),
        make_worker()?.source.relay.id.clone(),
      );
      Ok(json!({"ok":true}))
    }
    _ => anyhow::bail!("unknown control operation"),
  }
}
