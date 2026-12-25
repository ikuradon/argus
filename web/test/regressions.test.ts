// Regression tests for the S5 review findings (part 1). Each one failed before its fix; see docs/history/s5-report.md.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Controller, MAX_FRESH } from '../src/lib/controller.svelte';
import { toCsv, toJson } from '../src/lib/csv';
import { RateGate } from '../src/lib/ratelimit';
import type { Expr, Hit } from '../src/lib/types';
import { answer, ev, fakeSockets, relaySockets, type FakeWS } from './fakews';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const live: Expr = { type: 'predicate', predicate: { type: 'live', value: true } };
const rel = (e: Expr): Expr => ({
  type: 'and',
  children: [e, { type: 'predicate', predicate: { type: 'sort', value: 'relevance' } }]
});
// 猫 and 犬 search in relevance order (one-shot REQ pages); 'new 猫' and '猫 live:true' run the newest-order REQ
// (the abolished live:true is dropped).
const ASTS: Record<string, Expr> = {
  猫: rel(w('猫')),
  犬: rel(w('犬')),
  '猫 sort:relevance': rel(w('猫')),
  '犬 sort:relevance': rel(w('犬')),
  'new 猫': w('猫'),
  'a OR b': { type: 'or', children: [w('a'), w('b')] },
  '猫 live:true': { type: 'and', children: [w('猫'), live] }
};

let calls: { url: string; body: Record<string, unknown> }[] = [];
let handler: (url: string, body: Record<string, unknown>) => Promise<Response> | Response;
const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...headers } });
const parseOk = (q: string) => json(200, { grammar_version: 10, ast: ASTS[q], canonical: q, warnings: [] });

function make(allowed = true, sockets: FakeWS[] = []) {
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
    search_live_access: allowed ? 'anyone' : 'authenticated',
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
  return { c, requests: relay.requests };
}

beforeEach(() => {
  calls = [];
  handler = (url, body) => (url === '/api/query/parse' ? parseOk(body.q as string) : json(404, { code: 'not_found' }));
  vi.stubGlobal('location', { protocol: 'http:', host: 'x' });
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    const body = JSON.parse(init.body as string) as Record<string, unknown>;
    calls.push({ url, body });
    return handler(url, body);
  });
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const hold = () => {
  let release: () => void = () => {};
  const promise = new Promise<void>((r) => {
    release = r;
  });
  return { promise, release };
};

describe('1. a version change releases everything it owned', () => {
  it('an export that was loading pages when the search changed is reported stale and carries no hits of the new search', async () => {
    const slow = hold();
    const { c, requests } = makeRelay(async (f, id, n) => {
      if (n === 1) {
        await slow.promise;
        return answer(id, [ev(2)]);
      }
      return answer(id, [String(f.search).startsWith('犬') ? ev(50) : ev(1)]);
    });
    c.limit = 1;
    c.input = '猫';
    await c.search();
    const exporting = c.loadAll();
    await vi.waitFor(() => expect(requests.length).toBe(2));
    c.input = '犬';
    await c.search();
    slow.release();
    const result = (await exporting) as { stale?: boolean; hits?: Hit[] };
    expect(result.stale).toBe(true);
    expect(result.hits ?? []).toEqual([]);
    c.dispose();
  });
});

describe('2. paging and retry waits', () => {
  it('relevance pages have no cursor to expire: a page read minutes later still continues', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(0);
    const { c, requests } = makeRelay((_f, id, n) => answer(id, [ev(n + 1)]));
    c.limit = 1;
    c.input = '猫';
    await c.search();
    vi.setSystemTime(600_000);
    await c.more();
    expect(requests.length).toBe(2);
    expect(requests[1]?.search).toBe('猫 sort:relevance offset:1');
    expect(c.notice).toBeNull();
    expect(c.hits.length).toBe(2);
    c.dispose();
  });

  it('an automatic retry never comes before its wait (no negative jitter)', async () => {
    vi.useFakeTimers();
    vi.spyOn(Math, 'random').mockReturnValue(0);
    const { c, requests } = makeRelay((_f, id, n) =>
      n === 0 ? [['CLOSED', id, 'error: search busy']] : answer(id, [ev(1)])
    );
    c.input = '猫';
    const done = c.search();
    await vi.advanceTimersByTimeAsync(999);
    expect(requests.length).toBe(1);
    await vi.advanceTimersByTimeAsync(300);
    await done;
    expect(requests.length).toBe(2);
    expect(c.status).toBe('ready');
    c.dispose();
  });

  it('the rate gate holds explicit actions too while a server-requested pause is active', () => {
    let now = 0;
    const gate = new RateGate(10, 1, { now: () => now }, null);
    gate.pause(5000);
    expect(gate.delay('user')).toBeGreaterThan(0);
    expect(gate.take('user')).toBe(false);
    now = 5000;
    expect(gate.take('user')).toBe(true);
  });

  it('a failed new search does not continue the previous search, and "start over" repeats the displayed search', async () => {
    const { c, requests } = makeRelay((f, id) =>
      String(f.search).startsWith('犬') ? [['CLOSED', id, 'error: query too expensive']] : answer(id, [ev(1)])
    );
    c.limit = 1;
    c.input = '猫';
    await c.search();
    expect(c.hasMore).toBe(true);
    c.input = '犬';
    await c.search();
    expect(c.status).toBe('error');
    expect(c.hasMore).toBe(false);
    await c.more();
    expect(requests.length).toBe(2);
    await c.restart();
    expect(requests.at(-1)?.search).toBe('犬 sort:relevance');
    c.dispose();
  });
});

