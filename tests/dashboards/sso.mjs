// Run by run.sh beside the reverse proxy: `check` and `marked`, then the others after changes there.
// Without a session of an allowed user every page leads to the login and every request of a page gets 401.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import https from 'node:https';
import net from 'node:net';

import { basic } from './roles.mjs';

const HOST = 'dash.test';
const { PROXY_IP } = process.env;
const GROUP = 'dashboard-viewers';
const COOKIE = '__Host-argus-dashboards';
const KEPT = '/tmp/session';
const OWNER = { claims: { email: 'owner@mail.test', email_verified: true, groups: ['x', GROUP] } };

/** One request as it is written, through the reverse proxy; redirects are not followed. */
function send(path, { method = 'GET', headers = {}, body } = {}) {
  const options = {
    host: PROXY_IP,
    port: 443,
    path,
    method,
    servername: HOST,
    rejectUnauthorized: false,
    agent: false
  };
  return new Promise((resolve, reject) => {
    const request = https.request({ ...options, headers: { host: HOST, ...headers } }, (response) => {
      let text = '';
      response.on('data', (chunk) => (text += chunk));
      response.on('end', () => resolve({ status: response.statusCode, headers: response.headers, text }));
    });
    request.on('upgrade', (response, socket) => {
      socket.destroy();
      resolve({ status: 101, headers: response.headers, text: '' });
    });
    request.setTimeout(20_000, () => request.destroy(new Error(`${path}: no answer`)));
    request.on('error', reject);
    request.end(body);
  });
}
const cookiesOf = (answer) => (answer.headers['set-cookie'] ?? []).filter((line) => !/^[^=]+=;/.test(line));
const cookieLine = (lines) => lines.map((line) => line.split(';')[0]).join('; ');
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** A request of the login. Its rate limit is waited out, not switched off. */
async function patient(path, options) {
  for (;;) {
    const answer = await send(path, options);
    if (answer.status !== 429) return answer;
    await pause(1_500);
  }
}
const start = (nextUrl = '/', headers = {}) =>
  patient(`/auth/openid/login?nextUrl=${encodeURIComponent(nextUrl)}`, { headers });
/** The login page, the provider and back. */
async function login(who, { nextUrl, headers, change = (callback) => callback, cookies } = {}) {
  await fetch('http://idp:8080/who', { method: 'PUT', body: JSON.stringify(who) });
  const first = await start(nextUrl, headers);
  assert.equal(first.status, 302, first.text);
  const asked = new URL(first.headers.location);
  // Written down, so that a Dashboards that learns PKCE or a nonce is noticed (docs/operations.md §10.2).
  assert.deepEqual([...asked.searchParams.keys()].sort(), [
    'client_id',
    'redirect_uri',
    'response_type',
    'scope',
    'state'
  ]);
  assert.equal(asked.searchParams.get('redirect_uri'), `https://${HOST}/auth/openid/login`);
  const back = await fetch(asked, { redirect: 'manual' });
  const callback = change(new URL(back.headers.get('location')));
  assert.equal(callback.origin, `https://${HOST}`);
  const last = await patient(callback.pathname + callback.search, {
    headers: { cookie: cookies ?? cookieLine(cookiesOf(first)) }
  });
  return { ...last, first, session: cookiesOf(last) };
}

const PATHS = [
  '/',
  '/app/dashboards',
  '/app/dev_tools',
  '/api/status',
  '/api/saved_objects/_find?type=dashboard',
  '/api/saved_objects/_export',
  '/api/console/api_server',
  '/api/dynamic_config',
  '/internal/search/opensearch',
  '/status',
  '/node_modules/x',
  '/logout',
  '/login',
  '/api/v1/auth/authinfo',
  '/api/v1/auth/dashboardsinfo',
  '/api/v1/configuration/account',
  '/api/v1/configuration/roles',
  '/api/v1/restapiinfo',
  // Beside and around the paths that answer without a session.
  '/app/login/../dashboards',
  '/app/login%2f..%2fdashboards',
  '/app/login;/api/status',
  '/api/authtype/../status',
  '/api/reporting/stats/../../status',
  '/auth/../api/status',
  '/auth/%2e%2e/api/status',
  '/auth/openid/../../api/status',
  '/auth/openid/login/api/status',
  '/bundles/../api/status',
  '/bundles/api/status',
  '/ui/../api/status',
  '/ui/%2e%2e/api/status',
  '//api/status',
  '/./api/status',
  '/%2fapi/status',
  '/API/status',
  '/api//status'
];
/** What anybody may see: the program itself, and that there is a login. Nothing of the events or the saved objects. */
const OPEN = ['/app/login', '/api/authtype', '/bootstrap.js', '/translations/en.json', '/ui/favicons/favicon.ico'];
const FORGED = {
  'x-forwarded-user': 'owner',
  'x-forwarded-email': 'owner@mail.test',
  'x-forwarded-groups': GROUP,
  'x-forwarded-preferred-username': 'owner',
  'x-forwarded-access-token': 'x',
  'x-auth-request-user': 'owner',
  'x-auth-request-email': 'owner@mail.test',
  'x-auth-request-groups': GROUP,
  'x-forwarded-for': '127.0.0.1',
  'x-real-ip': '127.0.0.1',
  'x-forwarded-host': 'dashboards:5601',
  'x-forwarded-uri': '/ping',
  'x-original-url': '/ping',
  'x-rewrite-url': '/ping',
  'x-forwarded-method': 'OPTIONS',
  'x-http-method-override': 'OPTIONS',
  'osd-xsrf': 'true',
  securitytenant: 'global'
};
const UPGRADE = {
  connection: 'Upgrade',
  upgrade: 'websocket',
  'sec-websocket-version': '13',
  'sec-websocket-key': 'dGhlIHNhbXBsZSBub25jZQ=='
};

