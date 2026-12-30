import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Controller, MAX_LIST } from '../src/lib/controller.svelte';
import { RateGate } from '../src/lib/ratelimit';
import type { Expr } from '../src/lib/types';
import { answer, ev, fakeSockets, relaySockets, type FakeWS } from './fakews';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const rel = (e: Expr): Expr => ({
  type: 'and',
  children: [e, { type: 'predicate', predicate: { type: 'sort', value: 'relevance' } }]
});
// Relevance order runs over one-shot REQ pages (v3 §5); newest order over the REQ timeline.
const ASTS: Record<string, Expr> = {
  '猫 per_author:1': {
    type: 'and',
    children: [w('猫'), { type: 'predicate', predicate: { type: 'per_author', value: 1 } }]
  },
  猫: rel(w('猫')),
  犬: rel(w('犬')),
  '猫 sort:relevance': rel(w('猫')),
  '犬 sort:relevance': rel(w('犬')),
  '猫 offset:990': {
    type: 'and',
    children: [
      w('猫'),
      { type: 'predicate', predicate: { type: 'sort', value: 'relevance' } },
      { type: 'predicate', predicate: { type: 'offset', value: 990 } }
    ]
  },
  'a OR b': { type: 'or', children: [w('a'), w('b')] },
  '猫 offset:5': {
    type: 'and',
    children: [w('猫'), { type: 'predicate', predicate: { type: 'offset', value: 5 } }]
  },
  '猫 offset:0': {
    type: 'and',
    children: [w('猫'), { type: 'predicate', predicate: { type: 'offset', value: 0 } }]
  },
  'a OR b live:false': {
    type: 'or',
    children: [
      w('a'),
      { type: 'and', children: [w('b'), { type: 'predicate', predicate: { type: 'live', value: false } }] }
    ]
  },
  'a OR b live:true': {
    type: 'or',
    children: [
      w('a'),
      { type: 'and', children: [w('b'), { type: 'predicate', predicate: { type: 'live', value: true } }] }
    ]
  }
};

type Handler = (url: string, body: Record<string, unknown>, signal: AbortSignal) => Promise<Response> | Response;
let calls: { url: string; body: Record<string, unknown> }[] = [];
let handler: Handler;
const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...headers } });

function make(sockets: FakeWS[] = []) {
  const fake = fakeSockets();
  const c = new Controller({
    gate: new RateGate(1000, 1000, undefined, null),
    websocketCtor: class extends fake.ctor {
      constructor(url: string) {
        super(url);
        sockets.push(fake.sockets.at(-1) as FakeWS);
      }
    },
    // the COUNT socket is its own: the tests play the REQ socket only
    countWebsocketCtor: fakeSockets().ctor,
    wsUrl: () => 'ws://x/'
  });
  c.limitation = {
    max_limit: 100,
    default_limit: 20,
    max_subscriptions: 8,
    max_subid_length: 64,
    max_message_length: 65536,
    search_live_opt_in: false,
    search_live_access: 'anyone',
    ws_max_lifetime: 3600
  };
  return c;
}

/** A controller whose relay answers every REQ through `respond` (see relaySockets). */
function makeRelay(respond: Parameters<typeof relaySockets>[0]) {
  const relay = relaySockets(respond);
  const c = new Controller({
    gate: new RateGate(1000, 1000, undefined, null),
    websocketCtor: relay.ctor,
    countWebsocketCtor: fakeSockets().ctor,
    wsUrl: () => 'ws://x/'
  });
  c.limitation = {
    max_limit: 100,
    default_limit: 20,
    max_subscriptions: 8,
    max_subid_length: 64,
    max_message_length: 65536,
    search_live_opt_in: false,
    search_live_access: 'anyone',
    ws_max_lifetime: 3600
  };
  return { c, requests: relay.requests, sockets: relay.sockets };
}

