// Real stack for the browser tests: `argus ingest/backfill` builds a synthetic index, `argus serve`
// serves it, and a tiny proxy plays the role of Traefik (Upgrade -> WS listener, everything else ->
// HTTP listener, X-Forwarded-For per test). Nothing here talks to any real service.
import { spawn, spawnSync } from 'node:child_process';
import { createServer, request as httpRequest } from 'node:http';
import { createServer as netServer } from 'node:net';
import { createHash } from 'node:crypto';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { baseEvents, jsonl } from './fixture.mjs';

const ROOT = new URL('../../', import.meta.url).pathname;
export const ARGUS_BIN = process.env.ARGUS_BIN ?? join(ROOT, 'target/debug/argus');
/**
 * A disposable OpenSearch (`ARGUS_E2E_OS_URL=http://127.0.0.1:port`), required: serve searches it
 * like a deployment, and `argus ingest --once` fills it (its mirror writes every commit before it
 * exits). The stack deletes the argus-* indices first, so only one stack may use a cluster at a time
 * (playwright.config.ts runs one worker then). A test's own extra stack, `secondary: true`, has no
 * OpenSearch: its searches answer 503, which is all such a test (rate limits) needs.
 */
export const OS_URL = process.env.ARGUS_E2E_OS_URL ?? '';

function freePort() {
  return new Promise((resolve, reject) => {
    const s = netServer();
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
    s.on('error', reject);
  });
}

function ipFor(host) {
  const label = String(host ?? '')
    .split(':')[0]
    .split('.')[0];
  const h = createHash('sha256').update(label).digest();
  return `10.${h[0]}.${h[1]}.${h[2] || 1}`;
}