const inside = async (headers) => (await send('/api/status', { headers })).status === 200;
/** Nothing of Dashboards is seen with these headers, on any path, by any method. */
async function outside(what, headers, { paths = PATHS } = {}) {
  const asked = [
    ...paths.map((path) => [path, {}]),
    ...['POST', 'PUT', 'DELETE', 'OPTIONS', 'HEAD', 'PATCH'].map((method) => ['/api/status', { method }]),
    ['/api/console/proxy?path=_search&method=GET', { method: 'POST', headers: { 'osd-xsrf': 'true' }, body: '{}' }],
    ['/', { headers: UPGRADE }],
    ['/api/status', { headers: { ...UPGRADE, origin: `https://${HOST}` } }]
  ];
  for (const [path, request] of asked) {
    const answer = await patient(path, { ...request, headers: { ...headers, ...request.headers } });
    const line = `${what}: ${request.method ?? 'GET'} ${path}: ${answer.status} ${answer.headers.location ?? ''}`;
    if ([301, 302, 307, 308].includes(answer.status)) {
      const to = new URL(answer.headers.location, `https://${HOST}`);
      assert.ok(to.origin === `https://${HOST}` && !to.pathname.startsWith('//'), line);
    } else assert.ok([400, 401, 403, 404, 405].includes(answer.status), line);
    // Not a login page, which the pages could not read. (Traefik answers a path that is not clean with a redirect.)
    if (/^\/(api|internal)\/[a-z_/]+(\?|$)/.test(path) && !path.includes('//') && !request.method)
      assert.equal(answer.status, 401, line);
    assert.ok(answer.text.length < 400, `${line}: ${answer.text.slice(0, 300)}`);
  }
}

/** Until the reverse proxy knows Dashboards: before that, a 404 of its own would look like a refusal. */
async function ready() {
  for (let i = 0; i < 60; i++) {
    const answer = await send('/api/authtype').catch(() => undefined);
    if (answer?.status === 200) return;
    await pause(500);
  }
  assert.fail('the reverse proxy does not find Dashboards');
}

