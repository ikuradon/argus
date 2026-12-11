import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Controller } from '../src/lib/controller.svelte';
import { RateGate } from '../src/lib/ratelimit';
import type { Socket } from '../src/lib/relay';
import type { Expr } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const ASTS: Record<string, Expr> = {
  猫: w('猫'),
  犬: w('犬'),
  'a OR b': { type: 'or', children: [w('a'), w('b')] },
  '(a OR b) live:true': {
    type: 'and',
    children: [
      { type: 'or', children: [w('a'), w('b')] },
      { type: 'predicate', predicate: { type: 'live', value: true } }
    ]
  }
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

type Handler = (url: string, body: Record<string, unknown>, signal: AbortSignal) => Promise<Response> | Response;
let calls: { url: string; body: Record<string, unknown> }[] = [];
let handler: Handler;
const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...headers } });

function make(sockets: FakeSocket[] = []) {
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
    search_live_opt_in: true,
    search_live_access: 'anyone',
    ws_max_lifetime: 3600
  };
  return c;
}

beforeEach(() => {
  calls = [];
  handler = (url, body) => {
    if (url === '/api/query/parse') {
      const ast = ASTS[body.q as string];
      return ast
        ? json(200, { grammar_version: 2, ast, canonical: body.q, warnings: [] })
        : json(400, { code: 'syntax', message: 'x', span: { start: 0, end: 1 } });
    }
    return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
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
    let release: (r: Response) => void = () => {};
    handler = (url, body) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS[body.q as string], canonical: body.q, warnings: [] });
      if (body.q === '猫')
        return new Promise<Response>((r) => {
          release = r;
        });
      return json(200, { hits: [hit(2)], next_cursor: null, generation: gen });
    };
    const c = make();
    c.input = '猫';
    const slow = c.search();
    await vi.waitFor(() => expect(calls.some((x) => x.url === '/api/search')).toBe(true));
    c.input = '犬';
    await c.search();
    release(json(200, { hits: [hit(1)], next_cursor: null, generation: gen }));
    await slow;
    expect(c.hits.map((h) => h.event.id)).toEqual([hit(2).event.id]);
    expect(c.executedQuery).toBe('犬');
  });

  it('HTTP never carries live; a root OR keeps its parentheses on the WS side', async () => {
    const sockets: FakeSocket[] = [];
    const c = make(sockets);
    c.input = 'a OR b';
    await c.search();
    expect(calls.at(-1)?.body.q).toBe('a OR b');
    await c.setLive(true);
    expect(c.input).toBe('(a OR b) live:true');
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    expect((s.sent[0] as unknown[])[2]).toMatchObject({ search: '(a OR b) live:true', limit: 0 });
    for (const call of calls.filter((x) => x.url === '/api/search'))
      expect(JSON.stringify(call.body)).not.toContain('live');
    c.dispose();
  });

  it('refuses to turn live on when the generated expression would exceed the operator limit', async () => {
    const c = make();
    const five: Expr = {
      type: 'and',
      children: [1, 2, 3, 4, 5].map((n) => ({ type: 'predicate', predicate: { type: 'kind', value: n } }) as Expr)
    };
    ASTS['kind:1 kind:2 kind:3 kind:4 kind:5'] = five;
    c.input = 'kind:1 kind:2 kind:3 kind:4 kind:5';
    await c.search();
    await c.setLive(true);
    expect(c.liveOn).toBe(false);
    expect(c.notice).toContain('上限');
    c.dispose();
  });
});

describe('retries are bounded per operation (T42 T43)', () => {
  it('429 and 503 alternating give up after two automatic retries in total', async () => {
    vi.useFakeTimers();
    let n = 0;
    handler = (url, _body) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] });
      n += 1;
      return n % 2 ? json(429, { code: 'rate_limited' }, { 'retry-after': '1' }) : json(503, { code: 'busy' });
    };
    const c = make();
    c.input = '猫';
    const done = c.search();
    await vi.advanceTimersByTimeAsync(30_000);
    await done;
    expect(calls.filter((x) => x.url === '/api/search').length).toBe(3);
    expect(c.status).toBe('error');
    expect(c.error?.code).toBe('rate_limited');
    c.dispose();
  });

  it('does not auto-retry when Retry-After is long', async () => {
    handler = (url) =>
      url === '/api/query/parse'
        ? json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] })
        : json(429, { code: 'rate_limited' }, { 'retry-after': '90' });
    const c = make();
    c.input = '猫';
    await c.search();
    expect(calls.filter((x) => x.url === '/api/search').length).toBe(1);
    expect(c.error?.retry).toBe('manual');
  });
});

