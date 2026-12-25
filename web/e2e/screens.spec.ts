import { mkdirSync } from 'node:fs';
import { expect, searchBox, test } from './fixtures';
// @ts-expect-error plain JS helper
import { liveEvent } from './fixture.mjs';

// Screenshots of the main states with the synthetic fixture only (docs/screens when
// ARGUS_SCREENS_DIR is set; otherwise a scratch directory). They are artifacts, not assertions
// about pixels; the test fails if a state cannot be reached.
const dir = process.env.ARGUS_SCREENS_DIR ?? '/var/tmp/argus-s5-screens';
mkdirSync(dir, { recursive: true });

const sizes = { desktop: { width: 1100, height: 760 }, mobile: { width: 390, height: 780 } } as const;

const schemes = ['light', 'dark'] as const;

// the browser's language and the texts the steps look for
const languages = { ja: { locale: 'ja-JP', details: '詳細' }, en: { locale: 'en-US', details: 'Details' } } as const;

let serial = 0;
const cases = Object.entries(languages).flatMap(([lang, own]) =>
  Object.entries(sizes).flatMap(([name, size]) => schemes.map((scheme) => ({ lang, ...own, name, size, scheme })))
);
for (const { lang, locale, details, name, size, scheme } of cases)
  test.describe(`${lang}`, () => {
    test.use({ locale });
    // the stack is shared by the tests of a worker: every test publishes its own live event
    const n = 3 + 10 * serial++;
    test(`screens (${name}, ${scheme})`, async ({ page, app, stack }) => {
      test.slow(); // eight pictures in one go
      await page.setViewportSize(size);
      await page.emulateMedia({ colorScheme: scheme });
      const shot = (n: string) => page.screenshot({ path: `${dir}/${lang}-${name}-${scheme}-${n}.png` });
      await app.goto(page, '', { names: true, images: true });
      await expect(page.getByTestId('intro')).toBeVisible();
      await shot('1-empty');

      await searchBox(page).fill('猫 OR 犬 -spam kind:1');
      await searchBox(page).press('Enter');
      await expect(page.getByTestId('results')).toBeVisible();
      await shot('2-results');

      // the first card has a link in its middle: open it with its own button
      await page.getByTestId('result-item').first().getByRole('button', { name: details }).click();
      await expect(page.getByTestId('detail')).toBeVisible();
      await shot('3-detail');
      await page.keyboard.press('Escape');

      await page.getByTestId('advanced-button').click();
      await expect(page.getByTestId('advanced')).toBeVisible();
      await shot('4-advanced');
      await page.keyboard.press('Escape');

      // newest order stays open: scrolled down, a new post waits behind "新着 N 件"
      await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
      await page.getByTestId('result-item').last().scrollIntoViewIfNeeded();
      await expect.poll(() => page.evaluate(() => window.scrollY)).toBeGreaterThan(64);
      stack.publish([liveEvent(stack.now + 300, n, '猫')]);
      await expect(page.getByTestId('fresh-button')).toBeVisible({ timeout: 15_000 });
      await shot('5-live');

      await page.getByTestId('live-switch').uncheck();
      // a search the server refuses (semantic search is not available yet)
      await searchBox(page).fill('鳥 mode:semantic');
      await searchBox(page).press('Enter');
      await expect(page.getByTestId('error')).toBeVisible();
      await shot('6-error');

      await page.getByTestId('live-switch').blur();
      await page.locator('.actions button').last().click();
      await expect(page.getByTestId('help')).toBeVisible();
      await shot('7-help');
      await page.getByTestId('help').locator('a[href="#api"]').click();
      await expect(page.getByTestId('api-doc').locator('h1')).toBeVisible();
      await shot('8-api');
    });
  });
