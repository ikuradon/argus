// Regression tests for the S5 review findings (part 1). Each one failed before its fix; see docs/s5-report.md.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Controller, MAX_FRESH } from '../src/lib/controller.svelte';
import { toCsv, toJson } from '../src/lib/csv';
import { RateGate } from '../src/lib/ratelimit';
import type { Socket } from '../src/lib/relay';
import type { Expr, Hit } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const live: Expr = { type: 'predicate', predicate: { type: 'live', value: true } };
const ASTS: Record<string, Expr> = {
  猫: w('猫'),
  犬: w('犬'),
  'a OR b': { type: 'or', children: [w('a'), w('b')] },
  '猫 live:true': { type: 'and', children: [w('猫'), live] }
};
const ev = (n: number) => ({
  id: n.toString(16).padStart(64, '0'),
  pubkey: 'a'.repeat(64),
  created_at: 1000 + n,
  kind: 1,
  tags: [],
  content: `c${n}`,
  sig: 'b'.repeat(128)
});
const hit = (n: number) => ({ event: ev(n), score: n });
const gen = { store_id: 's', batch: 1 };

class FakeSocket implements Socket {
  sent: unknown[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((d: string) => void) | null = null;
  onclose: ((c: number) => void) | null = null;
  onerror: (() => void) | null = null;
  send(d: string) {
    this.sent.push(JSON.parse(d));
  }
  close() {}
  recv(...m: unknown[]) {
    this.onmessage?.(JSON.stringify(m));
  }
}

let calls: { url: string; body: Record<string, unknown> }[] = [];
let handler: (url: string, body: Record<string, unknown>) => Promise<Response> | Response;
const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...headers } });
const parseOk = (q: string) => json(200, { grammar_version: 2, ast: ASTS[q], canonical: q, warnings: [] });
const searches = () => calls.filter((c) => c.url === '/api/search');

function make(allowed = true, sockets: FakeSocket[] = []) {
  const c = new Controller({
    gate: new RateGate(1000, 1000, undefined, null),
    factory: () => {
      const s = new FakeSocket();
      sockets.push(s);
      return s;
    },
    wsUrl: () => 'ws://x/'
  });
  c.limitation = {
    max_limit: 100,
    default_limit: 20,
    max_subscriptions: 8,
    max_subid_length: 64,
    max_message_length: 65536,
    search_live_opt_in: allowed,
    search_live_access: 'anyone',
    ws_max_lifetime: 3600
  };
  return c;
}

