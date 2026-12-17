#!/usr/bin/env node
// Live (NIP-50 REQ live:true) load on a local stack with OpenSearch, like a deployment with
// search_backend = "opensearch". Never point it at a production serve or a production
// OpenSearch: it deletes the argus-* indices of the cluster it is given.
//
//   node tools/live-load.mjs --bin target/release/argus --os http://127.0.0.1:PORT \
//     --subs 10000 [--per-conn 8] [--steady-rate 1] [--steady-seconds 120] [--burst 1000] \
//     [--storm [--no-retry]] [--limit 20] [--out FILE]
//
// serve refuses max_total_subscriptions above 4,096 and reserves a fixed 64 MiB for subscription
// memory (about 7,700 one-filter REQs). --subs above 4,096 needs a measurement-only build with a
// wider range in Limits::new and a larger SUBSCRIPTION_BYTES (crates/argus-serve/src/resources.rs);
// docs/history/v3-ui-design.md §2.1 says which rows used one.
//
// Phases: register the subscriptions (REQ with `limit` and live:true, paced), a steady event
// rate, bursts, and optionally a storm (every connection closed and opened again at once, like a
// serve restart; each comes back after 1–5 s and retries `initial request capacity` refusals like
// the WebUI, or with --no-retry counts them as refused). Probe subscriptions with unique words give exact expected deliveries (misses are
// counted); the other subscriptions use a Zipf-distributed vocabulary. Latency is from the end of
// `argus ingest --once` (the generation is published) to the EVENT frame in the client.
// serve's CPU and RSS come from /proc; OpenSearch's from `docker stats` when --os-container is set.

import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { request } from 'node:http';
import { createServer } from 'node:net';
import { cpus } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { Worker, isMainThread, parentPort, workerData } from 'node:worker_threads';

// ---------------------------------------------------------------- minimal WebSocket client ----

/** A text-only RFC 6455 client over node:http (the X-Forwarded-For header needs the raw request). */
function wsConnect(port, xff) {
  return new Promise((resolve, reject) => {
    const req = request({
      host: '127.0.0.1',
      port,
      path: '/',
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        'Sec-WebSocket-Version': '13',
        'Sec-WebSocket-Key': randomBytes(16).toString('base64'),
        'X-Forwarded-For': xff
      }
    });
    req.on('upgrade', (_res, socket, head) => {
      socket.setNoDelay(true);
      const ws = { socket, onmessage: () => {}, onclose: () => {}, closed: false };
      let buf = head?.length ? head : Buffer.alloc(0);
      let parts = [];
      const parse = () => {
        for (;;) {
          if (buf.length < 2) return;
          const fin = (buf[0] & 0x80) !== 0;
          const op = buf[0] & 0x0f;
          let len = buf[1] & 0x7f;
          let off = 2;
          if (len === 126) {
            if (buf.length < 4) return;
            len = buf.readUInt16BE(2);
            off = 4;
          } else if (len === 127) {
            if (buf.length < 10) return;
            len = Number(buf.readBigUInt64BE(2));
            off = 10;
          }
          if (buf.length < off + len) return;
          const payload = buf.subarray(off, off + len);
          buf = buf.subarray(off + len);
          if (op === 0x9) send(ws, payload, 0xa);
          else if (op === 0x8) {
            ws.closed = true;
            const reason = payload.length > 2 ? payload.subarray(2).toString('utf8') : '';
            ws.onclose(payload.length >= 2 ? payload.readUInt16BE(0) : 1005, reason);
            socket.end();
          } else if (op === 0x1 || op === 0x0) {
            parts.push(Buffer.from(payload));
            if (fin) {
              const text = Buffer.concat(parts).toString('utf8');
              parts = [];
              ws.onmessage(text);
            }
          }
        }
      };
      socket.on('data', (d) => {
        buf = buf.length ? Buffer.concat([buf, d]) : d;
        parse();
      });
      socket.on('close', () => {
        if (!ws.closed) {
          ws.closed = true;
          ws.onclose(1006);
        }
      });
      socket.on('error', () => {});
      resolve(ws);
      parse();
    });
    req.on('response', (res) => reject(new Error(`upgrade refused: ${res.statusCode}`)));
    req.on('error', reject);
    req.end();
  });
}