beforeEach(() => {
  calls = [];
  handler = (url, body) => {
    if (url === '/api/query/parse') {
      const ast = ASTS[body.q as string];
      return ast
        ? json(200, { grammar_version: 10, ast, canonical: body.q, warnings: [] })
        : json(400, { code: 'syntax', message: 'x', span: { start: 0, end: 1 } });
    }
    // searches never use HTTP (v3 §5)
    return json(404, { code: 'not_found' });
  };
  vi.stubGlobal('location', { protocol: 'http:', host: 'x' });
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    const body = JSON.parse(init.body as string) as Record<string, unknown>;
    calls.push({ url, body });
    return handler(url, body, init.signal as AbortSignal);
  });
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe('search version (T8b)', () => {
  it('a slow older search can never overwrite a newer one', async () => {
    let release: () => void = () => {};
    const held = new Promise<void>((r) => {
      release = r;
    });
    const { c, requests } = makeRelay(async (f, id) => {
      if (String(f.search).startsWith('猫')) {
        await held;
        return answer(id, [ev(1)]);
      }
      return answer(id, [ev(2)]);
    });
    c.input = '猫';
    const slow = c.search();
    await vi.waitFor(() => expect(requests.length).toBe(1));
    c.input = '犬';
    await c.search();
    release();
    await slow;
    expect(c.hits.map((h) => h.event.id)).toEqual([ev(2).id]);
    expect(c.executedQuery).toBe('犬 sort:relevance');
    expect(calls.some((x) => x.url === '/api/search')).toBe(false);
    c.dispose();
  });
});

it('a slow answer to the form is not cut off by the parse that waits for a pause in typing', async () => {
  vi.useFakeTimers();
  let release: () => void = () => {};
  handler = (_url, body, signal) =>
    new Promise((resolve, reject) => {
      signal.addEventListener('abort', () => reject(new DOMException('', 'AbortError')));
      const ast = ASTS[body.q as string];
      release = () => resolve(json(200, { grammar_version: 10, ast, canonical: body.q, warnings: [] }));
    });
  const c = make();
  c.setInput('a OR b');
  const parsed = c.ensureParsed();
  await vi.advanceTimersByTimeAsync(1_000);
  release();
  await parsed;
  expect(c.openForm().form.anyOf).toHaveLength(2);
  expect(calls).toHaveLength(1);
  c.dispose();
});

describe('relative date words (grammar 3, v3 §3)', () => {
  const day = (type: 'since' | 'until', date: string): Expr => {
    const [year, month, d] = date.split('-').map(Number) as [number, number, number];
    return { type: 'predicate', predicate: { type, value: { type: 'iso', value: { year, month, day: d } } } };
  };
  it('are resolved to JST days before parsing, and the box shows what ran', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(Date.UTC(2024, 2, 3, 15, 0, 0)); // Monday 2024-03-04 00:00 JST
    handler = (url, body) => {
      if (url === '/api/query/parse') {
        if (/今|日前|週/.test(body.q as string)) return json(400, { code: 'invalid_date', message: 'x' });
        const ast = rel({ type: 'and', children: [w('猫'), day('since', '2024-02-26'), day('until', '2024-03-03')] });
        return json(200, { grammar_version: 10, ast, canonical: body.q, warnings: [] });
      }
      return json(404, { code: 'not_found' });
    };
    const { c, requests } = makeRelay((_f, id) => answer(id, [ev(1)]));
    c.setInput('猫 since:先週 until:昨日 sort:relevance');
    await c.search();
    const parsed = calls.filter((x) => x.url === '/api/query/parse').map((x) => x.body.q);
    expect(parsed).toEqual(['猫 since:2024-02-26 until:2024-03-03 sort:relevance']);
    expect(c.input).toBe('猫 since:2024-02-26 until:2024-03-03 sort:relevance');
    expect(c.status).toBe('ready');
    expect(c.executedQuery).toBe('猫 since:2024-02-26 until:2024-03-03 sort:relevance');
    expect(requests[0]?.search).toBe('猫 since:2024-02-26 until:2024-03-03 sort:relevance');
    c.dispose();
  });

  it('an error in a draft with a relative date points at what was typed', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(Date.UTC(2024, 2, 3, 15, 0, 0));
    handler = (url, body) => {
      const q = body.q as string;
      const at = new TextEncoder().encode(q.slice(0, q.indexOf('abc'))).length;
      return json(400, { code: 'invalid_value', message: 'x', span: { start: at, end: at + 3 } });
    };
    const c = make();
    c.setInput('猫 since:今週 kind:abc');
    await c.parseNow('user');
    expect(c.parse.span).not.toBeNull();
    const span = c.parse.span as { start: number; end: number };
    expect(c.input.slice(span.start, span.end)).toBe('abc');
    c.dispose();
  });

  it('from the form presets become days when the form is applied', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(Date.UTC(2024, 2, 3, 15, 0, 0));
    const c = make();
    c.input = '猫';
    await c.ensureParsed();
    const { form, token } = c.openForm();
    form.since = [{ text: '今週' }];
    expect(c.applyForm(form, token)).toBe(true);
    expect(c.input).toBe('猫 sort:relevance since:2024-03-04');
    c.dispose();
  });
});

