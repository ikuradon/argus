import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Add-ons D against the real stack (fixture: the 写真 posts and the xss post of e2e/fixture.mjs,
// synthetic): proximity and word prefixes are highlighted in the text, `similar:` lists posts like
// one in relevance order with no count, and the recent-topics panel searches a topic.
async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('count')).toHaveText(/件を表示|見つかりません|0 件/);
}

test.describe('add-ons D', () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 900 });
  });

  test('a proximity search marks both sides', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '猫 AROUND 3 写真');
    const first = page.getByTestId('result-item').first();
    await expect(first).toContainText('猫の写真');
    const marked = await first.locator('mark').allTextContents();
    expect(marked).toContain('猫');
    expect(marked).toContain('写真');
  });

  test('a word prefix marks the whole word, and a short one is refused', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'javas*');
    const first = page.getByTestId('result-item').first();
    await expect(first.locator('mark').first()).toHaveText('javascript');
    await searchBox(page).fill('ja*');
    await searchBox(page).press('Enter');
    await expect(page.getByText('前方一致（nost*）は英字・数字 3 文字以上').first()).toBeVisible();
  });

  test('similar: lists posts like one in relevance order, without a count', async ({ page, app }) => {
    const reply = await page.request.post(`${app.origin}/api/search`, {
      data: { q: '猫 写真', limit: 1 },
      headers: { 'content-type': 'application/json' }
    });
    expect(reply.status()).toBe(200);
    const id = (await reply.json()).hits[0].event.id as string;
    await app.goto(page);
    await search(page, `similar:${id}`);
    await expect(page.getByTestId('result-item').first()).toContainText('写真');
    await expect(page.getByTestId('total')).toHaveCount(0);
    expect(decodeURIComponent(page.url())).toContain(`similar:${id}`);
  });

  test('recent topics open on demand and search a topic', async ({ page, app }) => {
    let asked = 0;
    page.on('request', (r) => {
      if (r.url().endsWith('/api/topics')) asked += 1;
    });
    await app.goto(page);
    expect(asked).toBe(0);
    await page.getByTestId('topics-toggle').click();
    const panel = page.getByTestId('topics');
    await expect(panel).toContainText(/無作為に \d+ 件|目立つ話題がありません/);
    expect(asked).toBe(1);
    await page.getByTestId('topics-range-1h').click();
    await expect(panel).toContainText(/無作為に \d+ 件|目立つ話題がありません/);
    const topics = panel.getByTestId('topic');
    if ((await topics.count()) > 0) {
      const text = (await topics.first().textContent())?.trim() ?? '';
      await topics.first().click();
      await expect(page.getByTestId('count')).toHaveText(/件を表示|見つかりません|0 件/);
      expect(decodeURIComponent(page.url())).toContain(text);
    }
  });
});