function send(ws, data, op = 0x1) {
  if (ws.closed) return;
  const payload = typeof data === 'string' ? Buffer.from(data) : data;
  const mask = randomBytes(4);
  const len = payload.length;
  const head = len < 126 ? Buffer.alloc(6) : len < 65536 ? Buffer.alloc(8) : Buffer.alloc(14);
  head[0] = 0x80 | op;
  let off;
  if (len < 126) {
    head[1] = 0x80 | len;
    off = 2;
  } else if (len < 65536) {
    head[1] = 0x80 | 126;
    head.writeUInt16BE(len, 2);
    off = 4;
  } else {
    head[1] = 0x80 | 127;
    head.writeBigUInt64BE(BigInt(len), 2);
    off = 10;
  }
  mask.copy(head, off);
  const out = Buffer.alloc(len);
  for (let i = 0; i < len; i++) out[i] = payload[i] ^ mask[i & 3];
  ws.socket.write(Buffer.concat([head, out]));
}

function closeWs(ws) {
  if (ws.closed) return;
  const code = Buffer.alloc(2);
  code.writeUInt16BE(1000);
  send(ws, code, 0x8);
  ws.closed = true;
  setTimeout(() => ws.socket.destroy(), 500).unref();
}

// ------------------------------------------------------------------------------- worker ----

/** Wall clock in ms with sub-ms resolution, comparable across threads. */
const wall = () => performance.timeOrigin + performance.now();

if (!isMainThread) {
  const { port } = workerData;
  /** conn index → { ws, xff, subs: [{ id, search }] } */
  const conns = new Map();
  let deliveries = [];
  const eose = [];
  const closed = {};
  const sent = new Map();
  const refused = new Set();
  let disconnects = 0;
  let since = 0;
  const codes = {};
  /** Storm mode: the WebUI's retry of a REQ refused for server capacity. */
  let retryCapacity = false;
  const attempts = new Map();
  const ready = [];
  let stormStart = 0;
  const subOf = new Map();

  const open = async (c) => {
    const ws = await wsConnect(port, c.xff);
    c.ws = ws;
    ws.onmessage = (text) => {
      const t = wall();
      const m = JSON.parse(text);
      if (m[0] === 'EVENT') deliveries.push([m[1], m[2].id, t]);
      else if (m[0] === 'EOSE') {
        const s = sent.get(m[1]);
        if (s !== undefined) eose.push(t - s);
        if (stormStart) ready.push(t - stormStart);
        sent.delete(m[1]);
      } else if (m[0] === 'CLOSED') {
        const reason = String(m[2]).split(';')[0];
        const n = attempts.get(m[1]) ?? 0;
        if (retryCapacity && reason === 'rate-limited: initial request capacity' && n < 8) {
          // timeline.ts: full jitter over min(30 s, 2 s · 2^n)
          attempts.set(m[1], n + 1);
          const delay = Math.min(30_000, 2000 * 2 ** Math.min(n, 4)) * (0.25 + Math.random() * 0.75);
          sent.set(m[1], sent.get(m[1]) ?? wall());
          closed['retried: initial request capacity'] = (closed['retried: initial request capacity'] ?? 0) + 1;
          setTimeout(() => subscribe(c, subOf.get(m[1]), false), delay);
          return;
        }
        closed[reason] = (closed[reason] ?? 0) + 1;
        refused.add(m[1]);
        sent.delete(m[1]);
      }
    };
    ws.onclose = (code, reason = '') => {
      if (c.dropping) return;
      disconnects += 1;
      const key = `${code} ${reason}`.trim();
      codes[key] = (codes[key] ?? 0) + 1;
    };
  };
  const subscribe = (c, s, fresh = true) => {
    subOf.set(s.id, s);
    if (fresh || !sent.has(s.id)) sent.set(s.id, wall());
    const filter = { search: `${s.search} live:true`, limit: s.limit };
    if (since) filter.since = since;
    send(c.ws, JSON.stringify(['REQ', s.id, filter]));
  };

  parentPort.on('message', async (msg) => {
    if (msg.type === 'open') {
      since = msg.since ?? 0;
      // connections: [{ index, xff, subs }], paced by the main thread
      for (const c of msg.conns) {
        conns.set(c.index, c);
        c.dropping = false;
        try {
          await open(c);
          for (const s of c.subs) subscribe(c, s);
        } catch (e) {
          closed[`connect: ${e.message}`] = (closed[`connect: ${e.message}`] ?? 0) + 1;
        }
      }
      parentPort.postMessage({ type: 'opened', id: msg.id });
    } else if (msg.type === 'storm') {
      // every connection back after its own first reconnect delay (1–5 s, timeline.ts)
      since = msg.since;
      retryCapacity = !msg.noRetry;
      stormStart = wall();
      await Promise.all(
        msg.conns.map(
          (c) =>
            new Promise((resolve) =>
              setTimeout(
                async () => {
                  conns.set(c.index, c);
                  c.dropping = false;
                  try {
                    await open(c);
                    for (const s of c.subs) subscribe(c, s);
                  } catch (e) {
                    closed[`connect: ${e.message}`] = (closed[`connect: ${e.message}`] ?? 0) + 1;
                  }
                  resolve();
                },
                1000 + Math.random() * 4000
              )
            )
        )
      );
      parentPort.postMessage({ type: 'stormed', id: msg.id });
    } else if (msg.type === 'drop') {
      for (const c of conns.values())
        if (c.ws) {
          c.dropping = true;
          closeWs(c.ws);
        }
      parentPort.postMessage({ type: 'dropped', id: msg.id });
    } else if (msg.type === 'collect') {
      parentPort.postMessage({
        type: 'collected',
        id: msg.id,
        deliveries,
        eose: eose.splice(0),
        closed: { ...closed },
        pending: sent.size,
        disconnects,
        codes: { ...codes },
        refused: [...refused],
        ready: ready.splice(0)
      });
      refused.clear();
      deliveries = [];
      for (const k of Object.keys(closed)) delete closed[k];
    }
  });
} else {
  await main();
}

