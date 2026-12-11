import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { EventEmitter } from 'node:events';
import { readFileSync } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { syncBuiltinESMExports } from 'node:module';
import { join } from 'node:path';

const [work, mode] = process.argv.slice(2);
const url = 'http://127.0.0.1:1/';
const metricsUrl = 'http://127.0.0.1:2/metrics';
const snapshots = join(work, 'stress', 'snapshots');
const current = join(snapshots, 'CURRENT');
const usingRealScrape = mode === 'scrape';
const wsUrl = usingRealScrape ? url.replace('http:', 'ws:') : 'ws://127.0.0.1:3/';
const before = usingRealScrape ? readFileSync(join(work, 'before.prom'), 'utf8') : '';
const after = usingRealScrape ? readFileSync(join(work, 'after.prom'), 'utf8') : '';
const batches = usingRealScrape
  ? [{ batch: 2, seq: 19, ids: ['fixture-event-2'] }]
  : [
      { batch: 2, seq: 19, ids: ['fixture-event-2'] },
      { batch: 3, seq: 27, ids: ['fixture-event-3'] }
    ];
for (const batch of [1, 2]) await mkdir(join(snapshots, String(batch)), { recursive: true });
await writeFile(current, '1\n');
await writeFile(join(work, 'switches.json'), JSON.stringify(batches));

const clients = [];
let sentinels = 0;
let delivered = 1;
let load;

// The actual runner controls registration, publication, and pass/fail. Provide
// its external observations in-process, with no sockets or load subprocesses.
globalThis.WebSocket = class extends EventTarget {
  #subscriptions = [];

  constructor(target) {
    super();
    assert.equal(target, wsUrl);
    clients.push(this);
    queueMicrotask(() => this.dispatchEvent(new Event('open')));
  }

  #reply(frame) {
    queueMicrotask(() => this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(frame) })));
  }

  send(wire) {
    const [type, sub] = JSON.parse(wire);
    if (type === 'REQ') {
      this.#subscriptions.push(sub);
      this.#reply(['EOSE', sub]);
      return;
    }
    assert.deepEqual([type, sub], ['COUNT', 'end']);
    this.#reply(['CLOSED', sub, 'unsupported: COUNT']);
    if (++sentinels === clients.length) {
      queueMicrotask(() => {
        load.exitCode = 0;
        load.emit('exit', 0, null);
      });
    }
  }

  get registered() {
    return this.#subscriptions.length;
  }

  publish(event) {
    for (const sub of this.#subscriptions) this.#reply(['EVENT', sub, event]);
  }

  close() {
    this.dispatchEvent(new Event('close'));
  }
};

function simulatedTargets(batch, scrape) {
  const actualTargets = batch === 1 ? 0 : 1;
  const metric = 'argus_serve_live_publication_targets ';
  const lines = scrape
    .split('\n')
    .filter(
      (line) =>
        /^argus_serve_live_(match_seconds|publication_)/.test(line) &&
        !line.startsWith('argus_serve_live_publication_http_in_flight ')
    );
  assert.equal(
    lines.find((line) => line.startsWith(metric)),
    metric + actualTargets
  );
  // The elapsed sample is real. The target count follows the simulated cohort.
  return lines.map((line) => (line.startsWith(metric) ? metric + (batch === 1 ? 0 : 1000) : line));
}

globalThis.fetch = async (target) => {
  assert.equal(target, metricsUrl);
  const batch = Number(readFileSync(current, 'utf8'));
  if (batch > delivered) {
    assert.equal(clients.length, 480);
    assert.equal(
      clients.reduce((sum, client) => sum + client.registered, 0),
      1000
    );
    delivered = batch;
    for (const client of clients) client.publish({ id: `fixture-event-${batch}` });
  }
  const seq = batches.find((entry) => entry.batch === batch)?.seq ?? 1;
  const timing = mode === '501' ? 0.501 : 0.5;
  const samples = batch - 1 + Number(batch === 3 && mode === 'multiple');
  const legacy = batch === 1 ? 0 : batch === 2 ? 0.1 : 0.3 + Number(mode === '501') * 0.001;
  const publication = [
    `argus_serve_live_publication_targets ${batch === 1 ? 0 : batch === 3 && mode === 'wrong-target' ? 1001 : 1000}`,
    `argus_serve_live_publication_state ${batch === 1 ? 0 : batch === 3 && mode === 'incomplete' ? 3 : 2}`,
    `argus_serve_live_publication_batch ${batch === 3 && mode === 'wrong' ? 2 : batch}`,
    `argus_serve_live_publication_seq ${batch === 3 && mode === 'wrong-seq' ? 26 : seq}`,
    `argus_serve_live_publication_samples ${samples}`,
    `argus_serve_live_publication_seconds ${batch === 1 ? 0 : batch === 2 ? 0.1 : timing}`,
    'argus_serve_live_publication_incomplete_total 0'
  ];
  return new Response(
    [
      'argus_serve_queries_total{mode="keyword",result="ok"} 6',
      `argus_serve_http_search_started_total ${load ? 6 : 0}`,
      `argus_serve_http_search_in_flight ${load?.exitCode === null ? 1 : 0}`,
      `argus_serve_live_publication_http_in_flight ${batch > 1 ? 1 : 0}`,
      'argus_serve_registered_subscriptions 1000',
      `argus_serve_generation_seq ${seq}`,
      ...(usingRealScrape
        ? simulatedTargets(batch, batch === 1 ? before : after)
        : [
            `argus_serve_live_match_seconds_count ${samples}`,
            `argus_serve_live_match_seconds_sum ${legacy}`,
            ...(batch === 3 && mode === 'missing' ? [] : publication)
          ])
    ].join('\n')
  );
};

childProcess.spawn = (command, args) => {
  assert.equal(command, 'tools/loadtest');
  assert.equal(args[0], url);
  load = new EventEmitter();
  load.exitCode = null;
  load.kill = () => {};
  return load;
};
syncBuiltinESMExports();

process.argv.splice(2, Infinity, url, metricsUrl, work, 'regression', 'mixed');
if (!usingRealScrape) process.argv.push(wsUrl);
await import('../../tools/load-s3-switch.mjs');
