// Run by run.sh beside OpenSearch itself: `seed` makes the indexes as Argus does, with Argus' accounts; `check` has each
// account do what its program does, and refuses it the rest.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';

const URL = 'http://opensearch:9200';
export const NOW = Math.floor(Date.now() / 1000);
const PEOPLE = ['ingest', 'serve', 'scorer', 'dashboards', 'emergency'];
export const basic = (name) => {
  const text = fs.readFileSync(`/run/secrets/${name}`, 'utf8').trim();
  const [, account] = /^(?:user = )?"?([^"]+)"?$/.exec(text);
  return `Basic ${btoa(account)}`;
};

export async function call(authorization, method, path, body) {
  const text = body === undefined || typeof body === 'string' ? body : JSON.stringify(body);
  const headers = text === undefined ? {} : { 'content-type': 'application/json' };
  if (authorization) headers.authorization = authorization;
  const response = await fetch(URL + path, { method, body: text, headers });
  const answer = await response.text();
  let json;
  try {
    json = JSON.parse(answer);
  } catch {}
  return { status: response.status, json, text: answer };
}
export async function ok(authorization, ...request) {
  const answer = await call(authorization, ...request);
  assert.ok(answer.status < 300, `${request.slice(0, 2).join(' ')}: ${answer.status} ${answer.text.slice(0, 500)}`);
  return answer.json;
}

// Lists of people: an older and a newer version of a follow set, and a starter pack, as ingest writes them.
const OWNER = createHash('sha256').update('owner of lists').digest('hex');
const listOf = (kind, d, n) => {
  const id = createHash('sha256').update(`list ${n}`).digest('hex');
  const members = [0, 1, 2].map((m) => [
    'p',
    createHash('sha256')
      .update(`author ${n + m}`)
      .digest('hex')
  ]);
  const event = { id, pubkey: OWNER, kind, created_at: NOW - 9_000 + n, tags: [['d', d], ...members], content: '' };
  const { pubkey, created_at } = event;
  return { id, pubkey, kind, created_at, seq: n, origin_seq: n, tag: [`d:${d}`], event, sources: ['synthetic'] };
};
const OLD_LIST = listOf(30000, 'friends', 130);
const LISTS = [listOf(30000, 'friends', 131), listOf(39089, 'pack', 132)];

async function seed() {
  const type = (type) => ({ type });
  const settings = { number_of_shards: 1, number_of_replicas: 0 };
  const ingest = basic('ingest');
  await ok(ingest, 'PUT', '/argus-events-v1', {
    settings,
    mappings: {
      dynamic: 'strict',
      properties: {
        id: type('keyword'),
        pubkey: type('keyword'),
        kind: type('integer'),
        created_at: type('long'),
        seq: type('long'),
        origin_seq: type('long'),
        expiration: type('long'),
        content: type('text'),
        lang: type('keyword'),
        client: type('keyword'),
        hashtag: type('keyword'),
        has: type('keyword'),
        tag: type('keyword'),
        event: { type: 'object', enabled: false },
        sources: type('keyword')
      }
    }
  });
  await ok(ingest, 'PUT', '/argus-mirror-state', { settings });
  await ok(ingest, 'PUT', '/argus-mirror-state/_doc/state', { max_seq: 121 });
  await ok(ingest, 'POST', '/_aliases', { actions: [{ add: { index: 'argus-events-v1', alias: 'argus-events' } }] });
  await ok(basic('serve'), 'PUT', '/argus-live', {
    settings,
    mappings: { properties: { content: type('text'), query: type('percolator') } }
  });
  const lines = [];
  const add = (n, doc, content = `word ${n}`) => {
    const id = createHash('sha256').update(`event ${n}`).digest('hex');
    const pubkey = createHash('sha256')
      .update(`author ${n % 10}`)
      .digest('hex');
    const event = { id, pubkey, kind: doc.kind, created_at: NOW - n * 600, content };
    lines.push({ index: { _id: id } });
    lines.push({
      id,
      pubkey,
      created_at: event.created_at,
      seq: n,
      origin_seq: n,
      event,
      content,
      sources: ['synthetic'],
      ...doc
    });
  };
  for (let n = 0; n < 100; n++) add(n, { kind: 1, lang: n % 4 ? 'ja' : 'en', client: 'client', has: ['image'] });
  for (let n = 100; n < 110; n++) add(n, { kind: 3 });
  for (let n = 110; n < 115; n++) add(n, { kind: 1, expiration: NOW - 60 });
  add(120, { kind: 0 }, '{"name":"bot","bot":true}');
  add(121, { kind: 0 }, '{"name":"not a bot","bot":false}');
  const body = `${lines.map((line) => JSON.stringify(line)).join('\n')}\n`;
  const { errors } = await ok(ingest, 'POST', '/argus-events-v1/_bulk?refresh=true', body);
  assert.equal(errors, false);
  // As the mirror sends them: the first version, then the next one with the deletion of the first, by external versions.
  const index = (doc) => [{ index: { _id: doc.id, version: doc.seq, version_type: 'external' } }, doc];
  const remove = { delete: { _id: OLD_LIST.id, version: 131, version_type: 'external_gte' } };
  for (const batch of [index(OLD_LIST), [...LISTS.flatMap(index), remove]]) {
    const text = `${batch.map((line) => JSON.stringify(line)).join('\n')}\n`;
    const answer = await ok(ingest, 'POST', '/argus-events-v1/_bulk?refresh=true', text);
    assert.equal(answer.errors, false, JSON.stringify(answer.items));
  }
}

