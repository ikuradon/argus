// The rules of the gate between Dashboards and OpenSearch, without either. The live check is live.mjs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import test from 'node:test';

import { FIELDS, Refused, botsOf, checkCaller, checkRole, fieldCaps, judge } from '../../deploy/dashboards/rules.mjs';

const NOW = Date.parse('2026-01-10T00:00:00Z');
const DAY = 86_400;
const JSON_TYPE = 'application/json';

function ask(method, url, body, options = {}) {
  const contentType = options.contentType ?? (body === undefined ? '' : JSON_TYPE);
  const text = body === undefined ? '' : typeof body === 'string' ? body : JSON.stringify(body);
  return judge({ method, url, contentType, body: Buffer.from(text) }, { now: NOW, ...options });
}
const refused = (method, url, body, options) =>
  assert.throws(
    () => ask(method, url, body, options),
    (error) => error instanceof Refused,
    `${method} ${url} ${JSON.stringify(body)}`
  );

const week = { range: { created_at: { gte: '2026-01-03T00:00:00.000Z', lte: '2026-01-10T00:00:00.000Z' } } };
const search = (body, options) =>
  JSON.parse(ask('POST', '/argus-events/_search', { query: week, size: 0, ...body }, options).body);
const badSearch = (body) => refused('POST', '/argus-events/_search', { query: week, size: 0, ...body });

test('nothing writes the events or the cluster', () => {
  const doc = { a: 1 };
  for (const index of ['argus-events', 'argus-events-v7', 'argus-live', 'argus-mirror-state', '*', '_all', 'other']) {
    for (const [method, path, body] of [
      ['DELETE', ''],
      ['PUT', '', {}],
      ['DELETE', '/_doc/1'],
      ['PUT', '/_doc/1', doc],
      ['POST', '/_doc', doc],
      ['PUT', '/_create/1', doc],
      ['POST', '/_update/1', { doc }],
      ['POST', '/_delete_by_query', { query: { match_all: {} } }],
      ['POST', '/_update_by_query', {}],
      ['PUT', '/_settings', { index: { refresh_interval: '-1' } }],
      ['PUT', '/_mapping', { properties: {} }],
      ['PUT', '/_alias/argus-events'],
      ['DELETE', '/_alias/argus-events'],
      ['POST', '/_close'],
      ['POST', '/_forcemerge'],
      ['POST', '/_refresh'],
      ['POST', '/_flush'],
      ['POST', '/_cache/clear'],
      ['PUT', '/_block/write'],
      ['POST', '/_search/point_in_time?keep_alive=1m'],
      ['POST', '/_bulk', '{"delete":{"_id":"1"}}\n']
    ]) {
      refused(method, `/${index}${path}`, body);
    }
  }
  for (const [method, path, body] of [
    ['PUT', '/_cluster/settings', { transient: {} }],
    ['POST', '/_cluster/reroute', {}],
    ['POST', '/_reindex', { source: { index: 'argus-events' }, dest: { index: '.argus-dashboards_1' } }],
    ['PUT', '/_scripts/x', { script: {} }],
    ['POST', '/_scripts/painless/_execute', { script: {} }],
    ['PUT', '/_ingest/pipeline/x', {}],
    ['PUT', '/_search/pipeline/x', {}],
    ['PUT', '/_index_template/x', {}],
    ['DELETE', '/_template/x'],
    ['PUT', '/_snapshot/x', {}],
    ['POST', '/_tasks/_cancel'],
    ['DELETE', '/_search/scroll/_all'],
    ['DELETE', '/_search/point_in_time/_all'],
    ['POST', '/_msearch', '{}\n{}\n'],
    ['POST', '/_search', { query: week }],
    ['GET', '/_cat/indices'],
    ['POST', '/']
  ]) {
    refused(method, path, body);
  }
});

