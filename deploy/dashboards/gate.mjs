// The gate between OpenSearch Dashboards and OpenSearch (docs/operations.md §10): it sends on what rules.mjs allows,
// at most a few searches of the events at a time, and refuses the rest. It is no login and gives no right: every request
// goes on with the caller's own `authorization`, which OpenSearch checks, and with nothing in its place. Needs only Node.
import http from 'node:http';

import { EVENTS, LIMITS, Refused, botsBody, botsOf, checkCaller, checkRole, fieldCaps, judge } from './rules.mjs';

const upstream = new URL(process.env.ARGUS_GATE_OPENSEARCH_URL ?? 'http://opensearch:9200');
const port = Number(process.env.ARGUS_GATE_PORT ?? 9200);
const parallel = Number(process.env.ARGUS_GATE_SEARCHES ?? 1);
const passwordsOnly = process.env.ARGUS_GATE_PASSWORDS_ONLY === 'true';
const QUEUE = 40;
const QUEUE_MS = 45_000;
const BOTS_MS = 600_000;
const BOT_PAGES = 30;
const MAX_ANSWER = 32 << 20;

const agent = new http.Agent({ keepAlive: true, maxSockets: 16 });
const scrolls = new Set();

/** One request to OpenSearch. `signal` closes the connection, which cancels a running search. */
function ask({ method, path, body, contentType = 'application/json', authorization }, signal, timeout = 60_000) {
  return new Promise((resolve, reject) => {
    const payload = body === undefined ? undefined : Buffer.from(body);
    const headers = { authorization };
    if (payload) Object.assign(headers, { 'content-type': contentType, 'content-length': payload.length });
    const request = http.request(
      { agent, host: upstream.hostname, port: upstream.port || 80, method, path, headers, signal },
      (response) => {
        const chunks = [];
        let size = 0;
        response.on('data', (chunk) => {
          size += chunk.length;
          if (size > MAX_ANSWER) response.destroy(new Refused('the answer is too large: ask for fewer documents', 502));
          else chunks.push(chunk);
        });
        response.on('error', reject);
        response.on('end', () =>
          resolve({ status: response.statusCode, headers: response.headers, body: Buffer.concat(chunks) })
        );
      }
    );
    request.setTimeout(timeout, () => request.destroy(new Refused('OpenSearch did not answer in time', 504)));
    request.on('error', reject);
    request.end(payload);
  });
}

// Searches of the events, one after another by default: a dashboard asks for all its panels at once, and together they
// would take every core of the live search.
let running = 0;
const waiting = [];
function turn(signal) {
  if (running < parallel) {
    running++;
    return Promise.resolve();
  }
  if (waiting.length >= QUEUE) throw new Refused('too many searches are waiting', 429);
  return new Promise((resolve, reject) => {
    const entry = { resolve, timer: undefined };
    const leave = (error) => {
      const at = waiting.indexOf(entry);
      if (at < 0) return;
      waiting.splice(at, 1);
      clearTimeout(entry.timer);
      reject(error);
    };
    entry.timer = setTimeout(() => leave(new Refused('the search waited too long', 429)), QUEUE_MS);
    signal.addEventListener('abort', () => leave(new Refused('the client left', 499)), { once: true });
    waiting.push(entry);
  });
}
function done() {
  const next = waiting.shift();
  if (!next) {
    running--;
    return;
  }
  clearTimeout(next.timer);
  next.resolve();
}

let bots = { at: 0, keys: undefined };
/** The authors behind the field `bot`, read again when they are older than ten minutes. */
async function readBots(authorization, signal) {
  if (bots.keys && Date.now() - bots.at < BOTS_MS) return;
  const keys = new Set();
  let after;
  for (let page = 0; ; page++) {
    if (page === BOT_PAGES) throw new Refused('too many profiles for the field bot', 503);
    const body = JSON.stringify(botsBody(Date.now(), after));
    const path = `/${EVENTS}/_search?allow_partial_search_results=false`;
    const answer = await ask({ method: 'POST', path, body, authorization }, signal, LIMITS.timeoutMs + 5_000);
    const { hits, timed_out } = JSON.parse(answer.body);
    if (answer.status !== 200 || timed_out) throw new Refused('the list of bots cannot be read', 503);
    for (const key of botsOf(hits.hits)) keys.add(key);
    if (hits.hits.length < 1_000) break;
    after = hits.hits.at(-1).sort;
  }
  bots = { at: Date.now(), keys: [...keys] };
}

