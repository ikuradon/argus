// What Dashboards may ask of OpenSearch (docs/operations.md §10). Everything is refused unless it is on a list here.
//
// Two groups of indexes: the saved objects of Dashboards (read and write) and the alias of the events (searches only).
// A request is taken apart and built again from the parts that were understood: OpenSearch never sees the bytes that
// came in, so nothing is read one way here and another way there.

export const EVENTS = 'argus-events';
const EVENTS_CONCRETE = /^argus-events-v\d{1,9}$/;
const SAVED = /^\.argus-dashboards(_[0-9]{1,3})?$/;
const SAVED_CONCRETE = /^\.argus-dashboards_[0-9]{1,3}$/;

export const LIMITS = {
  savedBytes: 8 << 20,
  eventsBytes: 256 << 10,
  timeoutMs: 10_000,
  // The longest range of one search. Above the longest retention anyone looks at in one picture.
  rangeDays: 400,
  hits: 500,
  aggregations: 12,
  depth: 3,
  terms: 100,
  // Estimated buckets of one search: levels multiplied, branches added. The cluster's own limit (65,535) is only
  // checked at the end.
  buckets: 5_000,
  // Queries of one search, and how often the list of bots may be written into it (as `is:bot` of the search).
  clauses: 500,
  bots: 4,
  values: 1_000,
  // Patterns: characters of one (a Lucene query with a regular expression counts as one), and how many (times the
  // fields they look in) one search may have.
  pattern: 200,
  patterns: 100,
  nesting: 40
};

// Lists of people: follow lists, follow sets and starter packs (`HIDDEN_KINDS` of crates/argus-os/src/translate.rs).
const HIDDEN_KINDS = [3, 30000, 39089];

// Fields of the events as Dashboards sees them. `count`: may be counted (an aggregation or a sort). `pubkey` and `id`
// are not: no panel ranks users, and their global ordinals would fill the heap of the live search.
const text = { type: 'text' };
const keyword = { type: 'keyword' };
const counted = { type: 'keyword', count: true };
const number = (type, max) => ({ type, count: true, max });
export const FIELDS = {
  created_at: { type: 'date', count: true },
  // Not in the index: the authors whose profile says `"bot": true`, as `is:bot` of the search.
  bot: { type: 'boolean' },
  kind: number('integer', 65_535),
  lang: counted,
  client: counted,
  hashtag: counted,
  host: counted,
  emoji: counted,
  has: keyword,
  site: keyword,
  tag: keyword,
  label: keyword,
  via: keyword,
  geohash: keyword,
  id: keyword,
  pubkey: keyword,
  content: text,
  title: text,
  len: number('integer', 1_000_000),
  images: number('byte', 127),
  pow: number('byte', 127),
  spam: number('byte', 100),
  nsfw: number('byte', 100),
  likes: number('integer', 1_000_000),
  reposts: number('integer', 1_000_000),
  zaps: number('integer', 1_000_000),
  replies: number('integer', 1_000_000)
};
// `_source` fields that are the business of the store, not of a reader.
const HIDDEN_SOURCE = ['seq', 'origin_seq', 'sources', 'judge', 'ml', 'emb', 'emb_v'];

// The only scripts that reach the event index, both written here: `created_at` is in seconds and Dashboards needs a date.
const CREATED_AT_MS = { lang: 'painless', source: "doc['created_at'].value * 1000L" };

export class Refused extends Error {
  constructor(reason, status = 403) {
    super(reason);
    this.status = status;
  }
}
const refuse = (reason, status) => {
  throw new Refused(reason, status);
};
const isObject = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const object = (value, name) => (isObject(value) ? value : refuse(`${name} must be an object`, 400));
const list = (value) => (Array.isArray(value) ? value : [value]);

// --- Who asks ---

const USER_ROLE = 'argus_dashboards_user';
/** The accounts that come with a password: the server of Dashboards itself, and the operator while the provider is away. */
const ACCOUNTS = ['argus-dashboards', 'argus-emergency'];

/**
 * Refuses a request that cannot be Dashboards' own or the operator's. Not a login: OpenSearch checks the password or the
 * token of every request itself, and its roles say what may be done. Here is only what it cannot check: an address that
 * the provider has not verified, a token that never ends or is not signed with RS256, and accounts that have no business
 * in Dashboards. `passwordsOnly` (emergency.yaml): no token at all.
 */
export function checkCaller(authorization = '', passwordsOnly = false) {
  const [, scheme, value] = /^(Basic|Bearer) ([\w.~+/=-]+)$/i.exec(authorization) ?? [];
  let known = false;
  try {
    if (scheme?.toLowerCase() === 'basic') known = ACCOUNTS.includes(atob(value).split(':')[0]);
    else if (scheme && !passwordsOnly) {
      const [header, claims] = value.split('.', 2).map((part) => JSON.parse(Buffer.from(part, 'base64url')));
      known = header.alg === 'RS256' && Number.isFinite(claims.exp) && claims.email_verified === true;
    }
  } catch {
    // Not a token.
  }
  if (!known) refuse('not logged in', 401);
}

/** What OpenSearch says of the caller: an account without the role has no session, not an empty Dashboards. */
export function checkRole(answer) {
  if (!ACCOUNTS.includes(answer.user_name) && !answer.roles?.includes(USER_ROLE)) refuse('not in the group', 401);
}

// --- The request line ---

function pathOf(raw) {
  if (!raw.startsWith('/')) refuse('unreadable path', 400);
  if (raw === '/') return [];
  return raw
    .slice(1)
    .split('/')
    .map((part, at) => {
      let name;
      try {
        name = decodeURIComponent(part);
      } catch {
        refuse('unreadable path', 400);
      }
      // Index and verb: no comma list, wildcard, date math or dot segment is left. The id of a saved object may hold
      // more (`config:<current_user>_3.10.0`), but no slash, percent sign or control character.
      const plain = at < 2 ? /^[A-Za-z0-9_.-]+$/ : /^[^/\\%\p{C}]{1,512}$/u;
      if (!plain.test(name) || /^\.+$/.test(name)) refuse('unreadable path', 400);
      return name;
    });
}