/** The newest-order REQ of a search, once rx-nostr has opened the socket and sent it. */
async function opened(sockets: FakeWS[]): Promise<{ s: FakeWS; sub: string }> {
  await vi.waitFor(() => expect(sockets.length).toBe(1));
  const s = sockets[0] as FakeWS;
  s.open();
  await vi.waitFor(() => expect(s.reqs().length).toBe(1));
  return { s, sub: (s.reqs()[0] as unknown[])[1] as string };
}

describe('3. one decision for starting live', () => {
  it('a hand-written live:true is ignored: when NIP-11 does not allow live the page closes the REQ at EOSE', async () => {
    const sockets: FakeWS[] = [];
    const c = make(false, sockets);
    c.input = '猫 live:true';
    await c.search();
    const { s, sub } = await opened(sockets);
    expect(((s.reqs()[0] as unknown[])[2] as { search: string }).search).toBe('猫');
    expect(c.liveOn).toBe(false);
    s.recv('EOSE', sub);
    expect(c.status).toBe('ready');
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([['CLOSE', sub]]);
    c.restartLive();
    c.resumeLive();
    expect(s.reqs().length).toBe(1);
    c.dispose();
  });

  it('an id first held back as a live post is not shown again by an older page', async () => {
    const sockets: FakeWS[] = [];
    const c = make(true, sockets);
    c.limit = 1;
    c.input = 'new 猫';
    await c.search();
    const { s, sub } = await opened(sockets);
    s.recv('EVENT', sub, ev(9));
    s.recv('EOSE', sub);
    c.setAtTop(false);
    s.recv('EVENT', sub, ev(5));
    expect(c.fresh.map((e) => e.content)).toEqual(['c5']);
    const more = c.more();
    await vi.waitFor(() => expect(s.reqs().length).toBe(2));
    const page = (s.reqs()[1] as unknown[])[1];
    // until is inclusive, so the page asks for one more and gets the shown post back too
    expect(((s.reqs()[1] as unknown[])[2] as { limit: number }).limit).toBe(2);
    s.recv('EVENT', page, ev(9));
    s.recv('EVENT', page, ev(5));
    s.recv('EOSE', page);
    // a full page of known posts: one more step past that second, which comes back empty
    await vi.waitFor(() => expect(s.reqs().length).toBe(3));
    s.recv('EOSE', (s.reqs()[2] as unknown[])[1]);
    await more;
    expect(c.hits.map((h) => h.event.content)).toEqual(['c9']);
    c.dispose();
  });

  it('a truncated live buffer is reported, not silent', async () => {
    const sockets: FakeWS[] = [];
    const c = make(true, sockets);
    c.input = 'new 猫';
    await c.search();
    const { s, sub } = await opened(sockets);
    s.recv('EOSE', sub);
    c.setAtTop(false);
    for (let i = 100; i < 100 + MAX_FRESH + 3; i++) s.recv('EVENT', sub, ev(i));
    expect(c.freshTruncated).toBe(true);
    expect(c.gapUncertain).toBe(true);
    c.dispose();
  });

  it('a reconnect batch that fills the limit is reported as a possible gap', async () => {
    // the first reconnect delay is drawn from 1–5 s per client: take the shortest
    const random = vi.spyOn(Math, 'random').mockReturnValue(0);
    const sockets: FakeWS[] = [];
    const c = make(true, sockets);
    c.limit = 2;
    c.input = 'new 猫';
    await c.search();
    const { s, sub } = await opened(sockets);
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    s.drop(1001);
    await vi.waitFor(() => expect(sockets.length).toBe(2), { timeout: 5000 });
    const s2 = sockets[1] as FakeWS;
    s2.open();
    await vi.waitFor(() => expect(s2.reqs().length).toBe(1));
    s2.recv('EVENT', sub, ev(2));
    s2.recv('EVENT', sub, ev(3));
    s2.recv('EOSE', sub);
    expect(c.gapUncertain).toBe(true);
    expect(c.hits.map((h) => h.event.content)).toEqual(['c3', 'c2', 'c1']);
    c.dispose();
    random.mockRestore();
  });
});

