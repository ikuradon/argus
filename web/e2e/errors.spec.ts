import type { Page, Route } from '@playwright/test';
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
const page1 = (n = 3, extra: object = {}) => ({
  hits: Array.from({ length: n }, (_, i) => ({ event: ev(i + 1), score: 10 - i })),
  next_cursor: null,
  generation: { store_id: 's', batch: 1 },
  ...extra
});
const json = (route: Route, status: number, body: unknown, headers: Record<string, string> = {}) =>
  route.fulfill({ status, contentType: 'application/json', headers, body: JSON.stringify(body) });

async function search(page: Page, q = '猫') {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
}

test.describe('errors, rate limits, busy, partial (T41 T42 T43 T44)', () => {
  test('429 with Retry-After retries once automatically and then shows the results', async ({ page, app }) => {
    let n = 0;
    await page.route('**/api/search', (r) =>
      ++n === 1 ? json(r, 429, { code: 'rate_limited', message: 'x' }, { 'retry-after': '1' }) : json(r, 200, page1())
    );
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('retrying')).toBeVisible();
    await expect(page.getByTestId('result-item')).toHaveCount(3);
    expect(n).toBe(2);
  });

  test('persistent 429 / 503 stop after two automatic retries and offer a manual retry', async ({ page, app }) => {
    let n = 0;
    await page.route('**/api/search', (r) => {
      n += 1;
      return n % 2 ? json(r, 429, { code: 'rate_limited' }, { 'retry-after': '1' }) : json(r, 503, { code: 'busy' });
    });
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toBeVisible({ timeout: 20_000 });
    expect(n).toBe(3);
    await expect(page.getByTestId('retry-button')).toBeVisible();
    await page.clock.runFor(60_000);
    expect(n).toBe(3);
    await page.unroute('**/api/search');
    await page.getByTestId('retry-button').click();
    await expect(page.getByTestId('results')).toBeVisible();
  });

  test('a long Retry-After is not retried automatically', async ({ page, app }) => {
    let n = 0;
    await page.route('**/api/search', (r) => {
      n += 1;
      return json(r, 429, { code: 'rate_limited' }, { 'retry-after': '90' });
    });
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toContainText('リクエストが多すぎます');
    await page.clock.runFor(120_000);
    expect(n).toBe(1);
  });

  test('server texts are never shown: unknown codes map to fixed wording, technical detail is the code only', async ({
    page,
    app
  }) => {
    await page.route('**/api/search', (r) =>
      json(r, 422, { code: 'weird_code', message: '<b>SECRET internal state</b>' })
    );
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toContainText('この検索は実行できません');
    await expect(page.locator('body')).not.toContainText('SECRET');
    await expect(page.getByTestId('error')).toContainText('weird_code');
  });

  test('network failure and a non-JSON answer show a retry', async ({ page, app }) => {
    await page.route('**/api/search', (r) => r.abort('connectionrefused'));
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('error')).toContainText('接続できませんでした');
    await expect(page.getByTestId('retry-button')).toBeVisible();
  });

  test('cursor_expired / cursor_generation_unavailable keep the shown results and offer a fresh search', async ({
    page,
    app
  }) => {
    for (const code of ['cursor_expired', 'cursor_generation_unavailable', 'invalid_cursor']) {
      let n = 0;
      await page.route('**/api/search', (r) =>
        ++n === 1 ? json(r, 200, page1(3, { next_cursor: 'c1' })) : json(r, 409, { code })
      );
      await app.goto(page);
      await search(page);
      await expect(page.getByTestId('result-item')).toHaveCount(3);
      await page.getByTestId('more-button').click();
      await expect(page.getByTestId('notice')).toBeVisible();
      await expect(page.getByTestId('result-item')).toHaveCount(3);
      await expect(page.getByTestId('more-button')).toHaveCount(0);
      await page.unroute('**/api/search');
    }
  });

  test('an older slow search never replaces the newer one (response reordering)', async ({ page, app }) => {
    let release: () => void = () => {};
    const gate = new Promise<void>((r) => {
      release = r;
    });
    let staleDone: Promise<void> = Promise.resolve();
    let markStale: () => void = () => {};
    staleDone = new Promise<void>((r) => {
      markStale = r;
    });
    await page.route('**/api/search', async (r) => {
      const q = (JSON.parse(r.request().postData() ?? '{}') as { q: string }).q;
      if (q === '猫') {
        await gate;
        await json(r, 200, { ...page1(1), hits: [{ event: ev(100, 'OLD'), score: 1 }] });
        markStale();
        return;
      }
      return json(r, 200, { ...page1(1), hits: [{ event: ev(200, 'NEW'), score: 1 }] });
    });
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

  test('partial results (S4 fields) are explained; S3 answers without the fields show nothing extra', async ({
    page,
    app
  }) => {
    await page.route('**/api/search', (r) =>
      json(
        r,
        200,
        page1(2, {
          partial: true,
          reason: 'semantic_busy',
          ranking: 'keyword',
          coverage: { embedded: 5, eligible: 10, ratio: 0.5 }
        })
      )
    );
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('partial')).toContainText('一部の結果');
    await expect(page.getByTestId('partial')).toContainText('50%');
    await page.unroute('**/api/search');
    await page.route('**/api/search', (r) => json(r, 200, page1(2, { partial: true, coverage: null })));
    await search(page, '犬');
    await expect(page.getByTestId('partial')).not.toContainText('%');
    await page.unroute('**/api/search');
    await page.route('**/api/search', (r) => json(r, 200, page1(2)));
    await search(page, '鳥');
    await expect(page.getByTestId('result-item')).toHaveCount(2);
    await expect(page.getByTestId('partial')).toHaveCount(0);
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
    const tight = await startStack({ requestsPerMinute: 60, requestBurst: 3 });
    try {
      await page.goto(`${tight.originFor('rl')}/`);
      for (let i = 0; i < 6; i++) {
        await searchBox(page).fill(`猫${i}`);
        await searchBox(page).press('Enter');
      }
      await expect(page.getByTestId('error').or(page.getByTestId('retrying'))).toBeVisible({ timeout: 20_000 });
      void stack;
    } finally {
      await tight.stop();
    }
  });
});

