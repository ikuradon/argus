import AxeBuilder from '@axe-core/playwright';
import { readFileSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';
// @ts-expect-error plain JS helper
import { OS_URL } from './stack.mjs';

const axe = async (page: Page) =>
  (
    await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
  ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);

/** Searches sent by a page: HTTP (relevance order) and REQ frames (newest order). */
function countSearches(page: Page): () => number {
  let n = 0;
  page.on('request', (r) => {
    if (r.url().endsWith('/api/search')) n += 1;
  });
  page.on('websocket', (ws) =>
    ws.on('framesent', (f) => {
      if (String(f.payload).startsWith('["REQ"')) n += 1;
    })
  );
  return () => n;
}

async function run(page: Page, q = '猫') {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('results')).toBeVisible();
}

test.describe('accessibility, keyboard, mobile, IME (T15 T16 T17 T18)', () => {
  test('axe finds no violations in the main states (light and dark)', async ({ page, app }) => {
    for (const scheme of ['light', 'dark'] as const) {
      // colors only: without motion a dialog is not measured halfway through its fade-in
      await page.emulateMedia({ colorScheme: scheme, reducedMotion: 'reduce' });
      await app.goto(page);
      expect(await axe(page), `intro ${scheme}`).toEqual([]);
      await run(page);
      expect(await axe(page), `results ${scheme}`).toEqual([]);
      await page.getByTestId('result-item').first().click();
      expect(await axe(page), `detail ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
      await page.getByTestId('advanced-button').click();
      expect(await axe(page), `advanced ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
      await page.getByTestId('saved-button').click();
      expect(await axe(page), `saved ${scheme}`).toEqual([]);
      await page.keyboard.press('Escape');
      await page.getByRole('button', { name: 'ヘルプと設定' }).click();
      expect(await axe(page), `help ${scheme}`).toEqual([]);
    }
  });

  test('every inline logo paints its tile with a gradient that exists in the page', async ({ page, app }) => {
    await app.goto(page);
    const logos = page.locator('svg.logo');
    await expect(logos).toHaveCount(2); // header and intro
    const fills = await logos.evaluateAll((svgs) =>
      svgs.map((svg) => {
        const fill = svg.querySelector('rect')?.getAttribute('fill') ?? '';
        const id = /^url\(#([^)]+)\)$/.exec(fill)?.[1];
        return { fill, found: id ? document.getElementById(id) instanceof SVGLinearGradientElement : false };
      })
    );
    for (const f of fills) expect(f.found, f.fill).toBe(true);
    // mark B everywhere: a central eye ringed by six (8 circles: six eyes, the ring, the pupil; the
    // 16 px favicon merges ring and pupil into one circle)
    const shapes = (svg: string) => ({
      circles: svg.match(/<circle/g)?.length ?? 0,
      paths: svg.match(/<path/g)?.length ?? 0
    });
    for (const svg of await logos.evaluateAll((all) => all.map((s) => s.outerHTML)))
      expect(shapes(svg)).toEqual({ circles: 8, paths: 0 });
    expect(shapes(await (await page.request.get(`${app.origin}/favicon.svg`)).text())).toEqual({
      circles: 7,
      paths: 0
    });
  });

  test('keyboard only: search, move through results, open and close the detail with focus restored', async ({
    page,
    app
  }) => {
    await app.goto(page);
    await page.keyboard.press('/');
    await expect(searchBox(page)).toBeFocused();
    await page.keyboard.type('猫');
    await page.keyboard.press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.locator('body').click({ position: { x: 5, y: 400 } });
    await page.keyboard.press('j');
    await expect(page.getByTestId('result-item').first()).toBeFocused();
    await page.keyboard.press('j');
    await expect(page.getByTestId('result-item').nth(1)).toBeFocused();
    await page.keyboard.press('k');
    await page.keyboard.press('Enter');
    await expect(page.getByTestId('detail')).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('detail')).toHaveCount(0);
    await expect(page.getByTestId('result-item').first()).toBeFocused();
  });

  test('single-letter shortcuts are inactive inside inputs and can be switched off', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).click();
    await page.keyboard.type('l?/jk');
    await expect(searchBox(page)).toHaveValue('l?/jk');
    await expect(page.getByTestId('help')).toHaveCount(0);
    await page.getByRole('button', { name: 'ヘルプと設定' }).click();
    await page.getByLabel('1 文字のショートカット').uncheck();
    await page.keyboard.press('Escape');
    await page.locator('body').click({ position: { x: 5, y: 400 } });
    await page.keyboard.press('?');
    await expect(page.getByTestId('help')).toHaveCount(0);
  });

  test('IME: Enter during composition does not search; the confirmed text does', async ({ page, app }) => {
    const searches = countSearches(page);
    await page.clock.install();
    await app.goto(page);
    await searchBox(page).focus();
    await page.evaluate(() => {
      const el = document.querySelector('[data-testid=search-input]') as HTMLInputElement;
      el.dispatchEvent(new CompositionEvent('compositionstart'));
      el.value = 'ねこ';
      el.dispatchEvent(new InputEvent('input', { bubbles: true, isComposing: true }));
      el.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', keyCode: 229, isComposing: true, bubbles: true, cancelable: true })
      );
    });
    await page.clock.runFor(2000);
    expect(searches()).toBe(0);
    await page.evaluate(() => {
      const el = document.querySelector('[data-testid=search-input]') as HTMLInputElement;
      el.value = '猫';
      el.dispatchEvent(new CompositionEvent('compositionend', { data: '猫' }));
    });
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    expect(searches()).toBe(1);
  });

  for (const [w, h] of [
    [320, 640],
    [375, 700],
    [768, 900],
    [1280, 800]
  ] as const) {
    test(`layout at ${w}px: no horizontal scroll, touch targets, sheets are usable`, async ({ page, app }) => {
      await page.setViewportSize({ width: w, height: h });
      await app.goto(page);
      await run(page, '猫 OR 犬 kind:1 since:今週');
      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth - document.documentElement.clientWidth
      );
      expect(overflow).toBeLessThanOrEqual(0);
      const small = await page.evaluate(() =>
        Array.from(document.querySelectorAll('button, input[type=search], select, label.switch'))
          .filter((e) => {
            const r = e.getBoundingClientRect();
            return r.width > 0 && (r.height < 30 || r.width < 30); /* chips use 32px; primary controls 44px */
          })
          .map((e) => e.getAttribute('data-testid') ?? e.textContent)
      );
      expect(small.filter((s) => s !== '×')).toEqual([]);
      // a card's text can hold links (they open the link): use the card's own button
      await page.getByTestId('result-item').first().getByRole('button', { name: '詳細' }).click();
      const box = await page.getByTestId('detail').boundingBox();
      expect((box?.width ?? 0) <= w).toBe(true);
      await page.getByRole('button', { name: '閉じる' }).click();
      await page.getByTestId('advanced-button').click();
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
      ).toBeLessThanOrEqual(0);
    });
  }

  test('long Japanese text, long URLs, emoji, bidi controls and JST dates render safely', async ({ page, app }) => {
    await app.goto(page);
    await run(page, 'bidi');
    const body = page.getByTestId('result-item').first();
    await expect(body).toContainText('⟨U+202E⟩');
    // relative time on the card, the absolute JST time in its title
    await expect(body.locator('time')).toHaveAttribute('title', /JST$/);
    await run(page, 'xss猫');
    await page.getByTestId('result-item').first().click();
    const links = await page
      .locator('[data-testid=detail-body] a')
      .evaluateAll((as) => as.map((a) => (a as HTMLAnchorElement).href));
    expect(links.every((l) => /^https?:\/\//.test(l))).toBe(true);
    await expect(page.getByTestId('detail-body')).toContainText('javascript:alert(1)');
    expect(await page.locator('[data-testid=detail-body] a[href^="javascript"]').count()).toBe(0);
    expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
    ).toBeLessThanOrEqual(0);
  });
});

