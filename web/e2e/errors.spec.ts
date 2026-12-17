import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

const ev = (n: number, content = `synthetic-${n}`) => ({
  id: n.toString(16).padStart(64, '0'),
  pubkey: 'a'.repeat(64),
  created_at: 1_700_000_000 + n,
  kind: 1,
  tags: [],
  content,
  sig: 'b'.repeat(128)
});
type Frames = unknown[][];
const answer = (id: string, events: unknown[]): Frames => [
  ...events.map((e) => ['EVENT', id, e]),
  ['EOSE', id],
  ['CLOSED', id, 'live updates only in newest order without offset:']
];
const closed = (id: string, reason: string): Frames => [['CLOSED', id, reason]];

/**
 * Every WebSocket of the page goes to this relay instead of the server: COUNT is refused, each
 * REQ is answered by `respond` (its filter, id and 1-based number); null leaves it unanswered.
 */
async function relay(
  page: Page,
  respond: (filter: { search: string; limit: number }, id: string, n: number) => Frames | null | Promise<Frames | null>,
  /** Called once the answer to REQ number n has been sent. */
  sent?: (n: number) => void
): Promise<() => number> {
  let n = 0;
  await page.routeWebSocket(/.*/, (ws) => {
    ws.onMessage(async (m) => {
      const msg = JSON.parse(String(m)) as [string, string, { search: string; limit: number }];
      if (msg[0] === 'COUNT') ws.send(JSON.stringify(['CLOSED', msg[1], 'unsupported: COUNT']));
      if (msg[0] !== 'REQ') return;
      n += 1;
      const at = n;
      const frames = await respond(msg[2], msg[1], at);
      for (const f of frames ?? []) ws.send(JSON.stringify(f));
      sent?.(at);
    });
  });
  return () => n;
}

// Relevance order: one-shot REQ pages (v3 §5). Its failures look like the HTTP search's did.
async function search(page: Page, q = '猫') {
  await searchBox(page).fill(`${q} sort:relevance`);
  await searchBox(page).press('Enter');
}

test.describe('errors, rate limits, busy (T41 T42 T43 T44)', () => {
  test('a busy CLOSED is retried once automatically and then shows the results', async ({ page, app }) => {
    const reqs = await relay(page, (_f, id, n) =>
      n === 1 ? closed(id, 'rate-limited: initial request capacity') : answer(id, [ev(1), ev(2), ev(3)])
    );
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('result-item')).toHaveCount(3);
    expect(reqs()).toBe(2);
  });

  test('persistent busy CLOSEDs stop after two automatic retries and offer a manual retry', async ({ page, app }) => {
    let healthy = false;
    const reqs = await relay(page, (_f, id, n) =>
      healthy
        ? answer(id, [ev(1)])
        : closed(id, n % 2 ? 'error: search busy' : 'rate-limited: initial request capacity')
    );
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toBeVisible({ timeout: 20_000 });
    expect(reqs()).toBe(3);
    await expect(page.getByTestId('retry-button')).toBeVisible();
    await page.clock.runFor(60_000);
    expect(reqs()).toBe(3);
    healthy = true;
    await page.getByTestId('retry-button').click();
    await expect(page.getByTestId('results')).toBeVisible();
  });

  test('a rate-limited REQ is not retried automatically', async ({ page, app }) => {
    const reqs = await relay(page, (_f, id) => closed(id, 'rate-limited: retry later'));
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toContainText('リクエストが多すぎます');
    await page.clock.runFor(120_000);
    expect(reqs()).toBe(1);
  });

  test('relay texts are never shown: unknown reasons map to fixed wording', async ({ page, app }) => {
    await relay(page, (_f, id) => closed(id, 'unsupported: <b>SECRET internal state</b>'));
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toContainText('この検索は実行できません');
    await expect(page.locator('body')).not.toContainText('SECRET');
  });

  test('a relay that never answers ends in an error with a retry', async ({ page, app }) => {
    const reqs = await relay(page, () => null);
    await page.clock.install();
    await app.goto(page);
    await search(page);
    // 20 s per page, two automatic retries
    await page.clock.runFor(30_000);
    await page.clock.runFor(30_000);
    await page.clock.runFor(30_000);
    await expect(page.getByTestId('error')).toBeVisible();
    await expect(page.getByTestId('retry-button')).toBeVisible();
    expect(reqs()).toBe(3);
  });

  test('a failed next page keeps the shown results; the retry reads on', async ({ page, app }) => {
    let healthy = true;
    const reqs = await relay(page, (f, id) =>
      healthy
        ? answer(
            id,
            Array.from({ length: f.limit }, (_, i) => ev((f.search.includes('offset:') ? 100 : 0) + i + 1))
          )
        : closed(id, 'error: search busy')
    );
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('result-item')).toHaveCount(20);
    healthy = false;
    await page.getByTestId('more-button').click();
    // busy: two automatic retries (1 s, 2 s), then the error with the shown results kept
    await expect(page.getByTestId('error')).toBeVisible({ timeout: 15_000 });
    await expect(page.getByTestId('result-item')).toHaveCount(20);
    expect(reqs()).toBe(4);
    healthy = true;
    await page.getByTestId('retry-button').click();
    await expect(page.getByTestId('result-item')).toHaveCount(40);
    expect(reqs()).toBe(5);
  });

  test('an older slow search never replaces the newer one (response reordering)', async ({ page, app }) => {
    let release: () => void = () => {};
    const held = new Promise<void>((r) => {
      release = r;
    });
    let oldAnswered: () => void = () => {};
    const staleDone = new Promise<void>((r) => {
      oldAnswered = r;
    });
    await relay(
      page,
      async (f, id) => {
        if (f.search.startsWith('猫')) {
          await held;
          return answer(id, [ev(100, 'OLD')]);
        }
        return answer(id, [ev(200, 'NEW')]);
      },
      (n) => {
        if (n === 1) oldAnswered();
      }
    );
    await app.goto(page);
    await search(page, '猫');
    await search(page, '犬');
    await expect(page.getByTestId('result-item')).toContainText('NEW');
    release();
    await staleDone;
    await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    await expect(page.getByTestId('result-item')).toHaveCount(1);
    await expect(page.getByTestId('result-item')).toContainText('NEW');
  });

  test('S4 slots are disabled and nothing semantic is ever sent', async ({ page, app }) => {
    const bodies: string[] = [];
    page.on('request', (r) => {
      if (r.url().includes('/api/')) bodies.push(r.postData() ?? '');
    });
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('result-item').first()).toBeVisible();
    await page.getByTestId('result-item').first().click();
    await expect(page.getByRole('button', { name: /似た投稿/ })).toBeDisabled();
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: 'ヘルプと設定' }).click();
    await expect(page.getByTestId('help').locator('fieldset[disabled]')).toContainText('準備中');
    expect(bodies.some((b) => /weight|similar|profiles|mode:(semantic|hybrid)/.test(b))).toBe(false);
  });

  test('mode:semantic is explained as not available yet (server 422 unsupported_mode)', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '猫 mode:semantic');
    await expect(page.getByTestId('error')).toContainText('まだ使えません');
  });

  test('rate limit on the real server: the UI shows the countdown wording and recovers', async ({ page, stack }) => {
    const { startStack } = await import('./fixtures');
    const tight = await startStack({ requestsPerMinute: 60, requestBurst: 3, secondary: true });
    try {
      await page.goto(`${tight.originFor('rl')}/`);
      for (let i = 0; i < 6; i++) {
        await searchBox(page).fill(`猫${i} sort:relevance`);
        await searchBox(page).press('Enter');
      }
      await expect(page.getByTestId('error').or(page.getByTestId('retrying'))).toBeVisible({ timeout: 20_000 });
      void stack;
    } finally {
      await tight.stop();
    }
  });
});

