import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Grammar 7 against the real stack: operators, the text a post was found by, per_author:, the form.

async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('count')).toHaveText(/件を表示|見つかりません|0 件/);
}

test.describe('grammar 7', () => {
  test('a word in an image description finds the post and the card shows that text', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '灯台');
    const card = page.getByTestId('result-item');
    await expect(card).toHaveCount(1);
    await expect(card.getByTestId('article-title')).toHaveText('七版の題');
    await expect(card.getByTestId('matched-text')).toContainText('画像の説明');
    await expect(card.getByTestId('matched-text').locator('mark')).toHaveText('灯台');
  });

  test('the new operators search, and a tag written in the text is a tag', async ({ page, app }) => {
    await app.goto(page);
    for (const [q, count] of [
      ['title:七版', 1],
      ['七版 is:quote', 1],
      ['t:七版タグ', 1],
      ['geo:xn76u~5km', 1],
      ['七版 images:>=1', 1],
      ['七版', 4],
      ['七版 per_author:1', 3]
    ] as const) {
      await search(page, q);
      await expect(page.getByTestId('result-item'), q).toHaveCount(count);
    }
  });

  test('the form writes the new conditions', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('七版');
    await page
      .getByRole('button', { name: /詳細検索/ })
      .first()
      .click();
    const form = page.getByTestId('advanced');
    await form.locator('[data-field="len"]').fill('>=5');
    await form.locator('[data-field="geo"]').fill('xn76u');
    await form.locator('[data-field="perAuthor"]').selectOption('2');
    await expect(form.getByTestId('advanced-preview')).toHaveText('七版 len:>=5 geo:xn76u per_author:2');
    await form.getByTestId('advanced-search').click();
    await expect(page.getByTestId('result-item')).toHaveCount(1);
  });
});