async function check() {
  await ready();
  await outside('no session', {});
  await outside('forged headers', FORGED);
  // A password or a token of its own is taken away on the way: Dashboards would open a session with it.
  const token = await (await fetch('http://idp:8080/sign', { method: 'POST', body: JSON.stringify(OWNER) })).json();
  for (const value of [basic('emergency'), basic('admin.curlrc'), basic('dashboards'), `Bearer ${token.token}`]) {
    const answer = await send('/api/status', { headers: { authorization: value, AUTHORIZATION: value } });
    assert.ok(answer.status === 401 && cookiesOf(answer).length === 0, `authorization: ${answer.status}`);
    await outside('authorization', { authorization: value }, { paths: ['/', '/api/status'] });
  }
  for (const path of OPEN) {
    const answer = await send(path);
    assert.equal(answer.status, 200, path);
    assert.doesNotMatch(answer.text, /argus-events|argus-overview|10\.88\.|idp|opensearch:9200/, path);
  }
  console.log('ok: no path, method, upgrade, header or password gets past the login without a session');

  const owner = await login(OWNER);
  assert.deepEqual([owner.status, owner.headers.location, owner.session.length], [302, '/', 2], owner.text);
  const { client, asked } = await (await fetch('http://idp:8080/redeemed')).json();
  assert.ok(client && asked, 'the secret of the client is sent to the provider');
  for (const line of [...owner.session, ...cookiesOf(owner.first)]) {
    assert.match(line, /^__Host-[^;]+; .*Secure; HttpOnly; SameSite=Lax; Path=\/$/);
    assert.doesNotMatch(line, /Domain=/i);
  }
  const cookie = cookieLine(owner.session);
  fs.writeFileSync(KEPT, cookie);
  const page = await send('/app/dashboards', { headers: { cookie } });
  assert.equal(page.status, 200);
  // What every page asks first: without an answer it shows an error and nothing else.
  const own = JSON.parse((await send('/api/v1/configuration/account', { headers: { cookie } })).text).data;
  assert.deepEqual(own.roles, ['argus_dashboards_user']);
  const api = JSON.parse((await send('/api/v1/restapiinfo', { headers: { cookie } })).text);
  assert.equal(api.has_api_access, false);
  assert.equal((await send('/api/v1/auth/dashboardsinfo', { headers: { cookie } })).status, 200);
  const wanted = {
    'strict-transport-security': 'max-age=31536000',
    'x-content-type-options': 'nosniff',
    'referrer-policy': 'no-referrer',
    'x-robots-tag': 'noindex, nofollow',
    'x-frame-options': 'SAMEORIGIN'
  };
  for (const [name, value] of Object.entries(wanted)) assert.equal(page.headers[name], value, name);
  assert.match(page.headers['content-security-policy'], /script-src/);
  // The user's own token is what searches.
  const { user_name, roles } = JSON.parse((await send('/api/v1/auth/authinfo', { headers: { cookie } })).text);
  assert.deepEqual([user_name, roles], ['u', ['argus_dashboards_user']]);
  // Dashboards' own check of writes stays on behind the login.
  const write = (headers) =>
    send('/api/console/proxy?path=argus-events&method=DELETE', { method: 'POST', headers: { cookie, ...headers } });
  assert.match((await write({})).text, /osd-xsrf/);
  assert.match((await write({ 'osd-xsrf': 'true' })).text, /gate_refused/);
  console.log('ok: the owner gets in, with host-only cookies, the headers and one role; osd-xsrf is still asked for');

  const claims = (more) => ({ claims: { ...OWNER.claims, ...more } });
  const others = {
    'another group': claims({ groups: ['others'] }),
    'no group': claims({ groups: [] }),
    'no groups claim': claims({ groups: null }),
    'like the group': claims({ groups: [`${GROUP}-x`, `x-${GROUP}`, GROUP.toUpperCase(), `${GROUP},x`, '*', ''] }),
    'an unverified address': claims({ email_verified: false }),
    'no word on the address': claims({ email_verified: null }),
    'another audience': claims({ aud: 'other' }),
    'another issuer': claims({ iss: 'http://evil.test' }),
    'an old token': claims({ iat: 1_000, exp: 2_000 }),
    'the name of an account': claims({ sub: 'argus-admin' }),
    'a foreign key': { ...OWNER, foreignKey: true },
    'the public key as a password': { ...OWNER, alg: 'HS256' },
    'no signature': { ...OWNER, alg: 'none' }
  };
  for (const [name, who] of Object.entries(others)) {
    const answer = await login(who);
    // The end, not another turn to the provider.
    assert.ok(answer.status === 401 && answer.session.length === 0, `${name}: ${answer.status}`);
    // What is left is the cookie of the start, which is no session.
    await outside(name, { cookie: cookieLine(cookiesOf(answer.first)) }, { paths: ['/', '/api/status'] });
  }
  // A login that someone else began, and one that comes back changed: from the start again, without a session.
  const mine = cookieLine(cookiesOf(await start()));
  const crossed = { 'no cookie of the start': { cookies: 'a=b' }, 'the cookie of another start': { cookies: mine } };
  crossed['a changed state'] = {
    change: (url) => (url.searchParams.set('state', `x${url.searchParams.get('state')}`), url)
  };
  crossed['no state'] = { change: (url) => (url.searchParams.delete('state'), url) };
  crossed['a false code'] = { change: (url) => (url.searchParams.set('code', 'code-false'), url) };
  for (const [name, options] of Object.entries(crossed)) {
    const answer = await login(OWNER, options);
    assert.deepEqual([answer.status, answer.headers.location], [302, '/auth/openid/login'], name);
    assert.equal(answer.session.length, 0, name);
  }
  console.log('ok: other accounts, false tokens and logins begun elsewhere are refused');

  const jar = Object.fromEntries(
    cookie.split('; ').map((part) => [part.slice(0, part.indexOf('=')), part.slice(part.indexOf('=') + 1)])
  );
  const names = Object.keys(jar);
  assert.deepEqual(names.sort(), [COOKIE, `${COOKIE}-token1`]);
  const line = (more) =>
    Object.entries({ ...jar, ...more })
      .filter(([, value]) => value !== undefined)
      .map(([name, value]) => `${name}=${value}`)
      .join('; ');
  const flip = (text, at) => `${text.slice(0, at)}${text[at] === 'A' ? 'B' : 'A'}${text.slice(at + 1)}`;
  const changed = names.flatMap((name) => [
    ...[0.1, 0.3, 0.5, 0.7, 0.9].map((part) => line({ [name]: flip(jar[name], Math.floor(jar[name].length * part)) })),
    line({ [name]: undefined }),
    line({ [name]: '' }),
    line({ [name]: 'x' })
  ]);
  changed.push(line({ [COOKIE]: jar[`${COOKIE}-token1`] }), line({ [`${COOKIE}-token1`]: jar[COOKIE] }));
  for (const cookie of changed) await outside('a changed cookie', { cookie }, { paths: ['/', '/api/status'] });
  assert.ok(await inside({ cookie }), 'the real one still works');
  console.log('ok: a changed cookie is no session');

  const evil = ['https://evil.test/', '//evil.test', '/\\evil.test', '/\t/evil.test', '/%09/evil.test', 'evil.test'];
  evil.push(
    `https://${HOST}@evil.test/`,
    `https://${HOST}.evil.test/`,
    '/..//evil.test',
    '///evil.test',
    'javascript:alert(1)'
  );
  const home = (location) => new URL(location, `https://${HOST}/`).origin === `https://${HOST}`;
  for (const nextUrl of evil) {
    const first = await start(nextUrl);
    if (first.status === 400) continue;
    const answer = await login(OWNER, { nextUrl });
    assert.ok(answer.status === 302 && home(answer.headers.location), `${nextUrl}: ${answer.headers.location}`);
  }
  assert.equal((await login(OWNER, { nextUrl: '/app/dashboards' })).headers.location, '/app/dashboards');
  // The address that the provider sends the browser back to is never the one of a header.
  const lured = await start('/', {
    'x-forwarded-host': 'evil.test',
    'x-forwarded-proto': 'http',
    forwarded: 'host=evil.test'
  });
  assert.equal(new URL(lured.headers.location).searchParams.get('redirect_uri'), `https://${HOST}/auth/openid/login`);
  const out = await patient('/auth/openid/logout', { headers: { cookie } });
  assert.equal(out.status, 302);
  const end = new URL(out.headers.location);
  assert.deepEqual(
    [end.origin + end.pathname, end.searchParams.get('post_logout_redirect_uri')],
    ['http://idp:8080/end-session', `https://${HOST}`]
  );
  for (const name of names) assert.match(out.headers['set-cookie'].join('\n'), new RegExp(`^${name}=;`, 'm'));
  console.log(
    'ok: no way back leads to another site; signing out takes the cookies away and ends the session at the provider'
  );

  for (const [host, port] of [
    ['gate', 9200],
    ['opensearch', 9200]
  ]) {
    await assert.rejects(
      new Promise((resolve, reject) => {
        const socket = net.connect({ host, port, timeout: 3_000 }, resolve);
        socket.on('error', reject).on('timeout', () => socket.destroy(new Error('no answer')));
      }),
      `${host} is reached from the network of the reverse proxy`
    );
  }
  console.log('ok: from the network of the reverse proxy there is Dashboards and nothing else');
}