describe('newest order: one REQ, timeline (v3 §2)', () => {
  const open = async (sockets: FakeWS[]) => {
    await vi.waitFor(() => expect(sockets.length).toBe(1));
    const s = sockets[0] as FakeWS;
    s.open();
    await vi.waitFor(() => expect(s.reqs().length).toBe(1));
    return { s, req: s.reqs()[0] as [string, string, Record<string, unknown>] };
  };

  it('a newest search is one REQ (no live:true, no HTTP search); EOSE makes it ready; live posts join at the top', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    expect(c.status).toBe('loading');
    const { s, req } = await open(sockets);
    expect(req[2]).toEqual({ search: 'a OR b', limit: 20 });
    expect(calls.filter((x) => x.url === '/api/search')).toEqual([]);
    s.recv('EVENT', req[1], ev(2));
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    expect(c.status).toBe('ready');
    expect(c.hits.map((h) => h.event.content)).toEqual(['c2', 'c1']);
    expect(c.hasMore).toBe(false);
    expect(c.liveOn).toBe(true);
    s.recv('EVENT', req[1], ev(3));
    expect(c.hits.map((h) => h.event.content)).toEqual(['c3', 'c2', 'c1']);
    // scrolled down: new posts wait behind the button and the list does not move
    c.setAtTop(false);
    s.recv('EVENT', req[1], ev(4));
    expect(c.hits.length).toBe(3);
    expect(c.fresh.map((e) => e.content)).toEqual(['c4']);
    c.showFresh();
    expect(c.hits.map((h) => h.event.content)).toEqual(['c4', 'c3', 'c2', 'c1']);
    expect(c.fresh).toEqual([]);
    c.dispose();
  });

  it('the switch off: the same REQ, closed by the page at EOSE; a typed live: is dropped and ignored', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.keepLive = false;
    c.input = 'a OR b live:true';
    await c.search();
    expect(c.keepLive).toBe(false);
    expect(c.executedQuery).toBe('a OR b');
    const { s, req } = await open(sockets);
    expect(req[2]).toEqual({ search: 'a OR b', limit: 20 });
    expect(c.liveOn).toBe(false);
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    expect(c.status).toBe('ready');
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([['CLOSE', req[1]]]);
    // live:false in the box does not turn the switch off either
    c.keepLive = true;
    c.input = 'a OR b live:false';
    await c.search();
    expect(c.keepLive).toBe(true);
    expect(c.executedQuery).toBe('a OR b');
    expect(c.liveOn).toBe(true);
    c.dispose();
  });

  it('an expression at the 8-operator limit stays open too (nothing is appended to it)', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    ASTS['kind:1 kind:2 kind:3 kind:4 kind:5 kind:6 kind:7 kind:8'] = {
      type: 'and',
      children: [1, 2, 3, 4, 5, 6, 7, 8].map(
        (n) => ({ type: 'predicate', predicate: { type: 'kind', value: n } }) as Expr
      )
    };
    c.input = 'kind:1 kind:2 kind:3 kind:4 kind:5 kind:6 kind:7 kind:8';
    await c.search();
    const { req } = await open(sockets);
    expect(req[2].search).toBe('kind:1 kind:2 kind:3 kind:4 kind:5 kind:6 kind:7 kind:8');
    expect(c.liveOn).toBe(true);
    expect(c.liveNote).toBeNull();
    c.dispose();
  });

  it('an offset: page is closed at EOSE even when the switch goes on while it loads; offset:0 stays open', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.keepLive = false;
    c.input = '猫 offset:5';
    await c.search();
    const { s, req } = await open(sockets);
    await c.setLive(true);
    s.recv('EOSE', req[1]);
    expect(c.liveOn).toBe(false);
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([['CLOSE', req[1]]]);
    // the first page (offset:0) is what the server keeps open, as without offset:
    c.input = '猫 offset:0';
    await c.search();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const second = s.reqs()[1] as [string, string, Record<string, unknown>];
    s.recv('EOSE', second[1]);
    expect(c.liveOn).toBe(true);
    expect(c.liveState).toBe('live');
    c.dispose();
  });

  it('the switch off clears the note that live slots were full', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await open(sockets);
    s.recv('EOSE', req[1]);
    s.recv('CLOSED', req[1], 'live updates unavailable: subscription limit');
    expect(c.liveNote).toContain('リアルタイムの枠');
    await c.setLive(false);
    expect(c.liveNote).toBeNull();
    c.dispose();
  });

  it('live slots full on the server: the results stay ready and the page says no new posts will come', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await open(sockets);
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    s.recv('CLOSED', req[1], 'live updates unavailable: subscription limit');
    expect(c.status).toBe('ready');
    expect(c.hits.map((h) => h.event.content)).toEqual(['c1']);
    expect(c.liveState).toBe('idle');
    expect(c.liveNote).toContain('リアルタイムの枠');
    expect(s.reqs().length).toBe(1);
    c.dispose();
  });

  it('a refusal the page knows is told in its own words, before and after the first results', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const first = await open(sockets);
    first.s.recv('CLOSED', first.req[1], 'invalid: feed not found');
    expect(c.status).toBe('error');
    expect(c.error).toMatchObject({ key: 'feed_not_found', code: 'feed_not_found', status: 422, retry: 'manual' });
    expect(c.liveNote).toBeNull();
    c.dispose();

    const later: FakeWS[] = [];
    const d = make(later);
    d.input = 'a OR b';
    await d.search();
    const { s, req } = await open(later);
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    s.recv('CLOSED', req[1], 'invalid: feed not found');
    expect(d.status).toBe('ready');
    expect(d.liveNote).toContain('フィードが削除されたか変わった');
    d.dispose();
  });

  it('"もっと見る" asks for the page until the oldest post shown and drops ids it holds', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await open(sockets);
    s.recv('EVENT', req[1], ev(5));
    s.recv('EVENT', req[1], ev(4));
    s.recv('EOSE', req[1]);
    expect(c.hasMore).toBe(true);
    const more = c.more();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const page = s.reqs()[1] as [string, string, Record<string, unknown>];
    // until is inclusive: one more than the limit for the post of that second already shown
    expect(page[2]).toEqual({ search: 'a OR b', until: ev(4).created_at, limit: 3 });
    s.recv('EVENT', page[1], ev(4));
    s.recv('EVENT', page[1], ev(3));
    s.recv('EVENT', page[1], ev(2));
    s.recv('EOSE', page[1]);
    await more;
    expect(c.hits.map((h) => h.event.content)).toEqual(['c5', 'c4', 'c3', 'c2']);
    expect(c.hasMore).toBe(true);
    c.dispose();
  });

  it('a typed offset: places the first page only: older pages go on without it', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = '猫 offset:5';
    await c.search();
    const { s, req } = await open(sockets);
    expect(req[2]).toEqual({ search: '猫 offset:5', limit: 2 });
    s.recv('EVENT', req[1], ev(5));
    s.recv('EVENT', req[1], ev(4));
    s.recv('EOSE', req[1]);
    const more = c.more();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const page = s.reqs()[1] as [string, string, Record<string, unknown>];
    expect(page[2]).toEqual({ search: '猫', until: ev(4).created_at, limit: 3 });
    s.recv('EVENT', page[1], ev(3));
    s.recv('EVENT', page[1], ev(2));
    s.recv('EVENT', page[1], ev(1));
    s.recv('EOSE', page[1]);
    await more;
    expect(c.hits.map((h) => h.event.content)).toEqual(['c5', 'c4', 'c3', 'c2', 'c1']);
    expect(c.executedQuery).toBe('猫 offset:5');
    c.dispose();
  });

  it('per_author: a page with only the known post is not the end', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = '猫 per_author:1';
    await c.search();
    const { s, req } = await open(sockets);
    s.recv('EVENT', req[1], ev(9));
    s.recv('EVENT', req[1], ev(8));
    s.recv('EOSE', req[1]);
    const page = async (at: number, until: number, events: number[]) => {
      await vi.waitFor(() => expect(s.reqs().length).toBe(at + 1));
      const [, id, filter] = s.reqs()[at] as [string, string, Record<string, unknown>];
      expect(filter.until).toBe(until);
      for (const n of events) s.recv('EVENT', id, ev(n));
      s.recv('EOSE', id);
    };
    const more = c.more();
    await page(1, ev(8).created_at, [8]);
    await page(2, ev(8).created_at - 1, [3]);
    await more;
    expect(c.hits.map((h) => h.event.content)).toEqual(['c9', 'c8', 'c3']);
    expect(c.hasMore).toBe(true);
    const last = c.more();
    await page(3, ev(3).created_at, [3]);
    await page(4, ev(3).created_at - 1, []);
    await last;
    expect(c.hasMore).toBe(false);
    c.dispose();
  });

  it('a more() while a page loads (the automatic reading) shares that page: an export does not stop early', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await open(sockets);
    s.recv('EVENT', req[1], ev(9));
    s.recv('EVENT', req[1], ev(8));
    s.recv('EOSE', req[1]);
    // the automatic reading asks first, then the export starts while that page loads
    const auto = c.more();
    const all = c.loadAll();
    expect(c.more()).toBe(auto);
    // each page repeats the post of its `until` second (inclusive) and brings two older ones; the
    // last brings one
    let answered = 1;
    for (let oldest = 8; oldest > 1; oldest -= 2) {
      await vi.waitFor(() => expect(s.reqs().length).toBe(answered + 1));
      const page = s.reqs()[answered] as [string, string, Record<string, unknown>];
      answered += 1;
      for (let n = oldest; n >= Math.max(1, oldest - 2); n -= 1) s.recv('EVENT', page[1], ev(n));
      s.recv('EOSE', page[1]);
    }
    await auto;
    const result = await all;
    expect(result.complete).toBe(true);
    expect(result.loaded).toBe(9);
    c.dispose();
  });
});

