import { afterEach, describe, expect, it, vi } from 'vitest';
import { CountClient, CountError } from '../src/lib/count';
import { fakeSockets, type FakeWS } from './fakews';

afterEach(() => {
  vi.useRealTimers();
});

describe('NIP-45 COUNT over its own socket (v3 §4)', () => {
  it('sends COUNT once the socket opens and resolves the answer', async () => {
    const { ctor, sockets } = fakeSockets();
    const c = new CountClient(() => 'ws://x/', ctor);
    const total = c.count('猫 OR 犬');
    const s = sockets[0] as FakeWS;
    expect(s.sent).toEqual([]);
    s.open();
    const [type, id, filter] = s.sent[0] as [string, string, unknown];
    expect([type, filter]).toEqual(['COUNT', { search: '猫 OR 犬' }]);
    s.recv('COUNT', 'other', { count: 1 });
    s.recv('COUNT', id, { count: 1234, approximate: true });
    await expect(total).resolves.toEqual({ count: 1234, approximate: true });
    // the socket is reused for the next count
    const next = c.count('鳥');
    expect(sockets.length).toBe(1);
    s.recv('COUNT', (s.sent[1] as unknown[])[1], { count: 0 });
    await expect(next).resolves.toEqual({ count: 0, approximate: false });
    c.dispose();
    expect(s.closedWith).not.toBeNull();
  });

  it('rejects on CLOSED, a bad answer, a closed socket and a timeout', async () => {
    vi.useFakeTimers();
    const { ctor, sockets } = fakeSockets();
    const c = new CountClient(() => 'ws://x/', ctor);
    const refused = c.count('a');
    const s = sockets[0] as FakeWS;
    s.open();
    s.recv('CLOSED', (s.sent[0] as unknown[])[1], 'unsupported: COUNT');
    await expect(refused).rejects.toBeInstanceOf(CountError);
    const bad = c.count('b');
    s.recv('COUNT', (s.sent[1] as unknown[])[1], { count: -1 });
    const late = c.count('c');
    const slow = expect(late).rejects.toBeInstanceOf(CountError);
    s.drop(1001);
    await expect(bad).rejects.toBeInstanceOf(CountError);
    await slow;
    const silent = c.count('d');
    const timedOut = expect(silent).rejects.toThrow('timeout');
    await vi.advanceTimersByTimeAsync(15_000);
    await timedOut;
    expect(sockets.length).toBe(2);
    c.dispose();
  });

  it('closes the socket after 30 s without a count', async () => {
    vi.useFakeTimers();
    const { ctor, sockets } = fakeSockets();
    const c = new CountClient(() => 'ws://x/', ctor);
    const total = c.count('a');
    const s = sockets[0] as FakeWS;
    s.open();
    s.recv('COUNT', (s.sent[0] as unknown[])[1], { count: 3, approximate: true });
    await total;
    await vi.advanceTimersByTimeAsync(29_000);
    expect(s.closedWith).toBeNull();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(s.closedWith).not.toBeNull();
    c.dispose();
  });
});
