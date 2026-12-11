import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { classifyClosed, LiveClient, searchOnce, validEvent, type Socket, type State } from '../src/lib/relay';

class FakeSocket implements Socket {
  sent: unknown[] = [];
  closed = false;
  onopen: (() => void) | null = null;
  onmessage: ((d: string) => void) | null = null;
  onclose: ((c: number) => void) | null = null;
  onerror: (() => void) | null = null;
  send(d: string): void {
    this.sent.push(JSON.parse(d));
  }
  close(): void {
    this.closed = true;
  }
  open(): void {
    this.onopen?.();
  }
  recv(...m: unknown[]): void {
    this.onmessage?.(JSON.stringify(m));
  }
  drop(code = 1001): void {
    this.onclose?.(code);
  }
  get req(): [string, string, { search: string; limit: number }] | undefined {
    return this.sent.find((m) => (m as unknown[])[0] === 'REQ') as never;
  }
}

const ev = (n: number) => ({
  id: n.toString(16).padStart(64, '0'),
  pubkey: 'a'.repeat(64),
  created_at: 1000 + n,
  kind: 1,
  tags: [],
  content: `c${n}`,
  sig: 'b'.repeat(128)
});

function setup() {
  const sockets: FakeSocket[] = [];
  const states: State[] = [];
  const events: [number, string][] = [];
  const eose: boolean[] = [];
  const client = new LiveClient({
    url: () => 'ws://x/',
    factory: () => {
      const s = new FakeSocket();
      sockets.push(s);
      return s;
    },
    maxLimit: () => 100,
    maxSubId: () => 64,
    maxMessage: () => 65536,
    onEvent: (e, phase) => events.push([Number(BigInt('0x' + e.id)), phase]),
    onEose: (r) => eose.push(r),
    onState: (s) => states.push(s)
  });
  return { client, sockets, states, events, eose };
}

describe('CLOSED classification (T33, T40)', () => {
  it('treats the once-reason as completion only after EOSE of a one-shot REQ', () => {
    expect(classifyClosed('live updates require live:true', { live: false, eose: true })).toEqual({ type: 'complete' });
    expect(classifyClosed('live updates require live:true', { live: false, eose: false })).toEqual({
      type: 'mismatch'
    });
    expect(classifyClosed('live updates require live:true', { live: true, eose: true })).toEqual({ type: 'mismatch' });
  });
  it('maps the documented reasons', () => {
    const c = (r: string) => classifyClosed(r, { live: true, eose: true });
    expect(c('error: connection lifetime reached; please reconnect')).toEqual({ type: 'reconnect-now' });
    expect(c('error: live delivery interrupted; please re-subscribe')).toEqual({ type: 'resubscribe' });
    for (const r of [
      'subscription limit',
      'client subscription limit',
      'connection subscription limit',
      'subscription memory limit',
      'subscription output limit'
    ])
      expect(c(`error: ${r}`)).toEqual({ type: 'stop', reason: 'limit' });
    expect(c('error: initial search worker unavailable')).toEqual({ type: 'retry' });
    expect(c('invalid: inconsistent live setting')).toEqual({ type: 'stop', reason: 'invalid' });
    expect(c('unsupported: whatever')).toEqual({ type: 'stop', reason: 'unsupported' });
    expect(c('error: something new')).toEqual({ type: 'retry' });
    expect(c('???')).toEqual({ type: 'stop', reason: 'unknown' });
  });
  it('validates events strictly', () => {
    expect(validEvent(ev(1))).toBe(true);
    expect(validEvent({ ...ev(1), id: 'x' })).toBe(false);
    expect(validEvent({ ...ev(1), tags: [[1]] })).toBe(false);
    expect(validEvent(null)).toBe(false);
  });
});

