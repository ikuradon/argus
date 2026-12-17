use std::{
  fs,
  io::Write,
  sync::{Barrier, Mutex, OnceLock, mpsc},
  thread,
  time::{Duration, Instant},
};

use argus_nostr::NegClient;

use super::*;
use crate::relay::LmdbSample;

fn cpu_pressure() {
  let psi = fs::read_to_string("/proc/pressure/cpu").expect("CPU PSI required for load tests");
  println!("CPU PSI:\n{psi}");
}

#[test]
// C11 §3.6: calibrate retained LMDB free pages with a real NEG reader and
// a separate identical relay without a reader. Neither side requires Argus S2b.
fn foundation_lmdb_probe_detects_pinned_pages_in_real_neg_reader() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let history = gap_set(&env, env.now - 60 * DAY, 8);
  for relay in [&env.a.relay, &b.relay] {
    relay.import(&history, true);
  }
  let gate = env.a.relay.hold_neg_reader();
  let mut neg = env.a.relay.socket();
  let init = NegClient::new([], 4096)
    .unwrap()
    .start()
    .unwrap()
    .iter()
    .map(|n| format!("{n:02x}"))
    .collect::<Vec<_>>()
    .join("");
  send(
    &mut neg,
    json!(["NEG-OPEN","calibration",{"kinds":[1]},init]),
  );
  let reader = gate.active();
  let mut a = env.a.relay.socket();
  let mut bb = b.relay.socket();
  let states = updates(env.now, 8);
  for event in &states {
    Relay::publish(&mut a, event);
    Relay::publish(&mut bb, event);
  }
  let active = env.a.relay.lmdb();
  let control = b.relay.lmdb();
  assert_eq!(active.oldest_reader, Some(reader));
  assert!(active.latest > reader);
  assert!(control.oldest_reader.is_none());
  assert!(
    active.unavailable > control.unavailable,
    "held={active:?} control={control:?}"
  );
  drop(gate);
  let reply = recv(&mut neg);
  assert_eq!(reply[0], "NEG-MSG");
  wait("NEG transaction released", || {
    let after = env.a.relay.lmdb();
    (after.oldest_reader != Some(reader)).then_some(after)
  });
  let after = env.a.relay.lmdb();
  assert!(after.unavailable < active.unavailable);
  assert_eq!(env.a.relay.ids(&[0, 1]), b.relay.ids(&[0, 1]));
}

fn updates(now: u64, count: usize) -> Vec<Event> {
  let signer = Signer::new(10);
  (0..count)
    .map(|n| signer.event(0, now + n as u64, n, vec![]))
    .collect()
}

#[test]
// C5(b)/C26(4) §3.6: an OS-owned port forces a side launch to fail while
// parallel fixture setup and successful first relays remain independent.
fn foundation_parallel_relay_start_and_bind_failure_cleanup() {
  thread::scope(|scope| {
    let threads: Vec<_> = (0..4)
      .map(|n| {
        scope.spawn(move || {
          let env = Fixture::new(1, 500, 520);
          if n == 0 {
            env.a.relay.verify_bind_failure_cleanup(env.root());
          }
          let events = gap_set(&env, env.now, n + 1);
          env.a.relay.import(&events, true);
          assert_eq!(env.a.relay.ids(&[1]), ids(&events));
        })
      })
      .collect();
    for worker in threads {
      worker.join().unwrap();
    }
  });
}