test('a bulk or multi-get touches the saved objects only', () => {
  const ndjson = { contentType: 'application/x-ndjson' };
  const ok =
    '{"index":{"_index":".argus-dashboards","_id":"a:1"}}\n{"x":1}\n{"delete":{"_index":".argus-dashboards","_id":"b"}}\n';
  assert.equal(ask('POST', '/_bulk?refresh=wait_for', ok, ndjson).body, ok);
  for (const bad of [
    '{"delete":{"_index":"argus-events","_id":"1"}}\n',
    '{"delete":{"_id":"1"}}\n',
    '{"index":{"_index":".argus-dashboards"}}\n{}\n{"delete":{"_index":"argus-events-v7","_id":"1"}}\n',
    // An action with a second one beside it, and a key given twice (the last one counts, here and in what is sent).
    '{"index":{"_index":".argus-dashboards"},"delete":{"_index":"argus-events","_id":"1"}}\n{}\n',
    '{"delete":{"_index":".argus-dashboards","_index":"argus-events","_id":"1"}}\n',
    // A document that is missing would make the next action the document.
    '{"index":{"_index":".argus-dashboards"}}\n'
  ]) {
    refused('POST', '/_bulk', bad, ndjson);
    refused('POST', '/argus-events/_bulk', bad, ndjson);
  }
  const twice = '{"delete":{"_index":"argus-events","_index":".argus-dashboards","_id":"1"}}\n';
  assert.equal(ask('POST', '/_bulk', twice, ndjson).body, '{"delete":{"_index":".argus-dashboards","_id":"1"}}\n');
  // A path index is written into each line, so the line cannot be read otherwise.
  assert.match(
    ask('POST', '/.argus-dashboards/_bulk', '{"delete":{"_id":"1"}}\n', ndjson).body,
    /"_index":"\.argus-dashboards"/
  );
  refused('POST', '/.argus-dashboards/_bulk', '{"delete":{"_index":"argus-events","_id":"1"}}\n', ndjson);

  assert.ok(ask('POST', '/_mget', { docs: [{ _index: '.argus-dashboards', _id: 'a' }] }));
  refused('POST', '/_mget', { docs: [{ _index: 'argus-events', _id: 'a' }] });
  refused('POST', '/_mget', { docs: [{ _id: 'a' }] });
});

test('index and alias requests stay with the saved objects', () => {
  const add = (index, alias) => ({ actions: [{ add: { index, alias } }] });
  assert.ok(ask('POST', '/_aliases', add('.argus-dashboards_2', '.argus-dashboards')));
  for (const body of [
    add('argus-events-v7', '.argus-dashboards'),
    add('.argus-dashboards_1', 'argus-events'),
    add('*', '.argus-dashboards'),
    { actions: [{ remove: { index: 'argus-events-v7', alias: 'argus-events' } }] },
    { actions: [{ remove_index: { index: 'argus-events-v7' } }] },
    { actions: [{ add: { indices: ['argus-events-v7'], alias: '.argus-dashboards' } }] },
    { actions: [{ add: { index: '.argus-dashboards_1', alias: '.argus-dashboards', is_write_index: true } }] }
  ]) {
    refused('POST', '/_aliases', body);
  }
  assert.ok(
    ask('PUT', '/.argus-dashboards_1', { mappings: {}, settings: { number_of_shards: 1, auto_expand_replicas: '0-1' } })
  );
  refused('PUT', '/.argus-dashboards_1', { aliases: { 'argus-events': {} } });
  refused('PUT', '/.argus-dashboards_1', { settings: { number_of_shards: 500 } });
  refused('PUT', '/.argus-dashboards_1', { settings: { index: { number_of_shards: 500 } } });
  refused('DELETE', '/.argus-dashboards_1');
  refused('PUT', '/.argus-dashboards_1/_settings', {});
});

test('paths that another reader could take for something else are refused', () => {
  for (const path of [
    '/argus-events%2F_doc%2F1',
    '/.argus-dashboards/../argus-events/_doc/1',
    '/.argus-dashboards/%2e%2e/argus-events',
    '/.argus-dashboards,argus-events/_doc/1',
    '/.argus-dashboards%2Cargus-events/_doc/1',
    '/%3Cargus-events%3E/_doc/1',
    '//argus-events/_doc/1',
    '/.argus-dashboards//_doc/1',
    '/.argus-dashboards*/_doc/1',
    '/.argus-dashboards/_doc/a%252Fb',
    '/.argus-dashboards/_doc/a%2Fb',
    '/.argus-dashboards/_doc/..',
    '/.argus-dashboards/_doc/a%00',
    '/.argus-dashboards/_doc/%ff',
    '/.ARGUS-dashboards/_doc/1',
    '/.argus-dashboards_1x/_doc/1',
    'http://opensearch:9200/argus-events/_doc/1'
  ]) {
    refused('DELETE', path);
    refused('PUT', path, {});
  }
  assert.equal(
    ask('GET', '/.argus-dashboards/_doc/config%3A%3Ccurrent_user%3E_3.10.0').path,
    '/.argus-dashboards/_doc/config%3A%3Ccurrent_user%3E_3.10.0'
  );
  // The body in a parameter, a pipeline, a parameter given twice.
  refused('GET', '/argus-events/_search?source=%7B%7D&source_content_type=application/json', { query: week });
  refused('POST', '/argus-events/_search?scroll=1m', { query: week });
  refused('POST', '/argus-events/_search?size=10000', { query: week });
  refused('POST', '/argus-events/_search?q=*', { query: week });
  refused('POST', '/argus-events/_search?search_pipeline=x', { query: week });
  refused('PUT', '/.argus-dashboards/_doc/1?pipeline=x', {});
  refused('GET', '/.argus-dashboards/_doc/1?refresh=true&refresh=false');
  // Other encodings of a body than the one that is checked.
  refused('POST', '/argus-events/_search', { query: week }, { contentType: 'application/yaml' });
  refused('POST', '/argus-events/_search', { query: week }, { contentType: 'application/smile' });
  refused('POST', '/argus-events/_search', '{"query":', {});
});

