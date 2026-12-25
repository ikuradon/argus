import AxeBuilder from '@axe-core/playwright';
import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Add-ons B against the real stack (fixture: the アドオン events of e2e/fixture.mjs). Images come
// from the stubbed https host; nothing leaves the machine. With ARGUS_ADDON_SHOTS set, each item
// also leaves a screenshot there (synthetic data only).
const shots = process.env.ARGUS_ADDON_SHOTS;
if (shots) mkdirSync(shots, { recursive: true });
const shot = async (page: Page, name: string) => {
  if (shots) await page.screenshot({ path: `${shots}/${name}.png` });
};

async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('count')).toHaveText(/件を表示/);
}
const card = (page: Page, text: string) => page.getByTestId('result-item').filter({ hasText: text });
/** The card whose own text (not a post it answers or quotes) has the words. */
const own = (page: Page, text: string) =>
  page.getByTestId('result-item').filter({ has: page.getByTestId('note-body').filter({ hasText: text }) });
const all = { names: true, images: true, context: true };

test.describe('add-ons B', () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 900 });
  });

  test('1. custom emoji in names and posts, text without images', async ({ page, app }) => {
    await app.goto(page, '', all);
    await search(page, 'アドオン');
    const parent = own(page, '親の投稿です');
    const emoji = parent.locator('.content img.emoji');
    await expect(emoji).toHaveAttribute('src', 'https://img.example/emoji-wave.png');
    await expect(emoji).toHaveAttribute('alt', ':wave:');
    await expect(emoji).toHaveAttribute('referrerpolicy', 'no-referrer');
    // the author's name (their kind 0 has the emoji tag)
    await expect(parent.locator('.name img.emoji')).toHaveAttribute('alt', ':wave:');
    await expect(parent.locator('.name')).toContainText('アドオン係');
    await shot(page, '01-emoji');
    // images off: the shortcodes stay text and nothing is loaded
    await app.goto(page, '', { names: true, images: false, context: false });
    await search(page, 'アドオン');
    await expect(own(page, '親の投稿です').locator('.content')).toContainText(':wave:');
    await expect(page.locator('img.emoji')).toHaveCount(0);
  });

  test('2. operator and value completion by keyboard and mouse', async ({ page, app }) => {
    await app.goto(page);
    const box = searchBox(page);
    await box.click();
    await page.keyboard.type('アドオン si');
    const list = page.getByTestId('suggest');
    await expect(list.getByRole('option')).toHaveText([/since:/, /site:/, /similar:/]);
    await expect(box).toHaveAttribute('aria-expanded', 'true');
    await shot(page, '02-complete-keys');
    // Enter without a chosen item still searches; ArrowDown chooses
    await page.keyboard.press('ArrowDown');
    await expect(list.getByRole('option').first()).toHaveAttribute('aria-selected', 'true');
    await page.keyboard.press('Enter');
    await expect(box).toHaveValue('アドオン since:');
    // the values of the key follow at once
    await expect(list.getByRole('option').first()).toContainText('since:今日');
    await shot(page, '02-complete-values');
    await page.keyboard.press('Escape');
    await expect(list).toHaveCount(0);
    await expect(box).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(box).not.toBeFocused();
    // by mouse; a typed from: value is offered later, never a profile lookup
    await box.fill('');
    await box.click();
    await page.keyboard.type('アドオン has:');
    await list.getByRole('option', { name: /has:video/ }).click();
    await expect(box).toHaveValue('アドオン has:video ');
    await box.fill('アドオン from:npub1zzzz');
    await box.press('Enter');
    await box.fill('');
    await page.keyboard.type('犬 from:');
    await expect(list.getByRole('option')).toHaveText([/from:npub1zzzz/]);
  });

  test('3. a long-form article shows its title and a plain excerpt', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'アドオン');
    const article = card(page, 'アドオンの記事');
    await expect(article.getByTestId('article-title')).toHaveText('アドオンの記事');
    const body = article.getByTestId('note-body');
    await expect(body).toHaveText('見出し アドオン の記事の本文です。リンク 項目');
    await expect(body).not.toContainText('secret_code');
    await shot(page, '03-article');
    // the sheet keeps the whole Markdown text
    await article.getByRole('button', { name: '詳細' }).click();
    await expect(page.getByTestId('detail-body')).toContainText('secret_code()');
  });

  test('4. the parent and the quoted post come first, folded, read by one REQ', async ({ page, app }) => {
    const reqs: unknown[] = [];
    page.on('websocket', (ws) =>
      ws.on('framesent', (f) => {
        const frame = JSON.parse(String(f.payload)) as unknown[];
        if (frame[0] === 'REQ' && String(frame[1]).startsWith('argus-context-')) reqs.push(frame[2]);
      })
    );
    await app.goto(page, '', all);
    await search(page, 'アドオン');
    const reply = card(page, '返信です').getByTestId('context-reply');
    await expect(reply).toHaveAttribute('data-state', 'found');
    const head = reply.locator('button.ctx-head');
    await expect(head).toHaveAttribute('aria-expanded', 'false');
    await expect(head).toContainText('親の投稿です');
    await expect(head).toContainText('アドオン係');
    await expect(card(page, '引用します').getByTestId('context-quote')).toContainText('親の投稿です');
    const missing = card(page, '迷子の返信').getByTestId('context-reply');
    await expect(missing).toHaveAttribute('data-state', 'missing');
    await expect(missing.getByRole('link', { name: '開く' })).toHaveAttribute('href', /^https:\/\/njump\.me\/nevent1/);
    // opening it shows the text; the card itself does not open
    await head.click();
    await expect(head).toHaveAttribute('aria-expanded', 'true');
    await expect(reply.getByTestId('context-body')).toContainText('よろしく');
    await expect(page.getByTestId('detail')).toHaveCount(0);
    await shot(page, '04-context');
    await reply.getByRole('button', { name: 'この投稿の詳細' }).click();
    await expect(page.getByTestId('detail-body')).toContainText('親の投稿です');
    // one lookup for the page: the parent (in the results already) is not asked for
    expect(reqs).toEqual([{ ids: ['f'.repeat(64)], search: 'since:2000-01-01', limit: 1 }]);
  });

  test('5. a content warning hides the text as well as the images', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'アドオン');
    const id = await card(page, '展開の注意').getAttribute('data-id');
    const post = page.locator(`[data-testid=result-item][data-id="${id}"]`);
    await expect(post.getByTestId('cw-text')).toContainText('展開の注意');
    await expect(post).not.toContainText('注意の本文');
    // the sheet hides the text, the hashtags and the raw JSON as well
    await post.getByRole('button', { name: '詳細' }).click();
    const sheet = page.getByTestId('detail');
    await expect(sheet.getByTestId('cw-text')).toBeVisible();
    await expect(sheet).not.toContainText('注意の本文');
    await sheet.locator('summary').click();
    await expect(sheet.locator('pre')).toHaveCount(0);
    await page.keyboard.press('Escape');
    await expect(sheet).toHaveCount(0);
    await shot(page, '05-cw-closed');
    // the warning does not open the detail; the text shows after it
    await post.getByTestId('cw-text').click();
    await expect(page.getByTestId('detail')).toHaveCount(0);
    await expect(post.getByTestId('note-body')).toHaveText('アドオン 注意の本文');
    // opened once: the sheet shows the text too (and the JSON)
    await post.getByRole('button', { name: '詳細' }).click();
    await expect(sheet.getByTestId('cw-text')).toHaveCount(0);
    await expect(sheet.getByTestId('detail-body')).toHaveText('アドオン 注意の本文');
  });

  test('5b. with images, the thumbnails stay hidden behind the same warning', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true });
    await search(page, 'プレビュー');
    const spoiler = page.locator(
      `[data-testid=result-item][data-id="${await card(page, 'ネタバレ').getAttribute('data-id')}"]`
    );
    await expect(spoiler.getByTestId('previews')).toHaveCount(0);
    await spoiler.getByTestId('cw-text').click();
    await expect(spoiler.getByTestId('previews')).not.toHaveClass(/blurred/);
    await shot(page, '05-cw-opened');
  });

  test('6. detail actions: thread, copy nevent, open in a client', async ({ page, app, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: app.origin });
    await app.goto(page);
    await search(page, 'アドオン');
    await card(page, '返信です').getByRole('button', { name: '詳細' }).click();
    const detail = page.getByTestId('detail');
    await expect(detail.getByTestId('open-client')).toHaveAttribute('href', /^https:\/\/njump\.me\/nevent1/);
    await detail.getByTestId('copy-nevent').click();
    expect(await page.evaluate(() => navigator.clipboard.readText())).toMatch(/^nevent1[02-9ac-hj-np-z]+$/);
    // the server parses thread: (grammar 5): the probe turns the button into the whole thread
    const thread = detail.getByTestId('thread-button');
    await expect(thread).toHaveText('スレッド全体を表示');
    await shot(page, '06-detail-actions');
    await thread.click();
    await expect(searchBox(page)).toHaveValue(/^thread:note1[02-9ac-hj-np-z]+$/);
    // the root and the reply to it
    await expect(page.getByTestId('result-item')).toHaveCount(2);
    await expect(own(page, '返信です')).toBeVisible();
    await expect(own(page, '親の投稿です')).toBeVisible();
  });

  test('7. keyboard: j/k, Enter, o, ? and Esc', async ({ page, app, context }) => {
    await app.goto(page);
    await page.keyboard.press('/');
    await page.keyboard.type('アドオン');
    await page.keyboard.press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.keyboard.press('Escape');
    await page.keyboard.press('j');
    await expect(page.getByTestId('result-item').first()).toBeFocused();
    // the client is never contacted: the new tab gets a local answer
    await context.route(/^https:\/\/njump\.me\//, (route) => route.fulfill({ status: 200, body: 'ok' }));
    const popup = context.waitForEvent('page');
    await page.keyboard.press('o');
    const tab = await popup;
    await tab.waitForLoadState();
    expect(tab.url()).toMatch(/^https:\/\/njump\.me\/nevent1/);
    await tab.close();
    await page.bringToFront();
    await page.keyboard.press('?');
    const keys = page.getByTestId('keys');
    await expect(keys).toBeVisible();
    await expect(keys.locator('dt')).toContainText(['/', 'j', 'k', 'Enter', 'o', 'l', '↑↓', 'Esc', '?']);
    await shot(page, '07-keys');
    await page.keyboard.press('Escape');
    await expect(keys).toHaveCount(0);
  });

  test('8. browser search registration and card links', async ({ page, app }) => {
    const index = await (await page.request.get(`${app.origin}/`)).text();
    expect(index).toContain('<link rel="search" type="application/opensearchdescription+xml" href="/opensearch.xml"');
    const xml = await page.request.get(`${app.origin}/opensearch.xml`);
    expect(xml.status()).toBe(200);
    expect(xml.headers()['content-type']).toBe('application/opensearchdescription+xml; charset=utf-8');
    const desc = await xml.text();
    expect(desc).toMatch(/template="http:\/\/localhost:\d+\/\?q=\{searchTerms\}"/);
    // a card link: the expression is the title, never a post
    const html = await (await page.request.get(`${app.origin}/?q=${encodeURIComponent('アドオン 親')}`)).text();
    expect(html).toContain('<meta property="og:title" content="「アドオン 親」の検索 — Argus" />');
    expect(html).toContain('<title>「アドオン 親」の検索 — Argus</title>');
    expect(html).toMatch(/<meta property="og:url" content="http:\/\/localhost:\d+\/\?q=%E3%82%A2/);
    expect(html).not.toContain('よろしく');
    // opened in a browser: it searches and the address bar takes the # form
    await app.goto(page, `?q=${encodeURIComponent('アドオン 親')}`);
    await expect(own(page, '親の投稿です')).toBeVisible();
    expect(new URL(page.url()).search).toBe('');
    expect(decodeURIComponent(new URL(page.url()).hash)).toBe('#q=アドオン 親');
  });

  test('8b. the share button copies the card link', async ({ page, app, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: app.origin });
    await app.goto(page);
    await search(page, 'アドオン');
    await page.getByRole('button', { name: '共有リンク' }).click();
    await expect(page.getByTestId('message')).toContainText('共有リンクをコピーしました');
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
      `${app.origin}/?q=${encodeURIComponent('アドオン')}`
    );
  });

  test('9. zero hits: a misspelled operator, a condition to drop, the other order', async ({ page, app }) => {
    await app.goto(page);
    await search(page, 'アドオン form:npub1zzzz');
    const help = page.getByTestId('zero-help');
    await expect(help.getByTestId('zero-spelling')).toContainText('form:npub1zzzz');
    await expect(help.getByTestId('zero-sort')).toContainText('関連度順');
    await search(page, 'アドオン has:video or');
    await expect(help.getByTestId('zero-or')).toBeVisible();
    await shot(page, '09-zero-hits');
    await help.getByTestId('zero-drop').filter({ hasText: 'has:video' }).click();
    await expect(searchBox(page)).toHaveValue('アドオン or');
    await expect(page.getByTestId('empty')).toBeVisible();
    await search(page, 'アドオン has:video');
    await help.getByTestId('zero-drop').click();
    await expect(searchBox(page)).toHaveValue('アドオン');
    await expect(own(page, '親の投稿です')).toBeVisible();
  });

  test('10. the API page', async ({ page, app }) => {
    await app.goto(page);
    await page.getByTestId('api-link').click();
    const doc = page.getByTestId('api-doc');
    await expect(doc.locator('h1')).toHaveText('Argus 検索 API の使い方');
    expect(page.url()).toMatch(/#api$/);
    await expect(doc.locator('table').first()).toBeVisible();
    await shot(page, '10-api');
    await doc.getByRole('link', { name: '5. 上限' }).click();
    await expect(doc.locator('h2', { hasText: '5. 上限' })).toBeInViewport();
    await doc.getByRole('button', { name: '← 検索に戻る' }).click();
    await expect(page.getByTestId('intro')).toBeVisible();
    // opened directly
    await app.goto(page, '#api');
    await expect(page.getByTestId('api-doc')).toBeVisible();
    await search(page, 'アドオン');
    await expect(page.getByTestId('api-doc')).toHaveCount(0);
  });

  test('axe finds no violations in the new parts (light and dark)', async ({ page, app }) => {
    const axe = async () =>
      (
        await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
      ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await app.goto(page, '', all);
      await search(page, 'アドオン');
      await expect(card(page, '返信です').getByTestId('context-reply')).toHaveAttribute('data-state', 'found');
      await card(page, '返信です').getByTestId('context-reply').locator('button.ctx-head').click();
      expect(await axe(), `results ${scheme}`).toEqual([]);
      await searchBox(page).fill('');
      await searchBox(page).click();
      await page.keyboard.type('ha');
      await expect(page.getByTestId('suggest')).toBeVisible();
      expect(await axe(), `suggest ${scheme}`).toEqual([]);
      await search(page, 'アドオン has:video');
      expect(await axe(), `zero ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
      await page.keyboard.press('?');
      expect(await axe(), `keys ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
      await app.goto(page, '#api', all);
      await expect(page.getByTestId('api-doc')).toBeVisible();
      expect(await axe(), `api ${scheme}`).toEqual([]);
    }
  });
});