describe('searchOnce (T40)', () => {
  it('EVENT* EOSE CLOSED(live updates require live:true) resolves as success', async () => {
    const s = new FakeSocket();
    const p = searchOnce('ws://x/', '猫', 5, () => s);
    s.open();
    const sub = (s.req as unknown[])[1] as string;
    s.recv('EVENT', sub, ev(1));
    s.recv('EVENT', sub, ev(2));
    s.recv('EOSE', sub);
    s.recv('CLOSED', sub, 'live updates require live:true');
    expect((await p).length).toBe(2);
    expect(s.sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(1);
  });
  it('zero results are the same', async () => {
    const s = new FakeSocket();
    const p = searchOnce('ws://x/', '猫', 5, () => s);
    s.open();
    const sub = (s.req as unknown[])[1] as string;
    s.recv('EOSE', sub);
    s.recv('CLOSED', sub, 'live updates require live:true');
    expect(await p).toEqual([]);
  });
  it('a CLOSED before EOSE, or an error reason, is a failure', async () => {
    const a = new FakeSocket();
    const pa = searchOnce('ws://x/', 'q', 5, () => a);
    a.open();
    a.recv('CLOSED', (a.req as unknown[])[1], 'live updates require live:true');
    await expect(pa).rejects.toThrow('mismatch');
    const b = new FakeSocket();
    const pb = searchOnce('ws://x/', 'q', 5, () => b);
    b.open();
    b.recv('EOSE', (b.req as unknown[])[1]);
    b.recv('CLOSED', (b.req as unknown[])[1], 'invalid: bad');
    await expect(pb).rejects.toThrow('invalid');
  });
});

describe('LiveClient (T30 T33 T34)', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('opens with limit 0, de-duplicates by id and drops frames of other subscriptions', () => {
    const { client, sockets, events, eose } = setup();
    client.start('猫 live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    expect(s.req?.[2]).toEqual({ search: '猫 live:true', limit: 0 });
    const sub = s.req?.[1] as string;
    s.recv('EVENT', 'other', ev(9));
    s.recv('EOSE', sub);
    s.recv('EVENT', sub, ev(1));
    s.recv('EVENT', sub, ev(1));
    s.recv('EVENT', sub, { bad: true });
    expect(events).toEqual([[1, 'live']]);
    expect(eose).toEqual([false]);
    expect(sub.startsWith('argus-1-')).toBe(true);
  });

  it('after a 1001 it reconnects with jitter and re-subscribes with a bounded limit (recovery)', () => {
    const { client, sockets, eose, states } = setup();
    client.start('猫 live:true', 1);
    (sockets[0] as FakeSocket).open();
    (sockets[0] as FakeSocket).recv('EOSE', ((sockets[0] as FakeSocket).req as unknown[])[1]);
    (sockets[0] as FakeSocket).drop(1001);
    expect(states.at(-1)).toBe('backoff');
    vi.advanceTimersByTime(1100);
    expect(sockets.length).toBe(2);
    (sockets[1] as FakeSocket).open();
    expect((sockets[1] as FakeSocket).req?.[2].limit).toBe(50);
    (sockets[1] as FakeSocket).recv('EOSE', ((sockets[1] as FakeSocket).req as unknown[])[1]);
    expect(eose).toEqual([false, true]);
  });

  it('a CLOSED followed by the 1001 of the same socket schedules one reconnect', () => {
    const { client, sockets } = setup();
    client.start('猫 live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    s.recv('EOSE', (s.req as unknown[])[1]);
    s.recv('CLOSED', (s.req as unknown[])[1], 'error: connection lifetime reached; please reconnect');
    s.drop(1001);
    vi.advanceTimersByTime(2100);
    expect(sockets.length).toBe(2);
    vi.advanceTimersByTime(60_000);
    expect(sockets.length).toBe(2);
  });

  it('1008 pauses for a minute without counting as a failed attempt', () => {
    const { client, sockets, states } = setup();
    client.start('猫 live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    s.drop(1008);
    expect(states.at(-1)).toBe('paused');
    vi.advanceTimersByTime(59_000);
    expect(sockets.length).toBe(1);
    vi.advanceTimersByTime(2000);
    expect(sockets.length).toBe(2);
  });

  it('limit CLOSED stops without any automatic retry; invalid/unsupported fail', () => {
    for (const [reason, state] of [
      ['error: subscription limit', 'stopped'],
      ['invalid: inconsistent live setting', 'failed'],
      ['unsupported: x', 'failed']
    ] as const) {
      const { client, sockets, states } = setup();
      client.start('猫 live:true', 1);
      const s = sockets[0] as FakeSocket;
      s.open();
      s.recv('CLOSED', (s.req as unknown[])[1], reason);
      vi.advanceTimersByTime(120_000);
      expect(sockets.length).toBe(1);
      expect(states.at(-1)).toBe(state);
    }
  });

  it('the once-reason on a live REQ is a mismatch failure, not a success', () => {
    const { client, sockets, states } = setup();
    client.start('猫 live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    s.recv('EOSE', (s.req as unknown[])[1]);
    s.recv('CLOSED', (s.req as unknown[])[1], 'live updates require live:true');
    expect(states.at(-1)).toBe('failed');
  });

  it('gives up automatic reconnects after 8 attempts in ten minutes', () => {
    const { client, sockets, states } = setup();
    client.start('猫 live:true', 1);
    for (let i = 0; i < 12; i++) {
      const s = sockets.at(-1) as FakeSocket;
      s.open();
      s.drop(1006);
      vi.advanceTimersByTime(40_000);
    }
    expect(states).toContain('stopped');
    const count = sockets.length;
    vi.advanceTimersByTime(600_000);
    expect(sockets.length).toBe(count);
  });

  it('replacing the subscription sends CLOSE for the old one first and throttles REQs', () => {
    const { client, sockets } = setup();
    client.start('a live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    const first = (s.req as unknown[])[1];
    client.start('b live:true', 2);
    expect(s.sent).toContainEqual(['CLOSE', first]);
    expect(s.sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(1);
    vi.advanceTimersByTime(1100);
    expect(s.sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(2);
  });

  it('stop() sends CLOSE and ignores later frames', () => {
    const { client, sockets, events, states } = setup();
    client.start('a live:true', 1);
    const s = sockets[0] as FakeSocket;
    s.open();
    const sub = (s.req as unknown[])[1];
    client.stop();
    expect(s.sent).toContainEqual(['CLOSE', sub]);
    s.recv('EVENT', sub, ev(1));
    expect(events).toEqual([]);
    expect(states.at(-1)).toBe('idle');
  });
});