test('scrolls are those of the saved objects', () => {
  const scrolls = new Set(['known']);
  assert.ok(
    ask('POST', '/.argus-dashboards/_search?scroll=1m', { query: { match_all: {} } }, { scrolls }).issuesScroll
  );
  assert.ok(ask('POST', '/_search/scroll', { scroll: '1m', scroll_id: 'known' }, { scrolls }));
  assert.ok(ask('GET', '/_search/scroll/known?scroll=1m', undefined, { scrolls }));
  refused('GET', '/_search/scroll/other?scroll=1m', undefined, { scrolls });
  refused('GET', '/_search/scroll/known', { scroll_id: 'other' }, { scrolls });
  refused('DELETE', '/_search/scroll/_all', undefined, { scrolls });
  refused('POST', '/_search/scroll', { scroll: '1m', scroll_id: 'other' }, { scrolls });
  refused('DELETE', '/_search/scroll', { scroll_id: ['known', '_all'] }, { scrolls });
  refused('DELETE', '/_search/scroll', { scroll_id: [] }, { scrolls });
});

test('a search of the events is bounded and hides what the public search hides', () => {
  const sent = ask('POST', '/argus-events/_search?rest_total_hits_as_int=true&timeout=1h', { query: week, size: 0 });
  assert.equal(sent.kind, 'events');
  assert.match(sent.path, /cancel_after_time_interval=12000ms/);
  assert.doesNotMatch(sent.path, /[?&]timeout=/);
  const body = JSON.parse(sent.body);
  assert.equal(body.timeout, '10000ms');
  assert.deepEqual(body.query.bool.must_not, [
    { terms: { kind: [3, 30000, 39089] } },
    { range: { expiration: { lte: NOW / 1000 } } }
  ]);
  // The kinds of the public search: follow lists and `LIST_KINDS`.
  const source = (path) => fs.readFileSync(new URL(`../../crates/${path}`, import.meta.url), 'utf8');
  const [, lists] = /LIST_KINDS: \[u16; 2\] = \[([\d_, ]+)\]/.exec(source('argus-query/src/lib.rs'));
  assert.deepEqual(
    lists.split(',').map((kind) => Number(kind.replaceAll('_', ''))),
    [30000, 39089]
  );
  assert.match(source('argus-os/src/translate.rs'), /HIDDEN_KINDS: \[u16; 3\]/);
  // Dates of Dashboards are the seconds of the index.
  assert.deepEqual(body.query.bool.must, [{ range: { created_at: { gte: NOW / 1000 - 7 * DAY, lte: NOW / 1000 } } }]);

  badSearch({ query: { match_all: {} } });
  badSearch({ query: { bool: { should: [week, { match_all: {} }] } } });
  badSearch({ query: { bool: { must_not: [week] } } });
  badSearch({ query: { range: { created_at: { lte: 'now' } } } });
  badSearch({ query: { range: { created_at: { gte: '2001-01-01T00:00:00Z' } } } });
  badSearch({ size: 501 });
  badSearch({ size: 100, from: 5_000 });
  // The suggestions of the filter editor have no time range, but stop early.
  const suggested = search({ query: { bool: { filter: [] } }, terminate_after: 100_000 });
  assert.equal(suggested.terminate_after, 100_000);
  assert.equal(suggested.query.bool.filter[0].range.created_at.gte, NOW / 1000 - 7 * DAY);
  const hits = search({ size: 10, _source: { includes: ['*'] } });
  assert.ok(hits._source.excludes.includes('sources') && hits._source.excludes.includes('judge'));
});

