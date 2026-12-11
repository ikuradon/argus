import { once } from 'node:events';
import { createServer } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';

const [mode, marker, ids] = process.argv.slice(2);
const expected = new Set((ids ?? '').split(','));
if (
  !['same', 'distinct'].includes(mode) ||
  !/^argusmeasure[0-9]+$/.test(marker) ||
  expected.size > 100 ||
  [...expected].some((id) => !/^[0-9a-f]{64}$/.test(id))
) {
  process.exit(2);
}

const [
  httpUrl = 'http://127.0.0.1:8080/',
  wsUrl = 'ws://127.0.0.1:8081/',
  metricsUrl = 'http://127.0.0.1:9090/metrics'
] = process.argv.slice(5);
if ([httpUrl, wsUrl, metricsUrl].some((url) => new URL(url).hostname !== '127.0.0.1')) process.exit(2);
const liveLimitMs = 500;
const onceLoad = process.env.ARGUS_MEASURE_ONCE_LOAD !== '0';
const sessions = [];
const report = {
  mode,
  subscriptions: 1024,
  events: expected.size,
  deliveries: 0,
  onceLoad,
  onceCompleted: 0,
  live_limit_ms: liveLimitMs
};
let problem;
let stopOnce = false;
let mixed;
let burstUntil = 0;
let control;

async function metrics() {
  const response = await fetch(metricsUrl, { signal: AbortSignal.timeout(3000) });
  if (!response.ok) throw new Error('serve_metrics_unavailable');
  return Object.fromEntries(
    (await response.text())
      .split('\n')
      .filter((line) => /^argus_serve_[a-z_]+(?:\{[^}]+\})? [0-9.e+-]+$/.test(line))
      .map((line) => line.split(' '))
  );
}

async function until(check, stage, ms = 45000) {
  const end = performance.now() + ms;
  while (performance.now() < end && !problem) {
    const result = await check();
    if (result) return result;
    await delay(25);
  }
  throw new Error(problem ?? stage);
}

async function open(session) {
  const socket = new WebSocket(wsUrl);
  // Two subscriptions keep a 100-event batch below serve's 256-frame limit.
  const count = 2;
  const subscriptions = Array.from({ length: count }, () => ({ ready: false, seen: new Set() }));
  const state = { socket, subscriptions, flushed: false };
  sessions.push(state);
  socket.addEventListener('error', () => {
    problem = 'websocket_error';
  });
  socket.addEventListener('close', ({ code }) => {
    if (!problem) {
      report.close_code = code;
      problem = 'unexpected_disconnect';
    }
  });
  socket.addEventListener('message', ({ data }) => {
    try {
      const [frame, id, event] = JSON.parse(data);
      if (frame === 'CLOSED' && id === 'end' && !state.flushed) {
        state.flushed = true;
        return;
      }
      if (id === 'once' && onceLoad) {
        if (frame === 'EOSE' && !state.onceEose) {
          state.onceEose = true;
        } else if (frame === 'CLOSED' && state.onceEose && event === 'live updates require live:true') {
          state.onceComplete = true;
          report.onceCompleted++;
        } else if (frame !== 'EVENT' || state.onceEose) {
          throw Error();
        }
        return;
      }
      const sub = subscriptions[Number(id)];
      if (!sub) throw Error();
      if (frame === 'EOSE' && !sub.ready) {
        sub.ready = true;
      } else if (frame === 'EVENT' && sub.ready && expected.has(event.id) && !sub.seen.has(event.id)) {
        sub.seen.add(event.id);
        report.deliveries++;
      } else {
        throw Error();
      }
    } catch {
      problem = 'invalid_delivery';
    }
  });
  await Promise.race([
    once(socket, 'open'),
    delay(5000, undefined, { ref: false }).then(() => {
      throw new Error('open_timeout');
    })
  ]);
  for (let i = 0; i < count; i++) {
    const query = mode === 'same' ? marker : `${marker} -absent${session * count + i}`;
    socket.send(JSON.stringify(['REQ', String(i), { search: `${query} live:true`, limit: 0 }]));
    await until(() => subscriptions[i].ready, 'initial_eose_timeout', 5000);
  }
}