describe('retries are bounded per operation (T42 T43)', () => {
  it('busy CLOSEDs of a relevance page give up after two automatic retries in total', async () => {
    vi.useFakeTimers();
    const { c, requests } = makeRelay((_f, id, n) => [
      ['CLOSED', id, n % 2 ? 'error: search busy' : 'rate-limited: initial request capacity']
    ]);
    c.input = '猫';
    const done = c.search();
    await vi.advanceTimersByTimeAsync(30_000);
    await done;
    expect(requests.length).toBe(3);
    expect(c.status).toBe('error');
    expect(c.error?.code).toBe('busy');
    expect(c.error?.retry).toBe('manual');
    c.dispose();
  });

  it('a page whose socket the server ends (busy, request budget, lifetime) is resent on a fresh socket', async () => {
    vi.useFakeTimers();
    let sockets: FakeWS[] = [];
    const made = makeRelay((_f, id, n) => {
      if (n > 0) return answer(id, [ev(1)]);
      // the server ends the socket instead of answering
      queueMicrotask(() => sockets[0]?.drop(1001));
      return new Promise<unknown[][]>(() => {});
    });
    sockets = made.sockets;
    const { c, requests } = made;
    c.input = '猫';
    const done = c.search();
    await vi.advanceTimersByTimeAsync(5_000);
    await done;
    expect(requests.length).toBe(2);
    expect(sockets.length).toBe(2);
    expect(c.error).toBe(null);
    expect(c.hits.map((h) => h.event.content)).toEqual(['c1']);
    c.dispose();
  });

  it('a rate-limited REQ is not retried automatically and holds every request for a minute', async () => {
    const { c, requests } = makeRelay((_f, id) => [['CLOSED', id, 'rate-limited: retry later']]);
    c.input = '猫';
    const before = Date.now();
    await c.search();
    expect(requests.length).toBe(1);
    expect(c.error?.code).toBe('rate_limited');
    expect(c.error?.retry).toBe('manual');
    expect(c.pauseUntil).toBeGreaterThanOrEqual(before + 60_000);
    c.dispose();
  });

  it('unknown CLOSED reasons are never shown: classed by their prefix', async () => {
    const { c } = makeRelay((_f, id) => [['CLOSED', id, 'unsupported: <b>SECRET</b>']]);
    c.input = '猫';
    await c.search();
    expect(c.error?.title).toBe('この検索は実行できません。');
    expect(JSON.stringify(c.error)).not.toContain('SECRET');
    c.dispose();
  });
});