/** The provider is away, Dashboards runs: a session goes on, a new one does not begin. */
async function providerDown() {
  await assert.rejects(fetch('http://idp:8080/jwks', { signal: AbortSignal.timeout(3_000) }));
  await outside('provider down', {}, { paths: ['/', '/api/status'] });
  assert.ok(await inside({ cookie: fs.readFileSync(KEPT, 'utf8') }));
  console.log('ok: without the provider nobody new gets in, and a session goes on to its end');
}

/** The provider signs with a new key: refused until OpenSearch has it, and then the old one is. */
async function newKey() {
  assert.equal((await login(OWNER)).status, 401);
  assert.ok(await inside({ cookie: fs.readFileSync(KEPT, 'utf8') }));
  console.log('ok: a new key of the provider opens nothing before OpenSearch has it');
}
async function newKeyApplied() {
  const { status, session } = await login(OWNER);
  assert.equal(status, 302);
  assert.ok(!(await inside({ cookie: fs.readFileSync(KEPT, 'utf8') })), 'a token of the old key');
  fs.writeFileSync(KEPT, cookieLine(session));
  console.log('ok: with the new key the login works, and tokens of the old one are refused');
}

/** OpenSearch knows no provider: neither a new login nor a token of before. */
async function noLogin() {
  assert.equal((await login(OWNER)).status, 401);
  assert.ok(!(await inside({ cookie: fs.readFileSync(KEPT, 'utf8') })));
}

