import { afterEach, describe, expect, it, vi } from 'vitest';
import { validEvent } from '../src/lib/relay';
import {
  classifyClosed,
  comesOfAge,
  FIRST_EOSE_MS,
  IDLE_CLOSE_MS,
  MAX_RETRIES,
  ONCE_REASON,
  STABLE_MS,
  PageError,
  RESUME_OVERLAP_S,
  TimelineClient,
  type Phase,
  type State,
  type TimelineOptions
} from '../src/lib/timeline';
import type { Expr } from '../src/lib/types';
import { ev, fakeSockets, type FakeWS } from './fakews';

function setup(opts: Partial<TimelineOptions> = {}) {
  const { ctor, sockets } = fakeSockets();
  const states: State[] = [];
  const stops: (string | undefined)[] = [];
  const unavailable: ('limit' | 'behind' | 'prefix' | undefined)[] = [];
  const events: [number, Phase][] = [];
  const eose: { phase: Phase; count: number; limit: number }[] = [];
  const client = new TimelineClient({
    url: () => 'ws://x/',
    websocketCtor: ctor,
    onEvent: (e, phase) => events.push([Number(BigInt('0x' + e.id)), phase]),
    onEose: (info) => eose.push(info),
    onState: (s, info) => {
      states.push(s);
      stops.push(info.stop);
      unavailable.push(info.unavailable);
    },
    ...opts
  });
  return { client, sockets, states, stops, events, eose, unavailable };
}

/** The socket rx-nostr opened (the n-th), once it exists, opened by the "server". */
async function socket(sockets: FakeWS[], n = 0): Promise<FakeWS> {
  await vi.waitFor(() => expect(sockets.length).toBeGreaterThan(n), { timeout: 5000 });
  const s = sockets[n] as FakeWS;
  s.open();
  return s;
}
async function req(s: FakeWS, n = 0): Promise<[string, string, Record<string, unknown>]> {
  await vi.waitFor(() => expect(s.reqs().length).toBeGreaterThan(n));
  return s.reqs()[n] as [string, string, Record<string, unknown>];
}

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('CLOSED classification', () => {
  it('treats the once-reason and the live-unavailable reasons as completion only after EOSE', () => {
    expect(classifyClosed(ONCE_REASON, { eose: true })).toEqual({ type: 'complete' });
    expect(classifyClosed(ONCE_REASON, { eose: false })).toEqual({ type: 'stop', reason: 'mismatch' });
    // an older page (until in the past) and any later completion of the same family
    expect(classifyClosed('live updates only without an until in the past', { eose: true })).toEqual({
      type: 'complete'
    });
    expect(classifyClosed('live updates unavailable: subscription limit', { eose: true })).toEqual({
      type: 'complete',
      unavailable: 'limit'
    });
    expect(classifyClosed('live updates unavailable: connection subscription limit', { eose: true })).toEqual({
      type: 'complete',
      unavailable: 'limit'
    });
    expect(classifyClosed('live updates unavailable: search index behind', { eose: true })).toEqual({
      type: 'complete',
      unavailable: 'behind'
    });
    expect(classifyClosed('live updates unavailable: subscription limit', { eose: false })).toEqual({
      type: 'stop',
      reason: 'mismatch'
    });
  });
  it('maps the documented reasons', () => {
    const c = (r: string) => classifyClosed(r, { eose: false });
    expect(c('error: subscription limit')).toEqual({ type: 'stop', reason: 'limit' });
    expect(c('error: connection subscription limit')).toEqual({ type: 'stop', reason: 'limit' });
    expect(c('rate-limited: retry later')).toEqual({ type: 'pause' });
    // the server's initial search slots are full (not this client's rate): retried with backoff
    expect(c('rate-limited: initial request capacity')).toEqual({ type: 'retry' });
    expect(c('invalid: live: once per query, not negated, not alone as an OR branch')).toEqual({
      type: 'stop',
      reason: 'invalid'
    });
    expect(c('unsupported: whatever')).toEqual({ type: 'stop', reason: 'unsupported' });
    expect(c('error: search busy')).toEqual({ type: 'retry' });
    expect(c('???')).toEqual({ type: 'stop', reason: 'unknown' });
  });
  it('validates events strictly', () => {
    expect(validEvent(ev(1))).toBe(true);
    expect(validEvent({ ...ev(1), id: 'x' })).toBe(false);
    expect(validEvent({ ...ev(1), tags: [[1]] })).toBe(false);
    expect(validEvent(null)).toBe(false);
  });
});

