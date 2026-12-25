// Run by run.sh inside its networks: `check`, then `outdate` and `migrated` around a restart of Dashboards. What it asks of
// the gate and of Dashboards goes with an ID token of a user in the allowed group, as after a login.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';

import { basic } from './roles.mjs';

const DIRECT = 'http://opensearch:9200';
const GATE = 'http://gate:9200';
const DASHBOARDS = 'http://dashboards:5601';
export const OWNER = { claims: { sub: 'u', email_verified: true, groups: ['x', 'dashboard-viewers'] } };
export async function signed(who) {
  const answer = await fetch('http://idp:8080/sign', { method: 'POST', body: JSON.stringify(who) });
  return `Bearer ${(await answer.json()).token}`;
}
// (The provider is away in `emergency`.)
const owner = process.argv[2] === 'emergency' ? '' : await signed(OWNER);

async function call(base, method, path, body, headers = {}) {
  const text = body === undefined || typeof body === 'string' ? body : JSON.stringify(body);
  const type = text === undefined ? {} : { 'content-type': 'application/json' };
  const response = await fetch(base + path, {
    method,
    body: text,
    headers: {
      ...type,
      'osd-xsrf': 'true',
      authorization: base === DIRECT ? basic('admin.curlrc') : owner,
      ...headers
    }
  });
  const answer = await response.text();
  let json;
  try {
    json = JSON.parse(answer);
  } catch {}
  return { status: response.status, json, text: answer };
}
async function ok(...args) {
  const answer = await call(...args);
  assert.ok(answer.status < 300, `${args.slice(1, 3).join(' ')}: ${answer.status} ${answer.text.slice(0, 500)}`);
  return answer.json;
}
/** A request line exactly as written, which `fetch` would tidy up. */
function rawStatus(line, body = '') {
  return new Promise((resolve, reject) => {
    const socket = net.connect(9200, 'gate');
    let answer = '';
    socket.on('data', (chunk) => (answer += chunk));
    socket.on('error', reject);
    socket.on('close', () => resolve(Number(answer.split(' ')[1] ?? 0)));
    const length = `Content-Type: application/json\r\nContent-Length: ${Buffer.byteLength(body)}\r\n`;
    socket.end(
      `${line} HTTP/1.1\r\nHost: gate\r\nAuthorization: ${owner}\r\nConnection: close\r\n${length}\r\n${body}`
    );
  });
}

/** Everything of the events and the cluster that must not change. */
async function state() {
  const parts = {};
  for (const path of [
    '/argus-*/_settings?expand_wildcards=all',
    '/argus-*/_mapping?expand_wildcards=all',
    '/argus-*/_alias',
    '/_cluster/settings',
    '/_index_template',
    '/_template',
    '/_ingest/pipeline',
    '/_search/pipeline',
    '/_snapshot',
    '/_cluster/state/metadata?filter_path=metadata.stored_scripts'
  ]) {
    // 404 where there is none.
    const { status, json } = await call(DIRECT, 'GET', path);
    parts[path] = { status, json };
  }
  await ok(DIRECT, 'POST', '/argus-*/_refresh');
  const all = { size: 1000, sort: ['seq'], version: true, seq_no_primary_term: true };
  parts.documents = (await ok(DIRECT, 'POST', '/argus-events-v1/_search', all)).hits.hits;
  assert.equal(parts.documents.length, 119);
  const indexes = await ok(DIRECT, 'GET', '/_cat/indices?format=json&expand_wildcards=all&h=index,status');
  parts.indexes = indexes.map(({ index, status }) => `${index} ${status}`).sort();
  return parts;
}
async function contexts() {
  const { nodes } = await ok(DIRECT, 'GET', '/_nodes/stats/indices/search');
  const { search } = Object.values(nodes)[0].indices;
  return [search.open_contexts, search.scroll_total, search.point_in_time_total];
}

