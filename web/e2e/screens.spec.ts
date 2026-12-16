import { mkdirSync } from 'node:fs';
import { expect, searchBox, test } from './fixtures';
// @ts-expect-error plain JS helper
import { liveEvent } from './fixture.mjs';

// Screenshots of the main states with the synthetic fixture only (docs/s5-screens when
// ARGUS_SCREENS_DIR is set; otherwise a scratch directory). They are artifacts, not assertions
// about pixels; the test fails if a state cannot be reached.
const dir = process.env.ARGUS_SCREENS_DIR ?? '/var/tmp/argus-s5-screens';
mkdirSync(dir, { recursive: true });

const sizes = { desktop: { width: 1100, height: 760 }, mobile: { width: 390, height: 780 } } as const;

const schemes = ['light', 'dark'] as const;

let serial = 0;
for (const [name, size] of Object.entries(sizes))
  for (const scheme of schemes) {
    // the stack is shared by the tests of a worker: every test publishes its own live event
    const n = 3 + 10 * serial++;
    test(`screens (${name}, ${scheme})`, async ({ page, app, stack }) => {
      await page.setViewportSize(size);
      await page.emulateMedia({ colorScheme: scheme });
      const shot = (n: string) => page.screenshot({ path: `${dir}/${name}-${scheme}-${n}.png` });
      await app.goto(page, '', { names: true, images: true });
      await expect(page.getByTestId('intro')).toBeVisible();
      await shot('1-empty');

      await searchBox(page).fill('猫 OR 犬 -spam kind:1');
      await searchBox(page).press('Enter');
      await expect(page.getByTestId('results')).toBeVisible();
      await shot('2-results');

      // the first card has a link in its middle: open it with its own button
      await page.getByTestId('result-item').first().getByRole('button', { name: '詳細' }).click();
      await expect(page.getByTestId('detail')).toBeVisible();
      await shot('3-detail');
      await page.keyboard.press('Escape');

      await page.getByTestId('advanced-button').click();
      await expect(page.getByTestId('advanced')).toBeVisible();
      await shot('4-advanced');
      await page.keyboard.press('Escape');

      await page.getByTestId('live-switch').check();
      await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
      stack.publish([liveEvent(stack.now + 300, n, '猫')]);
      await expect(page.getByTestId('fresh-button')).toBeVisible({ timeout: 15_000 });
      await shot('5-live');

      await page.getByTestId('live-switch').uncheck();
      await page.route('**/api/search', (r) =>
        r.fulfill({
          status: 429,
          contentType: 'application/json',
          headers: { 'retry-after': '90' },
          body: JSON.stringify({ code: 'rate_limited' })
        })
      );
      await searchBox(page).fill('鳥');
      await searchBox(page).press('Enter');
      await expect(page.getByTestId('error')).toBeVisible();
      await shot('6-error');
    });
  }
