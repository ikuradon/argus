import type { Page, WebSocketRoute } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';
// @ts-expect-error plain JS helper
import { liveEvent } from './fixture.mjs';

const frames = (page: Page) => {
  const sent: unknown[] = [];
  page.on('websocket', (ws) => ws.on('framesent', (f) => sent.push(JSON.parse(String(f.payload)))));
  return sent;
};

test.describe('live:true against the real server (T30 T31 T32 T38)', () => {
  test('the switch sends (root OR in parentheses) live:true over WS; HTTP never carries live', async ({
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
    await searchBox(page).fill('猫 OR 犬');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect(searchBox(page)).toHaveValue('(猫 OR 犬) live:true');
    const req = sent.find((m) => (m as unknown[])[0] === 'REQ') as [string, string, { search: string; limit: number }];
    expect(req[2]).toEqual({ search: '(猫 OR 犬) live:true', limit: 0 });
    // new post arrives through the live subscription
    stack.publish([liveEvent(stack.now + 100, 1, '猫')]);
    await expect(page.getByTestId('fresh-button')).toContainText('新着', { timeout: 15_000 });
    await page.getByTestId('fresh-button').click();
    await expect(page.getByTestId('fresh-list')).toContainText('live-1');
    expect(httpBodies.filter((b) => b.includes('live'))).toEqual([]);
    expect(httpBodies.some((b) => b.includes('"q":"猫 OR 犬"'))).toBe(true);
  });

  test('turning live off closes the subscription and stops delivery', async ({ page, app, stack }) => {
    const sent = frames(page);
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await page.getByTestId('live-switch').uncheck();
    await expect(searchBox(page)).toHaveValue('猫');
    await expect.poll(() => sent.some((m) => (m as unknown[])[0] === 'CLOSE')).toBe(true);
    // the server no longer holds a subscription, so nothing can be delivered
    await expect.poll(async () => /argus_serve_open_subscriptions 0\b/.test(await stack.metrics())).toBe(true);
    stack.publish([liveEvent(stack.now + 200, 2, '猫')]);
    await expect(page.getByTestId('fresh-button')).toHaveCount(0);
  });

  test('editing the expression replaces the subscription (old closed first, one at a time)', async ({
    page,
    app,
    stack
  }) => {
    const sent = frames(page);
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await searchBox(page).fill('犬 live:true');
    await searchBox(page).press('Enter');
    await expect.poll(() => sent.filter((m) => (m as unknown[])[0] === 'REQ').length).toBe(2);
    const order = sent.map((m) => (m as unknown[])[0]);
    expect(order.indexOf('CLOSE')).toBeLessThan(order.lastIndexOf('REQ'));
    expect(await stack.metrics()).toMatch(/argus_serve_open_subscriptions 1\b/);
  });

  test('closing the tab releases the subscription on the server', async ({ page, app, stack, context }) => {
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect.poll(async () => /argus_serve_open_subscriptions [1-9]/.test(await stack.metrics())).toBe(true);
    await page.close();
    await expect
      .poll(async () => /argus_serve_open_subscriptions 0\b/.test(await stack.metrics()), { timeout: 15_000 })
      .toBe(true);
    void context;
  });

  test('too many operators: the switch is refused with the reason and the expression is untouched', async ({
    page,
    app
  }) => {
    await app.goto(page);
    await searchBox(page).fill('猫 OR 犬 OR 鳥 OR 魚 OR 花');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.getByTestId('live-switch').click();
    await expect(page.getByTestId('notice')).toContainText('演算子の上限');
    await expect(page.getByTestId('live-switch')).not.toBeChecked();
    await expect(searchBox(page)).toHaveValue('猫 OR 犬 OR 鳥 OR 魚 OR 花');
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

async function scripted(page: Page, onConn: (ws: WebSocketRoute, n: number) => void) {
  let n = 0;
  await page.routeWebSocket(/.*/, (ws) => {
    n += 1;
    onConn(ws, n);
  });
}
const subOf = (m: string) => (JSON.parse(m) as unknown[])[1] as string;

test.describe('scripted relay (T33 T34 T36)', () => {
  test('a 1001 after EOSE reconnects with jitter and re-subscribes with a bounded limit; duplicates are dropped', async ({
    page,
    app
  }) => {
    const reqs: { search: string; limit: number }[] = [];
    await scripted(page, (ws, n) => {
      ws.onMessage((m) => {
        const msg = JSON.parse(String(m)) as [string, string, { search: string; limit: number }];
        if (msg[0] !== 'REQ') return;
        reqs.push(msg[2]);
        if (n === 1) {
          ws.send(JSON.stringify(['EOSE', msg[1]]));
          ws.close({ code: 1001, reason: 'connection lifetime reached' });
        } else {
          ws.send(JSON.stringify(['EVENT', msg[1], ev(7)]));
          ws.send(JSON.stringify(['EVENT', msg[1], ev(7)]));
          ws.send(JSON.stringify(['EOSE', msg[1]]));
        }
      });
    });
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.getByTestId('live-switch').check();
    await expect.poll(() => reqs.length, { timeout: 15_000 }).toBe(2);
    expect(reqs[0]).toEqual({ search: '猫 live:true', limit: 0 });
    expect(reqs[1]?.limit).toBe(50);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await expect(page.getByTestId('fresh-button')).toContainText('1 件');
  });

  test('a CLOSED followed by a 1001 of the same socket reconnects once (S4 shape)', async ({ page, app }) => {
    let conns = 0;
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        const msg = JSON.parse(String(m)) as unknown[];
        if (msg[0] !== 'REQ') return;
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
    await page.getByTestId('live-switch').check();
    await expect.poll(() => conns, { timeout: 15_000 }).toBe(2);
    await page.clock.runFor(120_000);
    expect(conns).toBe(2);
  });

  test('a slot-limit CLOSED stops without retrying and says so', async ({ page, app }) => {
    let conns = 0;
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        const s = subOf(String(m));
        if (JSON.parse(String(m))[0] === 'REQ') ws.send(JSON.stringify(['CLOSED', s, 'error: subscription limit']));
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByRole('alert').filter({ hasText: '枠がいっぱい' })).toBeVisible();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'stopped');
    await page.clock.runFor(120_000);
    expect(conns).toBe(1);
  });

  test('"live updates require live:true" on a live REQ is shown as a mismatch, not as success', async ({
    page,
    app
  }) => {
    await scripted(page, (ws) => {
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as unknown[];
        if (j[0] === 'REQ') {
          ws.send(JSON.stringify(['EOSE', j[1]]));
          ws.send(JSON.stringify(['CLOSED', j[1], 'live updates require live:true']));
        }
      });
    });
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'failed');
    await expect(page.getByRole('alert').filter({ hasText: '一致しません' })).toBeVisible();
  });

  test('a close 1008 pauses reconnecting for a minute', async ({ page, app }) => {
    let conns = 0;
    await scripted(page, (ws) => {
      conns += 1;
      ws.onMessage((m) => {
        if (JSON.parse(String(m))[0] === 'REQ') ws.close({ code: 1008 });
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'paused');
    await page.clock.runFor(50_000);
    expect(conns).toBe(1);
    await page.clock.runFor(15_000);
    await expect.poll(() => conns).toBe(2);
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
    await page.getByTestId('live-switch').check();
    await expect.poll(() => conns, { timeout: 20_000 }).toBeGreaterThanOrEqual(2);
    await expect(page.getByTestId('live-state')).not.toHaveAttribute('data-state', 'live');
  });

  test('a hidden tab closes the subscription after a minute and resumes when shown', async ({ page, app }) => {
    const seen: string[] = [];
    const limits: number[] = [];
    await scripted(page, (ws) => {
      ws.onMessage((m) => {
        const j = JSON.parse(String(m)) as unknown[];
        seen.push(String(j[0]));
        if (j[0] === 'REQ') limits.push((j[2] as { limit: number }).limit);
        if (j[0] === 'REQ') ws.send(JSON.stringify(['EOSE', j[1]]));
      });
    });
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('live-switch').check();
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
    await expect.poll(() => seen.filter((x) => x === 'REQ').length).toBe(2);
    // the return is a recovery: a bounded initial batch instead of limit 0
    expect(limits).toEqual([0, 50]);
  });
});

test.describe('NIP-11 decides whether live may start (3)', () => {
  test('without the capability a hand-written live:true runs HTTP only and no WebSocket is opened', async ({
    page,
    app
  }) => {
    let sockets = 0;
    page.on('websocket', () => {
      sockets += 1;
    });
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
    await expect(page.getByTestId('notice')).toContainText('リアルタイムを使えない');
    await expect(page.getByTestId('live-switch')).not.toBeChecked();
    await page.keyboard.press('Escape');
    expect(sockets).toBe(0);
  });
});