// --------------------------------------------------------------------------------- main ----

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const subs = Number(args.subs ?? 10000);
  const perConn = Number(args['per-conn'] ?? 8);
  const limit = Number(args.limit ?? 20);
  const steadyRate = Number(args['steady-rate'] ?? 1);
  const steadySeconds = Number(args['steady-seconds'] ?? 120);
  const burst = Number(args.burst ?? 1000);
  const regRate = Number(args['reg-rate'] ?? 200);
  const bin = args.bin ?? 'target/release/argus';
  const os = args.os;
  if (!os) throw new Error('--os http://127.0.0.1:PORT (a disposable OpenSearch) is required');
  const osContainer = args['os-container'] ?? '';
  const probes = Math.min(500, Math.floor(subs / 20));
  const connections = Math.ceil(subs / perConn);
  const rng = mulberry32(Number(args.seed ?? 1));

  const { signEvent } = await import('../web/e2e/fixture.mjs');
  const keys = Array.from({ length: 40 }, (_, i) => (i + 1).toString(16).padStart(2, '0').repeat(32));

  // vocabulary: two or three characters, Zipf-distributed use
  const chars =
    '猫犬鳥魚花空海山星月雨雪風光森川石火水木金土日本東京大阪朝夜春夏秋冬赤青白黒音楽映画写真料理珈琲茶酒麺飯肉野菜果物電車旅行仕事学校'.split(
      ''
    );
  const vocab = [];
  const seen = new Set();
  while (vocab.length < 3000) {
    const n = rng() < 0.7 ? 2 : 3;
    let w = '';
    for (let i = 0; i < n; i++) w += chars[Math.floor(rng() * chars.length)];
    if (!seen.has(w)) {
      seen.add(w);
      vocab.push(w);
    }
  }
  const zipf = makeZipf(vocab.length, 1.0, rng);
  const word = () => vocab[zipf()];
  const probeWord = (i) => `prb${toLetters(i)}`;

  // subscriptions: probes first, then 70 % one word, 20 % two words (AND), 10 % `a OR b`
  const subList = [];
  for (let i = 0; i < subs; i++) {
    let search;
    if (i < probes) search = probeWord(i);
    else {
      const r = rng();
      search = r < 0.7 ? word() : r < 0.9 ? `${word()} ${word()}` : `${word()} OR ${word()}`;
    }
    subList.push({ id: `s${i}`, search, limit });
  }
  // spread probes over the connections
  shuffle(subList, rng);
  const conns = [];
  for (let c = 0; c < connections; c++)
    conns.push({
      index: c,
      xff: `198.18.${Math.floor(c / 250)}.${(c % 250) + 1}`,
      subs: subList.slice(c * perConn, (c + 1) * perConn)
    });
  const probeOf = new Map(subList.filter((s) => s.search.startsWith('prb')).map((s) => [s.search, s.id]));

  // ------------------------------------------------------------------------------ stack ----
  const dir = mkdtempSync(join(process.env.TMPDIR ?? '/var/tmp', 'argus-live-load-'));
  const data = join(dir, 'data');
  mkdirSync(data);
  mkdirSync(join(dir, 'backup'));
  const [httpPort, wsPort, metricsPort, mirrorPort] = await freePorts(4);
  const cfg = join(dir, 'argus.toml');
  writeFileSync(join(dir, 'denylist.json'), '{"source":"load","pubkeys":[]}');
  writeFileSync(
    cfg,
    `data_dir = "${data}"
spool_dir = "${data}/spool"
backup_dir = "${dir}/backup"
denylist = "${dir}/denylist.json"
signal_socket = "${dir}/gen.sock"
snapshot_retention_seconds = 600
maintenance_seconds = 60
backfill_threads = 1
monthly_night_utc = [17, 20]
[size_limits]
content_bytes = 65536
event_bytes = 262144
[serve]
listen = "127.0.0.1:${httpPort}"
ws_listen = "127.0.0.1:${wsPort}"
metrics_listen = "127.0.0.1:${metricsPort}"
trusted_proxies = ["127.0.0.1/32"]
requests_per_minute = 600000
request_burst = 10000
http_connections = 64
http_connections_per_ip = 64
ws_connections = ${Math.min(4096, connections + 64)}
ws_connections_per_ip = 64
max_subscriptions = ${perConn}
max_total_subscriptions = ${subs}
max_subscriptions_per_ip = ${Math.min(512, subs)}
max_message_length = 65536
ws_max_lifetime = 86400
search_backend = "opensearch"
[opensearch]
url = "${os}"
timeout_ms = 5000
`
  );
  const run = (a) =>
    new Promise((resolve, reject) => {
      const p = spawn(bin, ['--config', cfg, ...a], { stdio: ['ignore', 'ignore', 'pipe'] });
      let err = '';
      p.stderr.on('data', (d) => (err += d));
      p.on('exit', (code) => (code === 0 ? resolve() : reject(new Error(`argus ${a.join(' ')}: ${err}`))));
    });
  let batch = 0;
  const publish = async (events) => {
    const file = join(dir, `events-${batch++}.jsonl`);
    writeFileSync(file, events.map((e) => JSON.stringify(e)).join('\n') + '\n');
    await run(['backfill', file]);
    await run(['ingest', '--once']);
    rmSync(file);
  };
  const now = () => Math.floor(Date.now() / 1000);
  const content = (extra = '') => {
    const n = 4 + Math.floor(rng() * 5);
    const ws = [];
    for (let i = 0; i < n; i++) ws.push(word());
    return `${ws.join('と')}の話 ${extra}`.trim();
  };
  let serial = 0;
  const makeEvent = (text, createdAt = now()) =>
    signEvent(keys[serial++ % keys.length], { created_at: createdAt, content: `${text} #${serial}` });

  log(`corpus: 5000 events`);
  const corpus = [];
  for (let i = 0; i < 5000; i++) corpus.push(makeEvent(content(), now() - 600 - i * 60));
  await publish(corpus);

  await fetch(`${os}/argus-*?expand_wildcards=all`, { method: 'DELETE' });
  const mirror = spawn(bin, ['--config', cfg, 'mirror', '--backfill'], {
    stdio: ['ignore', 'ignore', 'ignore'],
    env: { ...process.env, ARGUS_MIRROR_METRICS_ADDR: `127.0.0.1:${mirrorPort}` }
  });
  await mirrored(mirrorPort);
  const serve = spawn(bin, ['--config', cfg, 'serve'], { stdio: ['ignore', 'ignore', 'ignore'] });
  await waitReady(httpPort);
  log(`stack up (serve pid ${serve.pid}); ${subs} subscriptions on ${connections} connections, ${probes} probes`);

  // ---------------------------------------------------------------------------- workers ----
  const nWorkers = Math.min(8, Math.max(2, Math.floor(cpus().length / 4)));
  const workers = Array.from(
    { length: nWorkers },
    () => new Worker(new URL(import.meta.url), { workerData: { port: wsPort } })
  );
  let msgId = 0;
  const ask = (w, msg) =>
    new Promise((resolve) => {
      const id = ++msgId;
      const on = (m) => {
        if (m.id === id) {
          w.off('message', on);
          resolve(m);
        }
      };
      w.on('message', on);
      w.postMessage({ ...msg, id });
    });
  const collect = async () => {
    const all = await Promise.all(workers.map((w) => ask(w, { type: 'collect' })));
    const closed = {};
    for (const r of all) for (const [k, v] of Object.entries(r.closed)) closed[k] = (closed[k] ?? 0) + v;
    return {
      deliveries: all.flatMap((r) => r.deliveries),
      eose: all.flatMap((r) => r.eose),
      closed,
      pending: all.reduce((a, r) => a + r.pending, 0),
      disconnects: all.reduce((a, r) => a + r.disconnects, 0),
      refused: all.flatMap((r) => r.refused),
      ready: all.flatMap((r) => r.ready),
      codes: all.reduce((a, r) => {
        for (const [k, v] of Object.entries(r.codes)) a[k] = (a[k] ?? 0) + v;
        return a;
      }, {})
    };
  };

  // ---------------------------------------------------------------------------- sampler ----
  const samples = [];
  let lastCpu = cpuTicks(serve.pid);
  let lastAt = Date.now();
  let phase = 'idle';
  const tick = 100; // USER_HZ
  const sampler = setInterval(() => {
    const ticks = cpuTicks(serve.pid);
    const at = Date.now();
    const cpu = ((ticks - lastCpu) / tick / ((at - lastAt) / 1000)) * 100;
    lastCpu = ticks;
    lastAt = at;
    samples.push({ phase, at, cpu, rss: rssMiB(serve.pid) });
  }, 1000);
  const osSamples = [];
  let osTimer = null;
  let osStop = false;
  if (osContainer) {
    const loop = () => {
      if (osStop) return;
      const p = spawn('docker', ['stats', '--no-stream', '--format', '{{.CPUPerc}} {{.MemUsage}}', osContainer]);
      let out = '';
      p.stdout.on('data', (d) => (out += d));
      p.on('exit', () => {
        const m = /([\d.]+)% ([\d.]+)(GiB|MiB)/.exec(out);
        if (m) osSamples.push({ phase, cpu: Number(m[1]), mem: Number(m[2]) * (m[3] === 'GiB' ? 1024 : 1) });
        osTimer = setTimeout(loop, 500);
      });
    };
    loop();
  }

  const result = { subs, connections, perConn, probes, limit, phases: {} };

  // -------------------------------------------------------------------------- register ----
  /** Subscriptions the server refused (a CLOSED): not expected to deliver. */
  const refusedSubs = new Set();
  const register = async (name, rate, since = 0) => {
    phase = name;
    const started = wall();
    const per = Math.max(1, Math.round(rate / perConn / 10)); // connections per 100 ms
    for (let i = 0; i < conns.length; i += per) {
      const slice = conns.slice(i, i + per);
      const byWorker = workers.map(() => []);
      slice.forEach((c, j) => byWorker[(i + j) % workers.length].push(c));
      await Promise.all(
        workers.map((w, k) => (byWorker[k].length ? ask(w, { type: 'open', conns: byWorker[k], since }) : null))
      );
      const due = started + ((i + per) / conns.length) * ((subs / rate) * 1000);
      const wait = due - wall();
      if (wait > 0) await sleep(wait);
    }
    const eose = [];
    const closed = {};
    let pending = 0;
    for (let t = 0; t < 120; t++) {
      const r = await collect();
      for (const id of r.refused) refusedSubs.add(id);
      eose.push(...r.eose);
      for (const [k, v] of Object.entries(r.closed)) closed[k] = (closed[k] ?? 0) + v;
      pending = r.pending;
      if (pending === 0) break;
      await sleep(1000);
    }
    const open = Number(/^argus_serve_open_subscriptions (\d+)/m.exec(await metrics(metricsPort))?.[1] ?? 0);
    result.phases[name] = {
      seconds: (wall() - started) / 1000,
      eose_ms: stats(eose),
      closed,
      pending,
      open_subscriptions: open,
      serve: phaseStats(samples, name)
    };
    log(`${name}: ${JSON.stringify(result.phases[name])}`);
  };
  await register('register', regRate);

  // ---------------------------------------------------------------------------- publish ----
  const published = new Map(); // event id → { at, probe }
  const runPublish = async (name, generations) => {
    phase = name;
    const started = wall();
    let expected = 0;
    for (const g of generations) {
      if (g.due) {
        const wait = started + g.due - wall();
        if (wait > 0) await sleep(wait);
      }
      const events = g.events.map(({ text, probe }) => ({ e: makeEvent(text), probe }));
      await publish(events.map((x) => x.e));
      const at = wall();
      for (const { e, probe } of events) {
        published.set(e.id, { at, probe });
        if (probe && !refusedSubs.has(probeOf.get(probe))) expected += 1;
      }
    }
    await sleep(5000);
    const r = await collect();
    for (const id of r.refused) refusedSubs.add(id);
    const lat = [];
    const probeLat = [];
    let probeHits = 0;
    let other = 0;
    for (const [sub, id, t] of r.deliveries) {
      const p = published.get(id);
      if (!p) continue; // an initial result
      lat.push(t - p.at);
      if (p.probe && probeOf.get(p.probe) === sub) {
        probeHits += 1;
        probeLat.push(t - p.at);
      } else other += 1;
    }
    result.phases[name] = {
      seconds: (wall() - started) / 1000,
      events: generations.reduce((a, g) => a + g.events.length, 0),
      generations: generations.length,
      deliveries: lat.length,
      latency_ms: stats(lat),
      probe: { expected, delivered: probeHits, missed: expected - probeHits, latency_ms: stats(probeLat) },
      closed: r.closed,
      disconnects: r.disconnects,
      close_codes: r.codes,
      serve: phaseStats(samples, name),
      opensearch: phaseStats(osSamples, name, 'mem')
    };
    void other;
    log(`${name}: ${JSON.stringify(result.phases[name])}`);
  };
  const probeList = [...probeOf.keys()];
  const ev = (withProbe) => {
    const probe = withProbe ? probeList[Math.floor(rng() * probeList.length)] : null;
    return { text: content(probe ?? ''), probe };
  };

  // steady: `steadyRate` events per second, one generation per second
  const steady = [];
  for (let s = 0; s < steadySeconds; s++)
    steady.push({
      due: s * 1000,
      events: Array.from({ length: Math.max(1, Math.round(steadyRate)) }, (_, i) => ev(i === 0))
    });
  await runPublish('steady', steady);

  // burst: one generation of `burst` events, then 10 generations of burst/5 back to back
  await runPublish('burst-one', [{ events: Array.from({ length: burst }, (_, i) => ev(i % 10 === 0)) }]);
  await runPublish(
    'burst-series',
    Array.from({ length: 10 }, () => ({
      events: Array.from({ length: Math.round(burst / 5) }, (_, i) => ev(i % 10 === 0))
    }))
  );

  if (args.storm) {
    // a serve restart: every connection drops, and the WebUI clients come back on their own
    phase = 'storm';
    await Promise.all(workers.map((w) => ask(w, { type: 'drop' })));
    await sleep(3000);
    await collect();
    const started = wall();
    const byWorker = workers.map(() => []);
    conns.forEach((c, i) => byWorker[i % workers.length].push(c));
    const since = Math.floor(Date.now() / 1000) - 600;
    await Promise.all(workers.map((w, k) => ask(w, { type: 'storm', conns: byWorker[k], since, noRetry: Boolean(args['no-retry']) })));
    const ready = [];
    const closed = {};
    let pending = 0;
    let open = 0;
    for (let t = 0; t < 240; t++) {
      const r = await collect();
      ready.push(...r.ready);
      for (const [k, v] of Object.entries(r.closed)) closed[k] = (closed[k] ?? 0) + v;
      pending = r.pending;
      open = Number(/^argus_serve_open_subscriptions (\d+)/m.exec(await metrics(metricsPort))?.[1] ?? 0);
      if (pending === 0 && t > 5) break;
      await sleep(1000);
    }
    result.phases.storm = {
      seconds: (wall() - started) / 1000,
      ready_ms_since_drop: stats(ready),
      closed,
      pending,
      open_subscriptions: open,
      serve: phaseStats(samples, 'storm'),
      opensearch: phaseStats(osSamples, 'storm', 'mem')
    };
    log(`storm: ${JSON.stringify(result.phases.storm)}`);
  }

  clearInterval(sampler);
  osStop = true;
  if (osTimer) clearTimeout(osTimer);
  result.serve_peak_rss_mib = Math.max(...samples.map((s) => s.rss));
  result.metrics = (await metrics(metricsPort))
    .split('\n')
    .filter((l) =>
      /^argus_serve_(live_stage_seconds_total|open_subscriptions|os_errors_total|rejected|slow_client)/.test(l)
    );
  const out = args.out ?? join(dir, '..', `live-load-${subs}.json`);
  writeFileSync(out, JSON.stringify(result, null, 2));
  log(`result: ${out}`);
  for (const w of workers) await w.terminate();
  serve.kill('SIGTERM');
  mirror.kill('SIGTERM');
  await sleep(2000);
  serve.kill('SIGKILL');
  mirror.kill('SIGKILL');
  rmSync(dir, { recursive: true, force: true });
}