test('no script, lookup or unknown query gets through', () => {
  const script = { source: 'while (true) {}' };
  for (const body of [
    { script_fields: { x: { script } } },
    { derived: { x: { type: 'long', script } } },
    { sort: [{ _script: { type: 'number', script } }] },
    { aggs: { x: { terms: { script } } } },
    { aggs: { x: { terms: { field: 'kind', script } } } },
    { aggs: { x: { date_histogram: { field: 'created_at', script, fixed_interval: '1d' } } } },
    { aggs: { x: { scripted_metric: { map_script: script } } } },
    { aggs: { x: { global: {}, aggs: { y: { terms: { field: 'kind' } } } } } },
    { aggs: { x: { top_hits: { size: 100 } } } },
    { aggs: { x: { significant_text: { field: 'content' } } } },
    { pit: { id: 'x' } },
    { suggest: {} },
    { rescore: {} },
    { knn: {} },
    { ext: {} },
    { profile: true }
  ]) {
    badSearch(body);
  }
  const under = (query) => badSearch({ query: { bool: { filter: [week, query] } } });
  under({ script: { script } });
  under({ script_score: { query: { match_all: {} }, script } });
  under({ function_score: { query: { match_all: {} } } });
  under({ wrapper: { query: 'eyJtYXRjaF9hbGwiOnt9fQ==' } });
  under({ percolate: { field: 'query', index: 'argus-live', id: '1' } });
  under({ terms: { pubkey: { index: 'argus-mirror-state', id: '1', path: 'x' } } });
  under({ terms_set: { tag: { terms: ['a'], minimum_should_match_script: script } } });
  under({ query_string: { query: 'created_at:[0 TO *]' } });
  under({ bool: { should: [{ bool: { filter: [{ wrapper: { query: '' } }] } }] } });
  let deep = { match_all: {} };
  for (let i = 0; i < 60; i++) deep = { bool: { must: [deep] } };
  under(deep);
});

test('aggregations are counted before they run, and never rank users', () => {
  for (const field of ['pubkey', 'id', '_id', '_index', 'content', 'tag', 'mention', 'constructor']) {
    badSearch({ aggs: { x: { terms: { field } } } });
    badSearch({ aggs: { x: { cardinality: { field } } } });
    badSearch({ sort: [{ [field]: 'asc' }] });
  }
  badSearch({ aggs: { x: { terms: { field: 'kind', size: 10_000 } } } });
  badSearch({ aggs: { x: { date_histogram: { field: 'created_at', fixed_interval: '1s' } } } });
  badSearch({ aggs: { x: { date_histogram: { field: 'created_at', fixed_interval: '1ms' } } } });
  badSearch({ aggs: { x: { histogram: { field: 'len', interval: 1 } } } });
  const nested = (n, inner) =>
    n === 0 ? inner : { x: { terms: { field: 'lang', size: 100 }, aggs: nested(n - 1, inner) } };
  badSearch({ aggs: nested(2, { y: { terms: { field: 'client', size: 5 } } }) });
  badSearch({ aggs: nested(4, { y: { terms: { field: 'client', size: 5 } } }) });
  badSearch({ aggs: Object.fromEntries(Array.from({ length: 13 }, (_, i) => [i, { terms: { field: 'kind' } }])) });

  const { aggs } = search({
    aggs: {
      time: {
        date_histogram: {
          field: 'created_at',
          calendar_interval: '1d',
          time_zone: 'Asia/Tokyo',
          min_doc_count: 0,
          extended_bounds: { min: 0, max: NOW * 10 }
        },
        aggs: { kinds: { terms: { field: 'kind', size: 5 } } }
      }
    }
  });
  const { date_histogram: time } = aggs.time;
  assert.deepEqual([time.field, time.value_type, time.time_zone], [undefined, 'date', 'Asia/Tokyo']);
  assert.match(time.script.source, /^doc\['created_at'\]\.value \* 1000L$/);
  // Empty buckets are not filled in outside the range.
  assert.deepEqual(time.extended_bounds, { min: NOW - 7 * DAY * 1000, max: NOW });
  assert.equal(aggs.time.aggs.kinds.terms.size, 5);
});

test('bot is the list of authors, everywhere a query may stand', () => {
  const keys = ['a'.repeat(64)];
  const filters = { bot: { bool: { should: [{ match: { bot: true } }] } }, other: { match_phrase: { bot: 'false' } } };
  const body = { query: week, size: 0, aggs: { x: { filters: { filters } } } };
  assert.ok(ask('POST', '/argus-events/_search', body).needsBots);
  const sent = search(body, { bots: keys }).aggs.x.filters.filters;
  assert.deepEqual(sent.bot.bool.should, [{ terms: { pubkey: keys } }]);
  assert.deepEqual(sent.other, { bool: { must_not: [{ terms: { pubkey: keys } }] } });
  badSearch({ query: { bool: { filter: [week, { term: { bot: 1 } }] } } });

  const profile = (content, pubkey = keys[0]) => ({ _source: { event: { pubkey, content } } });
  assert.deepEqual(botsOf(['{"bot":true}', '{"bot":"true"}', '{"bot":1}', 'bot', 'null'].map((c) => profile(c))), keys);
  assert.deepEqual(botsOf([profile('{"bot":true}', 'x')]), []);
});