describe('paging (T8 T9)', () => {
  it('relevance pages are REQs with offset:N; ids already shown are dropped; a short page ends the list', async () => {
    const pages = [[ev(1), ev(2)], [ev(2), ev(3)], [ev(4)]];
    const { c, requests } = makeRelay((_f, id, n) => answer(id, pages[n] ?? []));
    c.limit = 2;
    c.input = '猫';
    await c.search();
    expect(requests[0]).toEqual({ search: '猫 sort:relevance', limit: 2 });
    expect(c.hasMore).toBe(true);
    await c.more();
    expect(requests[1]).toEqual({ search: '猫 sort:relevance offset:2', limit: 2 });
    expect(c.hits.map((h) => h.event.content)).toEqual(['c1', 'c2', 'c3']);
    expect(c.hits.every((h) => h.score === null)).toBe(true);
    await c.more();
    expect(requests[2]).toEqual({ search: '猫 sort:relevance offset:4', limit: 2 });
    expect(c.hits.length).toBe(4);
    expect(c.ended).toBe(true);
    expect(c.hasMore).toBe(false);
    expect(calls.some((x) => x.url === '/api/search')).toBe(false);
    c.dispose();
  });

  it('a page made only of posts already shown reads on once more', async () => {
    const pages = [
      [ev(1), ev(2)],
      [ev(1), ev(2)],
      [ev(3), ev(4)]
    ];
    const { c, requests } = makeRelay((_f, id, n) => answer(id, pages[n] ?? []));
    c.limit = 2;
    c.input = '猫';
    await c.search();
    await c.more();
    expect(requests.length).toBe(3);
    expect(c.hits.length).toBe(4);
    c.dispose();
  });

  it('a typed offset: starts the list there and the depth (1,000) caps it', async () => {
    const { c, requests } = makeRelay((_f, id) =>
      answer(
        id,
        Array.from({ length: 10 }, (_, i) => ev(i + 1))
      )
    );
    c.input = '猫 offset:990';
    await c.search();
    expect(requests[0]).toEqual({ search: '猫 sort:relevance offset:990', limit: 10 });
    expect(c.hits.length).toBe(10);
    expect(c.hasMore).toBe(false);
    expect(c.full).toBe(true);
    c.dispose();
  });

  it('a second more() while one is running shares its request', async () => {
    let release: () => void = () => {};
    const held = new Promise<void>((r) => {
      release = r;
    });
    const { c, requests } = makeRelay(async (_f, id, n) => {
      if (n === 0) return answer(id, [ev(1)]);
      await held;
      return answer(id, [ev(2)]);
    });
    c.limit = 1;
    c.input = '猫';
    await c.search();
    const a = c.more();
    const b = c.more();
    await vi.waitFor(() => expect(requests.length).toBe(2));
    release();
    await Promise.all([a, b]);
    expect(requests.length).toBe(2);
    expect(c.hits.length).toBe(2);
    c.dispose();
  });
});

