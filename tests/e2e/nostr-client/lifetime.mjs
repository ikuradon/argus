import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [dependencies, url, first, second, mode = 'lifetime', gap] = process.argv.slice(2);
assert.equal(new URL(url).hostname, '127.0.0.1');
const events = [];
const requests = [];
const closes = [];
const ended = [];
const wireClosed = [];
const socketErrors = [];
const eose = new Set();
const onceEvents = [];
let connections = 0;
const require = createRequire(join(dependencies, 'package.json'));
const socket = require('ws');
globalThis.WebSocket = class extends socket {
  constructor(...args) {
    super(...args);
    this.number = ++connections;
    this.addEventListener('message', ({ data }) => {
      const [type, id] = JSON.parse(data);
      if (type === 'EOSE') eose.add(`${this.number}/${id}`);
      if (type === 'CLOSED') wireClosed.push({ connection: this.number, id });
    });
    this.addEventListener('error', ({ message }) => socketErrors.push(message));
    this.addEventListener('close', ({ code, reason }) => closes.push({ code, reason }));
  }

  send(data) {
    const [type, id, filter] = JSON.parse(data);
    if (type === 'REQ') requests.push({ connection: this.number, id, filter });
    super.send(data);
  }
};

const { SimplePool } = require('nostr-tools/pool');
const pool = new SimplePool({ enableReconnect: true });

async function until(description, check, ms) {
  const deadline = performance.now() + ms;
  while (!check()) {
    assert(performance.now() < deadline, description);
    await delay(20);
  }
}

try {
  pool.subscribeMany(
    [url],
    { search: 'lifetime sort:relevance', limit: 1 },
    {
      onevent: (event) => onceEvents.push(event.id),
      onclose: (reasons) => ended.push(reasons)
    }
  );
  await until(
    'one-shot EVENT, EOSE and CLOSED',
    () => {
      const once = requests.find((req) => req.filter.search === 'lifetime sort:relevance');
      return once && onceEvents.includes(first) && ended.length === 1 && eose.has(`1/${once.id}`);
    },
    2_500
  );
  pool.subscribeMany(
    [url],
    { search: 'lifetime', limit: mode === 'o1' ? 0 : 1 },
    {
      onevent: (event) => events.push(event.id),
      onclose: (reasons) => ended.push(reasons)
    }
  );
  const liveId = () => requests.find((req) => req.filter.search === 'lifetime')?.id;
  await until('live EOSE', () => eose.has(`1/${liveId()}`) && (mode === 'o1' || events.includes(first)), 2_500);
  console.log('initial');
  await until('socket reconnect', () => connections >= 2, 20_000);
  await until('SimplePool did not replay REQ after reconnect', () => eose.has(`2/${liveId()}`), 2_500);
  const reason =
    mode === 'o1'
      ? 'live delivery interrupted; please reconnect'
      : mode === 'restart'
        ? 'server shutting down'
        : 'connection lifetime reached';
  assert.deepEqual(closes, [{ code: 1001, reason }]);
  assert.deepEqual(wireClosed, [{ connection: 1, id: requests[0].id }]);
  assert.deepEqual(ended, [[{ url: new URL(url).href, reason: 'live updates only in newest order without offset:' }]]);
  assert.equal(requests.length, 3);
  assert.equal(requests[2].connection, 2);
  assert.equal(requests[2].id, requests[1].id);
  assert.equal(requests[2].filter.search, requests[1].filter.search);
  assert.deepEqual(onceEvents, [first]);
  if (gap) assert(!events.includes(gap), 'limit:0 replay included a gap event');
  console.log('replayed');
  await until('post-reconnect publication was not received', () => events.includes(second), 2_100);
  assert.equal(events.filter((id) => id === second).length, 1);
  if (gap) assert(!events.includes(gap), 'gap event was replayed');
  console.log('delivered');
} catch (error) {
  console.error(JSON.stringify({ connections, requests, closes, ended, wireClosed, socketErrors }));
  throw error;
} finally {
  pool.destroy();
}