// ------------------------------------------------------------------------------- helpers ----

function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) continue;
    const next = argv[i + 1];
    if (next === undefined || next.startsWith('--')) out[a.slice(2)] = true;
    else {
      out[a.slice(2)] = next;
      i += 1;
    }
  }
  return out;
}

function mulberry32(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function makeZipf(n, s, rng) {
  const cdf = [];
  let sum = 0;
  for (let i = 1; i <= n; i++) {
    sum += 1 / i ** s;
    cdf.push(sum);
  }
  return () => {
    const x = rng() * sum;
    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (cdf[mid] < x) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  };
}

function shuffle(a, rng) {
  for (let i = a.length - 1; i > 0; i--) {
    const j = Math.floor(rng() * (i + 1));
    [a[i], a[j]] = [a[j], a[i]];
  }
}

function toLetters(i) {
  let s = '';
  let n = i + 26 * 26 * 26;
  while (n > 0) {
    s = String.fromCharCode(97 + (n % 26)) + s;
    n = Math.floor(n / 26);
  }
  return s;
}

function stats(xs) {
  if (xs.length === 0) return { n: 0 };
  const s = [...xs].sort((a, b) => a - b);
  const q = (p) => Math.round(s[Math.min(s.length - 1, Math.ceil(s.length * p) - 1)]);
  return { n: s.length, p50: q(0.5), p95: q(0.95), p99: q(0.99), max: Math.round(s[s.length - 1]) };
}

function phaseStats(samples, name, memKey = 'rss') {
  const xs = samples.filter((s) => s.phase === name);
  if (xs.length === 0) return null;
  const cpu = xs.map((s) => s.cpu);
  return {
    cpu_avg: Math.round(cpu.reduce((a, b) => a + b, 0) / cpu.length),
    cpu_max: Math.round(Math.max(...cpu)),
    mem_max_mib: Math.round(Math.max(...xs.map((s) => s[memKey])))
  };
}

function cpuTicks(pid) {
  try {
    const f = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1].split(' ');
    return Number(f[11]) + Number(f[12]);
  } catch {
    return 0;
  }
}