test('the fields Dashboards sees', () => {
  const answer = {
    fields: Object.fromEntries(['created_at', 'kind', 'pubkey', 'seq', 'event', 'emb'].map((n) => [n, {}]))
  };
  const { fields } = fieldCaps(answer);
  assert.deepEqual(Object.keys(fields), ['created_at', 'bot', 'kind', 'pubkey']);
  assert.equal(fields.created_at.date.aggregatable, true);
  assert.equal(fields.pubkey.keyword.aggregatable, false);
  assert.ok(!FIELDS.id.count && !FIELDS.pubkey.count);
});

test('a number that is not finite does not switch a limit off', () => {
  const huge = (gte) =>
    `{"size":0,"query":{"range":{"created_at":{"gte":${gte}}}},"aggs":{"x":{"date_histogram":{"field":"created_at","fixed_interval":"1s"}}}}`;
  for (const gte of ['1e999', '-1e999', `"${'9'.repeat(400)}"`, '1e300', '{"a":1}', '[1]', 'true']) {
    refused('POST', '/argus-events/_search', huge(gte));
  }
});

test('options that size memory are not sent on', () => {
  const under = (query) => badSearch({ query: { bool: { filter: [week, query] } } });
  under({ regexp: { client: { value: '.*a.{30}', max_determinized_states: 2_147_483_647 } } });
  under({ fuzzy: { client: { value: 'a', max_expansions: 1_000_000 } } });
  under({ match_phrase_prefix: { content: { query: 'a', max_expansions: 1_000_000 } } });
  under({ terms: { boost: { index: 'argus-mirror-state', id: '1', path: 'x' } } });
  under({ term: { client: { value: { a: 1 } } } });
  badSearch({ aggs: { x: { percentiles: { field: 'len', hdr: { number_of_significant_value_digits: 5 } } } } });
  badSearch({ aggs: { x: { percentiles: { field: 'len', tdigest: { compression: 1e9 } } } } });
  badSearch({ aggs: { x: { cardinality: { field: 'client', precision_threshold: 40_000 } } } });
  const sent = search({ query: { bool: { filter: [week, { regexp: { client: 'a.*' } }] } } });
  assert.deepEqual(sent.query.bool.must[0].bool.filter[1], {
    regexp: { client: { value: 'a.*', max_determinized_states: 1_000 } }
  });
  // A sketch weighs more than a count, and branches add up.
  const under100 = (aggs) => ({ x: { terms: { field: 'lang', size: 100 }, aggs } });
  assert.ok(search({ aggs: under100({ y: { cardinality: { field: 'client' } } }) }));
  badSearch({
    aggs: under100({ y: { terms: { field: 'client', size: 40 }, aggs: { z: { percentiles: { field: 'len' } } } } })
  });
  const minutes = { date_histogram: { field: 'created_at', fixed_interval: '5m' } };
  assert.ok(search({ aggs: { a: minutes, b: minutes } }));
  badSearch({ aggs: { a: minutes, b: minutes, c: minutes } });
  assert.equal(search({ aggs: { x: { terms: { field: 'kind', min_doc_count: 0 } } } }).aggs.x.terms.min_doc_count, 1);
});

test('bot is used a few times only, and a search has a bounded number of queries', () => {
  const many = (n, query) => ({ query: { bool: { filter: [week], should: Array(n).fill(query) } } });
  assert.ok(search(many(4, { term: { bot: true } })));
  badSearch(many(5, { term: { bot: true } }));
  assert.ok(search(many(400, { term: { lang: 'ja' } })));
  badSearch(many(600, { term: { lang: 'ja' } }));
});