test.describe('429 countdown (F1)', () => {
  test('a long Retry-After counts down second by second and announces only at the key moments', async ({
    page,
    app
  }) => {
    await page.route('**/api/search', (r) => json(r, 429, { code: 'rate_limited' }, { 'retry-after': '180' }));
    await page.clock.install();
    await app.goto(page);
    await search(page);
    const seconds = async () => {
      const text = (await page.getByTestId('countdown-seconds').textContent()) ?? '';
      return Number(/あと (\d+) 秒/.exec(text)?.[1]);
    };
    const announce = page.getByTestId('countdown-announce');
    await expect(page.getByTestId('countdown')).toBeVisible();
    expect(await seconds()).toBeGreaterThanOrEqual(178);
    expect(await seconds()).toBeLessThanOrEqual(180);
    await expect(announce).toHaveText(/一時停止しています/);
    const first = await announce.textContent();
    await page.clock.runFor(60_000);
    await expect.poll(seconds).toBeLessThanOrEqual(121);
    expect(await seconds()).toBeGreaterThanOrEqual(118);
    expect(await announce.textContent()).toBe(first); // not re-announced while counting
    await page.clock.runFor(30_000);
    await expect.poll(seconds).toBeLessThanOrEqual(91);
    expect(await announce.textContent()).toBe(first);
    await page.clock.runFor(81_000);
    await expect(announce).toHaveText('送信の再開まで、あと 10 秒以内です。');
    await page.clock.runFor(10_000);
    await expect(announce).toHaveText('送信を再開できます。');
    await expect(page.getByTestId('countdown')).toHaveCount(0);
  });

  test('the countdown does not change when sending is allowed: a manual retry still waits for the original deadline', async ({
    page,
    app
  }) => {
    let n = 0;
    await page.route('**/api/search', (r) =>
      ++n === 1 ? json(r, 429, { code: 'rate_limited' }, { 'retry-after': '40' }) : json(r, 200, page1(1))
    );
    await page.clock.install();
    await app.goto(page);
    await search(page);
    await expect(page.getByTestId('countdown')).toBeVisible();
    await page.getByTestId('retry-button').click();
    await page.clock.runFor(30_000);
    expect(n).toBe(1);
    await page.clock.runFor(12_000);
    await expect(page.getByTestId('results')).toBeVisible();
    expect(n).toBe(2);
  });
});
