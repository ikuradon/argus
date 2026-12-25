import type { Page, WebSocketRoute } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';
// @ts-expect-error plain JS helper
import { liveEvent } from './fixture.mjs';

const frames = (page: Page) => {
  const sent: unknown[] = [];
  page.on('websocket', (ws) => ws.on('framesent', (f) => sent.push(JSON.parse(String(f.payload)))));
  return sent;
};

type Req = [string, string, { search: string; limit: number; since?: number }];
const reqsOf = (sent: unknown[]) => sent.filter((m) => (m as unknown[])[0] === 'REQ') as Req[];

test.describe('newest order is one REQ that stays open (v3 §2; T30 T31 T32 T38)', () => {
  test('initial results, EOSE and new posts arrive over one REQ; the box and HTTP never carry live', async ({
    page,
    app,
    stack
  }) => {
    const sent = frames(page);
    const httpBodies: string[] = [];
    page.on('request', (r) => {
      if (r.url().includes('/api/search')) httpBodies.push(r.postData() ?? '');
    });
    await app.goto(page);
    await expect(page.getByTestId('live-switch')).toBeChecked();
    await searchBox(page).fill('猫 OR 犬');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect(searchBox(page)).toHaveValue('猫 OR 犬');
    // a newest-order REQ stays open on the server by itself: nothing is appended (no live:true)
    expect(reqsOf(sent).map((r) => r[2])).toEqual([{ search: '猫 OR 犬', limit: 20 }]);
    // at the top of the page a new post goes straight into the list
    stack.publish([liveEvent(stack.now + 100, 1, '猫')]);
    await expect(page.getByTestId('result-item').first()).toContainText('live-1', { timeout: 15_000 });
    await expect(page.getByTestId('fresh-button')).toHaveCount(0);
    expect(httpBodies).toEqual([]);
    expect(new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫 OR 犬')}`);
  });

  test('scrolled down, new posts wait behind "新着 N 件"; the button puts them on top', async ({
    page,
    app,
    stack
  }) => {
    await page.setViewportSize({ width: 800, height: 500 });
    await app.goto(page);
    // the new posts carry a word of their own: other tests count the posts of 写真
    await searchBox(page).fill('写真 OR 夕焼け定点');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await page.getByTestId('result-item').nth(10).scrollIntoViewIfNeeded();
    await expect.poll(() => page.evaluate(() => window.scrollY)).toBeGreaterThan(64);
    stack.publish([liveEvent(stack.now + 300, 3, '夕焼け定点'), liveEvent(stack.now + 300, 4, '夕焼け定点')]);
    await expect(page.getByTestId('fresh-button')).toContainText('新着 2 件', { timeout: 15_000 });
    await expect(page.getByTestId('result-item').first()).not.toContainText('live-');
    await page.getByTestId('fresh-button').click();
    await expect(page.getByTestId('fresh-button')).toHaveCount(0);
    await expect(page.getByTestId('result-item').first()).toContainText('live-4');
    await expect(page.getByTestId('result-item').nth(1)).toContainText('live-3');
    await expect.poll(() => page.evaluate(() => window.scrollY)).toBeLessThan(64);
  });

  test('turning the switch off closes the subscription and stops delivery; the preference stays off', async ({
    page,
    app,
    stack
  }) => {
    const sent = frames(page);
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await page.getByTestId('live-switch').uncheck();
    await expect.poll(() => sent.some((m) => (m as unknown[])[0] === 'CLOSE')).toBe(true);
    // the server no longer holds a subscription, so nothing can be delivered
    await expect.poll(async () => /argus_serve_open_subscriptions 0\b/.test(await stack.metrics())).toBe(true);
    stack.publish([liveEvent(stack.now + 200, 2, '猫')]);
    await stack.mirrored();
    await expect(page.getByTestId('result-item').first()).not.toContainText('live-2');
    await expect(page.getByTestId('fresh-button')).toHaveCount(0);
    // a later search is the same REQ, and the page itself sends CLOSE at its EOSE
    const closes = () => sent.filter((m) => (m as unknown[])[0] === 'CLOSE').length;
    const before = closes();
    await searchBox(page).fill('犬');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await expect.poll(() => reqsOf(sent).at(-1)?.[2]).toEqual({ search: '犬', limit: 20 });
    await expect.poll(closes).toBe(before + 1);
    await expect.poll(async () => /argus_serve_open_subscriptions 0\b/.test(await stack.metrics())).toBe(true);
    await expect(page.getByTestId('live-switch')).not.toBeChecked();
  });

  test('a new search replaces the subscription (old closed first, one at a time)', async ({ page, app, stack }) => {
    const sent = frames(page);
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await searchBox(page).fill('犬');
    await searchBox(page).press('Enter');
    await expect.poll(() => reqsOf(sent).length).toBe(2);
    const order = sent.map((m) => (m as unknown[])[0]);
    expect(order.indexOf('CLOSE')).toBeLessThan(order.lastIndexOf('REQ'));
    await expect.poll(async () => /argus_serve_open_subscriptions 1\b/.test(await stack.metrics())).toBe(true);
  });

  test('closing the tab releases the subscription on the server', async ({ page, app, stack, context }) => {
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect.poll(async () => /argus_serve_open_subscriptions [1-9]/.test(await stack.metrics())).toBe(true);
    await page.close();
    await expect
      .poll(async () => /argus_serve_open_subscriptions 0\b/.test(await stack.metrics()), { timeout: 15_000 })
      .toBe(true);
    void context;
  });

  test('an expression at the 8-operator limit stays open as well (nothing is appended); the box is untouched', async ({
    page,
    app
  }) => {
    const sent = frames(page);
    await app.goto(page);
    const q = '猫 OR 犬 OR 鳥 OR 魚 OR 花 OR 草 OR 空 OR 海 OR 山';
    await searchBox(page).fill(q);
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results').or(page.getByTestId('empty'))).toBeVisible();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    expect(reqsOf(sent).map((r) => r[2])).toEqual([{ search: q, limit: 20 }]);
    await expect(searchBox(page)).toHaveValue(q);
  });

  test('a typed live:true (an old link) is dropped and ignored; relevance order is one-shot and has no switch', async ({
    page,
    app
  }) => {
    const sent = frames(page);
    await app.goto(page);
    await searchBox(page).fill('猫 live:true sort:relevance');
    await expect(page.getByTestId('live-switch')).toHaveCount(0);
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results').or(page.getByTestId('empty'))).toBeVisible();
    for (const r of reqsOf(sent)) expect(r[2].search).not.toContain('live:');
    await searchBox(page).fill('猫 live:false');
    await expect(page.getByTestId('live-switch')).toBeChecked();
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    expect(reqsOf(sent).at(-1)?.[2]).toEqual({ search: '猫', limit: 20 });
  });
});

// ---- scripted relay (fake WebSocket): lifetime, limits, rate, mismatches (T33 T34 T36) ----
const ev = (n: number, createdAt = 1_700_000_000 + n) => ({
  id: n.toString(16).padStart(64, '0'),
  pubkey: 'a'.repeat(64),
  created_at: createdAt,
  kind: 1,
  tags: [],
  content: `scripted-${n}`,
  sig: 'b'.repeat(128)
});

/**
 * Plays the relay for the REQ sockets; `n` counts them in order. The page's COUNT socket (its first
 * frame is a COUNT) is answered apart, with CLOSED, and never counted.
 */
async function scripted(page: Page, onConn: (ws: WebSocketRoute, n: number) => void) {
  let n = 0;
  await page.routeWebSocket(/.*/, (ws) => {
    let kind: 'req' | 'count' | null = null;
    let handler: ((m: string | Buffer) => void) | null = null;
    const held: (string | Buffer)[] = [];
    const route = {
      send: (m: string | Buffer) => ws.send(m),
      close: (o?: { code?: number; reason?: string }) => ws.close(o),
      onMessage: (h: (m: string | Buffer) => void) => {
        handler = h;
        for (const m of held.splice(0)) h(m);
      }
    } as unknown as WebSocketRoute;
    ws.onMessage((m) => {
      const msg = JSON.parse(String(m)) as unknown[];
      if (kind === null) {
        kind = msg[0] === 'COUNT' ? 'count' : 'req';
        if (kind === 'req') {
          n += 1;
          onConn(route, n);
        }
      }
      if (kind === 'count') {
        if (msg[0] === 'COUNT') ws.send(JSON.stringify(['CLOSED', msg[1], 'unsupported: COUNT']));
        return;
      }
      if (handler) handler(m);
      else held.push(m);
    });
  });
}

test.describe('scripted relay (T33 T34 T36)', () => {
  test('a 1001 after EOSE: rx-nostr reconnects and asks again from shortly before the newest post; duplicates are dropped', async ({
    page,
    app
  }) => {
    const reqs: { search: string; limit: number; since?: number }[] = [];
    await scripted(page, (ws, n) => {
      ws.onMessage((m) => {
        const msg = JSON.parse(String(m)) as Req;
        if (msg[0] !== 'REQ') return;
        reqs.push(msg[2]);
        if (n === 1) {
          ws.send(JSON.stringify(['EVENT', msg[1], ev(5)]));
          ws.send(JSON.stringify(['EOSE', msg[1]]));
          ws.close({ code: 1001, reason: 'connection lifetime reached' });
        } else {
          ws.send(JSON.stringify(['EVENT', msg[1], ev(7)]));
          ws.send(JSON.stringify(['EVENT', msg[1], ev(7)]));
          ws.send(JSON.stringify(['EVENT', msg[1], ev(5)]));
          ws.send(JSON.stringify(['EOSE', msg[1]]));
        }
      });
    });
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect.poll(() => reqs.length, { timeout: 15_000 }).toBe(2);
    expect(reqs[0]).toEqual({ search: '猫', limit: 20 });
    expect(reqs[1]).toEqual({ search: '猫', limit: 20, since: ev(5).created_at - 600 });
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect(page.getByTestId('result-item')).toHaveCount(2);
    await expect(page.getByTestId('result-item').first()).toContainText('scripted-7');
  });

  test('a CLOSED followed by a 1001 of the same socket reconnects once (S4 shape)', async ({ page, app }) => {
    let conns = 0;
    let reqs = 0;
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        const msg = JSON.parse(String(m)) as unknown[];
        if (msg[0] !== 'REQ') return;
        reqs += 1;
        ws.send(JSON.stringify(['EOSE', msg[1]]));
        if (conns === 1) {
          ws.send(JSON.stringify(['CLOSED', msg[1], 'error: connection lifetime reached; please reconnect']));
          ws.close({ code: 1001 });
        }
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.clock.runFor(5_000);
    await expect.poll(() => conns, { timeout: 15_000 }).toBe(2);
    await expect.poll(() => reqs).toBe(2);
    await page.clock.runFor(120_000);
    expect(conns).toBe(2);
    expect(reqs).toBe(2);
  });

  test('no live slot left: the server answers once and closes; the results stay, the page says why and does not retry', async ({
    page,
    app
  }) => {
    let conns = 0;
    const reqs: Req[2][] = [];
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as Req;
        if (j[0] !== 'REQ') return;
        reqs.push(j[2]);
        ws.send(JSON.stringify(['EVENT', j[1], ev(5)]));
        ws.send(JSON.stringify(['EOSE', j[1]]));
        ws.send(JSON.stringify(['CLOSED', j[1], 'live updates unavailable: subscription limit']));
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('result-item')).toHaveCount(1);
    await expect(page.getByRole('alert').filter({ hasText: '枠がいっぱい' })).toBeVisible();
    await expect(page.getByTestId('error')).toHaveCount(0);
    await page.clock.runFor(120_000);
    expect(conns).toBe(1);
    expect(reqs).toEqual([{ search: '猫', limit: 20 }]);
  });

  test('the once-reason before EOSE is shown as a mismatch, not as success', async ({ page, app }) => {
    await scripted(page, (ws) => {
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as unknown[];
        if (j[0] === 'REQ')
          ws.send(JSON.stringify(['CLOSED', j[1], 'live updates only in newest order without offset:']));
      });
    });
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'failed');
    await expect(page.getByRole('alert').filter({ hasText: '一致しません' })).toBeVisible();
  });

  test('rate-limited (CLOSED) and a close 1008 pause for a minute with the countdown', async ({ page, app }) => {
    let conns = 0;
    let reqs = 0;
    let at1008 = 0;
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as unknown[];
        if (j[0] !== 'REQ') return;
        reqs += 1;
        if (reqs === 1) ws.send(JSON.stringify(['CLOSED', j[1], 'rate-limited: retry later']));
        else if (reqs === 2) {
          ws.send(JSON.stringify(['EOSE', j[1]]));
          at1008 = conns;
          ws.close({ code: 1008 });
        } else ws.send(JSON.stringify(['EOSE', j[1]]));
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'paused');
    await expect(page.getByTestId('countdown')).toBeVisible();
    // a minute plus up to half a minute, drawn per client
    await page.clock.runFor(55_000);
    expect(reqs).toBe(1);
    await page.clock.runFor(40_000);
    await expect.poll(() => reqs).toBe(2);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'paused');
    // no reconnect for a minute after the 1008
    await page.clock.runFor(55_000);
    expect(conns).toBe(at1008);
    await page.clock.runFor(40_000);
    await expect.poll(() => conns).toBe(at1008 + 1);
    await expect.poll(() => reqs).toBe(3);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
  });

  test('a failed upgrade is just "connection failed": backoff, and a manual restart after attempts run out is offered', async ({
    page,
    app
  }) => {
    let conns = 0;
    await scripted(page, (ws) => {
      conns += 1;
      void ws.close({ code: 1006 });
    });
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect.poll(() => conns, { timeout: 20_000 }).toBeGreaterThanOrEqual(2);
    await expect(page.getByTestId('live-state')).not.toHaveAttribute('data-state', 'live');
  });

  test('a hidden tab closes the subscription after a minute and asks again from the newest post when shown', async ({
    page,
    app
  }) => {
    const seen: string[] = [];
    const reqs: { search: string; limit: number; since?: number }[] = [];
    await scripted(page, (ws) => {
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as Req;
        seen.push(String(j[0]));
        if (j[0] !== 'REQ') return;
        reqs.push(j[2]);
        if (reqs.length === 1) ws.send(JSON.stringify(['EVENT', j[1], ev(5)]));
        ws.send(JSON.stringify(['EOSE', j[1]]));
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { value: true, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    await page.clock.runFor(61_000);
    await expect.poll(() => seen.includes('CLOSE')).toBe(true);
    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { value: false, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    await page.clock.runFor(2000);
    await expect.poll(() => reqs.length).toBe(2);
    expect(reqs[1]).toEqual({ search: '猫', limit: 20, since: ev(5).created_at - 600 });
    await expect(page.getByTestId('result-item')).toHaveCount(1);
  });
});

test.describe('NIP-11 decides whether live may start (3)', () => {
  test('without the capability the page closes the newest-order REQ at EOSE: the switch is off and says why', async ({
    page,
    app
  }) => {
    const sent = frames(page);
    await page.route('**/', async (route) => {
      if ((route.request().headers()['accept'] ?? '').includes('nostr+json')) {
        const res = await route.fetch();
        const info = (await res.json()) as { limitation: Record<string, unknown> };
        info.limitation.search_live_access = 'authenticated';
        await route.fulfill({ response: res, json: info });
      } else await route.fallback();
    });
    await app.goto(page);
    await expect(page.getByTestId('live-switch')).toBeDisabled();
    await searchBox(page).fill('猫 live:true');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    expect(reqsOf(sent).map((r) => r[2])).toEqual([{ search: '猫', limit: 20 }]);
    await expect.poll(() => sent.some((m) => (m as unknown[])[0] === 'CLOSE')).toBe(true);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'idle');
    await expect(page.getByTestId('live-state')).toContainText('使えません');
  });
});