test('dates are read as a date field reads them', () => {
  const read = (range) =>
    search({ query: { bool: { filter: [{ range: { created_at: range } }] } } }).query.bool.must[0].bool.filter[0].range
      .created_at;
  const at = (text) => Date.parse(text) / 1000;
  const zone = { time_zone: 'Asia/Tokyo' };
  assert.deepEqual(read({ gte: '2026-01-05', lte: '2026-01-05', ...zone }), {
    gte: at('2026-01-05T00:00:00+09:00'),
    lte: at('2026-01-05T23:59:59+09:00')
  });
  assert.equal(read({ gte: '2026-01-05T06:00:00', ...zone }).gte, at('2026-01-05T06:00:00+09:00'));
  assert.equal(read({ gte: '2026-01-05T06:00:00Z', ...zone }).gte, at('2026-01-05T06:00:00Z'));
  assert.equal(read({ gte: '2026-01-05T06:00:00.250Z' }).gte, at('2026-01-05T06:00:01Z'));
  assert.equal(read({ gte: '2026-01-05T06:00:00-05:00' }).gte, at('2026-01-05T11:00:00Z'));
  assert.equal(read({ gte: '2025-12', lt: '2026-01' }).lt, at('2026-01-01T00:00:00Z'));
  assert.equal(read({ gt: '2026-01-04', ...zone }).gt, at('2026-01-04T23:59:59+09:00'));
  // Summer time starts on 2025-03-30 in Berlin.
  assert.equal(
    read({ gte: '2025-03-30', lte: '2025-03-30', time_zone: 'Europe/Berlin' }).lte,
    at('2025-03-30T23:59:59+02:00')
  );
  assert.equal(
    read({ gte: at('2026-01-05T00:00:00Z') * 1000, format: 'epoch_millis' }).gte,
    at('2026-01-05T00:00:00Z')
  );
  for (const bad of ['2026-02-30', '2026-13', '20260105x', 'yesterday', 'now/d']) {
    badSearch({ query: { range: { created_at: { gte: bad } } } });
  }
  badSearch({ query: { range: { created_at: { gte: '2026-01-05', time_zone: 'Mars/Base' } } } });
});

test('one document is seen by its id, but nobody is counted', () => {
  const ids = { ids: { values: ['a'.repeat(64)] } };
  const sent = JSON.parse(ask('POST', '/argus-events/_search', { query: ids }).body);
  assert.equal(sent.query.bool.filter[0].range.created_at.gte, 0);
  // The page of one document names the index behind the alias. Every version of it means the alias.
  assert.match(ask('POST', '/argus-events-v7/_search', { query: ids }).path, /^\/argus-events\/_search\?/);
  for (const other of ['argus-events-v7,x', 'argus-events-v*', 'argus-events-v', 'argus-events-old']) {
    refused('POST', `/${other}/_search`, { query: ids });
  }
  refused('GET', '/argus-events-v7/_field_caps?fields=*');
  refused('POST', '/argus-events/_search', { query: ids, aggs: { x: { terms: { field: 'kind' } } } });
  refused('POST', '/argus-events/_search', { query: { bool: { should: [ids] } } });
  // Filters may be named anything.
  assert.ok(
    search({
      aggs: { script: { filters: { filters: { 'hashtag:javascript': { match: { hashtag: 'javascript' } } } } } }
    })
  );
  for (const query of [
    { term: { pubkey: 'a' } },
    { bool: { should: [{ terms: { pubkey: ['a'] } }] } },
    ids,
    { query_string: { query: 'pubkey:a' } },
    { query_string: { query: 'a', fields: ['pubkey^2'] } }
  ]) {
    badSearch({ aggs: { x: { filters: { filters: { a: query } } } } });
    badSearch({ aggs: { x: { filter: query } } });
  }
  // To look at the posts of one author is a search, not a count of authors.
  assert.ok(search({ query: { bool: { filter: [week, { term: { pubkey: 'a' } }] } } }));
});

test('a search of the saved objects stays with them', () => {
  const lookup = { terms: { a: { index: 'argus-events', id: '1', path: 'x' } } };
  refused('POST', '/.argus-dashboards/_search', { query: lookup });
  refused('POST', '/.argus-dashboards/_count', { query: lookup });
  refused('POST', '/.argus-dashboards/_update_by_query', { query: lookup });
  refused('POST', '/.argus-dashboards/_search', { query: { script: { script: '1' } } });
  refused('GET', '/.argus-dashboards/_search?scroll=1d');
  assert.ok(ask('POST', '/.argus-dashboards/_count', { query: { match_all: {} } }));
});