describe('paging (T8 T9)', () => {
  it('keeps shown results when the cursor expires and asks for a restart', async () => {
    let page = 0;
    handler = (url, _body) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] });
      page += 1;
      return page === 1
        ? json(200, { hits: [hit(1), hit(2)], next_cursor: 'c1', generation: gen })
        : json(409, { code: 'cursor_expired' });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    expect(c.nextCursor).toBe('c1');
    await c.more();
    expect(c.hits.length).toBe(2);
    expect(c.notice).toContain('有効期限');
    expect(c.nextCursor).toBeNull();
  });

  it('completes with fewer than 200 shown when the server says next_cursor is null', async () => {
    handler = (url) =>
      url === '/api/query/parse'
        ? json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] })
        : json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
    const c = make();
    c.input = '猫';
    await c.search();
    expect(c.ended).toBe(true);
    expect(c.hits.length).toBe(1);
  });

  it('a second more() while one is running is ignored', async () => {
    let release: (r: Response) => void = () => {};
    let first = true;
    handler = (url) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] });
      if (first) {
        first = false;
        return json(200, { hits: [hit(1)], next_cursor: 'c', generation: gen });
      }
      return new Promise<Response>((r) => {
        release = r;
      });
    };
    const c = make();
    c.input = '猫';
    await c.search();
    const a = c.more();
    const b = c.more();
    await vi.waitFor(() => expect(calls.filter((x) => x.url === '/api/search').length).toBe(2));
    release(json(200, { hits: [hit(2)], next_cursor: null, generation: gen }));
    await Promise.all([a, b]);
    expect(calls.filter((x) => x.url === '/api/search').length).toBe(2);
    expect(c.hits.length).toBe(2);
  });
});

describe('live start and recovery overlap (T30b T34)', () => {
  it('after EOSE, page 1 fills the gap: unknown ids join the fresh list, known ones do not', async () => {
    const sockets: FakeSocket[] = [];
    handler = (url, _body) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] });
      if (calls.filter((x) => x.url === '/api/search').length === 1)
        return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
      return json(200, { hits: [hit(1), hit(5)], next_cursor: null, generation: gen });
    };
    const c = make(sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    s.recv('EOSE', (s.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(c.fresh.map((e) => e.id)).toEqual([ev(5).id]));
    expect(c.gapUncertain).toBe(false);
    c.dispose();
  });

  it('on recovery, a second page made only of unknown ids that ends the results is a complete overlap (no warning)', async () => {
    const sockets: FakeSocket[] = [];
    let recoveryPass = false;
    handler = (url, body) => {
      if (url === '/api/query/parse')
        return json(200, { grammar_version: 2, ast: ASTS['猫'], canonical: '猫', warnings: [] });
      if (!recoveryPass) return json(200, { hits: [hit(1)], next_cursor: null, generation: gen });
      return json(200, {
        hits: body.cursor ? [hit(20), hit(21)] : [hit(1), hit(10)],
        next_cursor: body.cursor ? null : 'p2',
        generation: gen
      });
    };
    const c = make(sockets);
    c.input = '猫';
    await c.search();
    await c.setLive(true);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    s.recv('EOSE', (s.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(c.liveState).toBe('live'));
    await vi.waitFor(() => expect(calls.filter((x) => x.url === '/api/search').length).toBeGreaterThanOrEqual(2));
    recoveryPass = true;
    s.onclose?.(1001);
    await vi.waitFor(() => expect(sockets.length).toBe(2), { timeout: 4000 });
    const s2 = sockets[1] as FakeSocket;
    s2.onopen?.();
    await vi.waitFor(() => expect(s2.sent.length).toBeGreaterThan(0), { timeout: 3000 });
    s2.recv('EOSE', (s2.sent[0] as unknown[])[1]);
    await vi.waitFor(() => expect(c.fresh.length).toBeGreaterThanOrEqual(3), { timeout: 3000 });
    // ids being new says nothing about a gap; the last cursor is null, so the overlap reached the end
    expect(c.gapUncertain).toBe(false);
    expect(c.gapUnverified).toBe(false);
    c.dispose();
  });
});