#[test]
// C18/C26(3) §3.9. Compare a full queue with and without a lost transport.
fn reconnect_uses_committed_position_under_backpressure() {
  for disconnect in [false, true] {
    let mut env = Fixture::new(1, 10_000, 10_000);
    env.settings("artemis_capacity = 2\npanoptes_capacity = 2");
    let mut ingest = env.relay_ingest();
    ready(&mut ingest, A);
    let source = Sensitive::new(A.into());
    let t = env.now - 5;
    let anchor = Signer::new(7).event(1, t, 99, vec![]);
    let mut writer = env.a.relay.socket();
    Relay::publish(&mut writer, &anchor);
    env.has(&anchor, A);
    let before = env.snapshot().unwrap().payload;
    assert!(before.positions[&source].live.is_some());
    ingest.advance(1);
    ingest.send(json!({"op":"hold_writer"}));
    let wire = env.a.proxy.mark();
    let log = ingest.logs().len();
    let events = gap_set(&env, t, 12);
    for event in &events {
      Relay::publish(&mut writer, event);
    }
    ingest.logged(log, "live_backpressure", |f| {
      f["source"] == A && f["capacity"] == 2 && f["depth"] == 2
    });
    let last = env.a.proxy.seen(wire, |f| {
      is(f, "EVENT", Response)
        && f.body[2]["id"] == json!(events.last().unwrap().id)
        && f.sent.is_some()
    });
    assert_eq!(env.snapshot().unwrap().payload, before);
    if !disconnect {
      ingest.send(json!({"op":"release_writer"}));
      for event in &events {
        env.has(event, A);
      }
      ingest.barrier();
      assert!(
        !env.a.proxy.frames()[wire..]
          .iter()
          .any(|f| is(f, "NEG-OPEN", Request) || f.direction == Request && lookup(&f.body))
      );
      env.matches(A, &env.a.relay, &[]);
      continue;
    }
    env.a.proxy.cut(true);
    env.a.proxy.seen(wire, |f| {
      is(f, "TRANSPORT-CLOSED", Response) && f.connection == last.connection
    });
    let only_outage = Signer::new(7).event(1, t, 88, vec![]);
    Relay::publish(&mut writer, &only_outage);
    ingest.send(json!({"op":"release_writer"}));
    ingest.logged(log, "relay_disconnected", |f| f["source"] == A);
    assert_gone(&env, &only_outage);
    let wire = env.a.proxy.mark();
    env.a.proxy.cut(false);
    let resumed = ingest.logged(log, "relay_connected", |f| f["source"] == A);
    let basis = env
      .generation(resumed["basis_generation"].as_u64().unwrap())
      .unwrap();
    assert_eq!(resumed["position"], json!(basis.payload.positions[&source]));
    assert!(basis.document(only_outage.id).is_none());
    let run = ingest.logged(log, "reconcile_started", |f| {
      f["trigger"] == "reconnect" && f["source"] == A
    });
    assert_complete(&mut ingest, &run["run"]);
    env.a.proxy.seen(wire, |f| {
      f.direction == Request && id_query_has(&f.body, only_outage.id) && f.sent.is_some()
    });
    env.matches(A, &env.a.relay, &[]);

    let old = env.snapshot().unwrap().payload.positions[&source].live;
    ingest.advance(1);
    let live = Signer::new(7).event(1, env.now, 87, vec![]);
    Relay::publish(&mut writer, &live);
    env.has(&live, A);
    assert!(env.snapshot().unwrap().payload.positions[&source].live > old);
  }
}

/// With one full second of burst capacity the token bucket may allow four
/// operations immediately, but every interval must fit the refill envelope.
fn verify_bucket(mut times: Vec<u64>, rate: u64) {
  assert!(times.len() > rate as usize * 2);
  times.sort_unstable();
  for start in 0..times.len() {
    for end in start..times.len() {
      let elapsed = u128::from(times[end] - times[start]);
      let granted = (end - start + 1) as u128;
      assert!(
        granted <= u128::from(rate) + (elapsed * u128::from(rate) + 1_000_000) / 1_000_000_000,
        "rate {rate}/s admitted {granted} in {elapsed}ns"
      );
    }
  }
}