describe('TimelineClient (newest order over one REQ)', () => {
  it('one REQ: initial results, EOSE, then live events on the same subscription, de-duplicated by id', async () => {
    const t = setup();
    t.client.start({ search: '猫 OR 犬', limit: 20, live: true });
    const s = await socket(t.sockets);
    const [, sub, filter] = await req(s);
    expect(filter).toEqual({ search: '猫 OR 犬', limit: 20 });
    s.recv('EVENT', sub, ev(2));
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    s.recv('EVENT', sub, ev(3));
    s.recv('EVENT', sub, ev(3));
    s.recv('EVENT', 'other', ev(9));
    await vi.waitFor(() => expect(t.events.length).toBe(3));
    expect(t.events).toEqual([
      [2, 'initial'],
      [1, 'initial'],
      [3, 'live']
    ]);
    expect(t.eose).toEqual([{ phase: 'initial', count: 2, limit: 20 }]);
    expect(t.states.at(-1)).toBe('live');
    // only one REQ was ever sent
    expect(s.reqs().length).toBe(1);
    t.client.dispose();
  });

  it('a live search whose range is over ends without an error and without another REQ', async () => {
    const t = setup();
    t.client.start({ search: '猫 until:2027-01-01', limit: 2, live: true });
    const s = await socket(t.sockets);
    const [, sub] = await req(s);
    s.recv('EOSE', sub);
    s.recv('EVENT', sub, ev(5, 5000));
    s.recv('CLOSED', sub, 'live updates only without an until in the past');
    await vi.waitFor(() => expect(t.states.at(-1)).toBe('idle'));
    expect(t.events).toEqual([[5, 'live']]);
    expect(t.stops.filter(Boolean)).toEqual([]);
    expect(s.reqs().length).toBe(1);
    expect(t.sockets.length).toBe(1);
    t.client.dispose();
  });

  it('a REQ sent again leaves room for the posts that are yet to come of age', async () => {
    const day = (type: 'since' | 'until', value: string): Expr => ({
      type: 'predicate',
      predicate: { type, value: { type: 'relative', value } }
    });
    const cat: Expr = { type: 'predicate', predicate: { type: 'word', value: '猫' } };
    const not = (child: Expr): Expr => ({ type: 'not', child });
    const all = (...children: Expr[]): Expr => ({ type: 'and', children });
    const fixed: Expr = {
      type: 'predicate',
      predicate: { type: 'until', value: { type: 'iso', value: { year: 2027, month: 1, day: 1 } } }
    };
    expect(comesOfAge(all(cat, day('since', '-7d'), fixed))).toBe(0);
    expect(comesOfAge(day('until', '-90m'))).toBe(5400);
    expect(comesOfAge({ type: 'or', children: [cat, day('until', '-1d'), not(day('since', '-2w'))] })).toBe(1_209_600);
    // 猫 -(犬 since:-1h), 猫 -(犬 until:-1h), 猫 -(犬 -until:-1h)
    expect(comesOfAge(all(cat, not(all(cat, day('since', '-1h')))))).toBe(3600);
    expect(comesOfAge(all(cat, not(all(cat, day('until', '-1h')))))).toBe(0);
    expect(comesOfAge(all(cat, not(all(cat, not(day('until', '-1h'))))))).toBe(3600);
    const t = setup();
    t.client.start({ search: '猫 OR until:-1h', limit: 2, live: true, age: 3600 }, { since: 50_000 });
    const [, , filter] = await req(await socket(t.sockets));
    expect(filter.since).toBe(50_000 - RESUME_OVERLAP_S - 3600);
    t.client.dispose();
  });

  it('after a 1001 rx-nostr reconnects and re-sends the REQ from shortly before the newest post; that batch is "recovery"', async () => {
    // the first reconnect waits 1 s (not up to 5 s, drawn per client) within the 5 s test timeout
    vi.spyOn(Math, 'random').mockReturnValue(0);
    const t = setup();
    t.client.start({ search: '猫', limit: 2, live: true });
    const s = await socket(t.sockets);
    const [, sub] = await req(s);
    s.recv('EVENT', sub, ev(5, 5000));
    s.recv('EOSE', sub);
    await vi.waitFor(() => expect(t.eose.length).toBe(1));
    s.drop(1001);
    const s2 = await socket(t.sockets, 1);
    const [, sub2, filter2] = await req(s2);
    expect(sub2).toBe(sub);
    expect(filter2).toEqual({ search: '猫', limit: 2, since: 5000 - RESUME_OVERLAP_S });
    s2.recv('EVENT', sub2, ev(5, 5000)); // already held: dropped
    s2.recv('EVENT', sub2, ev(6, 5100));
    s2.recv('EOSE', sub2);
    s2.recv('EVENT', sub2, ev(7, 5200));
    await vi.waitFor(() => expect(t.events.length).toBe(3));
    expect(t.events.slice(1)).toEqual([
      [6, 'recovery'],
      [7, 'live']
    ]);
    // the reconnect batch had 2 frames (one a repeat) for limit 2: the page may decide a gap is possible
    expect(t.eose[1]).toEqual({ phase: 'recovery', count: 1, limit: 2 });
    t.client.dispose();
  });

  it('the switch off: the same REQ (never live:true), and this client sends CLOSE at its EOSE', async () => {
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: false });
    const s = await socket(t.sockets);
    const [, sub, filter] = await req(s);
    expect(filter).toEqual({ search: '猫', limit: 20 });
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    await vi.waitFor(() => expect(t.states.at(-1)).toBe('idle'));
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([['CLOSE', sub]]);
    // a late frame of the closed subscription is not shown
    s.recv('EVENT', sub, ev(2));
    expect(t.events).toEqual([[1, 'initial']]);
    expect(t.stops.filter(Boolean)).toEqual([]);
    t.client.dispose();
  });

  it('the switch turned on before EOSE keeps the subscription open (no CLOSE, no second REQ)', async () => {
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: false });
    const s = await socket(t.sockets);
    const [, sub] = await req(s);
    t.client.keepAfterEose();
    expect(t.client.keeps).toBe(true);
    s.recv('EOSE', sub);
    s.recv('EVENT', sub, ev(3));
    await vi.waitFor(() => expect(t.events).toEqual([[3, 'live']]));
    expect(t.states.at(-1)).toBe('live');
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([]);
    expect(s.reqs().length).toBe(1);
    t.client.dispose();
  });

  it('no live slot on the server: the answer stays and the search ends quietly, saying why (no retry)', async () => {
    for (const [reason, why] of [
      ['live updates unavailable: subscription limit', 'limit'],
      ['live updates unavailable: client subscription limit', 'limit'],
      ['live updates unavailable: sliding range limit', 'limit'],
      ['live updates unavailable: search index behind', 'behind']
    ] as const) {
      const t = setup();
      t.client.start({ search: '猫', limit: 20, live: true });
      const s = await socket(t.sockets);
      const [, sub] = await req(s);
      s.recv('EVENT', sub, ev(1));
      s.recv('EOSE', sub);
      s.recv('CLOSED', sub, reason);
      await vi.waitFor(() => expect(t.states.at(-1)).toBe('idle'));
      expect(t.unavailable.at(-1)).toBe(why);
      expect(t.events).toEqual([[1, 'initial']]);
      expect(t.stops.filter(Boolean)).toEqual([]);
      expect(s.reqs().length).toBe(1);
      t.client.dispose();
    }
  });

  it('limit CLOSED after EOSE stops without retry; invalid fails; the once-reason before EOSE is a mismatch', async () => {
    for (const [reason, state, stop] of [
      ['error: connection subscription limit', 'stopped', 'limit'],
      ['invalid: request', 'failed', 'invalid'],
      [ONCE_REASON, 'failed', 'mismatch']
    ] as const) {
      const t = setup();
      t.client.start({ search: '猫', limit: 20, live: true });
      const s = await socket(t.sockets);
      const [, sub] = await req(s);
      if (reason.includes('limit')) s.recv('EOSE', sub);
      s.recv('CLOSED', sub, reason);
      await vi.waitFor(() => expect(t.states.at(-1)).toBe(state));
      expect(t.stops.at(-1)).toBe(stop);
      expect(s.reqs().length).toBe(1);
      t.client.dispose();
    }
  });

  it('a transient CLOSED (busy) sends the REQ again after a backoff, bounded', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    const s = t.sockets[0] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    expect(s.reqs().length).toBe(1);
    // live after the first results: the retries are not bounded by the first-results deadline
    s.recv('EOSE', s.reqs()[0]?.[1]);
    for (let i = 1; i <= MAX_RETRIES; i++) {
      const sub = s.reqs().at(-1)?.[1];
      s.recv('CLOSED', sub, 'error: search busy');
      expect(t.states.at(-1)).toBe('backoff');
      await vi.advanceTimersByTimeAsync(31_000);
      expect(s.reqs().length).toBe(i + 1);
    }
    s.recv('CLOSED', s.reqs().at(-1)?.[1], 'error: search busy');
    expect(t.states.at(-1)).toBe('stopped');
    expect(t.stops.at(-1)).toBe('attempts');
    t.client.dispose();
  });

  it('a close 1008 (too much sent) waits a minute before a new socket asks again from the newest post', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    const s = t.sockets[0] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    const sub = s.reqs()[0]?.[1];
    s.recv('EVENT', sub, ev(5, 5000));
    s.recv('EOSE', sub);
    s.drop(1008);
    expect(t.states.at(-1)).toBe('paused');
    // a minute and up to half a minute more, drawn per client
    await vi.advanceTimersByTimeAsync(59_000);
    expect(t.sockets.length).toBe(1);
    await vi.advanceTimersByTimeAsync(32_000);
    expect(t.sockets.length).toBe(2);
    const s2 = t.sockets[1] as FakeWS;
    s2.open();
    await vi.advanceTimersByTimeAsync(10);
    expect(s2.reqs()[0]?.[2]).toEqual({ search: '猫', limit: 20, since: 5000 - RESUME_OVERLAP_S });
    s2.recv('EOSE', s2.reqs()[0]?.[1]);
    expect(t.eose.at(-1)?.phase).toBe('recovery');
    t.client.dispose();
  });

  it('a socket with no subscription closes after 30 s and never reconnects by itself; a live one stays', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    const s = t.sockets[0] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    await vi.advanceTimersByTimeAsync(IDLE_CLOSE_MS * 3);
    expect(s.closedWith).toBeNull();
    // the switch off: CLOSE, then the empty socket is closed
    t.client.stop();
    await vi.advanceTimersByTimeAsync(IDLE_CLOSE_MS - 1000);
    expect(s.closedWith).toBeNull();
    await vi.advanceTimersByTimeAsync(2000);
    expect(s.closedWith).not.toBeNull();
    s.drop(s.closedWith ?? 1000);
    await vi.advanceTimersByTimeAsync(120_000);
    expect(t.sockets.length).toBe(1);
    // the next search opens a new one
    t.client.start({ search: '犬', limit: 20, live: false });
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(2);
    t.client.dispose();
  });

  it('every REQ waits for the shared request budget', async () => {
    vi.useFakeTimers();
    let wait = 5000;
    const t = setup({ reqDelay: () => wait });
    t.client.start({ search: '猫', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(4000);
    expect(t.sockets.length).toBe(0);
    wait = 0;
    await vi.advanceTimersByTimeAsync(1500);
    const s = t.sockets[0] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    expect(s.reqs().length).toBe(1);
    t.client.dispose();
  });

  it('replacing or stopping the subscription sends CLOSE and later frames of it are ignored', async () => {
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await socket(t.sockets);
    const [, first] = await req(s);
    t.client.start({ search: '犬', limit: 20, live: true });
    const [, second, filter] = await req(s, 1);
    expect(filter.search).toBe('犬');
    expect(s.sent.some((m) => m[0] === 'CLOSE' && m[1] === first)).toBe(true);
    s.recv('EVENT', first, ev(1));
    t.client.stop();
    await vi.waitFor(() => expect(s.sent.some((m) => m[0] === 'CLOSE' && m[1] === second)).toBe(true));
    s.recv('EVENT', second, ev(2));
    expect(t.events).toEqual([]);
    t.client.dispose();
  });

  it('page(): one older page with until, resolved at EOSE; a CLOSED before EOSE rejects', async () => {
    const t = setup();
    const p = t.client.page('猫', 1500, 20);
    const s = await socket(t.sockets);
    const [, sub, filter] = await req(s);
    expect(filter).toEqual({ search: '猫', until: 1500, limit: 20 });
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    expect((await p).map((e) => e.id)).toEqual([ev(1).id]);
    const q = t.client.page('猫', 1400, 20);
    const [, sub2] = await req(s, 1);
    s.recv('CLOSED', sub2, 'error: search busy');
    await expect(q).rejects.toBeInstanceOf(PageError);
    t.client.dispose();
  });
});