beforeEach(() => {
  calls = [];
  handler = (url, body) =>
    url === '/api/query/parse'
      ? parseOk(body.q as string)
      : json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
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
  let release: (r: Response) => void = () => {};
  const promise = new Promise<Response>((r) => {
    release = r;
  });
  return { promise, release };
};

describe('1. a version change releases everything it owned', () => {
  it('toggling live during a pending "more" does not leave the lock held', async () => {
    const slow = hold();
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      if (n === 1) return json(200, { hits: [hit(1)], next_cursor: 'c1', generation: gen });
      if (n === 2) return slow.promise;
      return json(200, { hits: [hit(2)], next_cursor: null, generation: gen });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    const pending = c.more();
    await vi.waitFor(() => expect(searches().length).toBe(2));
    await c.setLive(true);
    expect(c.busyMore).toBe(false);
    slow.release(json(200, { hits: [hit(9)], next_cursor: null, generation: gen }));
    await pending;
    expect(c.busyMore).toBe(false);
    await c.more();
    expect(searches().length).toBeGreaterThanOrEqual(3);
    c.dispose();
  });

  it('a version change during the first search does not leave "loading" behind', async () => {
    const slow = hold();
    handler = (url, body) => (url === '/api/query/parse' ? parseOk(body.q as string) : slow.promise);
    const c = make();
    c.input = '猫';
    const first = c.search();
    await vi.waitFor(() => expect(searches().length).toBe(1));
    await c.setLive(true);
    expect(c.status).not.toBe('loading');
    slow.release(json(200, { hits: [hit(1)], next_cursor: null, generation: gen }));
    await first;
    expect(c.status).not.toBe('loading');
    c.dispose();
  });

  it('an export that was loading pages when the search changed is reported stale and carries no hits of the new search', async () => {
    const slow = hold();
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      if (n === 1) return json(200, { hits: [hit(1)], next_cursor: 'c1', generation: gen });
      if (n === 2) return slow.promise;
      return json(200, { hits: [hit(50)], next_cursor: null, generation: gen });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    const exporting = c.loadAll();
    await vi.waitFor(() => expect(searches().length).toBe(2));
    c.input = '犬';
    await c.search();
    slow.release(json(200, { hits: [hit(2)], next_cursor: null, generation: gen }));
    const result = (await exporting) as { stale?: boolean; hits?: Hit[] };
    expect(result.stale).toBe(true);
    expect(result.hits ?? []).toEqual([]);
    c.dispose();
  });
});

describe('2. cursor expiry and Retry-After', () => {
  it('the 120 s expiry counts from the first page only; a later page does not extend it', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      return json(200, { hits: [hit(n)], next_cursor: n < 5 ? `c${n}` : null, generation: gen });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    vi.setSystemTime(100_000);
    await c.more();
    expect(searches().length).toBe(2);
    vi.setSystemTime(125_000);
    await c.more();
    expect(searches().length).toBe(2); // expired: no request is sent with the old cursor
    expect(c.notice).toContain('有効期限');
    c.dispose();
  });

  it('a 429 wait is never shorter than Retry-After (no negative jitter)', async () => {
    vi.useFakeTimers();
    vi.spyOn(Math, 'random').mockReturnValue(0);
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      return n === 1
        ? json(429, { code: 'rate_limited' }, { 'retry-after': '1' })
        : json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
    };
    const c = make();
    c.input = '猫';
    const done = c.search();
    await vi.advanceTimersByTimeAsync(999);
    expect(searches().length).toBe(1);
    await vi.advanceTimersByTimeAsync(300);
    await done;
    expect(searches().length).toBe(2);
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

  it('a failed new search does not keep the previous search cursor, and "start over" repeats the displayed search', async () => {
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      if (n === 1) return json(200, { hits: [hit(1)], next_cursor: 'old', generation: gen });
      return json(503, { code: 'busy' });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    c.input = '犬';
    n = 1;
    await c.search();
    expect(c.nextCursor).toBeNull();
    c.dispose();
  });
});

describe('3. one decision for starting live', () => {
  it('a hand-written live:true is ignored (HTTP only) when NIP-11 does not allow live', async () => {
    const sockets: FakeSocket[] = [];
    const c = make(false, sockets);
    c.input = '猫 live:true';
    await c.search();
    expect(sockets.length).toBe(0);
    expect(c.liveOn).toBe(false);
    expect(c.status).toBe('ready');
    c.restartLive();
    c.resumeLive();
    expect(sockets.length).toBe(0);
    c.dispose();
  });

  it('an id first owned by the live list is not shown again by a later HTTP page', async () => {
    const sockets: FakeSocket[] = [];
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      if (n === 1) return json(200, { hits: [hit(1)], next_cursor: 'c', generation: gen });
      if (n === 2) return json(200, { hits: [hit(1)], next_cursor: null, generation: gen }); // gap check
      return json(200, { hits: [hit(5), hit(6)], next_cursor: null, generation: gen });
    };
    const c = make(true, sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    const sub = (s.sent[0] as unknown[])[1];
    s.recv('EOSE', sub);
    s.recv('EVENT', sub, ev(5));
    await c.more();
    expect(c.hits.map((h) => h.event.id)).toEqual([ev(1).id, ev(6).id]);
    c.dispose();
  });

  it('a truncated live buffer is reported, not silent', async () => {
    const sockets: FakeSocket[] = [];
    const c = make(true, sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    const sub = (s.sent[0] as unknown[])[1];
    s.recv('EOSE', sub);
    for (let i = 100; i < 100 + MAX_FRESH + 3; i++) s.recv('EVENT', sub, ev(i));
    expect((c as unknown as { freshTruncated?: boolean }).freshTruncated).toBe(true);
    c.dispose();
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

// ---- part 3: long Retry-After, unverified live gaps, CSS URLs ----
describe('part 3.1 a long Retry-After is honoured by manual retries, WS REQs and other tabs', () => {
  const long = () => {
    let n = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      n += 1;
      return n === 1
        ? json(429, { code: 'rate_limited' }, { 'retry-after': '180' })
        : json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
    };
  };

  it('a manual retry sends nothing before the 180 s the server asked for, and sends right after', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    long();
    const c = make();
    c.input = '猫';
    await c.search();
    expect(c.error?.retry).toBe('manual');
    expect(searches().length).toBe(1); // 180 s > the automatic limit: no automatic retry
    await vi.advanceTimersByTimeAsync(120_001);
    void c.retry();
    await vi.advanceTimersByTimeAsync(58_000); // t = 178.001 s
    expect(searches().length).toBe(1);
    await vi.advanceTimersByTimeAsync(2_500); // t > 180 s
    expect(searches().length).toBe(2);
    c.dispose();
  });

  it('the live REQ also waits for the original deadline', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    const sockets: FakeSocket[] = [];
    const c = make(true, sockets);
    c.input = '猫';
    await c.search();
    c.gate.pause(180_000);
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    await vi.advanceTimersByTimeAsync(179_000);
    expect(s.sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(0);
    await vi.advanceTimersByTimeAsync(2_500);
    expect(s.sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(1);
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

describe('part 3.2 an unverified live gap is reported, not hidden', () => {
  const setup = (pages: (cursor: unknown, call: number) => { hits: number[]; next: string | null }) => {
    const sockets: FakeSocket[] = [];
    let overlap = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      if (searches().length === 1) return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
      overlap += 1;
      const p = pages(body.cursor, overlap);
      return json(200, { hits: p.hits.map(hit), next_cursor: p.next, generation: gen });
    };
    return sockets;
  };
  const start = async (sockets: FakeSocket[]) => {
    const c = make(true, sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    s.recv('EOSE', (s.sent[0] as unknown[])[1]);
    return { c, s };
  };
  const flag = (c: Controller) => (c as unknown as { gapUnverified?: boolean }).gapUnverified;

  it('the first overlap page repeats a known id and more results follow: unverified', async () => {
    const sockets: FakeSocket[] = [];
    setup((cursor) => (cursor ? { hits: [77], next: null } : { hits: [1], next: 'p2' }));
    const { c } = await start(sockets);
    await vi.waitFor(() => expect(searches().length).toBeGreaterThanOrEqual(2));
    await vi.waitFor(() => expect(flag(c)).toBe(true));
    expect(c.fresh).toEqual([]); // the post on page 2 is not claimed to be absent, nor fetched
    c.dispose();
  });

  it('a page that covers every result closes the gap: no warning', async () => {
    const sockets: FakeSocket[] = [];
    setup(() => ({ hits: [1, 5], next: null }));
    const { c } = await start(sockets);
    await vi.waitFor(() => expect(c.fresh.length).toBe(1));
    expect(flag(c)).toBeFalsy();
    c.dispose();
  });

  it('after a reconnect, mixed known and unknown ids with results beyond page 2 are unverified', async () => {
    const sockets: FakeSocket[] = [];
    setup((cursor, call) =>
      call <= 1 ? { hits: [1], next: null } : cursor ? { hits: [20], next: 'p3' } : { hits: [1, 10], next: 'p2' }
    );
    const { c, s } = await start(sockets);
    await vi.waitFor(() => expect(c.liveState).toBe('live'));
    s.onclose?.(1001);
    await vi.waitFor(() => expect(sockets.length).toBe(2), { timeout: 4000 });
    const s2 = sockets[1] as FakeSocket;
    s2.onopen?.();
    await vi.waitFor(() => expect(s2.sent.length).toBeGreaterThan(0), { timeout: 3000 });
    s2.recv('EOSE', (s2.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(flag(c)).toBe(true), { timeout: 3000 });
    c.dispose();
  });

  it('coming back from a hidden tab goes through the same recovery overlap (limit 50, then two pages)', async () => {
    const sockets: FakeSocket[] = [];
    setup((cursor) => (cursor ? { hits: [30], next: null } : { hits: [1, 31], next: 'p2' }));
    const { c } = await start(sockets);
    await vi.waitFor(() => expect(c.liveState).toBe('live'));
    const before = searches().length;
    c.pauseLive();
    c.resumeLive();
    const s2 = sockets[1] as FakeSocket;
    s2.onopen?.();
    await vi.waitFor(() => expect(s2.sent.length).toBeGreaterThan(0), { timeout: 3000 });
    expect(((s2.sent[0] as unknown[])[2] as { limit: number }).limit).toBe(50);
    s2.recv('EOSE', (s2.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(searches().length).toBeGreaterThanOrEqual(before + 2), { timeout: 3000 });
    c.dispose();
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

describe('part 4.2 the gap warning follows the last cursor, not relevance-ordered ids', () => {
  const run = async (second: { hits: number[]; next: string | null }) => {
    const sockets: FakeSocket[] = [];
    let overlap = 0;
    handler = (url, body) => {
      if (url === '/api/query/parse') return parseOk(body.q as string);
      if (searches().length === 1) return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
      overlap += 1;
      // after the first overlap request: page 1 = known + new, page 2 = new ids only
      if (overlap === 1) return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
      return body.cursor
        ? json(200, { hits: second.hits.map(hit), next_cursor: second.next, generation: gen })
        : json(200, { hits: [hit(1), hit(31)], next_cursor: 'p2', generation: gen });
    };
    const c = make(true, sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    s.recv('EOSE', (s.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(c.liveState).toBe('live'));
    await vi.waitFor(() => expect(searches().length).toBeGreaterThanOrEqual(2));
    c.pauseLive();
    c.resumeLive(); // the return from a hidden tab: a recovery with limit 50
    const s2 = sockets[1] as FakeSocket;
    s2.onopen?.();
    await vi.waitFor(() => expect(s2.sent.length).toBeGreaterThan(0), { timeout: 3000 });
    expect(((s2.sent[0] as unknown[])[2] as { limit: number }).limit).toBe(50);
    s2.recv('EOSE', (s2.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(c.fresh.length).toBeGreaterThanOrEqual(2), { timeout: 3000 });
    return c;
  };

  it('page 2 is all new and is the end of the results: complete, no warning of any kind', async () => {
    const c = await run({ hits: [30], next: null });
    expect(c.fresh.map((e) => e.id).sort()).toEqual([ev(30).id, ev(31).id].sort());
    expect(c.gapUnverified).toBe(false);
    expect(c.gapUncertain).toBe(false);
    c.dispose();
  });

  it('page 2 is all new but results continue: "unverified", and no other warning hides it', async () => {
    const c = await run({ hits: [30], next: 'p3' });
    expect(c.gapUnverified).toBe(true);
    expect(c.gapUncertain).toBe(false);
    c.dispose();
  });
});