function reply(response, status, value, headers = { 'content-type': 'application/json' }) {
  if (response.destroyed || response.headersSent) return;
  const body = Buffer.isBuffer(value) ? value : Buffer.from(JSON.stringify(value));
  response.writeHead(status, { ...headers, 'content-length': body.length });
  response.end(body);
}

async function read(request) {
  if (request.headers['content-encoding']) throw new Refused('a compressed body is not read', 415);
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > LIMITS.savedBytes) throw new Refused('the body is too large', 413);
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

async function search(received, order, signal) {
  const { authorization } = received;
  await turn(signal);
  try {
    if (order.needsBots) {
      await readBots(authorization, signal);
      order = judge(received, { bots: bots.keys, scrolls });
    }
    return await ask({ ...order, authorization }, signal, LIMITS.timeoutMs + 5_000);
  } finally {
    done();
  }
}

async function handle(request, response) {
  const { authorization } = request.headers;
  checkCaller(authorization, passwordsOnly);
  const left = new AbortController();
  response.on('close', () => {
    if (!response.writableFinished) left.abort();
  });
  const received = {
    method: request.method,
    url: request.url,
    contentType: request.headers['content-type'] ?? '',
    authorization,
    body: await read(request)
  };
  const order = judge(received, { bots: bots.keys, scrolls });
  if (order.kind === 'answer') return reply(response, 200, order.answer);
  const answer =
    order.kind === 'events'
      ? await search(received, order, left.signal)
      : await ask({ ...order, authorization }, left.signal);
  if (order.kind === 'caller' && answer.status === 200) checkRole(JSON.parse(answer.body));
  if (order.kind === 'fields' && answer.status === 200) return reply(response, 200, fieldCaps(JSON.parse(answer.body)));
  if (order.issuesScroll && answer.status === 200) {
    const id = JSON.parse(answer.body)._scroll_id;
    if (scrolls.size > 100) scrolls.clear();
    if (id) scrolls.add(id);
  }
  const headers = {};
  for (const name of ['content-type', 'warning', 'location'])
    if (answer.headers[name]) headers[name] = answer.headers[name];
  if (request.method !== 'HEAD') return reply(response, answer.status, answer.body, headers);
  response.writeHead(answer.status, headers);
  return response.end();
}

const server = http.createServer((request, response) => {
  if (request.url === '/_gate/health') return reply(response, 200, { status: 'up' });
  return handle(request, response).catch((failure) => {
    const error = failure.name === 'AbortError' ? new Refused('the client left', 499) : failure;
    const status = error instanceof Refused ? error.status : 502;
    const reason = error instanceof Refused ? error.message : 'OpenSearch cannot be reached';
    // Nothing of what was sent, the reason included: it names fields and parameters. The answer has it.
    const first = request.url.split(/[/?]/)[1] ?? '';
    const target = first === EVENTS ? 'events' : first.startsWith('.argus-dashboards') ? 'saved objects' : 'other';
    if (status !== 499) console.log(JSON.stringify({ level: 'WARN', status, method: request.method, target }));
    request.resume();
    // As OpenSearch says it: the login of Dashboards ends there, and does not begin again.
    if (status === 401) return reply(response, 401, Buffer.from('Unauthorized'), { 'content-type': 'text/plain' });
    // The shape of an OpenSearch error, so that Dashboards shows the reason.
    const type = status === 502 || status === 504 ? 'gate_upstream' : 'gate_refused';
    return reply(response, status, { error: { root_cause: [{ type, reason }], type, reason }, status });
  });
});
server.requestTimeout = 30_000;
server.listen(port, () => console.log(JSON.stringify({ level: 'INFO', message: 'gate listening', port })));
for (const name of ['SIGTERM', 'SIGINT']) process.on(name, () => process.exit(0));
