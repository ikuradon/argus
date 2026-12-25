import { test as base, expect, type Page } from '@playwright/test';
// @ts-expect-error plain JS helper
import { startStack } from './stack.mjs';
// @ts-expect-error plain JS helper
import { png } from './fixture.mjs';

export interface Stack {
  origin: string;
  proxyPort: number;
  now: number;
  direct: string;
  dir: string;
  originFor(name: string): string;
  publish(events: unknown[]): void;
  /** Resolves once the mirror has copied what was published (OpenSearch mode; immediate otherwise). */
  mirrored(): Promise<void>;
  log(): string;
  metrics(): Promise<string>;
  stop(): Promise<void>;
}

let counter = 0;

export const test = base.extend<
  {
    app: {
      origin: string;
      goto(page: Page, hash?: string, opts?: { names?: boolean; images?: boolean; context?: boolean }): Promise<void>;
    };
  },
  { stack: Stack }
>({
  stack: [
    // oxlint-disable-next-line no-empty-pattern -- Playwright requires a destructuring pattern here
    async ({}, use) => {
      const stack = (await startStack()) as Stack;
      await use(stack);
      await stack.stop();
    },
    { scope: 'worker' }
  ],
  // each test gets its own client IP (via a *.localhost origin), so rate buckets never collide
  app: async ({ stack }, use, info) => {
    const name = `t${info.workerIndex}x${++counter}`;
    const origin = stack.originFor(name);
    // Author names are read over an extra one-shot WebSocket, and images come from other hosts; the
    // tests that count sockets, REQs or requests run without them (a stored preference wins, so a
    // test can still change it), the name and image tests ask for them.
    const goto = async (page: Page, hash = '', opts: { names?: boolean; images?: boolean; context?: boolean } = {}) => {
      // the posts a result answers or quotes are read like the names: only for the tests that ask
      const prefs = { names: opts.names === true, images: opts.images === true, context: opts.context === true };
      // with all on (the defaults) nothing is stored
      if (!prefs.names || !prefs.images || !prefs.context)
        await page.addInitScript((p) => {
          if (localStorage.getItem('argus.v2.prefs') === null)
            localStorage.setItem('argus.v2.prefs', JSON.stringify(p));
        }, prefs);
      // nothing leaves the machine: https images get a generated PNG (404 for "broken"), the rest is aborted
      await page.route(/^https?:\/\/(?!(([a-z0-9-]+\.)?localhost|127\.0\.0\.1)[:/])/, async (route) => {
        const url = new URL(route.request().url());
        if (route.request().resourceType() !== 'image' || url.protocol !== 'https:') return route.abort();
        if (url.pathname.includes('broken')) return route.fulfill({ status: 404, body: '' });
        const [w, h] = url.pathname.includes('banner')
          ? [300, 100]
          : url.pathname.includes('sunset')
            ? [120, 80]
            : [64, 64];
        return route.fulfill({ status: 200, contentType: 'image/png', body: png(w, h, url.pathname) });
      });
      await page.goto(`${origin}/${hash}`);
      // the page is drawn once its language has loaded, which can be after the load event: keys wait for it
      await expect(searchBox(page)).toBeVisible();
    };
    await use({ origin, goto });
  }
});

export { expect, startStack };
export const searchBox = (page: Page) => page.getByTestId('search-input');
