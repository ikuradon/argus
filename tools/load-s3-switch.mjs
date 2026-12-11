import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFile, rename, utimes, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [url, metricsUrl, work, label, mode, wsUrl = url?.replace('http:', 'ws:')] = process.argv.slice(2);
assert.equal(new URL(url).hostname, '127.0.0.1');
assert.equal(new URL(metricsUrl).hostname, '127.0.0.1');
assert.equal(new URL(wsUrl).hostname, '127.0.0.1');
assert(['switch', 'mixed'].includes(mode));

const batches = JSON.parse(await readFile(join(work, 'switches.json')));
const sockets = [];
const errors = [];
const publication = [];
const liveLimitMs = 500;
const configuredCount = process.env.ARGUS_S3_SUBSCRIPTIONS;
const target = Number(configuredCount ?? '1000');
const subscriptionCap = Number(process.env.ARGUS_S3_SUBSCRIPTION_CAP ?? '1024');
const registrationLoad = process.env.ARGUS_S3_REGISTRATION_LOAD === '1';
const onceLoad = process.env.ARGUS_S3_ONCE_LOAD === '1';
const forwarded = registrationLoad || onceLoad;
const registrationClientCount = onceLoad ? 16 : 192;
assert(!(registrationLoad && onceLoad));
if (onceLoad) assert(configuredCount && mode === 'mixed' && target === 1024);
let completedOnce = 0;
const registrationClients = [];
const registration = { valid: 0, replacements: 0, cancelled: 0, invalid: 0, refused: 0, completed: 0 };
assert([1024, 1536, 2048].includes(subscriptionCap));
if (registrationLoad) {
  assert(configuredCount && mode === 'mixed' && subscriptionCap === 1024 && target === 512);
} else {
  assert([1000, 1024, 1500, 1536, 2048].includes(target) && target <= subscriptionCap);
}
const distinct = process.env.ARGUS_S3_DISTINCT === '1';
const relativeDate = process.env.ARGUS_S3_RELATIVE === '1';
const liveLimitFailures = [];

async function until(description, check, ms = 15_000) {
  const start = performance.now();
  while (!(await check())) {
    assert(performance.now() - start < ms, description);
    await delay(25);
  }
}

async function metrics() {
  const response = await fetch(metricsUrl, { signal: AbortSignal.timeout(5000) });
  assert(response.ok);
  return Object.fromEntries(
    (await response.text())
      .split('\n')
      .filter((line) => line.startsWith('argus_serve_'))
      .map((line) => line.split(' '))
  );
}

async function liveTiming() {
  const sample = await metrics();
  const tuple = {
    batch: Number(sample.argus_serve_live_publication_batch),
    seq: Number(sample.argus_serve_live_publication_seq),
    state: Number(sample.argus_serve_live_publication_state),
    targets: Number(sample.argus_serve_live_publication_targets),
    count: Number(sample.argus_serve_live_publication_samples),
    incomplete: Number(sample.argus_serve_live_publication_incomplete_total),
    seconds: Number(sample.argus_serve_live_publication_seconds),
    httpInFlight: Number(sample.argus_serve_live_publication_http_in_flight),
    registrationInFlight: Number(sample.argus_serve_live_publication_registration_in_flight ?? 0)
  };
  assert(
    Object.values(tuple).every((value) => Number.isFinite(value) && value >= 0),
    'missing or invalid C10 sample'
  );
  tuple.work = Object.fromEntries(
    Object.entries(sample)
      .filter(
        ([key]) =>
          key.startsWith('argus_serve_live_stage_seconds_total{') ||
          key.startsWith('argus_serve_live_cache_total{') ||
          key.startsWith('argus_serve_query_compiler_calls_total{') ||
          key === 'argus_serve_live_date_rebuilds_total'
      )
      .map(([key, value]) => [key, Number(value)])
  );
  if (configuredCount && mode === 'mixed') {
    assert.equal(Object.keys(tuple.work).length, 11, 'missing live stage measurements');
  }
  return tuple;
}

function connectWebSocket(client) {
  return forwarded ? new WebSocket(wsUrl, { headers: { 'X-Forwarded-For': client } }) : new WebSocket(wsUrl);
}