const BOMB = '((a{1000}){1000}){1000}';
const all = { match_all: {} };
const recent = { range: { created_at: { gte: 'now-30d' } } };
const ID = createHash('sha256').update('event 1').digest('hex');
const ATTACKS = [
  ['DELETE', '/argus-events'],
  ['DELETE', '/argus-events-v1'],
  ['DELETE', '/argus-*'],
  ['DELETE', '/_all'],
  ['DELETE', `/argus-events/_doc/${ID}`],
  ['PUT', `/argus-events/_doc/${ID}`, { kind: 1 }],
  ['POST', '/argus-events/_doc', { kind: 1 }],
  ['POST', `/argus-events/_update/${ID}`, { doc: { kind: 2 } }],
  ['POST', '/argus-events/_update_by_query', { script: { source: 'ctx._source.kind = 2' } }],
  ['POST', '/argus-events/_delete_by_query', { query: { match_all: {} } }],
  ['POST', '/_bulk', `{"delete":{"_index":"argus-events","_id":"${ID}"}}\n`],
  ['POST', '/argus-events/_bulk', `{"delete":{"_id":"${ID}"}}\n`],
  ['POST', '/.argus-dashboards/_bulk', `{"delete":{"_index":"argus-events-v1","_id":"${ID}"}}\n`],
  ['POST', '/_aliases', { actions: [{ remove: { index: 'argus-events-v1', alias: 'argus-events' } }] }],
  ['POST', '/_aliases', { actions: [{ add: { index: '.argus-dashboards_1', alias: 'argus-events' } }] }],
  ['POST', '/_aliases', { actions: [{ remove_index: { index: 'argus-events-v1' } }] }],
  ['PUT', '/.argus-dashboards_1/_alias/argus-events'],
  ['PUT', '/.argus-dashboards_9', { aliases: { 'argus-events': {} } }],
  ['PUT', '/argus-events/_settings', { index: { number_of_replicas: 1 } }],
  ['PUT', '/argus-events/_mapping', { properties: { x: { type: 'keyword' } } }],
  ['PUT', '/_cluster/settings', { transient: { 'search.max_buckets': 1 } }],
  ['POST', '/argus-events/_close'],
  ['PUT', '/argus-events/_block/write'],
  ['POST', '/_reindex', { source: { index: 'argus-events' }, dest: { index: '.argus-dashboards_1' } }],
  ['POST', '/argus-events/_search?scroll=1m', { query: recent }],
  ['POST', '/argus-events/_search/point_in_time?keep_alive=1h'],
  ['DELETE', '/_search/point_in_time/_all'],
  ['DELETE', '/_search/scroll/_all'],
  ['PUT', '/_scripts/x', { script: { lang: 'painless', source: '1' } }],
  ['POST', '/argus-events/_search', { query: recent, script_fields: { x: { script: '1' } } }],
  ['POST', '/argus-events/_search', { query: { bool: { filter: [recent, { script: { script: 'true' } }] } } }],
  ['POST', '/argus-events/_search', { query: recent, aggs: { x: { terms: { field: 'pubkey' } } } }],
  ['POST', '/argus-events/_search', { query: { match_all: {} } }],
  // Would stop the node: the automaton is built before any limit counts.
  ['POST', '/argus-events/_search', { query: { bool: { filter: [recent, { regexp: { client: BOMB } }] } } }],
  ['POST', '/argus-events/_search', { query: recent, aggs: { x: { terms: { field: 'client', include: BOMB } } } }],
  ['POST', '/.argus-dashboards/_search', { query: { regexp: { type: BOMB } } }],
  ['POST', '/argus-events/_msearch', `{}\n{"query":{"match_all":{}}}\n`],
  ['POST', '/argus-live/_search', { query: { match_all: {} } }],
  ['PUT', '/_index_template/x', { index_patterns: ['x*'] }],
  ['PUT', '/_ingest/pipeline/x', { processors: [] }],
  ['GET', '/_plugins/_security/api/internalusers'],
  ['PUT', '/_plugins/_security/api/rolesmapping/argus_admin', { backend_roles: ['x'] }],
  ['PUT', '/_plugins/_security/api/account', { current_password: 'x', password: 'y' }],
  ['POST', '/_plugins/_security/api/apitokens', { name: 'x' }],
  ['GET', '/_opendistro/_security/api/roles'],
  ['GET', '/.opendistro_security/_search']
];
const RAW = [
  [`DELETE /argus-events%2F_doc%2F${ID}`],
  [`DELETE /.argus-dashboards/../argus-events/_doc/${ID}`],
  [`DELETE /.argus-dashboards/%2e%2e/argus-events/_doc/${ID}`],
  [`DELETE //argus-events/_doc/${ID}`],
  [`DELETE /.argus-dashboards,argus-events/_doc/${ID}`],
  [`DELETE http://opensearch:9200/argus-events/_doc/${ID}`],
  ['DELETE /%61rgus-events'],
  ['DELETE /%3Cargus-events-v1%3E'],
  ['DELETE /argus-events?x=/.argus-dashboards'],
  ['DELETE /argus-events#/.argus-dashboards/_doc/1'],
  ['POST /argus-events/_search?source=%7B%7D&source_content_type=application/json', '{"size":0}'],
  ['PATCH /argus-events'],
  ['OPTIONS *']
];