#[test]
// C11/C26(4) §3.6/§3.9: compare admitted event tokens and actual short
// windows of COUNT/NEG/ids requests under independent quotas.
fn rate_limits_are_per_source_for_events_and_requests() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.start(
    &[(A, &env.a, 4, 4), (B, b, 1000, 1000)],
    json!({"count_threshold":2}),
  );
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  let time = env.now - 100;
  let signer = Signer::new(7);
  let a_live: Vec<_> = (0..16)
    .map(|n| signer.event(1, time + (n / 2) as u64, n, vec![]))
    .collect();
  let last = a_live.last().unwrap().id;
  let held_event = env.a.proxy.hold(Response, move |f| {
    f[0] == "EVENT" && f[2]["id"] == json!(last)
  });
  let b_live = signer.event(1, time, 41, vec![]);
  let logs = ingest.logs().len();
  thread::scope(|scope| {
    let live = scope.spawn(|| {
      let mut writer = env.a.relay.socket();
      for event in &a_live {
        Relay::publish(&mut writer, event);
      }
    });
    ingest.logged(logs, "source_rate_limited", |f| {
      f["source"] == A && f["budget"] == "events"
    });
    Relay::publish(&mut b.relay.socket(), &b_live);
    env.has(&b_live, B);
    assert!(env.snapshot().unwrap().ids(A).len() < a_live.len());
    drop(held_event);
    live.join().unwrap();
  });
  for event in &a_live {
    env.has(event, A);
  }
  let a_times = ingest.logs()[logs..]
    .iter()
    .filter(|f| f["phase"] == "source_rate_admitted" && f["source"] == A && f["budget"] == "events")
    .map(|f| f["monotonic_ns"].as_u64().unwrap())
    .collect::<Vec<_>>();
  assert_eq!(a_times.len(), a_live.len());
  verify_bucket(a_times, 4);

  let a_gap: Vec<_> = (0..10)
    .map(|n| signer.event(1, time + 8 + n as u64, n + 100, vec![]))
    .collect();
  let b_gap: Vec<_> = (0..4)
    .map(|n| signer.event(1, time + n as u64, n + 200, vec![]))
    .collect();
  env.a.proxy.drop_live(true);
  b.proxy.drop_live(true);
  env.a.relay.import(&a_gap, true);
  b.relay.import(&b_gap, true);
  let mark = env.a.proxy.mark();
  let log = ingest.logs().len();
  let held_count = env.a.proxy.hold(Request, move |f| {
    note_window(f, "COUNT", time + 9, time + 17)
  });
  let run = ingest.sync(A, time, time + 17);
  ingest.logged(log, "source_rate_limited", |f| {
    f["source"] == A && f["budget"] == "requests"
  });
  let b_run = ingest.sync(B, time, time + 9);
  assert_complete(&mut ingest, &b_run);
  env.matches(B, &b.relay, &[]);
  assert!(
    !ingest.logs()[log..]
      .iter()
      .any(|f| f["phase"] == "reconcile_finished" && f["run"] == run)
  );
  drop(held_count);
  assert_complete(&mut ingest, &run);
  let frames = env.a.proxy.frames();
  let requests = frames[mark..]
    .iter()
    .filter(|f| {
      f.direction == Request
        && f.sent.is_some()
        && (lookup(&f.body) || matches!(f.body[0].as_str(), Some("COUNT" | "NEG-OPEN" | "NEG-MSG")))
    })
    .collect::<Vec<_>>();
  assert!(requests.iter().any(|f| lookup(&f.body)));
  // Use the sender's monotonic clock at grant time. Proxy scheduling can
  // compress arrivals without changing the rate at which Argus sent them.
  let log_rows = ingest.logs();
  let mut granted = std::collections::BTreeMap::<_, std::collections::VecDeque<_>>::new();
  for log in &log_rows[log..] {
    if log["phase"] == "source_wire_request" && log["source"] == A {
      let key = (
        log["verb"].as_str().unwrap(),
        log["wire_id"].as_str().unwrap(),
      );
      granted
        .entry(key)
        .or_default()
        .push_back(log["monotonic_ns"].as_u64().unwrap());
    }
  }
  let times = requests
    .iter()
    .map(|frame| {
      let key = (
        frame.body[0].as_str().unwrap(),
        frame.body[1].as_str().unwrap(),
      );
      granted
        .get_mut(&key)
        .and_then(|queue| queue.pop_front())
        .expect("wire request has a grant")
    })
    .collect();
  assert!(granted.values().all(std::collections::VecDeque::is_empty));
  verify_bucket(times, 4);
  env.matches(A, &env.a.relay, &[]);
}