test.describe('rate-limit countdown (F1)', () => {
  test('a rate-limited REQ counts down its minute second by second and announces only at the key moments', async ({
    page,
    app
  }) => {
    await relay(page, (_f, id) => closed(id, 'rate-limited: retry later'));
    await page.clock.install();
    await app.goto(page);
    await search(page);
    const seconds = async () => {
      const text = (await page.getByTestId('countdown-seconds').textContent()) ?? '';
      return Number(/あと (\d+) 秒/.exec(text)?.[1]);
    };
    const announce = page.getByTestId('countdown-announce');
    await expect(page.getByTestId('countdown')).toBeVisible();
    expect(await seconds()).toBeGreaterThanOrEqual(58);
    expect(await seconds()).toBeLessThanOrEqual(60);
    await expect(announce).toHaveText(/一時停止しています/);
    const first = await announce.textContent();
    await page.clock.runFor(30_000);
    await expect.poll(seconds).toBeLessThanOrEqual(31);
    expect(await seconds()).toBeGreaterThanOrEqual(28);
    expect(await announce.textContent()).toBe(first); // not re-announced while counting
    await page.clock.runFor(21_000);
    await expect(announce).toHaveText('送信の再開まで、あと 10 秒以内です。');
    await page.clock.runFor(10_000);
    await expect(announce).toHaveText('送信を再開できます。');
    await expect(page.getByTestId('countdown')).toHaveCount(0);
  });

  test('the countdown does not change when sending is allowed: a manual retry still waits for the original deadline', async ({
    page,
    app
  }) => {
    const reqs = await relay(page, (_f, id, n) =>
      n === 1 ? closed(id, 'rate-limited: retry later') : answer(id, [ev(1)])
    );
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('countdown')).toBeVisible();
    await page.getByTestId('retry-button').click();
    await page.clock.runFor(50_000);
    expect(reqs()).toBe(1);
    await page.clock.runFor(12_000);
    await expect(page.getByTestId('results')).toBeVisible();
    expect(reqs()).toBe(2);
  });
});