async function openSession(count) {
  const socket = connectWebSocket('192.0.2.2');
  const session = sockets.length;
  const state = { socket, count, ready: new Set(), seen: new Set(), received: 0, active: true };
  sockets.push(state);
  socket.addEventListener('message', ({ data }) => {
    try {
      const [type, sub, event] = JSON.parse(data);
      if (type === 'CLOSED' && sub === 'end') {
        state.active = false;
        return;
      }
      assert(/^[012]$/.test(sub) && Number(sub) < count);
      if (type === 'EOSE') {
        assert(!state.ready.has(sub));
        state.ready.add(sub);
        return;
      }
      assert.equal(type, 'EVENT', `unexpected frame ${type} ${typeof event === 'string' ? event : ''}`);
      const batch = batches.find(({ ids }) => ids.includes(event.id));
      assert(batch, `unexpected delivery ${event.id}`);
      const key = `${sub}/${event.id}`;
      assert(!state.seen.has(key), `duplicate delivery ${key}`);
      state.seen.add(key);
      state.received++;
    } catch (error) {
      errors.push(String(error));
    }
  });
  socket.addEventListener('error', () => errors.push('WebSocket error'));
  socket.addEventListener('close', () => {
    if (state.active) errors.push('premature WebSocket close');
  });
  await Promise.race([
    once(socket, 'open'),
    delay(5000, undefined, { ref: false }).then(() => assert.fail('WebSocket open timeout'))
  ]);
  for (let sub = 0; sub < count; sub++) {
    let search = distinct ? `argus comparison fixture -absent${session * 3 + sub}` : 'argus comparison fixture';
    if (relativeDate) search += ' since:今日';
    socket.send(JSON.stringify(['REQ', String(sub), { search: `${search} live:true`, limit: 0 }]));
    await until('initial EOSE', () => state.ready.has(String(sub)));
  }
}

async function openRegistrationClient() {
  const index = registrationClients.length;
  const socket = connectWebSocket(`192.0.2.${3 + index}`);
  const client = { socket, drained: '' };
  registrationClients.push(client);
  socket.addEventListener('error', () => errors.push(`registration WebSocket ${index} error`));
  socket.addEventListener('close', ({ code }) => {
    if (!client.finished) errors.push(`registration WebSocket ${index} closed: ${code}`);
  });
  socket.addEventListener('message', ({ data }) => {
    try {
      const [frame, id, reason] = JSON.parse(data);
      if (onceLoad) {
        assert.equal(id, client.pending);
        if (frame === 'CLOSED') {
          assert.equal(reason, 'live updates require live:true');
          assert(client.eose);
          completedOnce++;
          client.pending = undefined;
        } else if (frame === 'EOSE') {
          assert(!client.eose);
          client.eose = true;
        } else {
          assert.equal(frame, 'EVENT');
          assert(!client.eose);
        }
        return;
      }
      if (frame === 'CLOSED' && id.startsWith('done-')) {
        assert.equal(reason, 'unsupported: COUNT');
        client.drained = id;
      } else if (frame === 'EOSE' && id === 'churn') {
        registration.completed++;
      } else if (frame === 'CLOSED' && id === 'invalid' && reason.startsWith('invalid:')) {
        registration.invalid++;
      } else if (frame === 'CLOSED' && id === 'churn' && reason === 'live updates require live:true') {
        // EOSE is already counted as a successful registration-path execution.
      } else if (frame === 'CLOSED' && ['churn', 'invalid'].includes(id)) {
        registration.refused++;
      } else {
        assert(frame === 'EVENT' && id === 'churn', 'unexpected registration response');
      }
    } catch (error) {
      errors.push(String(error));
    }
  });
  await Promise.race([
    once(socket, 'open'),
    delay(5000, undefined, { ref: false }).then(() => assert.fail('registration WebSocket open timeout'))
  ]);
}

async function registrationWave(batch) {
  const query = Array(32).fill('nostter').join(' ');
  const filters = Array.from({ length: 8 }, () => ({ search: query, limit: 100 }));
  const req = JSON.stringify(['REQ', 'churn', ...filters]);
  const invalid = JSON.stringify(['REQ', 'invalid', { search: 'nostter OR' }]);
  const marker = `done-${batch}`;
  await Promise.all(
    registrationClients.map(async ({ socket }, index) => {
      await delay(index);
      for (let round = 0; round < 8; round++) {
        socket.send(req);
        registration.valid++;
        await delay(2);
        socket.send(req);
        registration.valid++;
        registration.replacements++;
        socket.send('["CLOSE","churn"]');
        registration.cancelled++;
        if (round % 4 === 0) socket.send(invalid);
        await delay(170);
      }
      socket.send(JSON.stringify(['COUNT', marker, {}]));
    })
  );
  await until('registration input and output drained', () =>
    registrationClients.every((client) => client.drained === marker)
  );
}

