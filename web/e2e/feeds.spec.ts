// Named feeds in a browser: publish, find, open, share, edit and delete, with a stand-in for the
// reader's extension that signs with a throwaway key. What the page sends to the relay goes into this
// test's own index; no relay is involved.
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, searchBox, test, type Stack } from './fixtures';
// @ts-expect-error plain JS helper
import { KEYS, pubkeyOf, signEvent } from './fixture.mjs';

const KIND = 31890;
const AUTHOR = '21'.repeat(32);
const STRANGER = '22'.repeat(32);

/** An extension for `key`, and a relay that takes what `accept` allows into the index. */
async function reader(page: Page, stack: Stack, key: string, accept: (e: { kind: number }) => boolean = () => true) {
  const sent: { kind: number; tags: string[][]; pubkey: string; content: string }[] = [];
  await page.exposeFunction('testKey', () => pubkeyOf(key) as string);
  await page.exposeFunction('testSign', (e: object) => signEvent(key, e) as object);
  await page.addInitScript(() => {
    const w = window as unknown as { testKey: () => Promise<string>; testSign: (e: object) => Promise<object> };
    Object.assign(window, { nostr: { getPublicKey: () => w.testKey(), signEvent: (e: object) => w.testSign(e) } });
  });
  await page.routeWebSocket(/.*/, (ws) => {
    const server = ws.connectToServer();
    ws.onMessage((data) => {
      const frame = JSON.parse(String(data)) as [
        string,
        { id: string; kind: number; tags: string[][]; pubkey: string; content: string }
      ];
      if (frame[0] !== 'EVENT') return server.send(data);
      const ok = accept(frame[1]);
      if (ok) {
        sent.push(frame[1]);
        stack.publish([frame[1]]);
      }
      ws.send(JSON.stringify(['OK', frame[1].id, ok, ok ? '' : 'blocked: <b>not for display</b>']));
    });
  });
  return sent;
}
/** The list of bots (`-is:bot`) is read some seconds after the server starts. */
const botsKnown = (origin: string) =>
  expect
    .poll(
      async () => {
        const body = JSON.stringify({ q: '猫 -is:bot', limit: 1 });
        const headers = { 'content-type': 'application/json' };
        return (await fetch(`${origin}/api/search`, { method: 'POST', headers, body })).status;
      },
      { timeout: 20_000, intervals: [1_000] }
    )
    .toBe(200);
const feedOf = (key: string, d: string, title: string, definition: unknown, at: number, more: string[][] = []) =>
  signEvent(key, {
    kind: KIND,
    created_at: at,
    content: '',
    tags: [['d', d], ['title', title], ['feed', JSON.stringify(definition)], ...more]
  }) as { id: string };

test('publish a search as a feed, open it, share it, edit it and delete it', async ({ page, app, stack, context }) => {
  test.setTimeout(120_000);
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const sent = await reader(page, stack, AUTHOR);
  await app.goto(page);
  await searchBox(page).fill('猫 写真 me:' + 'a'.repeat(64));
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  // who searched is not in the address bar
  await expect.poll(() => decodeURIComponent(new URL(page.url()).hash)).toBe('#q=猫 写真');

  await page.getByTestId('saved-button').click();
  await page.getByTestId('saved-feed').click();
  await expect(page.getByTestId('feed-query')).toHaveValue('猫 写真');
  await page.getByTestId('feed-name').fill('猫の写真 <img src=x onerror="window.__pwned=9">');
  await page.getByTestId('feed-description').fill('写真だけ 👩\u200d🌾\n二行目');
  await page.getByTestId('feed-publish').click();
  await expect(page.getByTestId('feed-title')).toHaveText('猫の写真 <img src=x onerror="window.__pwned=9">');
  await expect(page.getByTestId('feed-definition')).toHaveText('猫 写真');
  await expect(page.getByTestId('feeds-message')).toContainText('もう開けます', { timeout: 20_000 });
  expect(sent).toHaveLength(1);
  const d = sent[0]?.tags.find((x) => x[0] === 'd')?.[1] ?? '';
  expect(d).toMatch(/^[a-z]{12}$/);
  // for this relay, by its public address; the feed opened below was therefore taken as its own
  const relay = `${stack.origin.replace('http', 'ws')}/`;
  expect(sent[0]?.tags).toContainEqual(['feed', `["intersection",["search","猫 写真"],["relay","${relay}"]]`]);
  const link = page.url();
  expect(link).toMatch(/#feed=naddr1[a-z0-9]+$/);

  await page.getByTestId('feed-copy').click();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect(copied).toBe(`feed:${link.split('#feed=')[1]}`);
  await page.getByTestId('feed-link').click();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(link);

  await page.getByTestId('feed-open').click();
  await expect(page.getByTestId('result-item').first()).toContainText('猫の写真');
  await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
  await expect(searchBox(page)).toHaveValue(copied);

  // combined with more conditions
  await searchBox(page).fill(`${copied} No.10`);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('result-item')).toHaveCount(1);

  // back to what the feed is, from the search
  await page.getByTestId('feed-about').getByRole('link').click();
  await page.getByTestId('feed-edit').click();
  await page.getByTestId('feed-query').fill('犬 写真');
  await page.getByTestId('feed-publish').click();
  await expect(page.getByTestId('feed-definition')).toHaveText('犬 写真');
  await expect(page.getByTestId('feeds-message')).toContainText('もう開けます', { timeout: 20_000 });
  expect(sent[1]?.tags.find((x) => x[0] === 'd')?.[1]).toBe(d);
  // what was not edited is as it was written, not as it is shown
  expect(sent[1]?.content).toBe('写真だけ 👩\u200d🌾\n二行目');
  await page.getByTestId('feed-open').click();
  await expect(page.getByTestId('result-item').first()).toContainText('犬の写真');

  await page.goto(link);
  page.once('dialog', (dialog) => void dialog.accept());
  await page.getByTestId('feed-delete').click();
  await expect(page.getByTestId('feeds-message')).toContainText('削除を依頼しました');
  await expect(page.getByTestId('feeds-opened').getByTestId('feed-item')).toHaveCount(0);
  expect(sent[2]).toMatchObject({ kind: 5 });
  await page.evaluate((q) => (location.hash = `#q=${encodeURIComponent(q)}`), copied);
  await expect(page.getByTestId('error')).toContainText('フィードが見つかりません');
  expect(await page.evaluate(() => (window as { __pwned?: number }).__pwned)).toBeUndefined();
});

