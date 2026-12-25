import AxeBuilder from '@axe-core/playwright';
import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Add-ons A+B against the real stack: the count graph on POST /api/aggregate and grammar 5 in the
// page (fixture: the グラフ events of e2e/fixture.mjs, synthetic). With ARGUS_ADDON_SHOTS set, the
// new parts also leave screenshots there.
const shots = process.env.ARGUS_ADDON_SHOTS;
if (shots) mkdirSync(shots, { recursive: true });
const shot = async (page: Page, name: string) => {
  if (shots) await page.screenshot({ path: `${shots}/${name}.png` });
};

async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('count')).toHaveText(/件を表示/);
}
const axe = async (page: Page) =>
  (
    await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
  ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);

test.describe('add-ons A+B', () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 900 });
  });

  test('the count graph shows posts over time and by kind, and narrows to one bucket', async ({ page, app }) => {
    await app.goto(page);
    const asked: unknown[] = [];
    page.on('request', (r) => {
      if (r.url().endsWith('/api/aggregate')) asked.push(r.postDataJSON());
    });
    await search(page, 'グラフ');
    // nothing is counted until the reader opens the graph
    expect(asked).toEqual([]);
    await page.getByTestId('counts-toggle').click();
    await expect(page.getByTestId('counts-toggle')).toHaveAttribute('aria-expanded', 'true');
    const counts = page.getByTestId('counts');
    await expect(counts).toContainText(/合計 \d+ 件（1 時間ごと）/);
    // the total is the sum of the kinds (the posts the index has; ingest may drop a few)
    const total = Number(/合計 (\d+) 件/.exec((await counts.textContent()) ?? '')?.[1]);
    expect(total).toBeGreaterThan(150);
    expect(asked).toHaveLength(1);
    expect(asked[0]).toMatchObject({ q: 'グラフ', bucket: 'hour' });
    const kinds = page.getByTestId('counts-kinds');
    await expect(kinds.locator('li').nth(0)).toContainText('投稿');
    await expect(kinds.locator('li').nth(0)).toContainText(String(total - 4));
    await expect(kinds.locator('li').nth(1)).toContainText('チャンネル');
    await expect(kinds.locator('li').nth(1)).toContainText('4');
    await shot(page, '11-counts-7d');
    // the keyboard picks a bucket; its number shows under the chart
    await page.getByTestId('counts-chart').focus();
    await page.keyboard.press('End');
    await page.keyboard.press('ArrowLeft');
    await expect(page.getByTestId('counts-pick')).toContainText(/時台: \d+ 件/);
    await expect(page.getByTestId('counts-chart')).toHaveAttribute('aria-valuetext', /件/);
    await shot(page, '11-counts-pick');
    // days, and the same counts in a table
    await page.getByTestId('counts-range-30d').click();
    await expect(counts).toContainText(`合計 ${total} 件（1 日ごと（JST））`);
    expect(asked).toHaveLength(2);
    await page.getByTestId('counts-table').locator('summary').click();
    // 30 days from now start inside a day: 30 or 31 JST days
    expect([30, 31]).toContain(await page.getByTestId('counts-table').locator('tbody tr').count());
    await shot(page, '11-counts-30d');
    // narrowing adds a grammar-5 instant range for the chosen day
    await page.getByTestId('counts-chart').focus();
    await page.keyboard.press('End');
    await page.getByTestId('counts-narrow').click();
    await expect(searchBox(page)).toHaveValue(
      /^グラフ since:\d{4}-\d{2}-\d{2}T00:00:00\+09:00 until:\d{4}-\d{2}-\d{2}T23:59:59\+09:00$/
    );
    await expect(page.getByTestId('count')).toHaveText(/件を表示/);
    // the graph follows the new search
    await expect(counts).toContainText(/合計 \d+ 件/);
    expect(asked).toHaveLength(3);
  });

  test('a busy or too expensive count says so; only the busy one offers a retry', async ({ page, app }) => {
    await app.goto(page);
    let answer = { status: 503, code: 'aggregate_busy' };
    let calls = 0;
    await page.route('**/api/aggregate', (route) => {
      calls += 1;
      return route.fulfill({
        status: answer.status,
        contentType: 'application/json',
        body: JSON.stringify({ code: answer.code, message: 'x' })
      });
    });
    await search(page, 'グラフ');
    await page.getByTestId('counts-toggle').click();
    const error = page.getByTestId('counts-error');
    await expect(error).toContainText('件数の集計が混み合っています。');
    await shot(page, '11-counts-busy');
    // an error does not ask again by itself
    expect(calls).toBe(1);
    answer = { status: 422, code: 'query_too_expensive' };
    await error.getByRole('button', { name: '再試行' }).click();
    await expect(error).toContainText('検索が重すぎます。');
    await expect(error.getByRole('button', { name: '再試行' })).toHaveCount(0);
    expect(calls).toBe(2);
  });

  test('grammar 5: is:, relative times and proximity run, and show as chips', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'グラフ -is:reply since:-2d "合成 投稿"~1');
    const labels = await page.getByTestId('chip').allTextContents();
    expect(labels.join(' ')).toContain('-is:reply');
    expect(labels.join(' ')).toContain('since:-2d');
    expect(labels.join(' ')).toContain('"合成 投稿"~1');
    await expect(page.getByTestId('result-item').first()).toContainText('グラフ 合成の投稿');
    // the chips' labels name the new keys
    await expect(page.getByTestId('chips')).toContainText('近接');
    await shot(page, '12-grammar5');
    // completion knows the new keys
    await searchBox(page).fill('');
    await searchBox(page).click();
    await page.keyboard.type('th');
    await expect(page.getByTestId('suggest')).toContainText('thread:');
  });

  test('axe finds no violations in the count graph (light and dark)', async ({ page, app }) => {
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await app.goto(page);
      await search(page, 'グラフ');
      await page.getByTestId('counts-toggle').click();
      await expect(page.getByTestId('counts')).toContainText(/合計 \d+ 件/);
      await page.getByTestId('counts-chart').focus();
      await page.keyboard.press('End');
      await page.getByTestId('counts-table').locator('summary').click();
      expect(await axe(page), `counts ${scheme}`).toEqual([]);
      if (scheme === 'dark') await shot(page, '11-counts-dark');
    }
  });
});