const COMMON_PARAMS = ['filter_path', 'pretty', 'human', 'format', 'typed_keys', 'timeout', 'error_trace'];
const SAVED_PARAMS = [
  ...COMMON_PARAMS,
  'refresh',
  'if_seq_no',
  'if_primary_term',
  'op_type',
  'version',
  'version_type',
  'routing',
  'retry_on_conflict',
  '_source',
  '_source_includes',
  '_source_excludes',
  'wait_for_active_shards',
  'require_alias',
  'conflicts',
  'rest_total_hits_as_int',
  'size',
  'from',
  'preference',
  'scroll',
  'track_total_hits',
  'ignore_unavailable',
  'allow_no_indices',
  'max_concurrent_shard_requests',
  'include_type_name',
  'master_timeout'
];
// The size, the timeout and the query of a search belong in its body, where they are checked.
const SEARCH_PARAMS = ['rest_total_hits_as_int', 'track_total_hits', 'preference', 'typed_keys', 'pretty', 'human'];
const SEARCH_IGNORED = [
  'timeout',
  'ignore_unavailable',
  'ignore_throttled',
  'max_concurrent_shard_requests',
  'allow_no_indices',
  'batched_reduce_size',
  'request_cache',
  'expand_wildcards',
  'cancel_after_time_interval'
];

function paramsOf(search, allowed, ignored = []) {
  const kept = new URLSearchParams();
  const seen = new Set();
  for (const [name, value] of new URLSearchParams(search)) {
    if (seen.has(name)) refuse(`parameter ${name} is given twice`, 400);
    seen.add(name);
    if (allowed.includes(name)) kept.append(name, value);
    else if (!ignored.includes(name)) refuse(`parameter ${name} is not allowed`);
  }
  return kept;
}

// --- The body ---

function nesting(value, depth = 0) {
  if (depth > LIMITS.nesting) refuse('the body is nested too deep', 400);
  if (value !== null && typeof value === 'object') for (const inner of Object.values(value)) nesting(inner, depth + 1);
}

function parse(textBody) {
  try {
    const value = JSON.parse(textBody);
    nesting(value);
    return value;
  } catch (error) {
    if (error instanceof Refused) throw error;
    return refuse('the body is not JSON', 400);
  }
}

function jsonBody(request, limit, required = true) {
  if (request.body.length > limit) refuse('the body is too large', 413);
  if (request.body.length === 0) return required ? refuse('a body is needed', 400) : undefined;
  if (!/^application\/json\b/i.test(request.contentType)) refuse('the body must be application/json', 415);
  return object(parse(request.body.toString('utf8')), 'the body');
}

// OpenSearch turns a pattern into an automaton before any limit (`max_determinized_states`, the timeout) counts, in
// the heap of the live search: running out of it stops the node. A short text must not make a large automaton.

/** The text without what a backslash escapes, each pair as one character that means nothing. */
const unescaped = (text) => text.replace(/\\./gs, '\uffff');