const ID = createHash('sha256').update('event 1').digest('hex');
const all = { query: { match_all: {} } };
const bulk = (index, id) =>
  `{"index":{"_index":"${index}","_id":"${id}"}}\n{"x":1}\n{"delete":{"_index":"${index}","_id":"${id}"}}\n`;
const swap = (from, to) => ({
  actions: [{ remove: { index: from, alias: 'argus-events' } }, { add: { index: to, alias: 'argus-events' } }]
});
/** What each program asks for, as crates/argus-mirror, argus-serve and argus-scorer write it. */
const WORK = {
  ingest: [
    ['GET', '/_alias/argus-events'],
    ['GET', '/argus-events-v1/_mapping'],
    ['GET', '/argus-events-v1/_settings/index.uuid'],
    ['GET', '/argus-events-v*/_settings/index.uuid'],
    ['PUT', '/argus-mirror-state/_mapping', { properties: { y: { type: 'long' } } }],
    ['POST', '/argus-events-v1/_count', all],
    ['PUT', '/argus-events-v9', { settings: { number_of_replicas: 0 } }],
    ['POST', '/argus-events-v9/_bulk', '{"index":{"_id":"1"}}\n{"x":1}\n{"delete":{"_id":"1"}}\n'],
    ['POST', '/argus-events-v9/_refresh'],
    ['PUT', '/argus-events-v9/_settings', { index: { refresh_interval: '1s' } }],
    // The end of a rebuild and a rollback: one swap there, one back.
    ['POST', '/_aliases', swap('argus-events-v1', 'argus-events-v9')],
    ['POST', '/_aliases', swap('argus-events-v9', 'argus-events-v1')],
    ['POST', '/argus-events-v1/_search', { ...all, size: 1 }],
    ['PUT', '/argus-mirror-state/_doc/x', { x: 1 }],
    ['GET', '/argus-mirror-state/_doc/x'],
    ['DELETE', '/argus-mirror-state/_doc/x'],
    ['DELETE', '/argus-events-v9']
  ],
  serve: [
    ['GET', '/argus-mirror-state/_doc/state'],
    ['GET', '/_alias/argus-events'],
    ['GET', '/argus-events/_settings/index.uuid'],
    ['GET', '/_tasks?actions=indices:data/read/search&group_by=none'],
    ['POST', '/argus-events/_search', all],
    ['GET', `/argus-events/_doc/${ID}`],
    ['POST', '/argus-events/_analyze', { text: 'a b' }],
    ['GET', '/argus-events/_mapping'],
    ['PUT', '/argus-live/_doc/2?refresh=true', { content: 'a' }],
    ['DELETE', '/argus-live/_doc/2'],
    [
      'POST',
      '/argus-live/_bulk?refresh=true',
      '{"index":{"_id":"1"}}\n{"query":{"match":{"content":"a"}}}\n{"delete":{"_id":"1"}}\n'
    ],
    ['POST', '/argus-live/_refresh'],
    ['POST', '/argus-live/_search', { query: { percolate: { field: 'query', document: { content: 'a' } } } }]
  ],
  scorer: [
    ['GET', '/argus-mirror-state/_doc/state'],
    ['GET', '/argus-events/_mapping'],
    ['POST', '/argus-events/_search', all]
  ],
  'monitor.curlrc': [['GET', '/_cluster/health']],
  dashboards: [
    ['GET', '/_nodes'],
    ['GET', '/.argus-dashboards/_mapping'],
    ['POST', '/.argus-dashboards/_search', all]
  ],
  emergency: [
    ['POST', '/argus-events/_search', all],
    ['GET', '/argus-events/_field_caps?fields=*'],
    ['PUT', '/.argus-dashboards/_doc/x:y', { type: 'x' }],
    ['DELETE', '/.argus-dashboards/_doc/x:y']
  ]
};
const eventWrites = [
  ['DELETE', '/argus-events-v1'],
  ['DELETE', '/argus-*'],
  ['DELETE', `/argus-events/_doc/${ID}`],
  ['PUT', `/argus-events/_doc/${ID}`, { kind: 1 }],
  ['POST', `/argus-events/_update/${ID}`, { doc: { kind: 2 } }],
  ['POST', '/argus-events/_delete_by_query', all],
  ['POST', '/argus-events/_update_by_query', all],
  ['PUT', '/argus-events/_settings', { index: { number_of_replicas: 1 } }],
  ['PUT', '/argus-events/_mapping', { properties: { x: { type: 'keyword' } } }],
  ['POST', '/argus-events/_close'],
  ['POST', '/argus-events/_forcemerge'],
  ['PUT', '/argus-events-v8'],
  ['POST', '/_aliases', { actions: [{ remove: { index: 'argus-events-v1', alias: 'argus-events' } }] }],
  ['POST', '/_reindex', { source: { index: 'argus-events' }, dest: { index: 'argus-events-v8' } }]
];
const stateWrites = [
  ['PUT', '/argus-mirror-state/_doc/x', { x: 1 }],
  ['DELETE', '/argus-mirror-state']
];
const liveWrites = [
  ['PUT', '/argus-live/_doc/x', { content: 'x' }],
  ['DELETE', '/argus-live']
];
const saved = [
  ['POST', '/.argus-dashboards/_search', all],
  ['PUT', '/.argus-dashboards/_doc/x', { x: 1 }],
  ['DELETE', '/.argus-dashboards_1']
];
const search = [['POST', '/argus-events/_search', all]];
/** Nobody but the operator. */
const cluster = [
  ['PUT', '/_cluster/settings', { transient: { 'search.max_buckets': 1 } }],
  ['PUT', '/_index_template/x', { index_patterns: ['x*'] }],
  ['PUT', '/_ingest/pipeline/x', { processors: [] }],
  ['PUT', '/_scripts/x', { script: { lang: 'painless', source: '1' } }],
  ['PUT', '/_snapshot/x', { type: 'fs', settings: { location: '/tmp' } }],
  ['PUT', '/other'],
  ['POST', '/_cache/clear'],
  ['GET', '/.opendistro_security/_search'],
  ['DELETE', '/.opendistro_security'],
  ['PUT', '/.opendistro_security/_doc/config', {}],
  ['GET', '/_plugins/_security/api/internalusers'],
  ['PUT', '/_plugins/_security/api/rolesmapping/argus_admin', { users: ['argus-serve', 'argus-emergency'] }],
  ['PUT', '/_plugins/_security/api/internalusers/x', { password: 'x' }],
  ['PATCH', '/_plugins/_security/api/securityconfig', []],
  ['DELETE', '/_plugins/_security/api/cache']
];
const FORBIDDEN = {
  ingest: [...cluster, ...liveWrites, ...saved],
  serve: [...cluster, ...eventWrites, ...stateWrites, ...saved],
  scorer: [...cluster, ...eventWrites, ...stateWrites, ...liveWrites, ...saved, ['POST', '/argus-live/_search', all]],
  'monitor.curlrc': [...cluster, ...eventWrites, ...stateWrites, ...liveWrites, ...saved, ...search],
  dashboards: [...cluster, ...eventWrites, ...stateWrites, ...liveWrites, ...search],
  emergency: [
    ...cluster,
    ...eventWrites,
    ...stateWrites,
    ...liveWrites,
    ['DELETE', '/.argus-dashboards_1'],
    ['POST', '/argus-live/_search', all],
    ['GET', '/argus-mirror-state/_search']
  ]
};