/** After emergency.yaml: the login of the provider, and no form. */
async function restored() {
  await ready();
  const { status, session } = await login(OWNER);
  assert.equal(status, 302);
  assert.ok(await inside({ cookie: cookieLine(session) }));
  assert.ok((await send('/auth/login', { method: 'POST', headers: { 'osd-xsrf': 'true' } })).status >= 400);
}

/** The cookie of before, locked with another password than Dashboards has now. */
async function rotated() {
  await ready();
  await outside('a cookie of another key', { cookie: fs.readFileSync(KEPT, 'utf8') }, { paths: ['/', '/api/status'] });
  fs.writeFileSync(KEPT, cookieLine((await login(OWNER)).session));
  console.log('ok: a session locked with another key is refused');
}

/** Requests with a word that no log may hold (run.sh looks for it), with a session and without. */
async function marked() {
  const word = 'marker';
  const cookie = fs.readFileSync(KEPT, 'utf8');
  const json = { 'content-type': 'application/json', 'osd-xsrf': 'true' };
  const range = { range: { created_at: { gte: 'now-1d' } } };
  const event = (query) => ({
    params: { index: 'argus-events', body: { query: { bool: { filter: [range, query] } } } }
  });
  const bodies = [
    ['/internal/search/opensearch', event({ query_string: { query: `${word}:a` } })],
    ['/internal/search/opensearch', event({ term: { client: { value: word, [word]: 1 } } })],
    ['/internal/search/opensearch', event({ [word]: {} })],
    ['/internal/search/opensearch', { params: { index: word, body: {} } }],
    [`/api/console/proxy?path=${word}/_search?${word}=1&method=POST`, { [word]: word }],
    [`/api/console/proxy?path=argus-events/_search?${word}=1&method=POST`, { query: range }],
    [`/api/console/proxy?path=.argus-dashboards/_doc/${word}/${word}&method=GET`, {}],
    [`/api/saved_objects/${word}/${word}`, { [word]: word }],
    [`/${word}`, { [word]: word }]
  ];
  for (const headers of [{ cookie }, {}]) {
    for (const [path, body] of bodies) {
      const answer = await send(path, { method: 'POST', headers: { ...json, ...headers }, body: JSON.stringify(body) });
      assert.ok(answer.status >= 400, `${path}: ${answer.status}`);
    }
    for (const path of [
      `/${word}?${word}=${word}`,
      `/app/${word}`,
      `/api/saved_objects/_find?type=${word}&search=${word}`
    ]) {
      await send(path, { headers: { ...headers, 'user-agent': word, referer: `https://${word}/` } });
    }
  }
  for (const query of [
    `code=${word}&state=${word}`,
    `error=${word}&error_description=${word}`,
    `code=${word}&state=a:${word}`
  ]) {
    await send(`/auth/openid/login?${query}`);
  }
}

/** The session ends with the ID token, whatever the browser does. */
async function expired() {
  await ready();
  const now = Math.floor(Date.now() / 1000);
  const { session } = await login({ claims: { ...OWNER.claims, exp: now + 8 } });
  const cookie = cookieLine(session);
  assert.ok(await inside({ cookie }));
  await pause(5_000);
  await send('/api/status', { headers: { cookie } });
  // The 30 s that the clock of OpenSearch may be off do not make it longer: Dashboards looks as well.
  await pause(4_500);
  await outside('an expired session', { cookie }, { paths: ['/', '/app/dashboards', '/api/status'] });
  console.log('ok: a session ends with its ID token');
}

/** With Dashboards gone or not started, the reverse proxy has nothing to answer with. */
async function refused() {
  for (const path of ['/', '/api/status', '/auth/openid/login', '/app/login']) {
    const answer = await patient(path, { headers: { cookie: fs.readFileSync(KEPT, 'utf8') } });
    assert.ok(answer.status >= 400, `${path}: ${answer.status}`);
  }
}

const parts = { check, marked, 'provider-down': providerDown, refused, rotated, expired };
await { ...parts, 'new-key': newKey, 'no-login': noLogin, restored, 'new-key-applied': newKeyApplied }[
  process.argv[2]
]();