test.describe('shared rate budget (T39)', () => {
  test('continuous typing makes at most a couple of parse calls, never one per keystroke', async ({ page, app }) => {
    let parses = 0;
    page.on('request', (r) => {
      if (r.url().endsWith('/api/query/parse')) parses += 1;
    });
    await app.goto(page);
    await searchBox(page).click();
    await page.keyboard.type('猫 犬 鳥 魚 花 空 海 山 星 月 猫 犬 鳥 魚 花 空 海 山 星 月 猫 犬 鳥', { delay: 25 });
    await expect(page.getByTestId('chip').first()).toBeVisible();
    expect(parses).toBeLessThanOrEqual(3);
  });
});

test.describe('saved searches, export, hash (T12 T13)', () => {
  test('save, reuse, rename, delete; only the saved data is stored locally', async ({ page, app }) => {
    await app.goto(page, '', { names: true, images: true }); // no preference seeded by the fixture
    await run(page, '猫 OR 犬');
    await page.getByTestId('saved-button').click();
    await page.getByLabel('保存する名前').fill('動物');
    await page.getByTestId('saved-save').click();
    await expect(page.getByTestId('saved-item')).toHaveCount(1);
    const keys = await page.evaluate(() => Object.keys(localStorage).sort());
    expect(keys).toEqual(['argus.v2.saved']);
    const stored = await page.evaluate(() => localStorage.getItem('argus.v2.saved') as string);
    expect(stored).not.toMatch(/synthetic|写真|cursor|npub/);
    await page.keyboard.press('Escape');
    // the address now carries the search (#q=); open the page without it
    await page.goto(`${app.origin}/`);
    await page.getByTestId('saved-button').click();
    await page.getByTestId('saved-item').getByRole('button').first().click();
    await expect(searchBox(page)).toHaveValue('猫 OR 犬');
    await expect(page.getByTestId('results')).toHaveCount(0); // loading a saved search never runs it
    await page.getByTestId('saved-button').click();
    page.once('dialog', (d) => d.accept('新しい名前'));
    await page.getByRole('button', { name: '名前', exact: true }).click();
    await expect(page.getByTestId('saved-item')).toContainText('新しい名前');
    await page.getByRole('button', { name: /を削除/ }).click();
    await expect(page.getByTestId('saved-item')).toHaveCount(0);
  });

  test('broken, oversized and duplicate stored data are handled; an old live:true entry asks first', async ({
    page,
    app
  }) => {
    await page.addInitScript(() => {
      if (!localStorage.getItem('argus.v2.saved'))
        localStorage.setItem(
          'argus.v2.saved',
          JSON.stringify([
            { id: 'x', name: '旧', q: 'live:true 猫' },
            { id: 'x', name: '重複', q: '犬', g: 2 },
            { q: 5 }
          ])
        );
    });
    await app.goto(page);
    await expect(page.getByTestId('message')).toContainText('1 件は壊れていた');
    await page.getByTestId('saved-button').click();
    await expect(page.getByTestId('saved-item')).toHaveCount(2);
    await page.getByTestId('saved-item').filter({ hasText: '旧' }).getByRole('button').first().click();
    await expect(page.getByTestId('confirm-v1')).toBeVisible();
    await expect(searchBox(page)).toHaveValue('');
    await page.getByRole('button', { name: /語として検索/ }).click();
    await expect(searchBox(page)).toHaveValue('"live:true" 猫');
    await expect(page.getByTestId('results')).toHaveCount(0);
  });

  test('importing: oversize files are rejected before parsing, valid entries are added', async ({ page, app }) => {
    await app.goto(page);
    await page.getByTestId('saved-button').click();
    const input = page.locator('input[type=file]');
    await input.setInputFiles({
      name: 'big.json',
      mimeType: 'application/json',
      buffer: Buffer.alloc(300 * 1024, 'x')
    });
    await expect(page.getByTestId('saved-message')).toContainText('大きすぎます');
    await input.setInputFiles({
      name: 'ok.json',
      mimeType: 'application/json',
      buffer: Buffer.from(JSON.stringify([{ name: 'a', q: '猫', g: 2 }, { q: 3 }]))
    });
    await expect(page.getByTestId('saved-message')).toContainText('1 件を取り込みました（1 件は無効のため除外）');
    await expect(page.getByTestId('saved-item')).toHaveCount(1);
  });

  test('JSON and CSV export: the server events as received, CSV cells neutralised against formulas', async ({
    page,
    app
  }) => {
    await app.goto(page);
    await run(page, '猫の式');
    const [csv] = await Promise.all([page.waitForEvent('download'), page.getByTestId('export-csv').click()]);
    const text = readFileSync((await csv.path()) as string, 'utf8');
    expect(text.startsWith(`${String.fromCodePoint(0xfeff)}"id"`)).toBe(true);
    expect(text).toContain(`"'=cmd|猫の式`);
    expect(text).not.toMatch(/(^|,)"[=+\-@]/m);
    const [json] = await Promise.all([page.waitForEvent('download'), page.getByTestId('export-json').click()]);
    const parsed = JSON.parse(readFileSync((await json.path()) as string, 'utf8')) as {
      event: { id: string; sig: string };
      score: number;
    }[];
    expect(parsed.length).toBeGreaterThan(0);
    expect(parsed[0]?.event.sig).toMatch(/^[0-9a-f]{128}$/);
  });

  test('every search writes its expression into the hash; opening the link runs it once; nothing leaks into URLs', async ({
    page,
    app
  }) => {
    // every request of every page of this context: neither term may appear in a URL or a Referer
    const leaks: string[] = [];
    page.context().on('request', (r) => {
      const text = `${r.url()} ${r.headers()['referer'] ?? ''}`;
      if (/猫|写真|%E7%8C%AB|%E5%86%99/i.test(text)) leaks.push(text);
    });
    await app.goto(page);
    await run(page, '猫 OR 犬');
    await expect(page.getByTestId('result-item').first()).toBeVisible();
    await expect.poll(() => new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫 OR 犬')}`);
    const url = page.url();
    // a second search replaces the hash (no new history entry)
    const before = await page.evaluate(() => history.length);
    await run(page, '写真');
    await expect.poll(() => new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('写真')}`);
    expect(await page.evaluate(() => history.length)).toBe(before);
    // the sort switch runs the search again, and so writes the hash
    await page.getByTestId('sort-relevance').click();
    await expect.poll(() => new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('写真 sort:relevance')}`);
    // a failed parse and loading a saved search leave the hash alone
    await run(page, '写真 (');
    await expect(page.getByTestId('parse-error')).toBeVisible();
    expect(new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('写真 sort:relevance')}`);

    const second = await page.context().newPage();
    const searches = countSearches(second);
    await app.goto(second, new URL(url).hash);
    await expect(second.getByTestId('search-input')).toHaveValue('猫 OR 犬');
    await expect(second.getByTestId('result-item').first()).toBeVisible();
    await second.waitForLoadState('networkidle');
    expect(searches()).toBe(1);

    // a link pasted into the same tab runs too
    await second.evaluate(() => (location.hash = `#q=${encodeURIComponent('写真')}`));
    await expect(second.getByTestId('search-input')).toHaveValue('写真');
    await expect(second.getByTestId('count')).toContainText('件を表示');
    expect(leaks).toEqual([]);

    const bad = await page.context().newPage();
    await bad.goto(`${app.origin}/#q=%E0%A4%A`);
    await expect(bad.getByTestId('message')).toContainText('読み込めませんでした');
  });

  test('a shared link waits for the limits but never overrides what the user typed meanwhile', async ({
    page,
    app
  }) => {
    let release: () => void = () => {};
    const held = new Promise<void>((r) => (release = r));
    await page.route(
      (u) => u.pathname === '/',
      async (route) => {
        if (route.request().headers()['accept'] === 'application/nostr+json') await held;
        await route.continue();
      }
    );
    const searches = countSearches(page);
    await app.goto(page, `#q=${encodeURIComponent('猫')}`);
    await expect(searchBox(page)).toHaveValue('猫');
    await searchBox(page).fill('写');
    const limits = page.waitForResponse((r) => r.request().headers()['accept'] === 'application/nostr+json');
    release();
    await limits;
    await page.waitForLoadState('networkidle');
    expect(searches()).toBe(0);
    await expect(searchBox(page)).toHaveValue('写');
    expect(new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫')}`);
  });

  test('the share button copies the link; the skip link keeps the hash; the same search repairs a changed hash', async ({
    page,
    app
  }) => {
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    await app.goto(page);
    await run(page, '猫');
    await expect.poll(() => new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫')}`);
    await page.getByRole('button', { name: '共有リンク' }).click();
    await expect(page.getByTestId('message')).toContainText('コピーしました');
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
      `${app.origin}/#q=${encodeURIComponent('猫')}`
    );
    await page.getByRole('link', { name: '本文へ移動' }).focus();
    await page.keyboard.press('Enter');
    await expect(page.locator('#main')).toBeFocused();
    expect(new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫')}`);
    // a fragment changed by anything else is replaced by the next execution of the same text
    await page.evaluate(() => history.replaceState(null, '', '#elsewhere'));
    await run(page, '猫');
    await expect.poll(() => new URL(page.url()).hash).toBe(`#q=${encodeURIComponent('猫')}`);
  });

  for (const order of ['relevance', 'newest'] as const)
    test(`"remaining pages, then export" (${order}) loads within the depth limit and the file includes what was loaded`, async ({
      page,
      app
    }) => {
      test.skip(order === 'newest' && !OS_URL, 'newest-order paging needs ARGUS_E2E_OS_URL');
      await app.goto(page);
      await run(page, order === 'newest' ? '写真' : '写真 sort:relevance');
      const [csv] = await Promise.all([
        page.waitForEvent('download'),
        page.getByRole('button', { name: '残りも読み込んで CSV' }).click()
      ]);
      const text = readFileSync((await csv.path()) as string, 'utf8');
      expect(text.trim().split('\r\n').length).toBe(71);
    });
});