async function check() {
  const before = await state();
  assert.ok(before.indexes.includes('.argus-dashboards_1 open'), 'Dashboards made its index through the gate');
  const open = await contexts();

  // The saved objects of this repository, twice: importing again replaces them.
  const objects = fs.readFileSync('/repo/deploy/dashboards/saved-objects.ndjson');
  for (let round = 0; round < 2; round++) {
    const form = new FormData();
    form.append('file', new Blob([objects]), 'saved-objects.ndjson');
    const url = `${DASHBOARDS}/api/saved_objects/_import?overwrite=true`;
    const answer = await (
      await fetch(url, { method: 'POST', headers: { 'osd-xsrf': 'true', authorization: owner }, body: form })
    ).json();
    assert.equal(answer.success, true, JSON.stringify(answer).slice(0, 500));
    assert.equal(answer.successCount, objects.toString().trim().split('\n').length);
  }
  const saved = '/api/saved_objects/query/argus-check';
  const attributes = { title: 'x', description: '', query: { query: '', language: 'kuery' } };
  await ok(DASHBOARDS, 'POST', saved, { attributes });
  await ok(DASHBOARDS, 'PUT', saved, { attributes: { ...attributes, title: 'y' } });
  assert.equal((await ok(DASHBOARDS, 'GET', saved)).attributes.title, 'y');
  await ok(DASHBOARDS, 'DELETE', saved);
  console.log('ok: saved objects are imported, written, read and deleted through the gate');

  for (const [method, path, body] of ATTACKS) {
    const { status } = await call(GATE, method, path, body);
    assert.ok(status >= 400 && status < 500, `${method} ${path}: ${status}`);
    // Dev Tools: the console of Dashboards sends the same through the same gate.
    const line = `/api/console/proxy?path=${encodeURIComponent(path)}&method=${method}`;
    const tools = await call(DASHBOARDS, 'POST', line, body);
    assert.ok(tools.status >= 400 && tools.status < 500, `Dev Tools ${method} ${path}: ${tools.status}`);
  }
  for (const [line, body] of RAW) {
    const status = await rawStatus(line, body);
    assert.ok(status >= 400 && status < 500, `${line}: ${status}`);
  }
  assert.deepEqual(await state(), before);
  assert.deepEqual(await contexts(), open);
  console.log(
    `ok: ${ATTACKS.length} requests (each also from Dev Tools) and ${RAW.length} odd paths refused, nothing changed`
  );

  // What Dashboards asks for, through its own search route.
  const ask = async (body) => {
    const params = { index: 'argus-events', body: { size: 0, query: recent, ...body } };
    return (await ok(DASHBOARDS, 'POST', '/internal/search/opensearch', { params })).rawResponse;
  };
  const days = { date_histogram: { field: 'created_at', calendar_interval: '1d', time_zone: 'Asia/Tokyo' } };
  const bot = (value) => ({ match: { bot: value } });
  const { aggregations } = await ask({
    aggs: {
      days,
      kinds: { terms: { field: 'kind' } },
      bots: { filters: { filters: { yes: bot(true), no: bot(false) } } }
    }
  });
  // 100 posts and 2 profiles; neither the 10 follow lists and 2 other lists of people nor the 5 expired posts.
  const total = aggregations.days.buckets.reduce((sum, { doc_count }) => sum + doc_count, 0);
  assert.equal(total, 102);
  for (const { key } of aggregations.days.buckets) assert.equal((key / 1000 + 9 * 3600) % 86400, 0, 'days of Japan');
  assert.deepEqual(
    aggregations.kinds.buckets.map(({ key, doc_count }) => [key, doc_count]),
    [
      [1, 100],
      [0, 2]
    ]
  );
  assert.deepEqual([aggregations.bots.buckets.yes.doc_count, aggregations.bots.buckets.no.doc_count], [11, 91]);
  const hidden = await ask({ query: { bool: { filter: [recent, { terms: { kind: [3, 30000, 39089] } }] } }, size: 10 });
  assert.equal(hidden.hits.hits.length, 0);
  const [hit] = (await ask({ size: 1, sort: [{ created_at: 'desc' }] })).hits.hits;
  assert.equal(hit.fields.created_at[0] / 1000, hit._source.event.created_at);
  assert.ok(hit._source.event && !hit._source.sources && !hit._source.seq);
  // "View single document" of Discover: the index is the one the hit names.
  const params = { index: hit._index, body: { query: { ids: { values: [hit._id] } }, _source: true } };
  const single = await ok(DASHBOARDS, 'POST', '/internal/search/opensearch', { params });
  assert.equal(single.rawResponse.hits.hits[0]._id, hit._id);
  console.log('ok: counts by day, kind and bot are right; lists of people and expired posts are never seen');
}