describe('COUNT (v3 §4)', () => {
  it('the total is asked once the search has been answered and is hidden once the list is complete or below it', async () => {
    const counts = fakeSockets();
    let release: () => void = () => {};
    const held = new Promise<void>((r) => {
      release = r;
    });
    const relay = relaySockets(async (_f, id, n) => {
      if (n === 0) await held;
      return answer(id, n === 0 ? [ev(1), ev(2)] : [ev(3)]);
    });
    const c = new Controller({
      gate: new RateGate(1000, 1000, undefined, null),
      websocketCtor: relay.ctor,
      countWebsocketCtor: counts.ctor,
      wsUrl: () => 'ws://x/'
    });
    c.limit = 2;
    c.input = '猫';
    const run = c.search();
    await vi.waitFor(() => expect(relay.requests.length).toBe(1));
    for (let i = 0; i < 20; i += 1) await Promise.resolve();
    expect(counts.sockets.length).toBe(0);
    release();
    await run;
    await vi.waitFor(() => expect(counts.sockets.length).toBe(1));
    const s = counts.sockets[0] as FakeWS;
    s.open();
    await vi.waitFor(() => expect(s.sent.length).toBe(1));
    s.recv('COUNT', s.sent[0]?.[1], { count: 50, approximate: true });
    await vi.waitFor(() => expect(c.shownTotal).toEqual({ count: 50, approximate: true }));
    // below what is shown: not shown
    c.total = { count: 1, approximate: true };
    expect(c.shownTotal).toBeNull();
    c.total = { count: 50, approximate: true };
    // the list is complete: the list is the answer
    await c.more();
    expect(c.ended).toBe(true);
    expect(c.total).not.toBeNull();
    expect(c.shownTotal).toBeNull();
    c.dispose();
  });

  it('each executed search asks for its total once; a newer search drops an older answer', async () => {
    const counts = fakeSockets();
    const relay = relaySockets((_f, id) => answer(id, [ev(1)]));
    const c = new Controller({
      gate: new RateGate(1000, 1000, undefined, null),
      websocketCtor: relay.ctor,
      countWebsocketCtor: counts.ctor,
      wsUrl: () => 'ws://x/'
    });
    c.input = '猫';
    await c.search();
    await vi.waitFor(() => expect(counts.sockets.length).toBe(1));
    const s = counts.sockets[0] as FakeWS;
    s.open();
    await vi.waitFor(() => expect(s.sent.length).toBe(1));
    expect(s.sent[0]?.[2]).toEqual({ search: '猫 sort:relevance' });
    s.recv('COUNT', s.sent[0]?.[1], { count: 4321, approximate: true });
    await vi.waitFor(() => expect(c.total).toEqual({ count: 4321, approximate: true }));
    c.input = '犬';
    await c.search();
    expect(c.total).toBeNull();
    await vi.waitFor(() => expect(s.sent.length).toBe(2));
    s.recv('CLOSED', s.sent[1]?.[1], 'unsupported: COUNT');
    // let the refused COUNT settle (promise continuations only; no timers in tests)
    for (let i = 0; i < 10; i += 1) await Promise.resolve();
    expect(c.total).toBeNull();
    // an answer to an older search arriving after a newer search was executed is dropped
    c.input = '猫';
    await c.search();
    await vi.waitFor(() => expect(s.sent.length).toBe(3));
    c.input = '犬';
    await c.search();
    await vi.waitFor(() => expect(s.sent.length).toBe(4));
    s.recv('COUNT', s.sent[2]?.[1], { count: 11, approximate: true });
    for (let i = 0; i < 10; i += 1) await Promise.resolve();
    expect(c.total).toBeNull();
    s.recv('COUNT', s.sent[3]?.[1], { count: 22, approximate: true });
    await vi.waitFor(() => expect(c.total).toEqual({ count: 22, approximate: true }));
    c.dispose();
  });
});

