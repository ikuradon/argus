import { expect, searchBox, test } from './fixtures';

// Run in every browser project (Chromium always; Firefox with ARGUS_FIREFOX=1): search, CSP with a
// same-origin WebSocket, and the explicit public_origin WebSocket origin.
test.describe('browser smoke @smoke', () => {
  test('@smoke search shows results and chips', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('猫 kind:1');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('result-item').first()).toBeVisible();
    await expect(page.getByTestId('chip')).toHaveCount(2);
  });

  test('@smoke same-origin live under the CSP: no violation, WebSocket to the page origin', async ({ page, app }) => {
    const violations: string[] = [];
    await page.addInitScript(() => {
      document.addEventListener('securitypolicyviolation', (e) => {
        (window as unknown as { __v: string[] }).__v = [
          ...((window as unknown as { __v?: string[] }).__v ?? []),
          `${e.violatedDirective} ${e.blockedURI}`
        ];
      });
    });
    const wsOrigins: string[] = [];
    page.on('websocket', (w) => wsOrigins.push(new URL(w.url()).origin));
    await app.goto(page);
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    violations.push(...((await page.evaluate(() => (window as unknown as { __v?: string[] }).__v)) ?? []));
    expect(violations).toEqual([]);
    // the live REQ socket and the short-lived NIP-45 COUNT socket, both to the page origin
    expect([...new Set(wsOrigins)]).toEqual([app.origin.replace(/^http:/, 'ws:')]);
  });

  test('@smoke explicit public_origin: the WebSocket goes to exactly ws://localhost:<port>', async ({
    page,
    stack
  }) => {
    await page.goto(`${stack.origin}/`);
    // newest order is a REQ: the search itself opens the socket
    const ws = page.waitForEvent('websocket');
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    expect((await ws).url()).toBe(`ws://localhost:${stack.proxyPort}/`);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
  });
});