#[test]
// C8/C23 §3.6. Check every spool cursor step, live's first commit, exact
// final membership and real publication latency while both inputs progress.
fn live_p95_stays_within_budget_during_large_spool() {
  let mut env = Fixture::new(1, 10_000, 10_000);
  env.settings("batch_events = 250\nspool_batch_events = 100");
  let mut ingest = env.relay_ingest();
  ready(&mut ingest, A);
  cpu_pressure();
  let budget =
    std::env::var("ARGUS_E2E_LIVE_P95_SECONDS").map_or(5.0, |s| s.parse::<f64>().unwrap());
  assert!(budget > 0.0 && budget.is_finite());
  let signer = Signer::new(7);
  let created = env.now - 10;
  let live: Vec<_> = (0..32)
    .map(|n| signer.event(1, created, n, vec![]))
    .collect();
  let mut offsets = Vec::new();
  let mut expected = BTreeSet::new();
  ingest.send(json!({"op":"hold_writer"}));
  let spool = env.write_spool(|write| {
    let mut total = 0;
    for n in 0..200_000 {
      let event = signer.event(1, created, n + live.len(), vec![]);
      expected.insert(event.id);
      let record = serde_json::to_vec(&env.sourced(&event, "local-spool", env.now)).unwrap();
      write.write_all(&record).unwrap();
      writeln!(write).unwrap();
      total += record.len() as u64 + 1;
      offsets.push(total);
    }
  });
  let base = env.snapshot().unwrap().payload.batch;
  let sends_and_acks = Mutex::new(Vec::new());
  let publications = Mutex::new(vec![None; live.len()]);
  let (proceed, pending) = mpsc::sync_channel(0);
  thread::scope(|scope| {
    let sender = scope.spawn({
      let (env, live, sends_and_acks) = (&env, &live, &sends_and_acks);
      move || {
        let mut writer = env.a.relay.socket();
        let sent = Instant::now();
        Relay::publish(&mut writer, &live[0]);
        sends_and_acks.lock().unwrap().push((sent, Instant::now()));
        pending.recv_timeout(fixture::HANG).unwrap();
        for event in &live[1..] {
          thread::sleep(Duration::from_millis(10));
          let sent = Instant::now();
          Relay::publish(&mut writer, event);
          sends_and_acks.lock().unwrap().push((sent, Instant::now()));
        }
      }
    });
    ingest.logged(0, "live_input_pending", |f| f["source"] == A);
    let observer = scope.spawn(|| {
      let spool_id = Sensitive::new("local-spool".into());
      let mut version = base + 1;
      let mut rows = 0;
      let mut observed = vec![false; live.len()];
      let mut follower = env.follower();
      while rows < offsets.len() || observed.iter().any(|seen| !*seen) {
        let (position, present) = wait("next committed batch", || {
          follower.at(version).unwrap().map(|store| {
            (
              store.payload.spool.get(&spool_id).map_or(0, |p| p.offset),
              live
                .iter()
                .map(|event| store.documents.contains_key(&event.id))
                .collect::<Vec<_>>(),
            )
          })
        });
        let now = Instant::now();
        let count = if position == 0 {
          0
        } else {
          offsets.binary_search(&position).unwrap() + 1
        };
        assert!(rows <= count && (count - rows) <= 100);
        for (i, &here) in present.iter().enumerate() {
          if !observed[i] && here {
            assert!(
              count < offsets.len(),
              "live sample must coexist with pending spool"
            );
            observed[i] = true;
            publications.lock().unwrap()[i] = Some((version, now, count));
          }
        }
        if version == base + 1 {
          assert!(
            observed[0],
            "live pending at release belongs to first commit"
          );
        }
        rows = count;
        version += 1;
      }
    });
    ingest.send(json!({"op":"release_writer"}));
    proceed.send(()).unwrap();
    sender.join().unwrap();
    observer.join().unwrap();
  });
  let timing = sends_and_acks.into_inner().unwrap();
  let observed = publications.into_inner().unwrap();
  assert_eq!(timing.len(), live.len());
  let first = observed[0].unwrap();
  assert!(
    observed
      .iter()
      .flatten()
      .any(|(generation, _, rows)| *generation > first.0 && *rows > first.2)
  );
  let percentile = |start: fn(&(Instant, Instant)) -> Instant| {
    let mut durations: Vec<_> = timing
      .iter()
      .zip(&observed)
      .map(|(sample, published)| {
        published
          .unwrap()
          .1
          .saturating_duration_since(start(sample))
          .as_secs_f64()
      })
      .collect();
    durations.sort_by(f64::total_cmp);
    durations[(durations.len() * 95).div_ceil(100) - 1]
  };
  let ack_p95 = percentile(|(_, ack)| *ack);
  let sent_p95 = percentile(|(sent, _)| *sent);
  println!("C23 published p95: send={sent_p95:.3}s ACK={ack_p95:.3}s budget={budget:.3}s");
  assert!(sent_p95 <= budget);
  wait("entire spool committed", || (!spool.exists()).then_some(()));
  let snapshot = env.snapshot().unwrap();
  assert_eq!(snapshot.ids("local-spool"), expected);
  assert_eq!(snapshot.ids(A), ids(&live));
}