try {
  const response = await fetch(httpUrl, { headers: { Accept: 'application/nostr+json' } });
  if (!response.ok) throw new Error('limits_unavailable');
  const { limitation } = await response.json();
  if (
    limitation.search_live_opt_in !== true ||
    limitation.max_total_subscriptions !== report.subscriptions ||
    limitation.max_subscriptions_per_ip !== report.subscriptions ||
    limitation.ws_connections_per_ip !== report.subscriptions / 2 ||
    limitation.subscription_memory_per_ip !== 64 * 1024 * 1024
  ) {
    throw new Error('unexpected_limits');
  }
  report.limitation = limitation;
  report.connections = report.subscriptions / 2;
  for (let offset = 0; offset < report.connections; offset += 5) {
    await Promise.all(Array.from({ length: Math.min(5, report.connections - offset) }, (_, i) => open(offset + i)));
  }
  const before = await until(async () => {
    const sample = await metrics();
    return Number(sample.argus_serve_registered_subscriptions) === report.subscriptions && sample;
  }, 'registration_timeout');
  const samples = Number(before.argus_serve_live_publication_samples);
  const incomplete = Number(before.argus_serve_live_publication_incomplete_total);
  const baseSeq = Number(before.argus_serve_generation_seq);
  if (![samples, incomplete, baseSeq].every(Number.isFinite)) throw new Error('baseline_missing');
  if (onceLoad) {
    control = createServer((socket) => {
      // The shell signals when the spool file is ready for ingest.
      // Accept only one bounded burst on this private loopback socket.
      if (!burstUntil) burstUntil = performance.now() + 3000;
      socket.end('ready\n');
    });
    control.listen(9091, '127.0.0.1');
    await once(control, 'listening');
    mixed = Promise.all(
      sessions.slice(0, 16).map(async (state, index) => {
        const filters = Array.from({ length: 4 }, () => ({ search: 'nostter', limit: 20 }));
        // All the clients share one IP. Stagger and pace the receipt of
        // REQs so the worker trial does not exhaust WS command or byte tokens.
        await delay(index * 7);
        while (!stopOnce) {
          state.onceEose = false;
          state.onceComplete = false;
          state.socket.send(JSON.stringify(['REQ', 'once', ...filters]));
          await Promise.all([
            until(() => state.onceComplete, 'once_query_timeout', 10000),
            delay(performance.now() < burstUntil ? 37 : 112)
          ]);
        }
      })
    ).catch((error) => {
      problem = error.message;
    });
  }
  console.error('READY');
  const after = await until(
    async () => {
      const sample = await metrics();
      return (
        Number(sample.argus_serve_live_publication_samples) > samples &&
        report.deliveries === report.subscriptions * expected.size &&
        sample
      );
    },
    'publication_or_delivery_timeout',
    90000
  );
  stopOnce = true;
  await mixed;
  for (const { socket } of sessions) socket.send('["COUNT","end",{}]');
  await until(() => sessions.every((session) => session.flushed), 'delivery_flush_timeout');
  report.targets = Number(after.argus_serve_live_publication_targets);
  report.batch = Number(after.argus_serve_live_publication_batch);
  report.sequence = Number(after.argus_serve_live_publication_seq);
  report.adoption_to_enqueue_ms = Number(after.argus_serve_live_publication_seconds) * 1000;
  report.http_in_flight_at_adoption = Number(after.argus_serve_live_publication_http_in_flight);
  report.registration_in_flight_at_adoption = Number(after.argus_serve_live_publication_registration_in_flight);
  if (
    !(report.http_in_flight_at_adoption > 0) ||
    (onceLoad && (!(report.registration_in_flight_at_adoption > 0) || report.onceCompleted === 0))
  ) {
    throw new Error('missing_concurrent_search');
  }
  if (
    report.targets !== report.subscriptions ||
    !Number.isFinite(report.batch) ||
    report.batch < 1 ||
    !Number.isFinite(report.adoption_to_enqueue_ms) ||
    report.adoption_to_enqueue_ms <= 0 ||
    report.sequence !== baseSeq + expected.size ||
    report.sequence !== Number(after.argus_serve_generation_seq) ||
    Number(after.argus_serve_live_publication_state) !== 2 ||
    Number(after.argus_serve_live_publication_samples) !== samples + 1 ||
    Number(after.argus_serve_live_publication_incomplete_total) !== incomplete
  ) {
    throw new Error('invalid_publication_sample');
  }
  report.stages = Object.fromEntries(
    Object.entries(after)
      .filter(
        ([key]) =>
          key.startsWith('argus_serve_live_stage_seconds_total{') ||
          key.startsWith('argus_serve_live_cache_total{') ||
          key.startsWith('argus_serve_query_compiler_calls_total{') ||
          key === 'argus_serve_live_date_rebuilds_total'
      )
      .map(([key, value]) => [key, Number(value) - Number(before[key])])
  );
  if (
    Object.keys(report.stages).length !== 11 ||
    Object.values(report.stages).some((value) => !Number.isFinite(value) || value < 0)
  ) {
    throw new Error('missing_stage_sample');
  }
  if (
    report.stages['argus_serve_live_stage_seconds_total{stage="compile"}'] !== 0 ||
    report.stages['argus_serve_query_compiler_calls_total{path="live"}'] !== 0
  ) {
    throw new Error('live_query_recompiled');
  }
  report.passed = report.adoption_to_enqueue_ms <= liveLimitMs;
  if (!report.passed) process.exitCode = 1;
} catch (error) {
  report.error = /^[a-z_]+$/.test(error.message) ? error.message : 'runner_error';
  report.passed = false;
  process.exitCode = 1;
} finally {
  stopOnce = true;
  if (mixed && problem) await mixed;
  control?.close();
  for (const { socket } of sessions) socket.close();
  console.log(JSON.stringify(report, null, 2));
}