test('no pattern makes a large automaton in the heap of the live search', () => {
  const filter = (query) => ({ query: { bool: { filter: [week, query] } } });
  const nested = `${'('.repeat(30)}a${'+)'.repeat(30)}`;
  const patterns = [
    '((a{1000}){1000}){1000}',
    '(aa)*&(aaa)*&(aaaaa)*',
    nested,
    'a+++++++',
    '~(a.*b)',
    '<1-9999>',
    '"a"'
  ];
  for (const pattern of patterns) {
    badSearch(filter({ regexp: { client: pattern } }));
    badSearch(filter({ regexp: { client: { value: pattern } } }));
    badSearch(filter({ query_string: { query: `client:/${pattern}/` } }));
    badSearch({ aggs: { x: { terms: { field: 'client', include: pattern } } } });
    badSearch({ aggs: { x: { terms: { field: 'client', exclude: pattern } } } });
    refused('POST', '/.argus-dashboards/_search', { query: { regexp: { type: pattern } } });
    refused('POST', '/.argus-dashboards/_count', { query: { query_string: { query: `/${pattern}/` } } });
    refused('POST', '/.argus-dashboards/_update_by_query', { query: { regexp: { type: pattern } } });
  }
  const long = '*'.repeat(20_000);
  for (const type of ['wildcard', 'prefix', 'fuzzy', 'regexp']) badSearch(filter({ [type]: { client: long } }));
  badSearch(filter({ term: { client: { value: long, case_insensitive: true } } }));
  badSearch(filter({ query_string: { query: '*'.repeat(1_500) } }));
  badSearch(filter({ query_string: { query: 'a~ '.repeat(300) } }));
  badSearch(filter({ bool: { should: Array(200).fill({ regexp: { client: 'a.*' } }) } }));
  refused('POST', '/.argus-dashboards/_search', { query: { wildcard: { type: long } } });
  // The same length in every form, and none for a list of values.
  for (const [length, takes] of [
    [200, search],
    [201, badSearch]
  ]) {
    const text = 'a'.repeat(length);
    takes({ aggs: { x: { terms: { field: 'client', include: text } } } });
    takes({ aggs: { x: { terms: { field: 'client', exclude: text } } } });
    for (const type of ['wildcard', 'prefix', 'fuzzy', 'regexp']) takes(filter({ [type]: { client: text } }));
    takes(filter({ query_string: { query: `/${'a '.repeat(99)}${'a'.repeat(length - 200)}/` } }));
    search({ aggs: { x: { terms: { field: 'client', include: [text] } } } });
  }
  // What Dashboards and a person write: suggestions escape every sign and add `.*`.
  search({ aggs: { x: { terms: { field: 'client', include: 'a\\{1\\}\\&\\+.*' } } } });
  search({ aggs: { x: { terms: { field: 'client', include: ['a{1}', 'b'] } } } });
  search(filter({ regexp: { client: '(web|app)-[0-9]+' } }));
  search(filter({ query_string: { query: 'client:/am.*/ and hashtag:nost*' } }));
  search(
    filter({ query_string: { query: 'len:{1 TO 5} AND (lang:ja OR -kind:7) AND _exists_:client "a: {b}" a\\:b' } })
  );
});

test('fields go by their full names', () => {
  const author = 'a'.repeat(64);
  const words = [
    { query_string: { query: `pub\\*:${author}` } },
    { query_string: { query: `pubke\\y:${author}` } },
    { query_string: { query: `pubkey :${author}` } },
    { query_string: { query: `/"/ pubkey:${author} /"/` } },
    { query_string: { query: author, fields: ['pub*'] } },
    { query_string: { query: author, default_field: 'p*' } },
    { simple_query_string: { query: author, fields: ['pub*'] } },
    { multi_match: { query: author, fields: ['p*y'] } },
    { multi_match: { query: author, fields: ['pubkey^2'] } }
  ];
  for (const query of words) badSearch({ aggs: { x: { filters: { filters: { a: query } } } } });
  for (const field of ['**', '*^1', 'emb', 'sources']) {
    badSearch({ query: { bool: { filter: [week, { multi_match: { query: 'x', fields: [field] } }] } } });
  }
  search({ query: { bool: { filter: [week, { multi_match: { query: author, fields: ['pubkey', 'content^2'] } }] } } });
});

test('a search of the saved objects hides no query and keeps no scroll', () => {
  for (const query of [
    { wrapper: { query: 'e30=' } },
    { more_like_this: { like: [{ _index: 'argus-events', _id: '1' }] } },
    { percolate: { field: 'q', index: 'argus-events', id: '1' } },
    { geo_shape: { a: { indexed_shape: { index: 'argus-events', id: '1' } } } }
  ]) {
    refused('POST', '/.argus-dashboards/_search', { query: { bool: { filter: [query] } } });
  }
  const scrolls = new Set(['abc']);
  ask('GET', '/_search/scroll/abc?scroll=15m', undefined, { scrolls });
  refused('GET', '/_search/scroll/abc?scroll=24h', undefined, { scrolls });
  refused('POST', '/_search/scroll', { scroll: '24h', scroll_id: 'abc' }, { scrolls });
});

test('empty buckets are not filled in outside the range', () => {
  const days = (offset) => ({ aggs: { x: { date_histogram: { field: 'created_at', fixed_interval: '1d', offset } } } });
  search(days('+6h'));
  for (const offset of ['+100000d', '-1d', '24h', 'x']) badSearch(days(offset));
  const sizes = (missing) => ({ aggs: { x: { histogram: { field: 'spam', interval: 10, missing } } } });
  search(sizes(0));
  for (const missing of [-1e15, 101, 'x']) badSearch(sizes(missing));
});