fn paired_load(
  env: &Fixture,
  b: &Relay,
  events: &[Event],
) -> (Vec<Instant>, Vec<Instant>, LmdbSample, LmdbSample) {
  let a_socket = env.a.relay.socket();
  let b_socket = b.socket();
  let start = Barrier::new(3);
  let origin = OnceLock::new();
  let progress = Mutex::new([0, 0]);
  thread::scope(|scope| {
    let emit = |mut ws: relay::Socket, slot: usize| {
      start.wait();
      let epoch = *origin.get_or_init(Instant::now);
      let mut offered = 0;
      let mut acks = Vec::new();
      while acks.len() < events.len() {
        let now = Instant::now();
        let due = epoch + Duration::from_millis(100 * offered as u64);
        if offered < events.len() && now >= due {
          let event = &events[offered];
          send(&mut ws, json!(["EVENT", event]));
          offered += 1;
        }
        let until = if offered < events.len() {
          (epoch + Duration::from_millis(100 * offered as u64))
            .saturating_duration_since(Instant::now())
        } else {
          Duration::from_secs(2)
        };
        if until.is_zero() {
          continue;
        }
        ws.get_ref().set_read_timeout(Some(until)).unwrap();
        match ws.read() {
          Ok(Message::Text(data)) => {
            let reply: Value = serde_json::from_str(&data).unwrap();
            assert_eq!(reply[0], "OK");
            assert_eq!(reply[1], json!(events[acks.len()].id));
            assert_eq!(reply[2], true);
            acks.push(Instant::now());
            progress.lock().unwrap()[slot] += 1;
          }
          Err(error) if relay::idle(&error) && offered < events.len() => {}
          response => panic!("expected strfry write acknowledgement, got {response:?}"),
        }
      }
      acks
    };
    let a = scope.spawn(move || emit(a_socket, 0));
    let bb = scope.spawn(move || emit(b_socket, 1));
    let sampler = scope.spawn(|| {
      start.wait();
      wait("writes seen in both relays", || {
        progress
          .lock()
          .unwrap()
          .iter()
          .all(|n| *n >= 2)
          .then_some(())
      });
      let a = scope.spawn(|| env.a.relay.lmdb());
      let bb = b.lmdb();
      (a.join().unwrap(), bb)
    });
    let acks_a = a.join().unwrap();
    let acks_b = bb.join().unwrap();
    let (a_sample, b_sample) = sampler.join().unwrap();
    (acks_a, acks_b, a_sample, b_sample)
  })
}

