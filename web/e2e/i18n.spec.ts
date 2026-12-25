import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

const JAPANESE = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u;

const overflow = (page: Page) =>
  page.evaluate(() => {
    const open = document.querySelector<HTMLElement>('dialog[open]');
    const of = (e: Element) => e.scrollWidth - e.clientWidth;
    return Math.max(of(document.documentElement), open ? of(open) : 0);
  });

/** What the page itself says in an element: its text and labels, without posts, examples and language names. */
const ownText = (page: Page, selector: string) =>
  page.evaluate((sel) => {
    const own = document.querySelector(sel)?.cloneNode(true) as HTMLElement;
    for (const e of own.querySelectorAll('code, option[lang], [data-testid=results], [data-testid=chips] button'))
      e.remove();
    const labels = [own, ...own.querySelectorAll('*')].flatMap((e) =>
      ['aria-label', 'title', 'placeholder', 'alt'].map((a) => e.getAttribute(a) ?? '')
    );
    return [own.textContent ?? '', ...labels].join('\n');
  }, selector);

async function run(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('results')).toBeVisible();
}

test.describe('an English browser', () => {
  test.use({ locale: 'en-US' });

  test('every page is in English, and only the English texts are loaded', async ({ page, app }) => {
    const chunks: string[] = [];
    page.on('request', (r) => {
      const name = /\/assets\/chunk-([\w-]+)\./.exec(r.url())?.[1];
      if (name) chunks.push(name);
    });
    await app.goto(page);
    await expect(page.getByTestId('intro')).toBeVisible();
    await expect(page.locator('html')).toHaveAttribute('lang', 'en');
    await expect(page).toHaveTitle('Argus — Nostr search');
    expect(chunks).toEqual(['en']);
    expect(await ownText(page, 'body')).not.toMatch(JAPANESE);

    await run(page, '猫 kind:1');
    await expect(page.getByTestId('chip').first()).toContainText('Word');
    await expect(page.getByTestId('result-item').first().getByRole('button', { name: 'Details' })).toBeVisible();
    await expect(page.getByRole('heading', { level: 2 })).toContainText(/^\d+ posts/);
    await page.getByTestId('counts-toggle').click();
    await expect(page.getByTestId('counts-chart')).toBeVisible();
    await expect(page.getByTestId('counts')).toContainText('JST');
    expect(await ownText(page, 'body')).not.toMatch(JAPANESE);

    await page.getByTestId('result-item').first().getByRole('button', { name: 'Details' }).click();
    await expect(page.getByTestId('detail')).toContainText(/\d{4}-\d{2}-\d{2} \d{2}:\d{2} JST/);
    await expect(page.getByTestId('open-client')).toHaveText('Open in a client');
    await page.keyboard.press('Escape');

    await page.getByTestId('advanced-button').click();
    await expect(page.getByTestId('advanced')).toBeVisible();
    // a date button writes the JST day, which the server takes
    await page.getByTestId('advanced').getByRole('button', { name: 'Today' }).first().click();
    await expect(page.getByTestId('advanced-preview')).toContainText(/since:\d{4}-\d{2}-\d{2}/);
    expect(await ownText(page, '[data-testid=advanced]')).not.toMatch(JAPANESE);
    await page.keyboard.press('Escape');

    await page.getByTestId('saved-button').click();
    await page.getByTestId('saved-save').click();
    await expect(page.getByTestId('saved-message')).toHaveText('Saved.');
    await page.keyboard.press('Escape');

    await page.getByRole('button', { name: 'Help and settings' }).click();
    // the one paragraph about Japanese synonyms names Japanese words
    const help = (await ownText(page, '[data-testid=help]')).replaceAll('鮨', '');
    expect(help).not.toMatch(JAPANESE);
    await page.getByTestId('help').getByRole('link', { name: 'API guide' }).click();
    await expect(page.getByTestId('api-doc').getByRole('heading', { level: 1 })).toHaveText(
      'Using the Argus search API'
    );
    expect(chunks).not.toContain('ja');
  });

  test('errors, suggestions and an empty result are in English', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('鳥 mode:semantic sort:relevance');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('error')).toContainText('available yet');
    await searchBox(page).fill('since:');
    await expect(page.getByTestId('suggest')).toContainText('today (JST)');
    await searchBox(page).fill('zzzunfindable form:x');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('empty')).toContainText('No posts found');
    await expect(page.getByTestId('unknown-operator')).toContainText('Did you mean from:?');
    await expect(page.getByTestId('zero-spelling')).toContainText('was searched as a word');
  });

  test('no accessibility problem in English', async ({ page, app }) => {
    const axe = async () =>
      (await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa']).analyze()).violations.map(
        (v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`
      );
    await app.goto(page);
    await expect(page.getByTestId('intro')).toBeVisible();
    expect(await axe()).toEqual([]);
    await page.getByRole('button', { name: 'Help and settings' }).click();
    expect(await axe()).toEqual([]);
  });
});

test('the switch changes the texts in place and is remembered; the search and its link stay', async ({ page, app }) => {
  const asked: string[] = [];
  page.on('websocket', (w) => w.on('framesent', (f) => asked.push(String(f.payload))));
  await app.goto(page);
  await run(page, '猫 -犬 sort:relevance');
  await expect(page.getByRole('button', { name: '関連度順' })).toBeVisible();
  const [hash, count] = [await page.evaluate(() => location.hash), await page.getByTestId('result-item').count()];
  const reqs = () => asked.filter((x) => x.startsWith('["REQ"')).length;
  const before = reqs();

  await page.getByTestId('lang-switch').selectOption('en');
  await expect(page.getByTestId('sort-relevance')).toHaveText('Relevance');
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  await expect(page.getByTestId('chip').nth(1)).toContainText('Not: Word');
  await expect(page.getByTestId('chip').nth(1)).toContainText('犬');
  await expect(searchBox(page)).toHaveValue('猫 -犬 sort:relevance');
  expect(await page.getByTestId('result-item').count()).toBe(count);
  expect(await page.evaluate(() => location.hash)).toBe(hash);
  expect(reqs()).toBe(before);

  // remembered on this device, and the link runs the same search
  await page.reload();
  await expect(page.getByTestId('sort-relevance')).toHaveText('Relevance');
  await expect(page.getByTestId('result-item')).toHaveCount(count);
  expect(await page.evaluate(() => location.hash)).toBe(hash);

  await page.getByRole('button', { name: 'Help and settings' }).click();
  await page.getByTestId('help-language').selectOption('ja');
  await expect(page.getByTestId('help')).toContainText('ヘルプと設定');
  await expect(page.locator('html')).toHaveAttribute('lang', 'ja');
  await expect(page).toHaveTitle('Argus — Nostr 検索');
});

test('an error on the screen follows the switch', async ({ page, app }) => {
  await app.goto(page);
  await searchBox(page).fill('鳥 mode:semantic sort:relevance');
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('error')).toContainText('まだ使えません');
  await page.getByTestId('lang-switch').selectOption('en');
  await expect(page.getByTestId('error')).toContainText('Semantic and hybrid search aren’t available yet.');
});

test('a language whose texts cannot be loaded leaves the page as it is', async ({ page, app }) => {
  await app.goto(page);
  await expect(page.getByTestId('intro')).toBeVisible();
  await page.route(/chunk-en\./, (r) => r.abort());
  await page.getByTestId('lang-switch').selectOption('en');
  await expect(page.getByTestId('message')).toContainText('表示言語を切り替えられませんでした');
  await expect(page.getByTestId('lang-switch')).toHaveValue('ja');
  await expect(page.locator('html')).toHaveAttribute('lang', 'ja');
});

for (const [locale, lang] of [
  ['ja-JP', 'ja'],
  ['en-US', 'en']
] as const)
  test.describe(`phone width (${lang})`, () => {
    test.use({ locale, viewport: { width: 360, height: 740 } });
    test('nothing is wider than the screen', async ({ page, app }) => {
      await app.goto(page);
      await expect(page.getByTestId('intro')).toBeVisible();
      expect(await overflow(page), 'intro').toBeLessThanOrEqual(0);
      await page.getByTestId('topics-toggle').click();
      await expect(page.getByTestId('topics')).toHaveAttribute('aria-busy', 'false');
      expect(await overflow(page), 'topics').toBeLessThanOrEqual(0);
      await run(page, '猫 OR 犬 -spam kind:1 since:-7d');
      await page.getByTestId('counts-toggle').click();
      await expect(page.getByTestId('counts-chart')).toBeVisible();
      expect(await overflow(page), 'results and counts').toBeLessThanOrEqual(0);
      // the brand, the actions and the switch share one line
      const top = async (s: string) => (await page.locator(s).boundingBox())?.y ?? -1;
      expect(Math.abs((await top('.brand')) - (await top('.actions')))).toBeLessThan(20);
      await page.getByTestId('result-item').first().press('Enter');
      expect(await overflow(page), 'detail').toBeLessThanOrEqual(0);
      await page.keyboard.press('Escape');
      await page.getByTestId('advanced-button').click();
      await expect(page.getByTestId('advanced')).toBeVisible();
      expect(await overflow(page), 'advanced').toBeLessThanOrEqual(0);
      await page.keyboard.press('Escape');
      await page.getByTestId('saved-button').click();
      expect(await overflow(page), 'saved').toBeLessThanOrEqual(0);
      await page.keyboard.press('Escape');
      await page.locator('.actions button').last().click();
      await expect(page.getByTestId('help')).toBeVisible();
      expect(await overflow(page), 'help').toBeLessThanOrEqual(0);
      await page.getByTestId('help').locator('a[href="#api"]').click();
      await expect(page.getByTestId('api-doc').locator('h1')).toBeVisible();
      expect(await overflow(page), 'api').toBeLessThanOrEqual(0);
    });
  });

test('a switch overtaken by a later one is not what is remembered', async ({ page, app }) => {
  let arrive = () => {};
  const held = new Promise<void>((done) => (arrive = done));
  await page.route(/\/assets\/chunk-en\./, async (route) => {
    await held;
    await route.continue();
  });
  await app.goto(page);
  await expect(page.getByTestId('intro')).toBeVisible();
  const stored = () => page.evaluate(() => localStorage.getItem('argus.v2.lang'));
  await page.getByTestId('lang-switch').selectOption('en');
  await page.getByTestId('lang-switch').selectOption('ja');
  await expect.poll(stored).toContain('ja');
  const loaded = page.waitForResponse(/\/assets\/chunk-en\./);
  arrive();
  // the same module: once it is there for us, the page's own import has settled too
  await page.evaluate((url) => import(url).then(() => undefined), (await loaded).url());
  expect(await stored()).toContain('ja');
  await expect(page.locator('html')).toHaveAttribute('lang', 'ja');
});