describe('TimelineClient failure paths', () => {
  const opened = async (t: ReturnType<typeof setup>, n: number) => {
    await vi.advanceTimersByTimeAsync(10);
    const s = t.sockets[n] as FakeWS;
    s.open();
    await vi.advanceTimersByTimeAsync(10);
    return s;
  };
  /** Every new socket fails to connect until rx-nostr gives up. */
  const failUntilStopped = async (t: ReturnType<typeof setup>) => {
    for (let i = 0; i < 40 && t.states.at(-1) !== 'stopped'; i++) {
      const s = t.sockets.at(-1) as FakeWS;
      if (s.readyState !== 3) s.drop(1006);
      await vi.advanceTimersByTimeAsync(70_000);
    }
  };

  it('after rx-nostr used up its reconnects, a restart and a new search open a socket again', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    await failUntilStopped(t);
    expect(t.states.at(-1)).toBe('stopped');
    expect(t.stops.at(-1)).toBe('attempts');
    const before = t.sockets.length;
    t.client.restart();
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(before + 1);
    const back = await opened(t, before);
    expect(back.reqs().length).toBe(1);
    // and once more for a new search after a second outage
    back.drop(1006);
    await failUntilStopped(t);
    const again = t.sockets.length;
    t.client.start({ search: '犬', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(again + 1);
    t.client.dispose();
  });

  it('an older page on a new socket leaves a stopped timeline stopped', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    await failUntilStopped(t);
    expect(t.states.at(-1)).toBe('stopped');
    const before = t.sockets.length;
    const page = t.client.page('猫', 1500, 20);
    const back = await opened(t, before);
    await vi.advanceTimersByTimeAsync(10);
    // only the page's REQ: no forward REQ, and the state still offers the manual reconnect
    expect(back.reqs().map((r) => String(r[1]).startsWith('argus-page-'))).toEqual([true]);
    expect(t.states.at(-1)).toBe('stopped');
    back.recv('EOSE', back.reqs()[0]?.[1]);
    await expect(page).resolves.toEqual([]);
    expect(t.states.at(-1)).toBe('stopped');
    t.client.dispose();
  });

  it('an older page after a finished one-shot search leaves the timeline idle', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: false });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    s.recv('CLOSED', s.reqs()[0]?.[1], ONCE_REASON);
    expect(t.states.at(-1)).toBe('idle');
    await vi.advanceTimersByTimeAsync(IDLE_CLOSE_MS + 1000);
    expect(s.closedWith).not.toBeNull();
    s.drop(s.closedWith ?? 1000);
    const page = t.client.page('猫', 1500, 20);
    const back = await opened(t, 1);
    await vi.advanceTimersByTimeAsync(10);
    expect(back.reqs().length).toBe(1);
    expect(t.states.at(-1)).toBe('idle');
    back.recv('EOSE', back.reqs()[0]?.[1]);
    await expect(page).resolves.toEqual([]);
    expect(t.states.at(-1)).toBe('idle');
    t.client.dispose();
  });

  it('CLOSED retries given up on: an older page leaves the stopped state', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    for (let i = 0; i <= MAX_RETRIES; i++) {
      s.recv('CLOSED', s.reqs().at(-1)?.[1], 'error: search busy');
      await vi.advanceTimersByTimeAsync(31_000);
    }
    expect(t.states.at(-1)).toBe('stopped');
    await vi.advanceTimersByTimeAsync(IDLE_CLOSE_MS + 1000);
    s.drop(s.closedWith ?? 1000);
    const n = t.sockets.length;
    const page = t.client.page('猫', 1500, 20);
    const back = await opened(t, n);
    await vi.advanceTimersByTimeAsync(10);
    expect(t.states.at(-1)).toBe('stopped');
    back.recv('EOSE', back.reqs()[0]?.[1]);
    await expect(page).resolves.toEqual([]);
    expect(t.states.at(-1)).toBe('stopped');
    t.client.dispose();
  });

  it('a CLOSED retry inside the first results keeps counting them toward limit', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 3, live: true });
    const s = await opened(t, 0);
    const first = s.reqs()[0]?.[1];
    s.recv('EVENT', first, ev(3));
    s.recv('EVENT', first, ev(2));
    s.recv('CLOSED', first, 'error: search busy');
    await vi.advanceTimersByTimeAsync(31_000);
    expect(s.reqs().length).toBe(2);
    const again = s.reqs().at(-1)?.[1];
    // the whole first page again: the two held are duplicates, one more is new
    s.recv('EVENT', again, ev(3));
    s.recv('EVENT', again, ev(2));
    s.recv('EVENT', again, ev(1));
    s.recv('EOSE', again);
    expect(t.eose.at(-1)).toEqual({ phase: 'initial', count: 3, limit: 3 });
    t.client.dispose();
  });

  it('a new search does not wait for the next reconnect attempt', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    s.drop(1006);
    await vi.advanceTimersByTimeAsync(10);
    expect(t.states.at(-1)).toBe('backoff');
    t.client.start({ search: '犬', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(2);
    t.client.dispose();
  });

  it('a page ends when its socket fails and the next page does not wait for the reconnect backoff', async () => {
    vi.useFakeTimers();
    const t = setup();
    const p = t.client.page('猫 sort:relevance', null, 20);
    const failed = expect(p).rejects.toMatchObject({ reason: 'unreachable' });
    const s = await opened(t, 0);
    expect(s.reqs().length).toBe(1);
    s.drop(1006);
    await vi.advanceTimersByTimeAsync(10);
    // at once, not at the 20 s timeout
    await failed;
    const q = t.client.page('猫 sort:relevance', null, 20);
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(2);
    const s2 = t.sockets[1] as FakeWS;
    s2.open();
    await vi.advanceTimersByTimeAsync(10);
    const sub = s2.reqs()[0]?.[1];
    s2.recv('EVENT', sub, ev(1));
    s2.recv('EOSE', sub);
    expect((await q).length).toBe(1);
    t.client.dispose();
  });

  it('the first results have a deadline: no answer turns into a failure a restart recovers from', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(1); // never opened: the server does not answer
    await vi.advanceTimersByTimeAsync(FIRST_EOSE_MS);
    expect(t.states.at(-1)).toBe('failed');
    expect(t.stops.at(-1)).toBe('timeout');
    t.client.restart();
    await vi.advanceTimersByTimeAsync(10);
    expect(t.sockets.length).toBe(2);
    const s = await opened(t, 1);
    expect(s.reqs().length).toBe(1);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    expect(t.states.at(-1)).toBe('live');
    t.client.dispose();
  });

  it('a post dated in the future does not move since past now', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    const sub = s.reqs()[0]?.[1];
    const now = Math.floor(Date.now() / 1000);
    s.recv('EVENT', sub, ev(1, now + 900));
    s.recv('EOSE', sub);
    s.drop(1001);
    await vi.advanceTimersByTimeAsync(6000);
    const s2 = await opened(t, 1);
    const since = (s2.reqs()[0] as [string, string, { since: number }])[2].since;
    expect(since).toBeLessThanOrEqual(now - RESUME_OVERLAP_S + 10);
    t.client.dispose();
  });

  it('a reconnect before the first EOSE asks for the whole first page again', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 4, live: true });
    const s = await opened(t, 0);
    const sub = s.reqs()[0]?.[1];
    s.recv('EVENT', sub, ev(9));
    s.recv('EVENT', sub, ev(8));
    s.drop(1001);
    await vi.advanceTimersByTimeAsync(6000);
    const s2 = await opened(t, 1);
    expect(s2.reqs()[0]?.[2]).toEqual({ search: '猫', limit: 4 });
    for (const n of [9, 8, 7, 6]) s2.recv('EVENT', sub, ev(n));
    s2.recv('EOSE', sub);
    expect(t.events.map(([n]) => n)).toEqual([9, 8, 7, 6]);
    expect(t.eose.at(-1)).toEqual({ phase: 'initial', count: 4, limit: 4 });
    t.client.dispose();
  });

  it('finishAtEose keeps the first results and closes at EOSE; keepAfterEose undoes it', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    const sub = s.reqs()[0]?.[1];
    t.client.finishAtEose();
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([]);
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    expect(t.events).toEqual([[1, 'initial']]);
    expect(s.sent.filter((m) => m[0] === 'CLOSE')).toEqual([['CLOSE', sub]]);
    expect(t.states.at(-1)).toBe('idle');
    t.client.start({ search: '犬', limit: 20, live: true });
    await vi.advanceTimersByTimeAsync(10);
    const sub2 = s.reqs()[1]?.[1];
    t.client.finishAtEose();
    t.client.keepAfterEose();
    s.recv('EOSE', sub2);
    expect(t.states.at(-1)).toBe('live');
    t.client.dispose();
  });

  it('CLOSED retries count from zero again once a subscription stayed open after its EOSE', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    // rare CLOSEDs far apart (each after STABLE_MS of live) never end the subscription
    for (let i = 0; i < MAX_RETRIES + 2; i++) {
      await vi.advanceTimersByTimeAsync(STABLE_MS);
      s.recv('CLOSED', s.reqs().at(-1)?.[1], 'error: live delivery interrupted');
      await vi.advanceTimersByTimeAsync(31_000);
      s.recv('EOSE', s.reqs().at(-1)?.[1]);
    }
    expect(t.stops).not.toContain('attempts');
    expect(t.states.at(-1)).toBe('live');
    t.client.dispose();
  });

  it('a server that answers and closes again and again is backed off and given up on', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 20, live: true });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    const delays: number[] = [];
    for (let i = 0; i <= MAX_RETRIES; i++) {
      const before = s.reqs().length;
      s.recv('CLOSED', s.reqs().at(-1)?.[1], 'error: live catch-up unavailable');
      if (i === MAX_RETRIES) break;
      const started = Date.now();
      await vi.waitFor(
        async () => {
          await vi.advanceTimersByTimeAsync(250);
          expect(s.reqs().length).toBe(before + 1);
        },
        { timeout: 60_000, interval: 1 }
      );
      delays.push(Date.now() - started);
      s.recv('EOSE', s.reqs().at(-1)?.[1]);
    }
    expect(t.stops.at(-1)).toBe('attempts');
    expect(t.states.at(-1)).toBe('stopped');
    // the backoff grows instead of staying at its first step
    expect(Math.max(...delays.slice(-3))).toBeGreaterThan(Math.max(...delays.slice(0, 1)));
    // nothing more is sent after giving up
    const sent = s.reqs().length;
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(s.reqs().length).toBe(sent);
    t.client.dispose();
  });

  it('a resumed list counts only posts it did not hold toward a possible gap', async () => {
    vi.useFakeTimers();
    const t = setup();
    t.client.start({ search: '猫', limit: 2, live: true });
    const s = await opened(t, 0);
    s.recv('EVENT', s.reqs()[0]?.[1], ev(2));
    s.recv('EVENT', s.reqs()[0]?.[1], ev(1));
    s.recv('EOSE', s.reqs()[0]?.[1]);
    t.client.stop();
    t.client.start({ search: '猫', limit: 2, live: true }, { since: ev(2).created_at });
    await vi.advanceTimersByTimeAsync(10);
    const sub = s.reqs()[1]?.[1];
    s.recv('EVENT', sub, ev(2));
    s.recv('EVENT', sub, ev(1));
    s.recv('EOSE', sub);
    expect(t.eose.at(-1)).toEqual({ phase: 'recovery', count: 0, limit: 2 });
    t.client.dispose();
  });

  it('a REQ refused for a limit before EOSE stops without sending it again', async () => {
    vi.useFakeTimers();
    for (const live of [false, true]) {
      const u = setup();
      u.client.start({ search: '猫', limit: 20, live });
      const s1 = await opened(u, 0);
      s1.recv('CLOSED', s1.reqs()[0]?.[1], 'error: subscription memory limit');
      expect(u.states.at(-1)).toBe('stopped');
      expect(u.stops.at(-1)).toBe('limit');
      await vi.advanceTimersByTimeAsync(10);
      expect(s1.reqs().length).toBe(1);
      u.client.dispose();
    }
  });

  it('a close 1008 with only an older page waiting still pauses every request', async () => {
    vi.useFakeTimers();
    const pauses: number[] = [];
    const t = setup({ onPause: (ms: number) => pauses.push(ms) });
    t.client.start({ search: '猫', limit: 20, live: false });
    const s = await opened(t, 0);
    s.recv('EOSE', s.reqs()[0]?.[1]);
    s.recv('CLOSED', s.reqs()[0]?.[1], ONCE_REASON);
    const page = t.client.page('猫', 100, 20);
    await vi.advanceTimersByTimeAsync(10);
    s.drop(1008);
    await expect(page).rejects.toBeInstanceOf(PageError);
    expect(pauses.length).toBe(1);
    expect(pauses[0]).toBeGreaterThanOrEqual(60_000);
    t.client.dispose();
  });
});
