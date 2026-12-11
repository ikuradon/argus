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

for (const [name, size] of Object.entries(sizes)) {
  test(`screens (${name})`, async ({ page, app, stack }) => {
    await page.setViewportSize(size);
    const shot = (n: string) => page.screenshot({ path: `${dir}/${name}-${n}.png` });
    await app.goto(page);
    await expect(page.getByTestId('intro')).toBeVisible();
    await shot('1-empty');

    await searchBox(page).fill('猫 OR 犬 -spam kind:1');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await shot('2-results');

    await page.getByTestId('result-item').first().click();
    await expect(page.getByTestId('detail')).toBeVisible();
    await shot('3-detail');
    await page.keyboard.press('Escape');

    await page.getByTestId('advanced-button').click();
    await expect(page.getByTestId('advanced')).toBeVisible();
    await shot('4-advanced');
    await page.keyboard.press('Escape');

    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    stack.publish([liveEvent(stack.now + 300, 3, '猫')]);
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