#[test]
// C11 §3.6. Measure during a known real strfry NEG read transaction and
// after close, comparing identical offered writes and final upstream/index sets.
fn lmdb_growth_and_pinned_pages_with_full_reconciliation_vs_control() {
  let env = Fixture::new(2, 10_000, 10_000);
  let b = env.b.as_ref().unwrap();
  let mut ingest = env.start(&[(A, &env.a, 1000, 250), (B, b, 1000, 250)], json!({}));
  ready(&mut ingest, A);
  ready(&mut ingest, B);
  cpu_pressure();
  let history = gap_set(&env, env.now - 60 * DAY, 128);
  for relay in [&env.a.relay, &b.relay] {
    relay.import(&history, true);
  }
  let baseline = (env.a.relay.lmdb(), b.relay.lmdb());
  let mark = env.a.proxy.mark();
  let hold = env
    .a
    .proxy
    .hold(Request, |f| f[0] == "NEG-OPEN" && includes_notes(f));
  let run = ingest.sync(A, 0, env.now);
  let neg = env
    .a
    .proxy
    .seen(mark, |f| is(f, "NEG-OPEN", Request) && f.action == "held");
  let gate = env.a.relay.hold_neg_reader();
  drop(hold);
  let cursor = gate.active();
  let events = updates(env.now - 60, 24);
  let (a_acks, b_acks, a_sample, b_sample) = paired_load(&env, &b.relay, &events);
  assert_eq!(a_acks.len(), events.len());
  assert_eq!(b_acks.len(), events.len());
  assert_eq!(a_sample.oldest_reader, Some(cursor));
  assert!(a_sample.latest > cursor);
  assert!(b_sample.oldest_reader.is_none());
  let same_writes = (env.a.relay.lmdb(), b.relay.lmdb());
  assert_eq!(same_writes.0.oldest_reader, Some(cursor));
  let opened = env.a.proxy.seen(mark, |f| {
    is(f, "NEG-OPEN", Request)
      && f.connection == neg.connection
      && f.body[1] == neg.body[1]
      && f.sent.is_some()
  });
  assert!(opened.sending.unwrap() < a_acks[0]);
  drop(gate);
  let replied = env.a.proxy.seen(mark, |f| {
    wire::reply_to(f, &neg, "NEG-MSG") && f.sent.is_some()
  });
  assert!(*a_acks.last().unwrap() < replied.at);
  assert_complete(&mut ingest, &run);
  let after = (env.a.relay.lmdb(), b.relay.lmdb());
  assert_ne!(after.0.oldest_reader, Some(cursor));
  env.has(events.last().unwrap(), A);
  assert_eq!(env.a.relay.ids(&[0, 1]), b.relay.ids(&[0, 1]));
  env.matches(A, &env.a.relay, &[]);
  for (label, treatment, control) in [
    ("during writes", &a_sample, &b_sample),
    (
      "same write count, during NEG",
      &same_writes.0,
      &same_writes.1,
    ),
    ("after NEG", &after.0, &after.1),
  ] {
    println!(
      "C11 {label}: treatment={treatment:?}, control={control:?}, growth={}B/{}B",
      treatment.bytes as i64 - baseline.0.bytes as i64,
      control.bytes as i64 - baseline.1.bytes as i64
    );
  }
  let offsets = |acks: &[Instant]| {
    acks
      .iter()
      .map(|a| (*a - acks[0]).as_millis())
      .collect::<Vec<_>>()
  };
  println!(
    "C11 {}/{} observed ACKs, offsets(ms) treatment={:?} control={:?}",
    a_acks.len(),
    b_acks.len(),
    offsets(&a_acks),
    offsets(&b_acks)
  );
}