function rssMiB(pid) {
  try {
    const m = /VmRSS:\s+(\d+) kB/.exec(readFileSync(`/proc/${pid}/status`, 'utf8'));
    return m ? Number(m[1]) / 1024 : 0;
  } catch {
    return 0;
  }
}

async function metrics(port) {
  return (await fetch(`http://127.0.0.1:${port}/metrics`)).text();
}

async function waitReady(port) {
  const started = Date.now();
  for (;;) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/`, {
        headers: { accept: 'application/nostr+json', 'x-forwarded-for': '198.19.0.1' }
      });
      if (r.ok) return;
    } catch {
      /* not yet */
    }
    if (Date.now() - started > 30000) throw new Error('serve did not start');
    await sleep(200);
  }
}

async function mirrored(port) {
  const started = Date.now();
  for (;;) {
    try {
      const text = await (await fetch(`http://127.0.0.1:${port}/metrics`)).text();
      if (/^argus_mirror_opensearch_up 1$/m.test(text) && /^argus_mirror_lag_generations 0$/m.test(text)) return;
    } catch {
      /* not yet */
    }
    if (Date.now() - started > 120000) throw new Error('mirror did not catch up');
    await sleep(500);
  }
}

function freePorts(n) {
  const one = () =>
    new Promise((resolve, reject) => {
      const s = createServer();
      s.listen(0, '127.0.0.1', () => {
        const { port } = s.address();
        s.close(() => resolve(port));
      });
      s.on('error', reject);
    });
  return Promise.all(Array.from({ length: n }, one));
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function log(s) {
  process.stderr.write(`[${new Date().toISOString().slice(11, 19)}] ${s}\n`);
}