/** @param {{serve?: string, now?: number, events?: object[], stats?: 'on'|'off', publicOrigin?: 'localhost'|'none'}} opts */
export async function startStack(opts = {}) {
  // a second stack (a test's own limits) has no OpenSearch: it must not wipe the shared cluster
  const os = opts.secondary ? '' : OS_URL;
  if (!opts.secondary && !os) throw new Error('set ARGUS_E2E_OS_URL to a disposable OpenSearch (just web-e2e)');
  const dir = mkdtempSync('/var/tmp/argus-s5-e2e-');
  const now = opts.now ?? Math.floor(Date.now() / 1000);
  const data = join(dir, 'data');
  mkdirSync(data);
  mkdirSync(join(dir, 'backup'));
  const ports = [];
  while (ports.length < 4) {
    const p = await freePort();
    if (!ports.includes(p)) ports.push(p);
  }
  const [httpPort, wsPort, metricsPort, proxyPort] = ports;
  const cfgPath = join(dir, 'argus.toml');
  const origin = `http://localhost:${proxyPort}`;
  writeFileSync(join(dir, 'denylist.json'), '{"source":"fixture","pubkeys":[]}');
  writeFileSync(
    cfgPath,
    `
data_dir = "${data}"
spool_dir = "${data}/spool"
backup_dir = "${dir}/backup"
denylist = "${dir}/denylist.json"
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
requests_per_minute = ${opts.requestsPerMinute ?? 6000}
request_burst = ${opts.requestBurst ?? 300}
${opts.publicOrigin === 'none' ? '' : `public_origin = "${origin}"\nfeeds = true\nlists = true`}
${opts.serve ?? ''}
${os ? `[opensearch]\nurl = "${os}"\ntimeout_ms = 5000` : ''}
`
  );
  const run = (args) => {
    const r = spawnSync(ARGUS_BIN, ['--config', cfgPath, ...args], { encoding: 'utf8' });
    if (r.status !== 0) throw new Error(`argus ${args.join(' ')} failed: ${r.stderr || r.stdout}`);
  };
  // `ingest --once` returns when its mirror has written the commit to OpenSearch (with a URL set).
  const publish = (events) => {
    const file = join(dir, `events-${Math.random().toString(36).slice(2)}.jsonl`);
    writeFileSync(file, jsonl(events));
    run(['backfill', file]);
    run(['ingest', '--once']);
  };
  // a clean cluster: the mirror builds the events index, serve creates the live index
  if (os) await fetch(`${os}/argus-*?expand_wildcards=all`, { method: 'DELETE' });
  publish(opts.events ?? baseEvents(now));

  const serve = spawn(ARGUS_BIN, ['--config', cfgPath, 'serve'], {
    stdio: ['ignore', 'pipe', 'pipe'],
    // serve reads this one from its environment only
    env: { ...process.env, ARGUS_STATS: opts.stats ?? 'on', ARGUS_STATS_HIDDEN: '' }
  });
  let serveLog = '';
  for (const stream of [serve.stdout, serve.stderr])
    stream.on('data', (d) => {
      serveLog += d;
    });
  const started = Date.now();
  for (;;) {
    try {
      const r = await fetch(`http://127.0.0.1:${httpPort}/`, {
        headers: { accept: 'application/nostr+json', 'x-forwarded-for': '10.255.0.1' }
      });
      if (r.ok) break;
    } catch {
      /* not yet */
    }
    if (serve.exitCode !== null) throw new Error(`argus serve exited: ${serveLog}`);
    if (Date.now() - started > 20000) {
      serve.kill('SIGKILL');
      rmSync(dir, { recursive: true, force: true });
      throw new Error(`argus serve did not start: ${serveLog}`);
    }
    await new Promise((r) => setTimeout(r, 100));
  }

  const proxy = createServer((req, res) => {
    const upstream = httpRequest(
      {
        host: '127.0.0.1',
        port: httpPort,
        method: req.method,
        path: req.url,
        headers: { ...req.headers, 'x-forwarded-for': ipFor(req.headers.host) }
      },
      (r) => {
        res.writeHead(r.statusCode ?? 502, r.headers);
        r.pipe(res);
      }
    );
    upstream.on('error', () => {
      res.writeHead(502).end();
    });
    req.pipe(upstream);
  });
  proxy.on('upgrade', (req, socket, head) => {
    const upstream = httpRequest({
      host: '127.0.0.1',
      port: wsPort,
      method: 'GET',
      path: req.url,
      headers: { ...req.headers, 'x-forwarded-for': ipFor(req.headers.host) }
    });
    upstream.on('upgrade', (r, upSocket, upHead) => {
      const lines = [
        'HTTP/1.1 101 Switching Protocols',
        ...Object.entries(r.headers).map(([k, v]) => `${k}: ${v}`),
        '',
        ''
      ];
      socket.write(lines.join('\r\n'));
      if (upHead?.length) socket.write(upHead);
      upSocket.pipe(socket);
      socket.pipe(upSocket);
      const end = () => {
        upSocket.destroy();
        socket.destroy();
      };
      upSocket.on('error', end);
      socket.on('error', end);
      upSocket.on('close', end);
      socket.on('close', end);
    });
    upstream.on('response', (r) => {
      socket.write(`HTTP/1.1 ${r.statusCode} X\r\nConnection: close\r\n\r\n`);
      socket.destroy();
    });
    upstream.on('error', () => socket.destroy());
    upstream.end(head);
  });
  await new Promise((resolve) => proxy.listen(proxyPort, '127.0.0.1', resolve));

  return {
    dir,
    now,
    httpPort,
    wsPort,
    metricsPort,
    proxyPort,
    origin,
    /** origin whose Host selects its own per-test client IP (and so its own rate buckets) */
    originFor: (name) => `http://${name}.localhost:${proxyPort}`,
    direct: `http://127.0.0.1:${httpPort}`,
    publish,
    /** What `argus serve` has written so far. */
    log: () => serveLog,
    /** Resolves when OpenSearch holds every commit: `publish` already waits for it. */
    async mirrored() {},
    async metrics() {
      return (await fetch(`http://127.0.0.1:${metricsPort}/metrics`)).text();
    },
    async stop() {
      proxy.closeAllConnections?.();
      await new Promise((r) => proxy.close(r));
      serve.kill('SIGTERM');
      await new Promise((r) => {
        if (serve.exitCode !== null) r();
        else serve.once('exit', r);
        setTimeout(r, 3000);
      });
      if (serve.exitCode === null) serve.kill('SIGKILL');
      rmSync(dir, { recursive: true, force: true });
    }
  };
}