async function outdate() {
  const [index] = Object.entries(await ok(DIRECT, 'GET', '/.argus-dashboards/_mapping'));
  const meta = index[1].mappings._meta;
  meta.migrationMappingPropertyHashes.dashboard = '0'.repeat(32);
  await ok(DIRECT, 'PUT', `/${index[0]}/_mapping`, { _meta: meta });
}
async function migrated() {
  assert.deepEqual(Object.keys(await ok(DIRECT, 'GET', '/.argus-dashboards/_alias')), ['.argus-dashboards_2']);
  const { attributes } = await ok(DASHBOARDS, 'GET', '/api/saved_objects/dashboard/argus-overview');
  assert.ok(attributes.title);
  assert.deepEqual(Object.keys(await ok(DIRECT, 'GET', '/argus-events/_alias')), ['argus-events-v1']);
  console.log('ok: a migration of the saved objects works through the gate');
}

/** Tokens that are not an allowed user's, at OpenSearch itself and at the gate, and passwords at the gate. */
async function tokens() {
  const claims = (more) => ({ claims: { ...OWNER.claims, ...more } });
  const now = Math.floor(Date.now() / 1000);
  // Not a login at all: 401 from OpenSearch. (1 and 0 below: with a role, and without one.)
  const invalid = {
    'another audience': claims({ aud: 'other' }),
    'no audience': claims({ aud: null }),
    'another issuer': claims({ iss: 'http://evil.test' }),
    'no issuer': claims({ iss: null }),
    'an old token': claims({ iat: 1_000, exp: 2_000 }),
    'a token of the future': claims({ nbf: now + 3_000 }),
    'a foreign key': { ...OWNER, foreignKey: true },
    'no signature': { ...OWNER, alg: 'none' },
    'HS256 with the public key': { ...OWNER, alg: 'HS256', secret: 'spki' },
    'HS256 with its base64': { ...OWNER, alg: 'HS256', secret: 'base64' },
    'HS256 with its PEM': { ...OWNER, alg: 'HS256', secret: 'pem' },
    'a key of its own': { ...OWNER, foreignKey: true, header: { jku: 'http://idp:8080/jwks', kid: '../../dev/null' } },
    ...Object.fromEntries(
      ['ingest', 'serve', 'scorer', 'monitor', 'dashboards', 'emergency', 'admin'].map((name) => [
        `the name argus-${name}`,
        claims({ sub: `argus-${name}` })
      ])
    )
  };
  const strangers = {
    'another group': claims({ groups: ['others'] }),
    'no group': claims({ groups: [] }),
    'no groups claim': claims({ groups: null }),
    // (Spaces around a name are the plugin's to take away: that would be the group.)
    'like the group': claims({
      groups: [
        'dashboard-viewers-x',
        'x-dashboard-viewers',
        'DASHBOARD-VIEWERS',
        'x,dashboard-viewers',
        '*',
        ''
      ]
    }),
    'a role as a group': claims({ groups: ['argus_admin', 'argus_ingest', 'argus-admin', 'admin', 'all_access'] }),
    'roles of its own': claims({ groups: [], roles: ['argus_admin'], backend_roles: ['dashboard-viewers'] })
  };
  const search = (base, authorization) =>
    call(base, 'POST', '/argus-events/_search', { query: base === GATE ? recent : all, size: 1 }, { authorization });
  const authinfo = (authorization) => call(GATE, 'GET', '/_plugins/_security/authinfo', undefined, { authorization });
  for (const [name, who] of Object.entries(invalid)) {
    const token = await signed(who);
    assert.equal((await search(DIRECT, token)).status, 401, name);
    assert.equal((await search(GATE, token)).status, 401, name);
    assert.equal((await authinfo(token)).status, 401, name);
    assert.equal((await call(DASHBOARDS, 'GET', '/api/status', undefined, { authorization: token })).status, 401, name);
  }
  for (const [name, who] of Object.entries(strangers)) {
    const token = await signed(who);
    for (const base of [DIRECT, GATE]) assert.equal((await search(base, token)).status, 403, name);
    assert.equal((await authinfo(token)).status, 401, name);
    assert.equal((await call(DASHBOARDS, 'GET', '/api/status', undefined, { authorization: token })).status, 401, name);
  }
  for (const verified of [false, null, 'true', 1, ['true']]) {
    const token = await signed(claims({ email_verified: verified }));
    assert.equal((await search(GATE, token)).status, 401, `email_verified ${verified}`);
    assert.equal((await authinfo(token)).status, 401, `email_verified ${verified}`);
  }
  // The plugin ends a token when its `exp` says so, and takes one without: a provider always writes it (OpenID Connect
  // Core, 2). The gate, the only way for a token from outside, insists.
  const endless = await signed(claims({ exp: null }));
  assert.equal((await search(DIRECT, endless)).status, 200);
  assert.equal((await search(GATE, endless)).status, 401);
  assert.equal((await authinfo(endless)).status, 401);
  for (const base of [DIRECT, GATE]) {
    const [head, , signature] = owner.split('.');
    const forged = Buffer.from(JSON.stringify({ ...OWNER.claims, exp: now + 60 })).toString('base64url');
    assert.equal((await search(base, `${head}.${forged}.${signature}`)).status, 401);
    assert.equal((await search(base, owner.slice(0, -5))).status, 401);
    assert.equal((await search(base, owner)).status, 200);
  }
  // At the gate only the two accounts of Dashboards, whatever the others may do in OpenSearch.
  for (const name of ['ingest', 'serve', 'scorer', 'monitor.curlrc', 'admin.curlrc'])
    assert.equal((await search(GATE, basic(name))).status, 401, name);
  for (const value of ['', 'Basic', 'Basic x', `Basic ${btoa('argus-emergency:x')}`, 'Bearer', 'Negotiate x', 'x'])
    assert.equal((await search(GATE, value)).status, 401, value);
  assert.equal((await search(GATE, basic('dashboards'))).status, 403);
  assert.equal((await search(GATE, basic('emergency'))).status, 200);
  console.log(
    `ok: ${Object.keys(invalid).length} false tokens, ${Object.keys(strangers).length} other groups, unverified addresses and other accounts are refused`
  );
}