const unauthorized = (run, what) =>
  assert.throws(run, (error) => error instanceof Refused && error.status === 401, what);

test('only the two accounts of Dashboards and a token with a verified address go on', () => {
  const basic = (text) => `Basic ${btoa(text)}`;
  const HEADER = { alg: 'RS256' };
  const encoded = (value) => Buffer.from(JSON.stringify(value)).toString('base64url');
  const bearer = (claims, scheme = 'Bearer', header = HEADER) =>
    `${scheme} ${encoded(header)}.${Buffer.from(typeof claims === 'string' ? claims : JSON.stringify(claims)).toString('base64url')}.c2ln`;
  for (const good of [
    basic('argus-dashboards:x'),
    basic('argus-emergency:x:y'),
    bearer({ email_verified: true, exp: 1 }),
    bearer({ email_verified: true, exp: 1 }, 'bearer')
  ])
    checkCaller(good);
  for (const bad of [
    undefined,
    '',
    'Basic',
    'Basic ',
    'Basic %%%',
    basic('argus-serve:x'),
    basic('argus-admin:x'),
    basic('argus-dashboards2:x'),
    basic(' argus-dashboards:x'),
    basic('admin:admin'),
    bearer({}),
    bearer({ email_verified: true }),
    bearer({ email_verified: true, exp: '1' }),
    bearer({ email_verified: true, exp: 1 }, 'Bearer', {}),
    bearer({ email_verified: true, exp: 1 }, 'Bearer', { alg: 'PS256' }),
    bearer({ email_verified: true, exp: 1 }, 'Bearer', { alg: 'HS256' }),
    bearer({ email_verified: false, exp: 1 }),
    bearer({ email_verified: 'true', exp: 1 }),
    bearer({ email_verified: 1, exp: 1 }),
    bearer([true]),
    bearer('null'),
    bearer('not json'),
    'Bearer x',
    'Bearer x.y.z',
    `${bearer({ email_verified: true, exp: 1 })}, ${basic('argus-serve:x')}`,
    `Negotiate ${btoa('argus-dashboards:x')}`,
    `ApiKey ${btoa('argus-dashboards:x')}`
  ])
    unauthorized(() => checkCaller(bad), String(bad));
  checkCaller(basic('argus-emergency:x'), true);
  unauthorized(() => checkCaller(bearer({ email_verified: true, exp: 1 }), true), 'a token in an emergency');
});

test('a session needs the role of the group', () => {
  checkRole({ user_name: 'someone', roles: ['own_index', 'argus_dashboards_user'] });
  checkRole({ user_name: 'argus-dashboards', roles: ['argus_dashboards_server'] });
  checkRole({ user_name: 'argus-emergency', roles: ['argus_dashboards_user'] });
  for (const bad of [
    {},
    { user_name: 'someone' },
    { user_name: 'someone', roles: [] },
    { user_name: 'someone', roles: ['argus_admin', 'argus_dashboards_users'] },
    { user_name: 'argus_dashboards_user', roles: null }
  ])
    unauthorized(() => checkRole(bad), JSON.stringify(bad));
});

test('of the security plugin only who the caller is and what the page needs', () => {
  assert.equal(ask('GET', '/_plugins/_security/authinfo').kind, 'caller');
  for (const path of ['dashboardsinfo', 'api/account', 'api/permissionsinfo'])
    ask('GET', `/_plugins/_security/${path}`);
  for (const method of ['POST', 'PUT', 'PATCH', 'DELETE'])
    for (const path of ['authinfo', 'dashboardsinfo', 'api/account', 'api/permissionsinfo'])
      refused(method, `/_plugins/_security/${path}`, {});
  for (const path of [
    '_plugins/_security/api',
    '_plugins/_security/account',
    '_plugins/_security/api/account/argus-admin',
    '_plugins/_security/api/internalusers',
    '_plugins/_security/api/roles/argus_admin',
    '_plugins/_security/api/authtoken',
    '_plugins/_security/api/cache',
    '_plugins/_security/api/ssl/certs',
    '_plugins/_security/authinfo/x',
    '_plugins/_security/authinfo%2F..%2Fapi',
    '_plugins/_security/health',
    '_plugins/_security/tenantinfo',
    '_plugins/_security/whoami',
    '_opendistro/_security/authinfo',
    '_opendistro/_security/api/roles',
    '.opendistro_security/_search',
    '.opendistro_security/_doc/config'
  ])
    for (const method of ['GET', 'POST', 'PUT', 'DELETE'])
      refused(method, `/${path}`, method === 'GET' ? undefined : {});
});
