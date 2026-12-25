// Lists of people in a browser: a pasted address, the chip with the list's name, and the lists a feed
// names. The names are read from the relay behind the entrance, which this test stands in for.
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, searchBox, test, type Stack } from './fixtures';
// @ts-expect-error plain JS helper
import { KEYS, pubkeyOf, signEvent } from './fixture.mjs';
import { feedToNaddr, listToNaddr } from '../src/lib/bech32';

const OWNER = '31'.repeat(32);
const TITLE = '猫の人 <img src=x onerror="window.__pwned=9">\u202e';
const owner = pubkeyOf(OWNER) as string;

interface Stored {
  id: string;
  kind: number;
  pubkey: string;
  tags: string[][];
}
const list = (d: string, tags: string[][], at: number, kind = 30000) =>
  signEvent(OWNER, { kind, created_at: at, content: '', tags: [['d', d], ...tags] }) as Stored;
const people = (...keys: string[]) => keys.map((k) => ['p', pubkeyOf(k) as string]);

/** The relay behind the entrance: it answers what has no `search`; the rest goes to the stack. */
async function relay(page: Page, stored: Stored[]) {
  const asked: Record<string, unknown>[] = [];
  await page.routeWebSocket(/.*/, (ws) => {
    const server = ws.connectToServer();
    ws.onMessage((data) => {
      const frame = JSON.parse(String(data)) as [string, string, Record<string, unknown> & { kinds?: number[] }];
      const filter = frame[2];
      if (frame[0] !== 'REQ' || 'search' in filter || !filter.kinds?.some((k) => k === 30000 || k === 39089))
        return server.send(data);
      asked.push(filter);
      const d = (filter['#d'] as string[])[0];
      const found = stored.filter((e) => filter.kinds?.includes(e.kind) && e.tags[0]?.[1] === d);
      for (const e of found) ws.send(JSON.stringify(['EVENT', frame[1], e]));
      ws.send(JSON.stringify(['EOSE', frame[1]]));
    });
  });
  return asked;
}
const publish = (stack: Stack, events: Stored[]) => stack.publish(events);

test('a pasted list is searched, shown by its name, edited by its address, and left out', async ({
  page,
  app,
  stack
}) => {
  const now = Math.floor(Date.now() / 1000);
  const cats = list(
    'cats',
    [['title', TITLE], ['image', 'https://img.example/list.png'], ...people(KEYS[0])],
    now - 60
  );
  publish(stack, [cats]);
  const asked = await relay(page, [cats]);
  const images: string[] = [];
  page.on('request', (r) => {
    if (r.url().includes('list.png')) images.push(r.url());
  });
  await app.goto(page, '', { names: true, images: true });
  const naddr = listToNaddr(`30000:${owner}:cats`) as string;
  await searchBox(page).fill(`nostr:${naddr}`);
  await expect(searchBox(page)).toHaveValue(`in:${naddr}`);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  const chip = page.locator('[data-testid="chip"][data-kind="in"]');
  await expect(chip).toContainText('リスト');
  // the name is text, and what is invisible in it is not
  await expect(chip).toContainText('猫の人 <img src=x onerror="window.__pwned=9">⟨U+202E⟩（1 人）');
  expect(asked).toEqual([{ kinds: [30000], authors: [owner], '#d': ['cats'], limit: 1 }]);
  expect(images).toEqual([]);
  expect(await page.evaluate(() => (window as { __pwned?: number }).__pwned)).toBeUndefined();

  // every result is by the member, and with -in: none is
  const member = pubkeyOf(KEYS[0]) as string;
  const authors = async (q: string) => {
    const body = JSON.stringify({ q, limit: 100 });
    const headers = { 'content-type': 'application/json' };
    const r = await fetch(`${app.origin}/api/search`, { method: 'POST', headers, body });
    const found = (await r.json()) as { hits: { event: { pubkey: string } }[] };
    return new Set(found.hits.map((h) => h.event.pubkey));
  };
  expect(await authors(`猫 in:${naddr}`)).toEqual(new Set([member]));
  const others = await authors(`猫 -in:${naddr}`);
  expect(others.size).toBeGreaterThan(0);
  expect(others.has(member)).toBe(false);

  const { violations } = await new AxeBuilder({ page }).include('[data-testid="chips"]').analyze();
  expect(violations).toEqual([]);
  // the address is what is edited
  await chip.locator('button[data-edit]').click();
  await expect(chip.getByRole('textbox')).toHaveValue(`in:a:30000:${owner}:cats`);
});

test('a list that is gone or names nobody in public says so', async ({ page, app, stack }) => {
  const now = Math.floor(Date.now() / 1000);
  const secret = list('secret', [['title', '非公開だけ']], now - 60);
  publish(stack, [secret]);
  await relay(page, [secret]);
  await app.goto(page, `#q=${encodeURIComponent(`in:a:30000:${owner}:nowhere`)}`);
  await expect(page.getByTestId('error')).toContainText('リストが見つかりません');
  await searchBox(page).fill(listToNaddr(`30000:${owner}:secret`) as string);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('error')).toContainText('公開のメンバーがいません');
});

test('the page of a feed names its lists, each with a link to its search', async ({ page, app, stack }) => {
  const now = Math.floor(Date.now() / 1000);
  const pack = list('pack', [['title', 'はじめの一歩'], ...people(KEYS[1], KEYS[2])], now - 60, 39089);
  const address = `39089:${owner}:pack`;
  const definition = ['intersection', ['list', { addresses: [address] }], ['search', '猫']];
  const feed = signEvent(OWNER, {
    kind: 31890,
    created_at: now - 50,
    content: '',
    tags: [
      ['d', 'withlist'],
      ['title', 'リストのフィード'],
      ['feed', JSON.stringify(definition)]
    ]
  }) as Stored;
  publish(stack, [pack, feed]);
  await relay(page, [pack]);
  await app.goto(page, `#feed=${feedToNaddr(owner, 'withlist')}`, { names: true });
  await expect(page.getByTestId('feed-title')).toHaveText('リストのフィード');
  const link = page.getByTestId('feed-lists').getByRole('link');
  await expect(link).toHaveText('はじめの一歩（2 人）');
  const { violations } = await new AxeBuilder({ page }).include('[data-testid="feeds"]').analyze();
  expect(violations).toEqual([]);
  await link.click();
  await expect(searchBox(page)).toHaveValue(`in:${listToNaddr(address)}`);
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  await expect(page.locator('[data-testid="chip"][data-kind="in"]')).toContainText('はじめの一歩（2 人）');
});