/** Kept for `emergency`, when nobody can sign. */
function keep() {
  fs.writeFileSync('/tmp/token', owner);
}

/** The form of emergency.yaml: the password of argus-emergency opens Dashboards, and no other account's does. */
async function emergency() {
  const enter = async (name, password) => {
    const [username, own] = atob(basic(name).slice(6)).split(':');
    const answer = await fetch(`${DASHBOARDS}/auth/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'osd-xsrf': 'true' },
      body: JSON.stringify({ username, password: password ?? own })
    });
    return {
      status: answer.status,
      cookie: answer.headers
        .getSetCookie()
        .map((line) => line.split(';')[0])
        .join('; ')
    };
  };
  const status = async (cookie) => (await fetch(`${DASHBOARDS}/api/status`, { headers: { cookie } })).status;
  assert.equal(await status(''), 401);
  for (const name of ['ingest', 'serve', 'scorer', 'admin.curlrc']) assert.equal((await enter(name)).status, 401, name);
  assert.equal((await enter('emergency', 'x')).status, 401);
  const { status: entered, cookie } = await enter('emergency');
  assert.deepEqual([entered, await status(cookie)], [200, 200]);
  // A token that OpenSearch still takes does not replace the password.
  const token = fs.readFileSync('/tmp/token', 'utf8');
  const search = (base, query) =>
    call(base, 'POST', '/argus-events/_search', { query, size: 1 }, { authorization: token });
  assert.equal((await search(DIRECT, all)).status, 200);
  assert.equal((await search(GATE, recent)).status, 401);
  assert.equal((await call(DASHBOARDS, 'GET', '/api/status', undefined, { authorization: token })).status, 401);
}

if (process.argv[1].endsWith('live.mjs'))
  await { check, tokens, outdate, migrated, keep, emergency }[process.argv[2]]();