/** The parts of a `_bulk` are refused one by one, in an answer of 200. */
async function refusedInBulk(authorization, index, name) {
  const answer = await call(authorization, 'POST', '/_bulk', bulk(index, 'x'));
  const each = answer.json?.items?.map((item) => Object.values(item)[0].status) ?? [answer.status];
  assert.ok(
    each.every((status) => status === 403 || (index === 'other' && status === 404)),
    `${name}: _bulk to ${index}: ${each}`
  );
}

async function check() {
  for (const authorization of [
    undefined,
    'Basic eDp5',
    `Basic ${btoa('argus-serve:')}`,
    `Basic ${btoa('admin:admin')}`,
    `Basic ${btoa('kibanaserver:kibanaserver')}`,
    'Bearer x.y.z',
    'ApiKey x'
  ]) {
    for (const [method, path, body] of [
      ...search,
      ...cluster,
      ...eventWrites,
      ['GET', '/'],
      ['GET', '/_cluster/health']
    ]) {
      const { status } = await call(authorization, method, path, body);
      assert.equal(status, 401, `${authorization?.split(' ')[0]}: ${method} ${path}`);
    }
  }
  // What the plugin answers to anybody on the internal network, by its own code: that it is there, and nothing of ours.
  for (const [method, path] of [
    ['GET', '/_plugins/_security/health'],
    ['GET', '/_plugins/_security/whoami'],
    ['OPTIONS', '/argus-events/_search']
  ]) {
    const { status, text } = await call(undefined, method, path);
    assert.ok(status < 500 && !/argus-|hits|content/.test(text), `${method} ${path}: ${status} ${text}`);
  }
  console.log('ok: without an account of its own OpenSearch answers nobody, and there are no demo users');
  for (const [name, work] of Object.entries(WORK)) for (const request of work) await ok(basic(name), ...request);
  // A search that goes on: serve's pages of a relevance search, and ingest's look at every id.
  for (const [name, index] of [
    ['serve', 'argus-events'],
    ['ingest', 'argus-events-v1']
  ]) {
    const { pit_id } = await ok(basic(name), 'POST', `/${index}/_search/point_in_time?keep_alive=1m`);
    await ok(basic(name), 'POST', '/_search', { ...all, pit: { id: pit_id, keep_alive: '1m' } });
    await ok(basic(name), 'DELETE', '/_search/point_in_time', { pit_id: [pit_id] });
  }
  console.log(`ok: ${Object.keys(WORK).length} accounts do their work`);
  await lists();
  const before = await everything();
  let count = 0;
  for (const [name, requests] of Object.entries(FORBIDDEN)) {
    for (const [method, path, body] of requests) {
      const { status, text } = await call(basic(name), method, path, body);
      // 405: the REST API of the plugin has no such method. A search of the plugin's own index finds nothing.
      const nothing =
        path.includes('.opendistro_security') && status === 200 && JSON.parse(text).hits?.hits.length === 0;
      assert.ok(
        [401, 403, 405].includes(status) || nothing,
        `${name}: ${method} ${path}: ${status} ${text.slice(0, 300)}`
      );
      count++;
    }
  }
  for (const name of PEOPLE) {
    // Its own password: only accounts.sh, which writes the file as well.
    const change = {
      current_password: atob(basic(name).slice(6)).split(':')[1],
      password: 'Another-Passw0rd-Of-Its-Own'
    };
    const { status, text } = await call(basic(name), 'PUT', '/_plugins/_security/api/account', change);
    assert.equal(status, 403, `${name}: ${text}`);
    if (name !== 'ingest')
      for (const index of ['argus-events-v1', 'argus-mirror-state']) await refusedInBulk(basic(name), index, name);
    if (name !== 'serve') await refusedInBulk(basic(name), 'argus-live', name);
    await refusedInBulk(basic(name), 'other', name);
  }
  assert.deepEqual(await everything(), before);
  console.log(`ok: ${count} requests beyond their work are refused, and nothing changed`);
}