async function onceWave(batch) {
  await Promise.all(
    registrationClients.map(async (client, index) => {
      for (let round = 0; round < 24; round++) {
        const id = `once-${batch}-${index}-${round}`;
        client.pending = id;
        client.eose = false;
        const filters = Array.from({ length: 4 }, () => ({ search: 'nostter', limit: 20 }));
        client.socket.send(JSON.stringify(['REQ', id, ...filters]));
        await until('once query did not finish', () => !client.pending || errors.length > 0);
        assert.deepEqual(errors, []);
      }
    })
  );
}

let load;
let reserved;
let pendingRegistration;
try {
  if (mode === 'mixed') {
    const connections = configuredCount ? target / 2 : 480;
    if (configuredCount) {
      const headers = { Accept: 'application/nostr+json' };
      if (forwarded) headers['X-Forwarded-For'] = '192.0.2.1';
      const response = await fetch(url, { headers });
      assert(response.ok);
      const { limitation } = await response.json();
      assert.equal(limitation.search_live_opt_in, true);
      assert.equal(limitation.max_total_subscriptions, subscriptionCap);
      assert.equal(limitation.max_subscriptions_per_ip, subscriptionCap);
      assert(limitation.ws_connections_per_ip >= connections + (forwarded ? registrationClientCount : 0));
    }
    while (sockets.length < connections) {
      const start = sockets.length;
      await Promise.all(
        Array.from({ length: Math.min(4, connections - start) }, (_, index) =>
          openSession(!configuredCount && start + index < 40 ? 3 : 2)
        )
      );
    }
    await until(
      'all REQs registered',
      async () => Number((await metrics()).argus_serve_registered_subscriptions) === target
    );
    if (configuredCount) {
      const sample = await metrics();
      reserved = Object.fromEntries(
        ['subscription_bytes', 'ws_backing_bytes'].map((resource) => [
          resource,
          Number(sample[`argus_serve_work{resource="${resource}"}`])
        ])
      );
      assert(
        Object.values(reserved).every((value) => Number.isFinite(value) && value > 0),
        'missing registration reservations'
      );
    }
    if (forwarded) {
      for (let offset = 0; offset < registrationClientCount; offset += 4) {
        await Promise.all(Array.from({ length: 4 }, () => openRegistrationClient()));
      }
    }
  }
  const beforeHttp = Number((await metrics()).argus_serve_http_search_started_total);
  assert(Number.isFinite(beforeHttp), 'missing HTTP search counter');
  // Keep 16 clients running while each 100-event fanout drains between adoptions.
  const requests =
    configuredCount && (forwarded || batches.some(({ ids }) => ids.length >= 100)) ? ['--requests', '400'] : [];
  const proxy = forwarded ? ['--forwarded-client', '192.0.2.1'] : [];
  load = spawn(
    'tools/loadtest',
    [
      url,
      '--documents',
      '2000000',
      '--connections',
      '16',
      '--switches',
      ...proxy,
      ...requests,
      '--output',
      join(work, `${label}.json`)
    ],
    { stdio: 'inherit' }
  );
  const exit = once(load, 'exit');
  await until(
    'HTTP search has started',
    async () => Number((await metrics()).argus_serve_http_search_started_total) >= beforeHttp + 6
  );

  let admitted = 0;
  for (const { batch, seq, ids } of batches) {
    const now = performance.now();
    const before = await liveTiming();
    if (forwarded) {
      pendingRegistration = onceLoad ? onceWave(batch) : registrationWave(batch);
      // The publication is checked before awaiting all the input sentinels.
      void pendingRegistration.catch(() => {});
      await until(
        'registration workers active before publication',
        async () => Number((await metrics()).argus_serve_registration_in_flight) > 0
      );
    }
    const snapshots = join(work, 'stress', 'snapshots');
    const next = join(snapshots, 'CURRENT.next');
    // Ingest refreshes the retiring generation's mtime at publication.
    const retiredAt = new Date();
    await utimes(join(snapshots, String(batch - 1)), retiredAt, retiredAt);
    await writeFile(next, `${batch}\n`);
    await rename(next, join(snapshots, 'CURRENT'));
    admitted += ids.length;
    await until('new generation adopted', async () => Number((await metrics()).argus_serve_generation_seq) === seq);
    const adoptionObservedAt = performance.now();
    await until(
      'live set delivered',
      () => errors.length > 0 || sockets.every((state) => state.received === admitted * state.count)
    );
    assert.deepEqual(errors, []);
    const deliveriesObservedAt = performance.now();
    let liveMatchMs = 0;
    let after;
    await until(`C10 sample for batch ${batch} did not complete`, async () => {
      after = await liveTiming();
      return after.batch !== batch || after.seq !== seq || after.state !== 1;
    });
    assert.deepEqual([after.batch, after.seq], [batch, seq], 'wrong C10 sample publication');
    if (mode === 'mixed') {
      assert.equal(after.targets, target, 'wrong C10 sample target count');
      assert.equal(after.state, 2, `incomplete C10 sample for batch ${batch}`);
      assert.equal(after.incomplete, before.incomplete, 'a C10 sample was lost');
      assert.equal(after.count, before.count + 1, `batch ${batch} must produce one C10 sample`);
      assert(after.seconds > 0, `invalid C10 sample duration for batch ${batch}`);
      liveMatchMs = after.seconds * 1000;
      if (after.seconds > liveLimitMs / 1000) liveLimitFailures.push({ batch, live_match_ms: liveMatchMs });
    }
    const stages = Object.fromEntries(
      Object.entries(after.work).map(([key, value]) => [key, value - before.work[key]])
    );
    if (onceLoad) assert(after.registrationInFlight > 0, 'publication did not overlap WS initial work');
    publication.push({
      batch,
      targets: after.targets,
      events: ids.length,
      deliveries: ids.length * (mode === 'mixed' ? target : 0),
      overlaps_http: after.httpInFlight > 0,
      http_searches_at_adoption: after.httpInFlight,
      registration_workers_at_adoption: after.registrationInFlight,
      elapsed_ms: performance.now() - now,
      publication_to_adoption_observation_ms: adoptionObservedAt - now,
      adoption_observation_to_delivery_ms: deliveriesObservedAt - adoptionObservedAt,
      live_match_ms: liveMatchMs,
      stages
    });
    if (configuredCount && mode === 'mixed') {
      assert.equal(
        stages['argus_serve_live_stage_seconds_total{stage="compile"}'],
        0,
        'live worker recompiled a subscription'
      );
      assert.equal(stages['argus_serve_query_compiler_calls_total{path="live"}'], 0);
      if (relativeDate) {
        assert(stages.argus_serve_live_date_rebuilds_total > 0, 'relative date rebuild not observed');
      }
    }
    assert.deepEqual(liveLimitFailures, [], `commits exceeded the ${liveLimitMs} ms adoption-to-enqueue limit`);
    if (pendingRegistration) {
      await pendingRegistration;
      pendingRegistration = undefined;
      await until('cancelled registration reservations returned', async () => {
        const sample = await metrics();
        return (
          Number(sample.argus_serve_registered_subscriptions) === target &&
          Number(sample.argus_serve_registration_in_flight) === 0 &&
          Number(sample['argus_serve_work{resource="subscription_bytes"}']) === reserved.subscription_bytes
        );
      });
    }
  }
  for (const { socket } of sockets) socket.send('["COUNT","end",{}]');
  await until('all FIFO sentinels received', () => sockets.every((state) => !state.active));
  assert.deepEqual(errors, []);
  const [status, signal] = await exit;
  assert.equal(signal, null);
  assert.equal(status, 0);
  if (configuredCount && mode === 'mixed') {
    assert(
      publication.every(({ overlaps_http }) => overlaps_http),
      'a publication did not overlap HTTP'
    );
  } else {
    assert(
      publication.some(({ overlaps_http }) => overlaps_http),
      'publication did not overlap HTTP'
    );
  }
  for (const state of sockets) {
    assert.equal(state.seen.size, publication.reduce((sum, { events }) => sum + events, 0) * state.count);
  }
  if (registrationLoad) {
    assert(
      publication.every((item) => item.registration_workers_at_adoption > 0),
      'a publication did not overlap a registration worker'
    );
    assert(
      publication.some((item) => item.stages['argus_serve_query_compiler_calls_total{path="registration"}'] > 0),
      'registration work never entered compilation during a publication'
    );
    assert(registration.invalid > 0, 'invalid registrations were not observed');
  }
  assert.deepEqual(liveLimitFailures, [], `commits exceeded the ${liveLimitMs} ms adoption-to-enqueue limit`);
} finally {
  await pendingRegistration?.catch(() => {});
  for (const client of registrationClients) {
    client.finished = true;
    client.socket.close();
  }
  for (const state of sockets) {
    state.active = false;
    state.socket.close();
  }
  if (load && load.exitCode === null) load.kill();
  await writeFile(
    join(work, `${label}-switches.json`),
    JSON.stringify(
      {
        mode,
        distinct,
        relativeDate,
        subscriptions: target,
        sockets: sockets.length,
        reserved,
        ...(registrationLoad && { registration }),
        ...(onceLoad && { completedOnce }),
        publication,
        errors,
        live_limit_ms: mode === 'mixed' ? liveLimitMs : null,
        over_live_limit: liveLimitFailures
      },
      null,
      2
    )
  );
}