/** Counted repetition and intersection multiply, and so does each `+` around another. Interval, complement, quote: unused. */
function checkRegexp(text) {
  if (text.length > LIMITS.pattern) refuse('a pattern is too long', 400);
  const open = unescaped(text);
  if (/[{}&~<>"]/.test(open)) refuse('a regular expression here has no { } & ~ < > or " (escape them with \\)', 400);
  if (open.split('+').length > 5) refuse('a regular expression here has at most four +', 400);
}

/** The text of a query of words: what a regular expression in it may be, and the number of its patterns. */
function patternsOf(text, regexps) {
  const open = unescaped(text);
  if (regexps && open.includes('/')) checkRegexp(text);
  if (/[^\s]{201}/.test(text) && /[*?~/]/.test(open)) refuse('a pattern is too long', 400);
  return open.match(/[*?~/]/g)?.length ?? 0;
}

// Queries that hold another index, a hidden query, or patterns that Dashboards does not use on its saved objects.
const NOT_PLAIN = [
  'wrapper',
  'more_like_this',
  'percolate',
  'indexed_shape',
  'regexp',
  'fuzzy',
  'fuzziness',
  'intervals',
  'span_multi',
  'include',
  'exclude',
  'max_determinized_states',
  'hdr',
  'tdigest'
];

/** A search of the saved objects runs no script, looks nothing up in another index and builds no large pattern. */
function plain(value) {
  if (typeof value === 'string' && value.length > 2_000) refuse('a value is too long', 400);
  if (value === null || typeof value !== 'object') return;
  for (const [key, inner] of Object.entries(value)) {
    if (!Array.isArray(value) && /script/i.test(key)) refuse('scripts are not allowed');
    if (!Array.isArray(value) && NOT_PLAIN.includes(key))
      refuse(`${key} is not allowed in a search of the saved objects`);
    if (['wildcard', 'prefix'].includes(key) && JSON.stringify(inner).length > 1_000)
      refuse('a pattern is too long', 400);
    if (key === 'query' && typeof inner === 'string' && (/[~/]/.test(unescaped(inner)) || patternsOf(inner) > 20))
      refuse('this pattern is not allowed in a search of the saved objects', 400);
    if (key === 'terms' && isObject(inner) && Object.values(inner).some(isObject)) refuse('no lookup in an index');
    plain(inner);
  }
}

/** The keys of `body` that are on the list; one that is not is refused by name. */
function pick(body, allowed, name) {
  for (const key of Object.keys(body)) if (!allowed.includes(key)) refuse(`${key} of ${name} is not allowed`, 400);
  return { ...body };
}

// --- Saved objects ---

const savedName = (name) =>
  typeof name === 'string' && SAVED.test(name) ? name : refuse('only the saved objects may be written');

function bulkBody(request, index) {
  if (request.body.length > LIMITS.savedBytes) refuse('the body is too large', 413);
  if (!/^application\/(x-ndjson|json)\b/i.test(request.contentType)) refuse('the body must be NDJSON', 415);
  const lines = request.body.toString('utf8').split('\n');
  const out = [];
  for (let at = 0; at < lines.length; at++) {
    if (lines[at].trim() === '') continue;
    const line = object(parse(lines[at]), 'a bulk action');
    const [action, ...more] = Object.keys(line);
    if (more.length > 0 || !['index', 'create', 'update', 'delete'].includes(action))
      refuse('unknown bulk action', 400);
    const meta = { ...object(line[action], 'a bulk action') };
    meta._index = savedName(meta._index ?? index);
    out.push(JSON.stringify({ [action]: meta }));
    if (action !== 'delete') out.push(JSON.stringify(object(parse(lines[++at] ?? ''), 'a bulk document')));
  }
  return `${out.join('\n')}\n`;
}

function mgetBody(request, index) {
  const body = jsonBody(request, LIMITS.savedBytes);
  if (Object.keys(body).some((key) => !['docs', 'ids'].includes(key))) refuse('unknown key in the body', 400);
  if (body.ids !== undefined && index === undefined) refuse('ids without an index', 400);
  if (body.docs !== undefined && !Array.isArray(body.docs)) refuse('docs must be a list', 400);
  for (const doc of body.docs ?? []) savedName(object(doc, 'a document')._index ?? index);
  return body;
}

function aliasesBody(request) {
  const body = jsonBody(request, LIMITS.savedBytes);
  if (Object.keys(body).join() !== 'actions' || !Array.isArray(body.actions)) refuse('only alias actions are allowed');
  for (const action of body.actions) {
    const [name, ...more] = Object.keys(object(action, 'an action'));
    const target = object(action[name], 'an action');
    if (more.length > 0 || !['add', 'remove'].includes(name)) refuse('only add and remove of an alias are allowed');
    if (Object.keys(target).sort().join() !== 'alias,index') refuse('an alias action names one index and one alias');
    savedName(target.index);
    savedName(target.alias);
  }
  return body;
}

function createBody(request) {
  const body = jsonBody(request, LIMITS.savedBytes);
  // `aliases` here could add this index to the alias of the events.
  if (Object.keys(body).some((key) => !['mappings', 'settings'].includes(key))) refuse('unknown key in the body');
  const settings = object(body.settings ?? {}, 'settings');
  const flat = isObject(settings.index) ? settings.index : settings;
  if (flat !== settings && Object.keys(settings).length > 1) refuse('unknown index settings');
  for (const [key, value] of Object.entries(flat)) {
    const known =
      (key === 'number_of_shards' && Number(value) === 1) ||
      (key === 'number_of_replicas' && Number(value) === 0) ||
      (key === 'auto_expand_replicas' && value === '0-1');
    if (!known) refuse(`index setting ${key} is not allowed`);
  }
  return body;
}

/** The open contexts are shared with the live search: as long as Dashboards asks for, and no longer. */
function checkScroll(time) {
  if (time !== undefined && time !== null && !/^([1-9]|1[0-5])m$/.test(time)) refuse('a scroll lasts at most 15m', 400);
}

function savedSearch(request, params, scrolls) {
  const body = jsonBody(request, LIMITS.eventsBytes, false);
  plain(body);
  checkScroll(params.get('scroll'));
  return { params, body, issuesScroll: params.has('scroll') && scrolls !== undefined };
}

function savedRequest(request, [index, verb, id, ...rest], scrolls) {
  const { method } = request;
  if (rest.length > 0) refuse('this path is not allowed');
  const params = paramsOf(request.search, SAVED_PARAMS);
  const empty = () => (request.body.length > 0 ? refuse('no body is expected', 400) : { params });
  if (verb === undefined) {
    if (method === 'GET' || method === 'HEAD') return empty();
    if (method === 'PUT' && SAVED_CONCRETE.test(index)) return { params, body: createBody(request) };
  } else if (id !== undefined) {
    if (verb === '_doc' && ['GET', 'HEAD', 'DELETE'].includes(method)) return empty();
    if (['_doc', '_create'].includes(verb) && ['PUT', 'POST'].includes(method)) {
      return { params, body: jsonBody(request, LIMITS.savedBytes) };
    }
    // The counters of Dashboards are updated by a script, which reaches nothing but the one document.
    if (verb === '_update' && method === 'POST') return { params, body: jsonBody(request, LIMITS.savedBytes) };
  } else if (['_search', '_count'].includes(verb) && ['GET', 'POST'].includes(method)) {
    return savedSearch(request, params, scrolls);
  } else if (['_mapping', '_settings', '_alias'].includes(verb) && method === 'GET') {
    return empty();
  } else if (verb === '_mapping' && method === 'PUT') {
    return { params, body: jsonBody(request, LIMITS.savedBytes) };
  } else if (verb === '_refresh' && ['GET', 'POST'].includes(method)) {
    return empty();
  } else if (verb === '_update_by_query' && method === 'POST') {
    const body = jsonBody(request, LIMITS.savedBytes);
    plain(body.query);
    return { params, body };
  } else if (verb === '_mget' && ['GET', 'POST'].includes(method)) {
    return { params, body: mgetBody(request, index) };
  } else if (verb === '_bulk' && ['PUT', 'POST'].includes(method)) {
    return { params, ndjson: bulkBody(request, index) };
  }
  return refuse('this path is not allowed');
}

// --- Searches of the events ---

const SECOND = 1000;
const UNITS = { s: SECOND, m: 60 * SECOND, h: 3_600 * SECOND, d: 86_400 * SECOND, w: 7 * 86_400 * SECOND };
const CALENDAR = {
  minute: UNITS.m,
  hour: UNITS.h,
  day: UNITS.d,
  week: UNITS.w,
  month: 28 * UNITS.d,
  quarter: 90 * UNITS.d,
  year: 365 * UNITS.d,
  '1m': UNITS.m,
  '1h': UNITS.h,
  '1d': UNITS.d,
  '1w': UNITS.w,
  '1M': 28 * UNITS.d,
  '1q': 90 * UNITS.d,
  '1y': 365 * UNITS.d
};

const DATE =
  /^(\d{4})(?:-(\d{2})(?:-(\d{2})(?:T(\d{2})(?::(\d{2})(?::(\d{2})(?:[.,](\d{1,9}))?)?)?)?)?)?(Z|[+-]\d{2}:?\d{2})?$/;

/** How far `zone` (`Asia/Tokyo`, `+09:00`) is ahead of UTC at `at`, in milliseconds. */
function offsetOf(zone, at) {
  const fixed = /^([+-])(\d{2}):?(\d{2})$/.exec(zone);
  if (fixed) return (fixed[1] === '-' ? -1 : 1) * (Number(fixed[2]) * 60 + Number(fixed[3])) * UNITS.m;
  if (zone === 'Z' || zone === 'UTC') return 0;
  try {
    const parts = new Intl.DateTimeFormat('en-US', {
      timeZone: zone,
      hourCycle: 'h23',
      year: 'numeric',
      month: 'numeric',
      day: 'numeric',
      hour: 'numeric',
      minute: 'numeric',
      second: 'numeric'
    }).formatToParts(at);
    const of = (type) => Number(parts.find((part) => part.type === type).value);
    const local = Date.UTC(of('year'), of('month') - 1, of('day'), of('hour'), of('minute'), of('second'));
    return local - Math.floor(at / SECOND) * SECOND;
  } catch {
    return refuse('unknown time zone', 400);
  }
}

/** An ISO 8601 time, as a date field reads it: `2026-12-22` is the whole day, so `end` is its last millisecond. */
function isoMillis(value, zone, end) {
  const [match, year, ...rest] = DATE.exec(value) ?? [];
  if (match === undefined) return NaN;
  const offset = rest.pop();
  const [month, day, hour, minute, second, fraction] = rest;
  const given = [month, day, hour, minute, second].map((part) => (part === undefined ? undefined : Number(part)));
  const fields = [Number(year), (given[0] ?? 1) - 1, given[1] ?? 1, given[2] ?? 0, given[3] ?? 0, given[4] ?? 0];
  // The 31st of a short month would roll over into the next one.
  const at = new Date(Date.UTC(...fields));
  if (at.getUTCMonth() !== fields[1] || at.getUTCDate() !== fields[2] || at.getUTCHours() !== fields[3]) return NaN;
  if (fraction !== undefined) fields.push(Number(fraction.slice(0, 3).padEnd(3, '0')));
  else if (end) {
    const missing = given.findIndex((part) => part === undefined);
    fields[missing < 0 ? 5 : missing] += 1;
  }
  const local = Date.UTC(...fields) - (fraction === undefined && end ? 1 : 0);
  const name = offset ?? zone ?? 'UTC';
  return local - offsetOf(name, local - offsetOf(name, local));
}

/** Milliseconds of a time as Dashboards writes it: ISO 8601, epoch milliseconds, or `now-7d`. */
function millis(value, now, { format, time_zone: zone, end = false } = {}) {
  if (format === 'epoch_second') refuse('epoch_second is not supported: use epoch_millis or ISO 8601', 400);
  let at = NaN;
  if (typeof value === 'number' || (typeof value === 'string' && /^-?[0-9]{6,15}$/.test(value))) at = Number(value);
  else if (typeof value === 'string') {
    const math = /^now(?:-([0-9]{1,6})([smhdw]))?$/.exec(value);
    if (math) at = now - (math[1] ? Number(math[1]) * UNITS[math[2]] : 0);
    else at = isoMillis(value, zone, end);
  }
  // Up to the year 9999. Neither NaN nor Infinity may reach a limit below: every comparison with NaN is false.
  if (!(Math.abs(at) <= 253_402_300_799_999)) refuse('created_at takes ISO 8601, epoch milliseconds or now-7d', 400);
  return at;
}

function createdAt(range, now) {
  const {
    format,
    boost: _,
    relation: __,
    time_zone,
    ...bounds
  } = pick(object(range, 'a range'), ['gte', 'gt', 'lte', 'lt', 'format', 'boost', 'time_zone', 'relation'], 'a range');
  const out = {};
  const round = { gte: Math.ceil, gt: Math.floor, lte: Math.floor, lt: Math.ceil };
  for (const [key, value] of Object.entries(bounds)) {
    if (value === null) continue;
    const end = key === 'lte' || key === 'gt';
    out[key] = round[key](millis(value, now, { format, time_zone, end }) / SECOND);
  }
  return out;
}

// Queries on one field, with the options that cost nothing beyond the query. The rest stays at the defaults of OpenSearch.
const LEAVES = {
  term: ['value', 'boost', 'case_insensitive'],
  match: ['query', 'operator', 'minimum_should_match', 'lenient', 'boost', 'zero_terms_query'],
  match_phrase: ['query', 'slop', 'boost', 'zero_terms_query'],
  match_phrase_prefix: ['query', 'slop', 'boost'],
  range: ['gte', 'gt', 'lte', 'lt', 'boost', 'format', 'time_zone', 'relation'],
  prefix: ['value', 'boost', 'case_insensitive'],
  wildcard: ['value', 'wildcard', 'boost', 'case_insensitive'],
  regexp: ['value', 'boost', 'case_insensitive'],
  fuzzy: ['value', 'boost']
};
// Whose posts these are: never the question of an aggregation.
const PERSON = ['pubkey', 'id', '_id'];
const TEXT_FIELDS = ['content', 'title'];
const PATTERNS = ['prefix', 'wildcard', 'regexp', 'fuzzy'];

// Aggregations on one field, with the options that are sent on. What sizes the memory of one (`hdr`, `tdigest`,
// `precision_threshold`) is not among them.
const COUNTS = {
  terms: [
    'size',
    'shard_size',
    'order',
    'min_doc_count',
    'include',
    'exclude',
    'missing',
    'format',
    'execution_hint',
    'show_term_doc_count_error'
  ],
  histogram: ['interval', 'offset', 'min_doc_count', 'extended_bounds', 'keyed', 'order', 'missing', 'format'],
  range: ['ranges', 'keyed', 'missing', 'format'],
  missing: [],
  value_count: [],
  cardinality: ['missing'],
  percentiles: ['percents', 'keyed', 'missing', 'format'],
  percentile_ranks: ['values', 'keyed', 'missing', 'format'],
  ...Object.fromEntries(
    ['min', 'max', 'avg', 'sum', 'stats', 'extended_stats'].map((type) => [type, ['missing', 'format']])
  )
};
const PIPELINES = ['avg_bucket', 'min_bucket', 'max_bucket', 'sum_bucket', 'cumulative_sum', 'derivative'];
// A sketch of distinct values or percentiles takes some 16 KB, a hundred times a count.
const SKETCH = 20;

class Search {
  constructor(now, bots) {
    this.now = now;
    this.bots = bots;
    this.botUses = 0;
    this.aggregations = 0;
    this.buckets = 0;
    this.clauses = 0;
    this.patterns = 0;
    this.counting = false;
  }

  botQuery(value) {
    const wanted = isObject(value) ? (value.value ?? value.query) : value;
    if (![true, false, 'true', 'false'].includes(wanted)) refuse('bot is true or false', 400);
    // Each use writes the whole list into the search.
    if (++this.botUses > LIMITS.bots) refuse(`bot may be used ${LIMITS.bots} times in one search`, 400);
    const query = { terms: { pubkey: this.bots ?? [] } };
    return String(wanted) === 'true' ? query : { bool: { must_not: [query] } };
  }

  pattern(count) {
    this.patterns += count;
    if (this.patterns > LIMITS.patterns) refuse('too many patterns (* ? ~ /) in one search', 400);
  }

  person(field) {
    if (this.counting && PERSON.includes(field)) refuse(`${field} cannot be counted by`);
  }

  query(query) {
    if (++this.clauses > LIMITS.clauses) refuse(`at most ${LIMITS.clauses} queries in one search`, 400);
    const [type, ...more] = Object.keys(object(query, 'a query'));
    if (type === undefined || more.length > 0) refuse('a query has one type', 400);
    const body = object(query[type], `the query ${type}`);
    if (type === 'bool') {
      const out = {};
      for (const [key, value] of Object.entries(body)) {
        if (['filter', 'must', 'should', 'must_not'].includes(key)) out[key] = list(value).map((q) => this.query(q));
        else if (['minimum_should_match', 'boost'].includes(key)) out[key] = value;
        else refuse(`unknown key ${key} of bool`, 400);
      }
      return { bool: out };
    }
    if (type === 'constant_score') return { constant_score: { filter: this.query(body.filter) } };
    if (type === 'match_all' || type === 'match_none') return { [type]: {} };
    if (['multi_match', 'query_string', 'simple_query_string'].includes(type)) return this.words(type, body);
    if (type === 'exists') {
      if (typeof body.field !== 'string') refuse('exists takes a field', 400);
      return body.field === 'bot' ? { match_all: {} } : { exists: { field: body.field } };
    }
    if (type === 'ids') {
      this.person('id');
      if (!Array.isArray(body.values) || body.values.length > LIMITS.values) refuse('too many ids', 400);
      return { ids: { values: body.values.map(String) } };
    }
    if (type !== 'terms' && !Object.hasOwn(LEAVES, type)) refuse(`the query ${type} is not allowed`);
    const { boost, ...fields } = body;
    if (boost !== undefined && !(type === 'terms' && typeof boost === 'number'))
      refuse(`boost of ${type} is not allowed`, 400);
    const [field, ...others] = Object.keys(fields);
    if (field === undefined || others.length > 0) refuse(`${type} takes one field`, 400);
    this.person(field);
    const value = fields[field];
    if (field === 'bot') {
      if (!['term', 'match', 'match_phrase'].includes(type)) refuse('bot is true or false', 400);
      return this.botQuery(value);
    }
    if (type === 'terms') {
      // An object would be a lookup in another index.
      if (!Array.isArray(value) || value.length > LIMITS.values) refuse('terms takes a list of values', 400);
      return { terms: { [field]: value } };
    }
    if (field === 'created_at') {
      if (type !== 'range') refuse('created_at takes a range', 400);
      return { range: { created_at: createdAt(value, this.now) } };
    }
    if (Array.isArray(value)) refuse(`${type} takes one value`, 400);
    const key = LEAVES[type][0];
    if (type === 'range' && !isObject(value)) refuse('range takes an object', 400);
    const options = isObject(value) ? pick(value, LEAVES[type], type) : { [key]: value };
    if (Object.values(options).some((option) => option !== null && typeof option === 'object'))
      refuse(`unreadable ${type}`, 400);
    if (PATTERNS.includes(type) || options.case_insensitive) {
      this.pattern(1);
      for (const text of [options.value, options.wildcard]) {
        if (String(text ?? '').length > LIMITS.pattern) refuse('a pattern is too long', 400);
        if (type === 'regexp') checkRegexp(String(text ?? ''));
      }
    }
    if (type === 'regexp') options.max_determinized_states = 1_000;
    return { [type]: { [field]: options } };
  }

  words(type, body) {
    const allowed = ['query', 'fields', 'default_field', 'type', 'operator', 'default_operator', 'lenient', 'boost'];
    const ignored = ['analyze_wildcard', 'time_zone', 'allow_leading_wildcard', 'minimum_should_match'];
    const out = {};
    for (const [key, value] of Object.entries(body)) {
      if (allowed.includes(key)) out[key] = value;
      else if (!ignored.includes(key)) refuse(`unknown key ${key} of ${type}`, 400);
    }
    if (typeof out.query !== 'string' || out.query.length > 2_000) refuse('the query is too long', 400);
    const everywhere = (field) => typeof field !== 'string' || field === '*';
    if (out.default_field !== undefined && everywhere(out.default_field)) delete out.default_field;
    // Without fields a word would be looked for in every field of the index.
    if (
      out.default_field === undefined &&
      (!Array.isArray(out.fields) || out.fields.length === 0 || out.fields.some(everywhere))
    ) {
      out.fields = TEXT_FIELDS;
    }
    // By their full names: a pattern such as `pub*` would find the fields that are refused.
    const fields = [...(out.default_field === undefined ? [] : [out.default_field]), ...list(out.fields ?? [])];
    if (fields.length > Object.keys(FIELDS).length) refuse('too many fields', 400);
    for (const field of fields) this.wordField(String(field).replace(/\^[0-9.]{1,9}$/, ''));
    this.pattern(patternsOf(out.query, type === 'query_string') * fields.length);
    if (type === 'query_string') {
      this.namesIn(out.query);
      out.allow_leading_wildcard = false;
      out.max_determinized_states = 1_000;
    }
    return { [type]: out };
  }

  /** A field that a query of words may look in. */
  wordField(name) {
    if (name === 'created_at' || name === 'bot') {
      refuse('created_at and bot work in DQL, a filter or the time picker, not in a Lucene query', 400);
    }
    if (name !== '_id' && !Object.hasOwn(FIELDS, name)) refuse(`${name} is not a field that can be searched`, 400);
    this.person(name);
  }

  /** The `name:` of a Lucene query, outside quotes. One that is written with an escape or a wildcard is refused. */
  namesIn(text) {
    const open = text.replace(/\\.|"(?:\\.|[^"\\])*"/gs, '\uffff');
    for (let at = open.indexOf(':'); at >= 0; at = open.indexOf(':', at + 1)) {
      const name = /(?:^|[\s(+\-!&|])([a-z_]+)\s*$/.exec(open.slice(0, at))?.[1];
      if (name === undefined) refuse('a colon follows the name of a field, or is written \\: or in quotes', 400);
      if (name !== '_exists_') this.wordField(name);
    }
  }

  /** The range every hit is in: the `created_at` ranges that no `should` or `must_not` can widen. */
  range(query, found = { from: -Infinity, to: Infinity }) {
    if (query.range?.created_at) {
      const { gte, gt, lte, lt } = query.range.created_at;
      found.from = Math.max(found.from, gte ?? -Infinity, gt ?? -Infinity);
      found.to = Math.min(found.to, lte ?? Infinity, lt ?? Infinity);
    }
    for (const inner of [...(query.bool?.filter ?? []), ...(query.bool?.must ?? [])]) this.range(inner, found);
    return found;
  }

  /** Whether the query asks for documents by their ids, and so for no more than those. */
  static byIds(query) {
    return (
      query.ids !== undefined ||
      [...(query.bool?.filter ?? []), ...(query.bool?.must ?? [])].some((inner) => Search.byIds(inner))
    );
  }

  field(name) {
    const field = Object.hasOwn(FIELDS, name) ? FIELDS[name] : undefined;
    if (!field?.count) refuse(`${name} cannot be counted or sorted by`);
    return field;
  }

  aggregate(aggs, span, depth, buckets) {
    if (depth > LIMITS.depth) refuse(`aggregations nest at most ${LIMITS.depth} deep`, 400);
    const out = {};
    for (const [name, spec] of Object.entries(object(aggs, 'aggs'))) {
      if (++this.aggregations > LIMITS.aggregations) refuse(`at most ${LIMITS.aggregations} aggregations`, 400);
      const { aggs: a, aggregations: b, meta, ...types } = object(spec, 'an aggregation');
      const [type, ...more] = Object.keys(types);
      if (type === undefined || more.length > 0 || (a && b)) refuse('an aggregation has one type', 400);
      const [body, own, weight = 1] = this.aggregation(type, object(types[type], type), span);
      this.buckets += buckets * own * weight;
      if (!(this.buckets <= LIMITS.buckets)) {
        refuse(
          `too many buckets (over ${LIMITS.buckets}): take a longer interval, a shorter range or fewer values`,
          400
        );
      }
      out[name] = { [type]: body };
      if (meta !== undefined) out[name].meta = meta;
      const inner = a ?? b;
      if (inner !== undefined) out[name].aggs = this.aggregate(inner, span, depth + 1, buckets * own);
    }
    return out;
  }

  /** An aggregation as it is sent, the buckets it can make, and what one of them weighs beside a plain count. */
  aggregation(type, body, span) {
    if (type === 'date_histogram') return this.dateHistogram(body, span);
    if (type === 'filter') return [this.query(body), 1];
    if (type === 'filters') {
      const { filters, ...rest } = pick(body, ['filters', 'other_bucket', 'other_bucket_key'], type);
      if (filters === null || typeof filters !== 'object') refuse('filters needs filters', 400);
      const entries = Object.entries(filters).map(([key, query]) => [key, this.query(query)]);
      const queries = Array.isArray(filters) ? entries.map(([, query]) => query) : Object.fromEntries(entries);
      return [{ filters: queries, ...rest }, entries.length + 1];
    }
    if (PIPELINES.includes(type)) return [pick(body, ['buckets_path', 'gap_policy', 'format', 'unit'], type), 1];
    if (!Object.hasOwn(COUNTS, type)) refuse(`the aggregation ${type} is not allowed`);
    if (typeof body.field !== 'string') refuse(`the aggregation ${type} needs a field`, 400);
    const out = pick(body, ['field', ...COUNTS[type]], type);
    const field = this.field(body.field);
    if (body.field === 'created_at') refuse(`the aggregation ${type} does not take created_at`, 400);
    if (type === 'terms') {
      const size = Number(body.size ?? 10);
      if (!(size >= 1 && size <= LIMITS.terms)) refuse(`terms takes at most ${LIMITS.terms} values`, 400);
      for (const key of ['include', 'exclude']) {
        const wanted = body[key] ?? '';
        if (String(wanted).length > 1_000) refuse(`${key} is too long`, 400);
        // A list holds values, a string is a regular expression.
        if (typeof wanted === 'string') checkRegexp(wanted);
        else if (!Array.isArray(wanted) || wanted.some(isObject)) refuse(`unreadable ${key}`, 400);
        if (wanted !== '') this.pattern(1);
      }
      out.size = size;
      out.shard_size = Math.min(Number(body.shard_size ?? 500) || 500, 1_000);
      // With 0 it would list values from outside the query.
      out.min_doc_count = Math.max(Number(body.min_doc_count ?? 1) || 1, 1);
      return [out, size];
    }
    if (type === 'histogram') {
      if (!(Number(body.interval) > 0)) refuse('histogram needs an interval', 400);
      delete out.extended_bounds;
      // Empty buckets are filled in from the lowest value to the highest, this one among them.
      if (out.missing !== undefined && !(Number(out.missing) >= 0 && Number(out.missing) <= field.max))
        refuse('missing is outside the values of the field', 400);
      return [out, Math.ceil((field.max ?? Infinity) / Number(body.interval)) + 1];
    }
    if (type === 'range') return [out, list(body.ranges).length];
    if (type === 'percentiles' || type === 'percentile_ranks') {
      if (list(body.percents ?? body.values ?? []).length > 20) refuse('at most 20 percentiles', 400);
      return [out, 1, SKETCH];
    }
    if (type === 'cardinality') return [{ ...out, precision_threshold: 1_000 }, 1, SKETCH];
    return [out, 1];
  }

  dateHistogram(body, span) {
    if (body.field !== 'created_at') refuse('date_histogram takes created_at', 400);
    const { field: _, interval, format, order, ...rest } = body;
    const known = [
      'fixed_interval',
      'calendar_interval',
      'time_zone',
      'min_doc_count',
      'extended_bounds',
      'offset',
      'keyed'
    ];
    for (const key of Object.keys(rest)) if (!known.includes(key)) refuse(`unknown key ${key} of date_histogram`, 400);
    if (interval !== undefined)
      rest[Object.hasOwn(CALENDAR, interval) ? 'calendar_interval' : 'fixed_interval'] = interval;
    let width = Object.hasOwn(CALENDAR, rest.calendar_interval) ? CALENDAR[rest.calendar_interval] : undefined;
    if (rest.calendar_interval === undefined) {
      const fixed = /^([0-9]{1,9})(ms|s|m|h|d)$/.exec(rest.fixed_interval);
      width = fixed ? Number(fixed[1]) * (fixed[2] === 'ms' ? 1 : UNITS[fixed[2]]) : 0;
    }
    if (!(width >= SECOND)) refuse('date_histogram needs an interval of a second or more', 400);
    if (rest.offset !== undefined) {
      const offset = /^[+-]?([0-9]{1,9})(ms|s|m|h|d)$/.exec(rest.offset);
      if (!offset || Number(offset[1]) * (offset[2] === 'ms' ? 1 : UNITS[offset[2]]) >= width)
        refuse('offset must be shorter than the interval', 400);
    }
    if (rest.extended_bounds !== undefined) {
      const { min, max } = object(rest.extended_bounds, 'extended_bounds');
      // Empty buckets are filled in up to these bounds, so they stay inside the range of the search.
      const inside = (value, or) =>
        Math.min(Math.max(millis(value ?? or, this.now), span.from * SECOND), span.to * SECOND);
      rest.extended_bounds = { min: inside(min, span.from * SECOND), max: inside(max, span.to * SECOND) };
    }
    if (order !== undefined) rest.order = order;
    if (format !== undefined) rest.format = format;
    const buckets = Math.ceil(((span.to - span.from) * SECOND) / width) + 1;
    return [{ ...rest, script: CREATED_AT_MS, value_type: 'date' }, buckets];
  }

  body(body) {
    const known = [
      'query',
      'post_filter',
      'aggs',
      'aggregations',
      'size',
      'from',
      'sort',
      '_source',
      'docvalue_fields'
    ];
    // Asked for by Discover, of no use here: `content` is not in `_source`, so nothing could be highlighted.
    const ignored = ['highlight', 'stored_fields', 'script_fields', 'version', 'timeout', 'min_score', 'track_scores'];
    for (const key of Object.keys(body)) {
      if (![...known, ...ignored, 'track_total_hits', 'terminate_after', 'search_after'].includes(key)) {
        refuse(`${key} is not allowed in a search`);
      }
    }
    if (Object.keys(body.script_fields ?? {}).length > 0) refuse('scripts are not allowed');
    if (body.aggs && body.aggregations) refuse('aggs is given twice', 400);
    const query = this.query(body.query ?? { match_all: {} });
    const now = Math.floor(this.now / SECOND);
    const span = this.range(query);
    const sampled = Number(body.terminate_after) > 0 && Number(body.terminate_after) <= 100_000;
    const byIds = span.from === -Infinity && Search.byIds(query);
    if (byIds) {
      // "View single document" of Discover.
      if (body.aggs ?? body.aggregations) refuse('documents by id are not counted', 400);
      span.from = 0;
    } else if (span.from === -Infinity) {
      // Only the suggestions of the filter editor, which stop after a fixed number of documents.
      if (!sampled) refuse('a range of created_at is needed (time picker, or range with gte)', 400);
      span.from = now - 7 * 86_400;
    }
    span.to = Math.max(Math.min(span.to, now + 86_400), span.from);
    if (!byIds && !(span.to - span.from <= LIMITS.rangeDays * 86_400 + 3_600))
      refuse(`the range is longer than ${LIMITS.rangeDays} days`, 400);

    const size = body.size ?? 10;
    const from = body.from ?? 0;
    if (
      ![size, from].every((n) => Number.isInteger(n) && n >= 0) ||
      size > LIMITS.hits ||
      size + from > 2 * LIMITS.hits
    ) {
      refuse(`at most ${LIMITS.hits} documents of one search`, 400);
    }
    const minute = Math.floor(now / 60) * 60;
    const out = {
      // Around every query: no lists of people, nothing expired, nothing outside the checked range.
      query: {
        bool: {
          must: [query],
          filter: [{ range: { created_at: { gte: span.from, lte: span.to } } }],
          must_not: [{ terms: { kind: HIDDEN_KINDS } }, { range: { expiration: { lte: minute } } }]
        }
      },
      size,
      from,
      timeout: `${LIMITS.timeoutMs}ms`
    };
    if (body.track_total_hits !== undefined) out.track_total_hits = body.track_total_hits;
    if (body.post_filter !== undefined) out.post_filter = this.query(body.post_filter);
    if (sampled) out.terminate_after = Number(body.terminate_after);
    if (body.search_after !== undefined) out.search_after = body.search_after;
    const aggs = body.aggs ?? body.aggregations;
    if (aggs !== undefined) {
      this.counting = true;
      out.aggs = this.aggregate(aggs, span, 1, 1);
    }
    if (body.sort !== undefined) out.sort = list(body.sort).map((entry) => this.sort(entry));
    if (size > 0) {
      const source = isObject(body._source) ? (body._source.includes ?? []) : (body._source ?? true);
      const includes = source === true ? [] : list(source);
      out._source = body._source === false ? false : { includes, excludes: HIDDEN_SOURCE };
      // `_source` holds the event alone; the derived fields come from their doc values.
      out.docvalue_fields = Object.keys(FIELDS).filter((name) => FIELDS[name].count && name !== 'created_at');
      out.script_fields = { created_at: { script: CREATED_AT_MS } };
    }
    return out;
  }

  sort(entry) {
    if (typeof entry === 'string') return ['_score', '_doc'].includes(entry) || this.field(entry) ? entry : undefined;
    const [name, ...more] = Object.keys(object(entry, 'a sort'));
    if (more.length > 0) refuse('a sort has one field', 400);
    if (!['_score', '_doc'].includes(name)) this.field(name);
    const order = isObject(entry[name]) ? (entry[name].order ?? 'asc') : entry[name];
    if (!['asc', 'desc'].includes(order)) refuse('a sort is asc or desc', 400);
    return { [name]: { order } };
  }
}

/** The fields of the events for Dashboards, from what the index answers: dates, `bot`, nothing internal. */
export function fieldCaps(answer) {
  const fields = {};
  for (const [name, field] of Object.entries(FIELDS)) {
    if (name !== 'bot' && !answer.fields?.[name]) continue;
    fields[name] = { [field.type]: { type: field.type, searchable: true, aggregatable: field.count === true } };
  }
  return { indices: [EVENTS], fields };
}

/** The search body of the profiles that say they are bots, after `after`; [`botsOf`] reads the answer. */
export const botsBody = (now, after) => ({
  query: {
    bool: {
      filter: [{ term: { kind: 0 } }, { match: { content: 'bot' } }],
      must_not: [{ range: { expiration: { lte: Math.floor(now / SECOND) } } }]
    }
  },
  sort: [{ origin_seq: 'asc' }],
  size: 1_000,
  timeout: `${LIMITS.timeoutMs}ms`,
  track_total_hits: false,
  _source: ['event.pubkey', 'event.content'],
  ...(after === undefined ? {} : { search_after: after })
});

export function botsOf(hits) {
  return hits.flatMap((hit) => {
    const { pubkey, content } = hit._source?.event ?? {};
    try {
      return JSON.parse(content)?.bot === true && /^[0-9a-f]{64}$/.test(pubkey) ? [pubkey] : [];
    } catch {
      return [];
    }
  });
}

/**
 * What to send for `request` ({method, url, contentType, body: Buffer}): {method, path, body, kind}, where `kind` is
 * `events` (a search of the events, limited in number), `fields`, `caller` (who is logged in) or `saved`. Throws [`Refused`]. `scrolls` holds the
 * scroll ids of the saved objects, `bots` the pubkeys behind the field `bot` (`needsBots` says that they were used).
 */
export function judge(request, { now = Date.now(), bots, scrolls } = {}) {
  const [raw, ...query] = request.url.split('?');
  const search = query.join('?');
  const { method } = request;
  // Dashboards asks at every start for the index templates of its first versions, with a wildcard: there are none.
  if (method === 'GET' && raw.startsWith('/_cat/templates/')) return { kind: 'answer', answer: [] };
  const path = pathOf(raw);
  // "View single document" names the index behind the alias, as the hit does. The search goes to the alias all the same.
  if (path.length === 2 && path[1] === '_search' && EVENTS_CONCRETE.test(path[0])) path[0] = EVENTS;
  const [first, second] = path;
  const send = (kind, { params, body, ndjson, ...more }) => {
    const line = params?.toString();
    return {
      ...more,
      kind,
      method,
      path: `/${path.map(encodeURIComponent).join('/')}${line ? `?${line}` : ''}`,
      contentType: ndjson === undefined ? 'application/json' : 'application/x-ndjson',
      body: ndjson ?? (body === undefined ? undefined : JSON.stringify(body))
    };
  };
  const parts = { ...request, search };

  if (first === EVENTS && path.length === 2) {
    if (second === '_field_caps' && ['GET', 'POST'].includes(method)) {
      return { kind: 'fields', method: 'GET', path: `/${EVENTS}/_field_caps?fields=*` };
    }
    if (second === '_search' && ['GET', 'POST'].includes(method)) {
      const params = paramsOf(search, SEARCH_PARAMS, SEARCH_IGNORED);
      const state = new Search(now, bots);
      const body = state.body(jsonBody(parts, LIMITS.eventsBytes));
      // Cancelled by the cluster soon after the timeout, which the collection of hits alone obeys.
      params.set('cancel_after_time_interval', `${LIMITS.timeoutMs + 2_000}ms`);
      params.set('allow_partial_search_results', 'false');
      return { ...send('events', { params, body }), method: 'POST', needsBots: state.botUses > 0 };
    }
  }
  if (SAVED.test(first ?? '')) return send('saved', savedRequest(parts, path, scrolls));
  if (first === '_bulk' && path.length === 1 && ['PUT', 'POST'].includes(method)) {
    return send('saved', { params: paramsOf(search, SAVED_PARAMS), ndjson: bulkBody(parts) });
  }
  if (first === '_mget' && path.length === 1 && ['GET', 'POST'].includes(method)) {
    return send('saved', { params: paramsOf(search, SAVED_PARAMS), body: mgetBody(parts) });
  }
  if (first === '_aliases' && path.length === 1 && method === 'POST') {
    return send('saved', { params: paramsOf(search, COMMON_PARAMS), body: aliasesBody(parts) });
  }
  // Only a migration of the saved objects to a new version of Dashboards scrolls, with the id in the path or the body.
  if (first === '_search' && second === 'scroll' && path.length <= 3 && ['GET', 'POST', 'DELETE'].includes(method)) {
    const body = jsonBody(parts, LIMITS.savedBytes, path.length === 2);
    if (Object.keys(body ?? {}).some((key) => !['scroll', 'scroll_id'].includes(key)))
      refuse('unknown key in the body', 400);
    const ids = [...path.slice(2), ...(body?.scroll_id === undefined ? [] : list(body.scroll_id))];
    if (ids.length === 0 || !ids.every((id) => scrolls?.has(id))) refuse('this scroll is not one of the saved objects');
    const params = paramsOf(search, [...COMMON_PARAMS, 'rest_total_hits_as_int', 'scroll']);
    checkScroll(params.get('scroll'));
    checkScroll(body?.scroll);
    return send('saved', { params, body, issuesScroll: method !== 'DELETE' });
  }
  if (['GET', 'HEAD'].includes(method) && request.body.length === 0) {
    const open =
      path.length === 0 ||
      (path.length === 1 && first === '_nodes') ||
      (path.length === 2 && first === '_cluster' && second === 'health') ||
      (path.length === 2 && first === '_cat' && second === 'plugins') ||
      (path.length === 2 && first === '_alias' && SAVED.test(second));
    // What the pages ask of the plugin at every start: who the caller is, and that there is nothing to administer. Reads
    // of the caller's own account only; every other path of the plugin is refused.
    if (first === '_plugins' && second === '_security') {
      const asked = path.slice(2).join('/');
      if (asked === 'authinfo') return send('caller', { params: paramsOf(search, []) });
      if (['dashboardsinfo', 'api/account', 'api/permissionsinfo'].includes(asked))
        return send('saved', { params: paramsOf(search, []) });
    }
    if (open) return send('saved', { params: paramsOf(search, COMMON_PARAMS) });
  }
  return refuse('this path is not allowed');
}