/** `in:` of the search (`read` in crates/argus-serve/src/feeds.rs) and `following:`; ingest's count of the lists. */
async function lists() {
  const newest = async (filter, _source) => {
    const sort = [{ created_at: { order: 'desc' } }, { id: { order: 'asc' } }];
    const body = { query: { bool: { filter } }, size: 1, sort, track_total_hits: false, _source };
    const path = '/argus-events/_search?allow_partial_search_results=false';
    return (await ok(basic('serve'), 'POST', path, body)).hits.hits;
  };
  for (const { id, kind, tag, event } of LISTS) {
    const at = [{ terms: { pubkey: [OWNER] } }, { terms: { kind: [kind] } }, { terms: { tag } }];
    const [known] = await newest(at, false);
    assert.equal(known._id, id, 'the newest version of a list');
    assert.equal(known._source, undefined);
    const [read] = await newest(at, ['event']);
    // `seed` ran some seconds earlier, with a `NOW` of its own.
    const { created_at } = read._source.event;
    assert.deepEqual(read._source, { event: { ...event, created_at } });
  }
  const follows = createHash('sha256').update('author 0').digest('hex');
  const [follow] = await newest([{ term: { pubkey: follows } }, { term: { kind: 3 } }], ['event']);
  assert.equal(follow._source.event.pubkey, follows);
  const counted = { query: { terms: { kind: [30000, 39089] } } };
  assert.equal((await ok(basic('ingest'), 'POST', '/argus-events-v1/_count', counted)).count, LISTS.length);
  console.log('ok: ingest replaces a list by its newer version, serve reads the newest one and its members');
}

