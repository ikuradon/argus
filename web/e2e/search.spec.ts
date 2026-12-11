import { expect, searchBox, test } from './fixtures';

test.describe('search, chips, paging, detail (T7 T8 T10 T11 T14)', () => {
  test('a search shows results and the chips of the expression', async ({ page, app }) => {
    await app.goto(page);
    await expect(page.getByTestId('intro')).toBeVisible();
    await searchBox(page).fill('猫 -犬 kind:1');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await expect(page.getByTestId('result-item').first()).toContainText('猫');
    await expect(page.getByTestId('count')).toContainText('件を表示');
    const kinds = await page.getByTestId('chip').evaluateAll((els) => els.map((e) => (e as HTMLElement).dataset.kind));
    expect(kinds).toEqual(['word', 'word', 'kind']);
    await expect(page.getByTestId('chip').nth(1)).toHaveClass(/negated/);
  });

  test('zero results show the empty state without a reason', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('存在しない語zzzqq');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('empty')).toContainText('該当する投稿がありません');
    await expect(page.getByTestId('empty')).not.toContainText(/削除|拒否|失効/);
  });

  test('"もっと見る" continues with the cursor without duplicates and ends cleanly', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('写真');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('result-item')).toHaveCount(20);
    await page.getByTestId('more-button').click();
    await expect(page.getByTestId('result-item')).toHaveCount(40);
    await page.getByTestId('more-button').click();
    await expect(page.getByTestId('result-item')).toHaveCount(60);
    await page.getByTestId('more-button').click();
    await expect(page.getByTestId('end')).toContainText('これ以上の結果はありません');
    const ids = await page
      .getByTestId('result-item')
      .evaluateAll((els) => els.map((e) => (e as HTMLElement).dataset.id));
    expect(new Set(ids).size).toBe(ids.length);
    expect(ids.length).toBe(70);
  });

  test('changing the expression starts again from the first page', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('写真');
    await searchBox(page).press('Enter');
    await page.getByTestId('more-button').click();
    await expect(page.getByTestId('result-item')).toHaveCount(40);
    await searchBox(page).fill('猫 写真');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('result-item')).toHaveCount(7);
    await expect(page.getByTestId('more-button')).toHaveCount(0);
  });

  test('a syntax error shows the position and runs no search', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('猫 OR');
    await expect(page.getByTestId('parse-error')).toBeVisible();
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('error')).toBeVisible();
    await expect(page.getByTestId('results')).toHaveCount(0);
  });

  test('chips can be removed and edited', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('猫 犬 kind:1');
    await expect(page.getByTestId('chip')).toHaveCount(3);
    await page.getByRole('button', { name: /kind kind:1 を条件から外す/ }).click();
    await expect(searchBox(page)).toHaveValue('猫 犬');
    await page.getByRole('button', { name: '語 犬 を編集' }).click();
    await page.getByRole('textbox', { name: '語を編集' }).fill('鳥');
    await page.getByRole('textbox', { name: '語を編集' }).press('Enter');
    await expect(searchBox(page)).toHaveValue('猫 鳥');
  });

  test('the advanced form round-trips and keeps what it cannot represent', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('猫 -(犬 OR 鳥) kind:1');
    await expect(page.getByTestId('chip').first()).toBeVisible();
    await page.getByTestId('advanced-button').click();
    await expect(page.getByTestId('advanced')).toBeVisible();
    await expect(page.getByTestId('advanced')).toContainText('フォームで表せない条件が 1 個');
    // untouched apply changes nothing
    await page.getByTestId('advanced-apply').click();
    await expect(searchBox(page)).toHaveValue('猫 -(犬 OR 鳥) kind:1');
    // edit one field, the opaque negated group keeps its place
    await page.getByTestId('advanced-button').click();
    await page.locator('[data-field=kinds]').fill('42');
    await page.locator('[data-add=tags]').click();
    await page.locator('[data-field=tags]').fill('nostr');
    await page.getByTestId('advanced-apply').click();
    await expect(searchBox(page)).toHaveValue('猫 -(犬 OR 鳥) kind:42 t:nostr');
  });

  test('a detail dialog shows the post as text and can add the author as a filter', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('xss猫');
    await searchBox(page).press('Enter');
    await page.getByTestId('result-item').first().click();
    const detail = page.getByTestId('detail');
    await expect(detail).toBeVisible();
    await expect(page.getByTestId('detail-body')).toContainText('<img src=x onerror');
    expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
    expect(await page.locator('[data-testid=detail-body] img, [data-testid=detail-body] script').count()).toBe(0);
    await page.getByRole('button', { name: 'この投稿者で絞る' }).click();
    await expect(searchBox(page)).toHaveValue(/^xss猫 from:npub1/);
    await expect(searchBox(page)).toBeFocused();
  });
});

test.describe('the form is built from the parse of the text in the box (4)', () => {
  test('opening the advanced form right after typing waits for that text to be parsed', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('犬 OR 鳥');
    await page.getByTestId('advanced-button').click();
    const anyOf = page.locator('[data-field=anyOf]');
    await expect(anyOf).toHaveCount(2);
    await expect(anyOf.nth(0)).toHaveValue('犬');
    await expect(anyOf.nth(1)).toHaveValue('鳥');
  });
});