describe('4. form and chips never apply a stale parse', () => {
  it('a form opened on an older parse is refused after a newer parse arrived', async () => {
    const c = make();
    c.input = 'a OR b';
    await c.parseNow('user');
    const opened = c.openForm() as { form: ReturnType<Controller['openForm']>['form']; token?: unknown };
    c.setInput('猫');
    await c.parseNow('user');
    const applied = c.applyForm(opened.form, opened.token as never) as unknown;
    expect(applied).not.toBe(true);
    expect(c.input).toBe('猫');
    c.dispose();
  });
});

describe('7. export size is counted in UTF-8 bytes of the real output', () => {
  const big = (n: number): Hit[] =>
    Array.from({ length: n }, (_, i) => ({
      score: i,
      event: { ...ev(i), content: 'あ'.repeat(40_000), tags: [['t', 'タグ']] }
    }));
  const bytes = (s: string) => new TextEncoder().encode(s).length;
  it('CSV stays within 8 MiB including separators and BOM', () => {
    const r = toCsv(big(80), true);
    expect(bytes(r.text)).toBeLessThanOrEqual(8 * 1024 * 1024);
    expect(r.truncated).toBe(true);
  });
  it('JSON stays within 8 MiB including indentation', () => {
    const r = toJson(big(80));
    expect(bytes(r.text)).toBeLessThanOrEqual(8 * 1024 * 1024);
    expect(r.truncated).toBe(true);
  });
});

// ---- part 3: long Retry-After and other tabs ----
describe('part 3.1 a long pause is honoured by manual retries, WS REQs and other tabs', () => {
  it('a manual retry sends nothing before the minute a rate-limited REQ asked for, and sends right after', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    vi.spyOn(Math, 'random').mockReturnValue(0);
    const { c, requests } = makeRelay((_f, id, n) =>
      n === 0 ? [['CLOSED', id, 'rate-limited: retry later']] : answer(id, [ev(1)])
    );
    c.input = '猫';
    await c.search();
    expect(c.error?.retry).toBe('manual');
    expect(requests.length).toBe(1); // a minute > the automatic limit: no automatic retry
    await vi.advanceTimersByTimeAsync(30_000);
    void c.retry();
    await vi.advanceTimersByTimeAsync(29_000); // t = 59 s
    expect(requests.length).toBe(1);
    await vi.advanceTimersByTimeAsync(2_000); // t > 60 s
    expect(requests.length).toBe(2);
    c.dispose();
  });

  it('the newest-order REQ also waits for the original deadline', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    const sockets: FakeWS[] = [];
    const c = make(true, sockets);
    await c.parseNow('user');
    c.input = 'new 猫';
    await c.parseNow('user');
    c.gate.pause(180_000);
    void c.search();
    await vi.advanceTimersByTimeAsync(179_000);
    expect(sockets.length).toBe(0);
    await vi.advanceTimersByTimeAsync(2_500);
    const s = sockets[0] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    expect(s.reqs().length).toBe(1);
    c.dispose();
  });

  it('another tab learns the full pause, not a 120 s cut', async () => {
    const a = new RateGate(10, 1, undefined, 'argus-rate-part3');
    const b = new RateGate(10, 1, undefined, 'argus-rate-part3');
    a.pause(180_000);
    await vi.waitFor(() => expect(b.pausedFor()).toBeGreaterThan(170_000));
    expect(a.pausedFor()).toBeGreaterThan(170_000);
    a.close();
    b.close();
  });
});

// ---- part 4 ----
describe('part 4.1 a pause of exactly one day is received by other tabs', () => {
  const DAY = 24 * 3600 * 1000;

  it('exactly one day (same clock tick) is accepted by the receiving tab', async () => {
    const clock = { now: () => 1_000_000 };
    const a = new RateGate(10, 1, clock, 'argus-rate-day-exact');
    const b = new RateGate(10, 1, clock, 'argus-rate-day-exact');
    a.pause(DAY);
    expect(a.pausedFor()).toBe(DAY);
    await vi.waitFor(() => expect(b.delay('user')).toBe(DAY));
    a.close();
    b.close();
  });

  it('a notice beyond one day is ignored by the receiving tab', async () => {
    const clock = { now: () => 1_000_000 };
    const b = new RateGate(10, 1, clock, 'argus-rate-day-over');
    const sender = new BroadcastChannel('argus-rate-day-over');
    sender.postMessage({ until: 1_000_000 + DAY + 1 });
    // delivered in order: once the following valid notice has arrived, the first was already judged.
    // If it had been accepted, the longer pause would still be in force instead of these 5 s.
    sender.postMessage({ until: 1_000_000 + 5000 });
    await vi.waitFor(() => expect(b.delay('user')).toBe(5000));
    sender.close();
    b.close();
  });
});