describe('newest order: failure paths', () => {
  type Req = [string, string, Record<string, unknown>];
  const first = async (sockets: FakeWS[]) => {
    await vi.waitFor(() => expect(sockets.length).toBe(1));
    const s = sockets[0] as FakeWS;
    s.open();
    await vi.waitFor(() => expect(s.reqs().length).toBe(1));
    return { s, req: s.reqs()[0] as Req };
  };
  const closes = (s: FakeWS) => s.sent.filter((m) => m[0] === 'CLOSE');

  it('the switch off while the first results load keeps that REQ and closes it at EOSE', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    await c.setLive(false);
    expect(closes(s)).toEqual([]);
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    expect(c.status).toBe('ready');
    expect(c.hits.length).toBe(1);
    expect(closes(s)).toEqual([['CLOSE', req[1]]]);
    c.dispose();
  });

  it('a hidden tab while loading still gets the first results; coming back keeps the subscription', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    c.pauseLive();
    c.resumeLive();
    s.recv('EOSE', req[1]);
    expect(c.status).toBe('ready');
    expect(closes(s)).toEqual([]);
    expect(c.liveState).toBe('live');
    // hidden while loading, still hidden at EOSE: closed then, and opened again from the posts on return
    c.input = '猫 OR 犬';
    ASTS['猫 OR 犬'] = { type: 'or', children: [w('猫'), w('犬')] };
    await c.search();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const second = s.reqs()[1] as Req;
    c.pauseLive();
    s.recv('EVENT', second[1], ev(7));
    s.recv('EOSE', second[1]);
    expect(c.status).toBe('ready');
    expect(closes(s).at(-1)).toEqual(['CLOSE', second[1]]);
    c.resumeLive();
    await vi.waitFor(() => expect(s.reqs().length).toBe(3));
    expect((s.reqs()[2] as Req)[2].since).toBe(ev(7).created_at - 600);
    c.dispose();
  });

  it('a search with until:-1h opened again asks from an hour earlier: those posts are yet to come', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    const until: Expr = {
      type: 'predicate',
      predicate: { type: 'until', value: { type: 'relative', value: '-1h' } }
    };
    ASTS['猫 OR until:-1h'] = { type: 'or', children: [w('猫'), until] };
    c.input = '猫 OR until:-1h';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(7, 50_000));
    s.recv('EOSE', req[1]);
    c.pauseLive();
    c.resumeLive();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    expect((s.reqs()[1] as Req)[2].since).toBe(50_000 - 600 - 3600);
    c.dispose();
  });

  it('a post that comes of age goes to its place by time, and the end of the range is no error', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(3, 3000));
    s.recv('EVENT', req[1], ev(1, 1000));
    s.recv('EOSE', req[1]);
    s.recv('EVENT', req[1], ev(2, 2000));
    expect(c.hits.map((h) => h.event.created_at)).toEqual([3000, 2000, 1000]);
    s.recv('CLOSED', req[1], 'live updates only without an until in the past');
    // the switch keeps the wish, the state beside it says that nothing comes any more
    expect([c.liveOn, c.liveState, c.liveNote, c.error, c.status]).toEqual([true, 'idle', null, null, 'ready']);
    expect(s.reqs().length).toBe(1);
    c.dispose();
  });

  it('the switch on while the first results load keeps that same REQ open after its EOSE', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.keepLive = false;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    expect(req[2].search).toBe('a OR b');
    await c.setLive(true);
    s.recv('EVENT', req[1], ev(3));
    s.recv('EOSE', req[1]);
    expect(c.status).toBe('ready');
    expect(c.liveOn).toBe(true);
    s.recv('EVENT', req[1], ev(4));
    expect(c.hits.map((h) => h.event.content)).toEqual(['c4', 'c3']);
    expect(s.reqs().length).toBe(1);
    expect(closes(s)).toEqual([]);
    c.dispose();
  });

  it('a live post dated long ago does not move the "もっと見る" cursor', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(5));
    s.recv('EVENT', req[1], ev(4));
    s.recv('EOSE', req[1]);
    s.recv('EVENT', req[1], ev(9, 500));
    expect(c.hits.length).toBe(3);
    const more = c.more();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    expect((s.reqs()[1] as Req)[2].until).toBe(ev(4).created_at);
    s.recv('EOSE', (s.reqs()[1] as Req)[1]);
    await more;
    c.dispose();
  });

  it('a one-shot refused for a limit ends the loading with an error', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b live:false';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('CLOSED', req[1], 'error: subscription memory limit');
    expect(c.status).toBe('error');
    expect(c.error?.retry).toBe('manual');
    c.dispose();
  });

  it('a full list offers no "もっと見る" and says so', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 2;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(2));
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    expect(c.hasMore).toBe(true);
    c.hits = Array.from({ length: MAX_LIST }, (_, i) => ({ event: ev(100 + i, 10 + i), score: null }));
    // exactly full already: an older page would be cut off again
    expect(c.hasMore).toBe(false);
    s.recv('EVENT', req[1], ev(5000, 99_999));
    expect(c.hits.length).toBe(MAX_LIST);
    expect(c.hasMore).toBe(false);
    expect(c.full).toBe(true);
    c.dispose();
  });

  it('resuming after a post dated in the future asks from when it arrived', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const t0 = 1_800_000_000;
    vi.setSystemTime(t0 * 1000);
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(1, t0 - 10));
    s.recv('EOSE', req[1]);
    // 15 minutes ahead (the server takes it), into the list at the top
    s.recv('EVENT', req[1], ev(2, t0 + 900));
    expect(c.hits.length).toBe(2);
    c.pauseLive();
    vi.setSystemTime((t0 + 3600) * 1000);
    c.resumeLive();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    expect((s.reqs()[1] as Req)[2].since).toBe(t0 - 600);
    c.dispose();
    vi.useRealTimers();
  });

  it('switching off and on keeps the posts waiting behind "新着 N 件"', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(1));
    s.recv('EOSE', req[1]);
    c.setAtTop(false);
    s.recv('EVENT', req[1], ev(2));
    s.recv('EVENT', req[1], ev(3));
    expect(c.fresh.length).toBe(2);
    await c.setLive(false);
    expect(c.fresh.length).toBe(2);
    await c.setLive(true);
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const again = s.reqs()[1] as Req;
    // the recovery REQ brings them again; they are duplicates of what waits
    s.recv('EVENT', again[1], ev(3));
    s.recv('EVENT', again[1], ev(2));
    s.recv('EOSE', again[1]);
    c.showFresh();
    expect(c.hits.map((h) => h.event.content)).toEqual(['c3', 'c2', 'c1']);
    c.dispose();
  });

  it('a manual reconnect after a failed first search clears the error', async () => {
    vi.useFakeTimers();
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    await vi.advanceTimersByTimeAsync(10);
    expect(sockets.length).toBe(1);
    await vi.advanceTimersByTimeAsync(45_000);
    expect(c.status).toBe('error');
    expect(c.liveState).toBe('failed');
    c.restartLive();
    await vi.advanceTimersByTimeAsync(10);
    const s = sockets.at(-1) as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    s.recv('EVENT', (s.reqs()[0] as Req)[1], ev(1));
    s.recv('EOSE', (s.reqs()[0] as Req)[1]);
    expect(c.status).toBe('ready');
    expect(c.error).toBeNull();
    c.dispose();
  });

  it('an older page refused as rate-limited holds every request', async () => {
    const sockets: FakeWS[] = [];
    const c = make(sockets);
    c.limit = 1;
    c.input = 'a OR b';
    await c.search();
    const { s, req } = await first(sockets);
    s.recv('EVENT', req[1], ev(5));
    s.recv('EOSE', req[1]);
    const more = c.more();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    s.recv('CLOSED', (s.reqs()[1] as Req)[1], 'rate-limited: slow down');
    await more;
    expect(c.error?.title).toContain('続き');
    expect(c.pauseUntil).toBeGreaterThan(Date.now());
    c.dispose();
  });
});
