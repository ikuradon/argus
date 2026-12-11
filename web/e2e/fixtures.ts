import { test as base, expect, type Page } from '@playwright/test';
// @ts-expect-error plain JS helper
import { startStack } from './stack.mjs';

export interface Stack {
  origin: string;
  proxyPort: number;
  now: number;
  direct: string;
  dir: string;
  originFor(name: string): string;
  publish(events: unknown[]): void;
  metrics(): Promise<string>;
  stop(): Promise<void>;
}

let counter = 0;

export const test = base.extend<
  { app: { origin: string; goto(page: Page, hash?: string): Promise<void> } },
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
    await use({ origin, goto: (page, hash = '') => page.goto(`${origin}/${hash}`).then(() => undefined) });
  }
});

export { expect, startStack };
export const searchBox = (page: Page) => page.getByTestId('search-input');