test('what the list shows: own, opened and followed feeds, others by words only', async ({ page, app, stack }) => {
  const now = Math.floor(Date.now() / 1000);
  stack.publish([
    signEvent(AUTHOR, { kind: 3, created_at: now - 50, content: '', tags: [['p', pubkeyOf(KEYS[1])]] }),
    feedOf(AUTHOR, 'mine', '一覧の自分', ['search', '猫'], now - 40),
    feedOf(KEYS[1], 'followed', '一覧のフォロー', ['search', '犬'], now - 40),
    feedOf(STRANGER, 'other', '一覧の他人', ['union', ['search', '鳥'], ['search', '魚']], now - 40, [
      ['image', 'https://img.example/feed.png'],
      ['description', 'カナリア語']
    ])
  ]);
  await botsKnown(stack.origin);
  await reader(page, stack, AUTHOR);
  const images: string[] = [];
  page.on('request', (r) => {
    if (r.url().includes('feed.png')) images.push(r.url());
  });
  await app.goto(page, '#feeds', { images: true });
  await expect(page.getByTestId('feeds')).toBeVisible();
  // nothing is listed, and the extension is not asked, before a click
  await expect(page.getByTestId('feed-item')).toHaveCount(0);
  await page.getByTestId('feeds-connect').click();
  await expect(page.getByTestId('feeds-own')).toContainText('一覧の自分');
  await expect(page.getByTestId('feeds-followed')).toContainText('一覧のフォロー');
  await expect(page.getByTestId('feeds')).not.toContainText('一覧の他人');
  await page.getByTestId('feeds-words').fill('カナリア語');
  await page.getByTestId('feeds-find').click();
  await page.getByTestId('feeds-found').getByRole('link', { name: '一覧の他人' }).click();
  await expect(page.getByTestId('feed-definition')).toHaveText('["union",["search","鳥"],["search","魚"]]');
  // a stranger's feed: no edit, no delete, no image
  await expect(page.getByTestId('feed-edit')).toHaveCount(0);
  await expect(page.getByTestId('feed-delete')).toHaveCount(0);
  expect(images).toEqual([]);
  // an ordinary search never shows a feed; the kind asked for does, with a way to its page
  await searchBox(page).fill('カナリア語');
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('result-item')).toHaveCount(0);
  await searchBox(page).fill('カナリア語 kind:31890');
  await searchBox(page).press('Enter');
  await page.getByTestId('result-item').getByRole('link', { name: 'フィードの内容' }).click();
  await expect(page.getByTestId('feed-title')).toHaveText('一覧の他人');
  await page.goBack();
  await page.goto(page.url().replace(/#.*/, '#feeds'));
  await expect(page.getByTestId('feeds-opened')).toContainText('一覧の他人');
});

test('a feed about its reader asks for me:, and shared links leave it out', async ({ page, app, stack, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const now = Math.floor(Date.now() / 1000);
  const own = feedOf(STRANGER, 'self', '自分の投稿', ['search', 'from:me 猫'], now - 30);
  stack.publish([own]);
  await reader(page, stack, KEYS[0] as string);
  await app.goto(page, `#q=${encodeURIComponent(`feed:a:31890:${pubkeyOf(STRANGER)}:self`)}`);
  await expect(page.getByTestId('error')).toContainText('見る人（me）');
  await page.getByTestId('add-me').click();
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  expect(await searchBox(page).inputValue()).toContain(' me:npub1');
  expect(decodeURIComponent(page.url())).not.toContain('me:');
  await page.getByRole('button', { name: '共有リンク' }).click();
  expect(decodeURIComponent(await page.evaluate(() => navigator.clipboard.readText()))).not.toContain('me:');
  // back from its page to the same search
  await page.getByTestId('feed-about').getByRole('link').click();
  await expect(page.getByTestId('feed-title')).toHaveText('自分の投稿');
  await page.goBack();
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  expect(await searchBox(page).inputValue()).toContain(' me:');
  // from its page: the form for a new feed, and the key goes in by itself
  await page.getByTestId('feed-about').getByRole('link').click();
  await page.getByTestId('saved-button').click();
  await page.getByTestId('saved-feed').click();
  await expect.poll(() => new URL(page.url()).hash).toBe('#feeds');
  await expect(page.getByTestId('feed-query')).toBeVisible();
  await page.goBack();
  await page.getByTestId('feed-open').click();
  await expect(page.getByTestId('result-item').first()).toBeVisible();
  // which feed and whose key it was is not in the log of the server
  const log = stack.log();
  for (const secret of [pubkeyOf(STRANGER), pubkeyOf(KEYS[0]), 'naddr1', 'npub1', '自分の投稿'])
    expect(log).not.toContain(secret);
  expect(await stack.metrics()).toMatch(/argus_serve_feeds_total\{result="ok"\} [1-9]/);
});

test('a refusal of the relay, a feed with a mistake and a reader without an extension are told', async ({
  page,
  app,
  stack
}) => {
  const sent = await reader(page, stack, AUTHOR, () => false);
  await app.goto(page, '#feeds');
  await page.getByTestId('feed-new').click();
  await page.getByTestId('feed-name').fill('名前');
  await page.getByTestId('feed-query').fill('-犬');
  await page.getByTestId('feed-publish').click();
  await expect(page.getByTestId('feeds-message')).toContainText('肯定の条件が必要');
  await page.getByTestId('feed-query').fill('犬');
  await page.getByTestId('feed-publish').click();
  await expect(page.getByTestId('feeds-message')).toHaveText('リレーが受け付けませんでした（blocked）。');
  // what was typed is still there
  await expect(page.getByTestId('feed-name')).toHaveValue('名前');
  await page.evaluate(() => Object.assign(window, { nostr: undefined }));
  await page.getByTestId('feed-publish').click();
  await expect(page.getByTestId('feeds-message')).toContainText('拡張機能が見つかりません');
  expect(sent).toEqual([]);
});

test('on a phone, in both languages: no sideways scrolling, no accessibility findings', async ({
  page,
  app,
  stack
}) => {
  const now = Math.floor(Date.now() / 1000);
  stack.publish([feedOf(STRANGER, 'long', '長'.repeat(300), ['search', '猫'.repeat(120)], now - 20)]);
  await botsKnown(stack.origin);
  await page.setViewportSize({ width: 360, height: 740 });
  await app.goto(page, '#feeds');
  const naddr = async () => {
    await page.getByTestId('feeds-words').fill('長'.repeat(4));
    await page.getByTestId('feeds-find').click();
    await page.getByTestId('feeds-found').getByRole('link').first().click();
  };
  const check = async (what: string) => {
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), what).toBe(true);
    const { violations } = await new AxeBuilder({ page }).analyze();
    expect(violations.map((v) => `${what}: ${v.id}`)).toEqual([]);
    if (process.env.ARGUS_FEEDS_SHOTS)
      await page.screenshot({ path: `${process.env.ARGUS_FEEDS_SHOTS}/${what}.png`, fullPage: true });
  };
  for (const lang of ['ja', 'en']) {
    await page.getByTestId('lang-switch').selectOption(lang);
    await page.goto(page.url().replace(/#.*/, '#feeds'));
    await expect(page.getByTestId('feed-new')).toHaveText(lang === 'ja' ? '新しいフィード' : 'New feed');
    await check(`list-${lang}`);
    await page.getByTestId('feed-new').click();
    await check(`form-${lang}`);
    await page.getByRole('button', { name: lang === 'ja' ? 'キャンセル' : 'Cancel' }).click();
    await naddr();
    await expect(page.getByTestId('feed-title')).toBeVisible();
    await check(`feed-${lang}`);
  }
});
