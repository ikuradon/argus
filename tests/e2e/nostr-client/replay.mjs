import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [dependencies, seed, target, http, before, after] = process.argv.slice(2);
for (const address of [seed, target, http]) assert.equal(new URL(address).hostname, '127.0.0.1');
const require = createRequire(join(dependencies, 'package.json'));
const WireSocket = require('ws');
globalThis.WebSocket = WireSocket;
const { SimplePool } = require('nostr-tools/pool');
const connections = 128;
const perConnection = 8;
const count = connections * perConnection;
const completed = new Set();
const lost = new Map();
const replayed = new Set();
const delivered = new Set();
const initialEvents = new Set();
const pools = [];
const socketErrors = [];
let firstReplay;
let latestReplay;
let httpDuringReplay = 0;
let httpErrors = 0;
let sampled = false;

function makePool(n) {
  let attempts = 0;
  const initial = new Set();
  const address = `127.77.${Math.floor(n / 4)}.1`;
  const pool = new SimplePool({
    enableReconnect: true,
    websocketImplementation: class extends WireSocket {
      constructor() {
        const reconnect = attempts++ > 0;
        super(reconnect ? target : seed, { localAddress: address });
        this.reconnect = reconnect;
        this.on('error', (error) => socketErrors.push(error.message));
        this.on('message', (data) => {
          const [type, id, reason] = JSON.parse(data);
          const key = `${n}/${id}`;
          if (type === 'EOSE') (reconnect ? completed : initial).add(key);
          if (type === 'CLOSED' && reconnect) lost.set(key, reason);
        });
      }

      send(data) {
        const [type, id] = JSON.parse(data);
        if (this.reconnect && type === 'REQ') {
          const at = performance.now();
          firstReplay ??= at;
          latestReplay = at;
          replayed.add(`${n}/${id}`);
        }
        super.send(data);
      }
    }
  });
  pools.push(pool);
  const register = async () => {
    for (let sub = 0; sub < perConnection; sub++) {
      const id = `version-${sub}`;
      const key = `${n}/${id}`;
      pool.subscribeMany(
        [seed],
        { search: `sample -absent${n * perConnection + sub} live:true`, limit: 3 },
        {
          id,
          onevent: (event) => {
            if (event.id === before) initialEvents.add(key);
            if (event.id === after) delivered.add(key);
          }
        }
      );
      await until('seed EOSE', () => initial.has(key), 4_000);
    }
  };
  return { connect: () => pool.ensureRelay(seed), register };
}

async function until(description, check, ms) {
  const deadline = performance.now() + ms;
  while (!check()) {
    assert(performance.now() < deadline, description);
    await delay(10);
  }
}

const sample = () => {
  sampled = true;
  const reasons = {};
  for (const reason of lost.values()) reasons[reason] = (reasons[reason] ?? 0) + 1;
  console.log(
    JSON.stringify({
      replayed: replayed.size,
      retained: completed.size,
      lost: count - completed.size,
      reasons,
      httpDuringReplay,
      httpErrors,
      socketErrors,
      replayWindowMs: latestReplay - firstReplay
    })
  );
};

try {
  const seeders = Array.from({ length: connections }, (_, n) => makePool(n));
  await Promise.all(seeders.map(({ connect }) => connect()));
  for (let offset = 0; offset < connections; offset += 8) {
    await Promise.all(seeders.slice(offset, offset + 8).map(({ register }) => register()));
  }
  assert.equal(initialEvents.size, count, 'initial history must be delivered');
  await until('first automatic replay', () => replayed.size > 0, 25_000);
  const untilFinished = async () => {
    const deadline = performance.now() + 18_000;
    while (completed.size + lost.size < count && performance.now() < deadline) {
      try {
        const reply = await fetch(http, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ q: 'sample', limit: 1 }),
          signal: AbortSignal.timeout(2000)
        });
        await reply.text();
        if (reply.ok) httpDuringReplay++;
        else httpErrors++;
      } catch {
        httpErrors++;
      }
      await delay(250);
    }
  };
  await Promise.all([
    untilFinished(),
    until('all retained subscriptions settled', () => completed.size + lost.size === count, 18_000)
  ]);
  sample();
  assert.equal(replayed.size, count);
  assert.equal(lost.size, 0, 'a server CLOSED discarded a replayed subscription');
  assert.equal(completed.size, count);
  assert(httpDuringReplay > 0);
  assert.equal(httpErrors, 0);
  assert.deepEqual(socketErrors, []);
  assert(latestReplay - firstReplay < 2000, 'replay must arrive as a burst');
  await until('all subscriptions received the live publication', () => delivered.size === count, 10_000);
  console.log('delivered');
} catch (error) {
  if (!sampled) sample();
  throw error;
} finally {
  for (const pool of pools) pool.destroy();
}
