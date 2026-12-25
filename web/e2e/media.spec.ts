import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Avatars, image previews and kind 0 profiles (fixture: the プレビュー events of MEDIA_KEY). Images
// come from a stubbed https host (e2e/fixtures.ts); nothing leaves the machine.
async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('results')).toBeVisible();
}
const card = (page: Page, text: string) => page.getByTestId('result-item').filter({ hasText: text });

test.describe('remote images', () => {
  test('avatars show the kind 0 picture over the initial, lazily, without a referrer', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true });
    await search(page, 'プレビュー');
    const avatar = card(page, 'プレビュー 1 枚').getByTestId('avatar');
    const img = avatar.locator('img');
    await expect(img).toHaveClass(/loaded/);
    await expect(img).toHaveAttribute('src', 'https://img.example/avatar.png');
    await expect(img).toHaveAttribute('loading', 'lazy');
    await expect(img).toHaveAttribute('referrerpolicy', 'no-referrer');
    await expect(img).toHaveAttribute('width', '40');
    await expect(img).toHaveAttribute('height', '40');
    // the initial stays underneath as the placeholder
    await expect(avatar).toContainText('プ');
    const box = await avatar.boundingBox();
    expect([box?.width, box?.height]).toEqual([40, 40]);
  });

  test('a picture that fails to load leaves the initial', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true });
    await page.route('https://img.example/avatar.png', (route) => route.fulfill({ status: 404, body: '' }));
    await search(page, 'プレビュー');
    const avatar = card(page, 'プレビュー 1 枚').getByTestId('avatar');
    await expect(avatar.locator('img')).toHaveCount(0);
    await expect(avatar).toHaveText('プ');
  });

  test('image links become thumbnails that open the image; failures keep only the link', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true });
    await search(page, 'プレビュー');
    const one = card(page, 'プレビュー 1 枚').getByTestId('previews');
    await expect(one).toHaveAttribute('data-count', '1');
    const img = one.locator('img');
    await expect(img).toHaveAttribute('alt', '夕焼けの海');
    await expect(img).toHaveAttribute('referrerpolicy', 'no-referrer');
    await expect(img).toHaveAttribute('loading', 'lazy');
    await expect(img).toHaveAttribute('width', '1200');
    await expect(one.locator('a')).toHaveAttribute('style', /aspect-ratio: 1500 \/ 1000/);

    const three = card(page, 'プレビュー 3 枚').getByTestId('previews');
    await expect(three).toHaveAttribute('data-count', '3');
    await expect(three).toHaveClass(/grid/);
    // http is loaded over https; the click goes to the URL as written
    await expect(three.locator('img').nth(2)).toHaveAttribute('src', 'https://img.example/c.gif');
    await expect(three.locator('a').nth(2)).toHaveAttribute('href', 'http://img.example/c.gif');
    await expect(three.locator('a').first()).toHaveAttribute('target', '_blank');

    const broken = card(page, '壊れた画像');
    await expect(broken.getByTestId('previews')).toHaveCount(0);
    await expect(broken.locator('a.media')).toHaveAttribute('href', 'https://img.example/broken.png');
  });

  test('a content warning hides the text and the thumbnails until the reader asks', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true });
    await search(page, 'プレビュー');
    const id = await card(page, 'ネタバレ').getAttribute('data-id');
    const post = page.locator(`[data-testid=result-item][data-id="${id}"]`);
    await expect(post.getByTestId('previews')).toHaveCount(0);
    await expect(post.getByTestId('cw-text')).toContainText('ネタバレ');
    await expect(post.getByTestId('cw-text')).toContainText('本文と画像を表示する');
    // by keyboard: focus moves to the first image when the button goes away
    await post.getByTestId('cw-text').focus();
    await page.keyboard.press('Enter');
    await expect(post.getByTestId('previews')).not.toHaveClass(/blurred/);
    await expect(post.locator('a.thumb').first()).toBeFocused();
    await expect(post.getByTestId('note-body')).toContainText('注意つき');
    await expect(page.getByTestId('detail')).toHaveCount(0);
  });

  test('with images off nothing is requested from image hosts', async ({ page, app }) => {
    const requests: string[] = [];
    page.on('request', (r) => requests.push(r.url()));
    await app.goto(page, '', { names: true, images: false });
    await search(page, 'プレビュー');
    await expect(card(page, 'プレビュー 3 枚')).toBeVisible();
    await expect(page.locator('[data-testid=results] img')).toHaveCount(0);
    expect(requests.filter((u) => !u.includes('localhost'))).toEqual([]);
    // deleting the saved data keeps images off (in the page and in storage)
    await page.getByRole('button', { name: 'ヘルプと設定' }).click();
    await page.getByRole('button', { name: '保存データをすべて削除' }).click();
    await expect(page.getByLabel(/画像とアイコンを表示/)).not.toBeChecked();
    expect(await page.evaluate(() => JSON.parse(localStorage.getItem('argus.v2.prefs') ?? '{}').images)).toBe(false);
    await page.keyboard.press('Escape');
    await expect(page.locator('[data-testid=results] img')).toHaveCount(0);
    expect(requests.filter((u) => !u.includes('localhost'))).toEqual([]);
    // the setting turns them on without a reload
    await page.getByRole('button', { name: 'ヘルプと設定' }).click();
    await page.getByLabel(/画像とアイコンを表示/).check();
    await page.keyboard.press('Escape');
    await expect(card(page, 'プレビュー 3 枚').getByTestId('previews')).toHaveAttribute('data-count', '3');
  });
});