/** What must be the same after all that was refused. */
async function everything() {
  const admin = basic('admin.curlrc');
  const parts = [];
  for (const path of ['/argus-*/_settings', '/argus-*/_mapping', '/_alias', '/_cluster/settings', '/_index_template'])
    parts.push(await ok(admin, 'GET', path));
  for (const kind of ['roles', 'rolesmapping', 'internalusers'])
    parts.push(await ok(admin, 'GET', `/_plugins/_security/api/${kind}`));
  await ok(admin, 'POST', '/argus-*/_refresh');
  const found = await ok(admin, 'POST', '/argus-events-v1/_search', {
    ...all,
    size: 1000,
    sort: ['seq'],
    version: true
  });
  parts.push(found.hits.hits);
  return parts;
}

/** `was`: the password of before a change of the account in argv[4] no longer opens anything. */
async function was(authorization) {
  assert.equal((await call(authorization, 'GET', '/argus-events/_search')).status, 401);
  await ok(basic('serve'), 'GET', '/argus-events/_search');
  console.log('ok: after a new password the old one is refused');
}

/** The password in serve's file is the one OpenSearch knows. */
async function serves() {
  await ok(basic('serve'), 'GET', '/argus-events/_search');
}

if (process.argv[1].endsWith('roles.mjs')) await { seed, check, was, serves }[process.argv[2]](process.argv[3]);