test.describe('profiles and titles by kind', () => {
  test('a kind 0 result is a profile in the card and the sheet, all as text', async ({ page, app }) => {
    await app.goto(page, '', { images: true });
    await search(page, 'kind:0 プレビュー');
    const profile = card(page, 'preview@example.org');
    await expect(profile.locator('.name')).toHaveText('プレビュー<script>window.__pwned=3</script>');
    await expect(profile.locator('.name mark').first()).toHaveText('プレビュー');
    await expect(profile.getByTestId('profile-about')).toContainText('プレビュー確認用のプロフィール');
    await expect(profile.getByTestId('profile-about').locator('a')).toHaveAttribute(
      'href',
      'https://example.org/about'
    );
    await expect(profile.getByTestId('profile-about').locator('.hashtag')).toHaveText('#nostr');
    await expect(profile.getByTestId('profile-facts')).toContainText('NIP-05 preview@example.org （未検証）');
    await expect(profile.getByTestId('profile-facts')).toContainText('⚡ preview@example.org');
    await expect(profile.getByTestId('profile-facts').locator('a')).toHaveAttribute('href', 'https://example.org/me');
    await expect(profile).not.toContainText('"display_name"');
    await expect(profile.getByTestId('avatar').locator('img')).toHaveAttribute('src', 'https://img.example/avatar.png');

    await profile.getByRole('button', { name: '詳細' }).click();
    const detail = page.getByTestId('detail');
    await expect(detail.locator('#detail-title')).toHaveText('プロフィール');
    await expect(detail.getByTestId('banner').locator('img')).toHaveAttribute('referrerpolicy', 'no-referrer');
    await expect(detail.getByTestId('detail-profile')).toContainText('（未検証）');
    await expect(detail.getByTestId('detail-body')).toHaveCount(0);
    // the raw JSON only behind the folded 生データ
    await expect(detail.locator('details')).not.toHaveAttribute('open', /.*/);
    await expect(detail.locator('summary')).toContainText('生データ');
    await expect(detail.locator('pre')).toBeHidden();
    expect(await detail.locator('script, [data-testid=detail-profile] img').count()).toBe(0);
    expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  });

  test('a kind 0 that is not a JSON object falls back to the text', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'kind:0 プレビュー壊れたJSON');
    const broken = card(page, '{"name": "プレビュー壊れたJSON"');
    await expect(broken).toBeVisible();
    // no name: the npub is shown once, not again as the handle
    await expect(broken.locator('.handle')).toHaveCount(0);
  });

  test('a long-form article shows its title, and the sheet is named after the kind', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'プレビュー');
    const article = card(page, '長文の本文');
    await expect(article.locator('.article-title')).toHaveText('プレビューの長文記事');
    await article.getByRole('button', { name: '詳細' }).click();
    await expect(page.locator('#detail-title')).toHaveText('長文記事');
    await expect(page.getByTestId('detail').locator('h3.article-title')).toHaveText('プレビューの長文記事');
    await page.keyboard.press('Escape');
    await card(page, 'プレビュー 1 枚').getByRole('button', { name: '詳細' }).click();
    await expect(page.locator('#detail-title')).toHaveText('投稿の詳細');
  });

  test('axe finds no violations with previews, a content warning and a profile sheet (light and dark)', async ({
    page,
    app
  }) => {
    const axe = async () =>
      (
        await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
      ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await app.goto(page, '', { names: true, images: true });
      await search(page, 'プレビュー');
      await expect(card(page, 'プレビュー 3 枚').locator('img').first()).toBeVisible();
      expect(await axe(), `previews ${scheme}`).toEqual([]);
      await search(page, 'kind:0 プレビュー');
      await card(page, 'preview@example.org').getByRole('button', { name: '詳細' }).click();
      await expect(page.getByTestId('banner')).toBeVisible();
      expect(await axe(), `profile ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
    }
  });
});
