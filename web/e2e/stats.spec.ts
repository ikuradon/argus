import { mkdirSync } from 'node:fs';
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, searchBox, startStack, test, type Stack } from './fixtures';
import { answer, period } from './stats-data';

// The page /stats. Its numbers are made up (stats-data.ts), except where the test says "real".
const JAPANESE = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u;
const dir = process.env.ARGUS_SCREENS_DIR ?? '/var/tmp/argus-s5-screens';
mkdirSync(dir, { recursive: true });

const json = (body: unknown, status = 200) => ({ status, contentType: 'application/json', body: JSON.stringify(body) });
const problem = (code: string, status = 503) => json({ code, message: 'error: made up' }, status);

/** Answers `/api/stats` with what `reply` gives, and counts the requests. */
async function mock(page: Page, reply: () => ReturnType<typeof json> | 'abort'): Promise<() => number> {
  let asked = 0;
  await page.route('**/api/stats', (route) => {
    asked += 1;
    const r = reply();
    return r === 'abort' ? route.abort() : route.fulfill(r);
  });
  return () => asked;
}
const rows = (page: Page, card: string) => page.getByTestId(card).locator('tbody tr');
const overflow = (page: Page) =>
  page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
const axe = async (page: Page) =>
  (
    await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
  ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);

test('delivery: the page with the headers of the search page, and its two files', async ({ app, request }) => {
  const r = await request.get(`${app.origin}/stats`, { headers: { accept: 'text/html' } });
  expect(r.status()).toBe(200);
  const h = r.headers();
  expect(h['content-type']).toBe('text/html; charset=utf-8');
  expect(h['cache-control']).toBe('no-cache');
  expect(h['content-security-policy']).toContain("script-src 'self'");
  expect(h['content-security-policy']).not.toContain('unsafe');
  const assets = [...(await r.text()).matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1] as string);
  expect(assets.map((a) => a.replace(/\.[\w-]+\./, '.*.')).sort()).toEqual([
    '/assets/stats.*.css',
    '/assets/stats.*.js'
  ]);
  for (const a of assets)
    expect((await request.get(`${app.origin}${a}`)).headers()['cache-control']).toContain('immutable');
  const again = await request.get(`${app.origin}/stats`, { headers: { 'if-none-match': h['etag'] as string } });
  expect(again.status()).toBe(304);
});

test('one request for the numbers, whatever is chosen, nothing external, no CSP violation', async ({ page, app }) => {
  const requests: string[] = [];
  page.on('request', (r) => requests.push(r.url()));
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(e.message));
  page.on('console', (m) => m.type() === 'error' && errors.push(m.text()));
  const asked = await mock(page, () => json(answer()));
  await page.goto(`${app.origin}/stats`);
  for (const range of ['24h', '30d', '1y', '7d']) {
    const button = page.locator(`[data-range="${range}"]`);
    await button.click();
    await expect(button).toHaveAttribute('aria-pressed', 'true');
    await expect(button).toBeFocused();
    await expect(page.locator('[aria-pressed=true]')).toHaveCount(1);
  }
  await page.getByTestId('lang').selectOption('en');
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Post statistics');
  expect(asked()).toBe(1);
  expect(new Set(requests.map((u) => new URL(u).origin))).toEqual(new Set([app.origin]));
  expect(errors).toEqual([]);
  await expect(page.locator('[style]')).toHaveCount(0);
});

for (const [locale, scheme, width] of [
  ['ja-JP', 'light', 1100],
  ['ja-JP', 'dark', 360],
  ['en-US', 'dark', 1100],
  ['en-US', 'light', 360]
] as const)
  test.describe(`${locale}, ${scheme}, ${width} px`, () => {
    test.use({ locale, colorScheme: scheme, viewport: { width, height: 800 } });
    const lang = locale.slice(0, 2);

    test('looks right with 20, 6, 1 and no hashtags, and with the 24 hours that list none', async ({ page, app }) => {
      let hashtags = 20;
      await mock(page, () => json(answer(hashtags)));
      const check = async (name: string) => {
        expect(await overflow(page), name).toBeLessThanOrEqual(0);
        expect(await axe(page), name).toEqual([]);
        await page.screenshot({ path: `${dir}/stats-${lang}-${scheme}-${width}-${name}.png`, fullPage: true });
      };
      for (hashtags of [20, 6, 1, 0]) {
        await page.goto(`${app.origin}/stats`);
        await expect(page.locator('html')).toHaveAttribute('lang', lang);
        await expect(page.getByTestId('hashtags')).toBeVisible();
        await expect(rows(page, 'hashtags')).toHaveCount(hashtags);
        if (hashtags === 0)
          await expect(page.getByTestId('hashtags')).toContainText(lang === 'ja' ? '11 人以上' : '11 or more');
        if (lang === 'en') {
          const own = await page.evaluate(() => {
            const copy = document.body.cloneNode(true) as HTMLElement;
            for (const e of copy.querySelectorAll('bdi, option[lang]')) e.remove();
            return copy.textContent;
          });
          expect(own).not.toMatch(JAPANESE);
        }
        await check(`${hashtags}-tags`);
      }
      await page.locator('[data-range="24h"]').click();
      await expect(rows(page, 'hashtags')).toHaveCount(0);
      await expect(page.getByTestId('hashtags')).toContainText(lang === 'ja' ? '7 日以上' : '7 days or longer');
      await check('24h');
      hashtags = 20;
      await page.reload();
      await page.locator('[data-range="1y"]').click();
      await page.locator('summary').click();
      await expect(rows(page, 'times')).toHaveCount(53);
      await check('1y');
    });

    test('says that it is still counting, and that there are no numbers', async ({ page, app }) => {
      for (const [code, text] of [
        ['stats_loading', lang === 'ja' ? '数えている途中' : 'Still counting'],
        ['stats_unavailable', lang === 'ja' ? 'いま統計を出せません' : 'aren’t available']
      ] as const) {
        await page.unrouteAll();
        await mock(page, () => problem(code));
        await page.goto(`${app.origin}/stats`);
        await expect(page.getByTestId('status')).toContainText(text);
        await expect(page.getByTestId('again')).toBeVisible();
        await expect(page.getByTestId('periods')).toBeHidden();
        expect(await overflow(page)).toBeLessThanOrEqual(0);
        expect(await axe(page)).toEqual([]);
        await page.screenshot({ path: `${dir}/stats-${lang}-${scheme}-${width}-${code}.png`, fullPage: true });
      }
    });
  });

test('still counting: the page asks again by itself, and keeps the focus and the message', async ({ page, app }) => {
  await page.clock.install();
  let ready = false;
  const asked = await mock(page, () => (ready ? json(answer()) : problem('stats_loading')));
  await page.goto(`${app.origin}/stats`);
  await expect(page.getByTestId('status')).toContainText('数えている途中');
  await page.getByTestId('again').focus();
  await page.clock.runFor(15_000);
  await expect.poll(asked).toBe(2);
  await expect(page.getByTestId('again')).toBeFocused();
  // a request of the test's own that the page has seen answered: what the page asked before is counted
  const settled = () => page.evaluate(async () => void (await (await fetch('/favicon.svg')).text()));
  await settled();
  // a click in between moves the next retry (it was due in 15 s): there is no second series
  await page.clock.runFor(5_000);
  await page.getByTestId('again').click();
  await expect.poll(asked).toBe(3);
  await expect(page.getByTestId('status')).toContainText('数えている途中');
  await page.clock.runFor(11_000);
  await settled();
  expect(asked()).toBe(3);
  ready = true;
  await page.clock.runFor(15_000);
  await expect(page.getByTestId('total')).toBeVisible();
  await expect(page.getByTestId('again')).toBeHidden();
  await expect(page.locator('#main')).toBeFocused();
  await page.clock.runFor(60_000);
  expect(asked()).toBe(4);
});

test('a failure is said, and "try again" asks again', async ({ page, app }) => {
  let reply: ReturnType<typeof json> | 'abort' = 'abort';
  const asked = await mock(page, () => reply);
  await page.goto(`${app.origin}/stats`);
  const status = page.getByTestId('status');
  await expect(status).toHaveText('統計を読み込めませんでした。');
  for (const [next, text] of [
    [problem('rate_limited', 429), 'アクセスが続いた'],
    [problem('not_found', 404), 'いま統計を出せません'],
    [json({ periods: [{}] }), '統計を読み込めませんでした']
  ] as const) {
    reply = next;
    await page.getByTestId('again').click();
    await expect(status).toContainText(text);
    await expect(page.getByTestId('again')).toBeFocused();
  }
  reply = json(answer());
  await page.getByTestId('again').click();
  await expect(status).toContainText('12/27 14:15 時点');
  expect(asked()).toBe(5);
});

test('periods that are not counted yet cannot be chosen', async ({ page, app }) => {
  await mock(page, () => json(answer(6, ['24h'])));
  await page.goto(`${app.origin}/stats`);
  await expect(page.locator('[data-range="24h"]')).toHaveAttribute('aria-pressed', 'true');
  for (const range of ['7d', '30d', '1y']) await expect(page.locator(`[data-range="${range}"]`)).toBeDisabled();
  await expect(page.getByTestId('missing')).toContainText('7 日・30 日・1 年の数はまだありません');
});

test('what the shares are of, and the pale bar that is not over yet', async ({ page, app }) => {
  const p = period('7d');
  await mock(page, () => json({ periods: [p] }));
  await page.goto(`${app.origin}/stats`);
  for (const [card, n, of] of [
    ['kinds', p.kinds[0]?.[1], p.total],
    ['hashtags', p.hashtags?.[0]?.[1], p.total - p.bots],
    ['languages', p.languages.top[0]?.[1], p.total - p.languages.none],
    ['clients', p.clients.top[0]?.[1], p.total - p.clients.none],
    ['media', p.media.image, p.total],
    ['bots', p.bots, p.total]
  ] as const)
    await expect(rows(page, card).first().locator('td').last(), card).toHaveText(
      `${(((n ?? 0) / of) * 100).toFixed(1)}%`
    );
  const bars = page.getByTestId('plot').locator('.bar');
  await expect(bars).toHaveCount(169);
  await expect(page.locator('.now')).toHaveCount(1);
  await expect(bars.last()).toHaveClass('bar now');
});

test('the graph over time by keyboard and by pointer', async ({ page, app }) => {
  await mock(page, () => json(answer()));
  await page.goto(`${app.origin}/stats`);
  const plot = page.getByTestId('plot');
  const pick = page.getByTestId('pick');
  await plot.focus();
  await expect(plot).toHaveAttribute('aria-valuetext', /^12\/27 14時.*: \d+ 件$/);
  for (const [key, now] of [
    ['ArrowLeft', 167],
    ['PageDown', 143],
    ['Home', 0],
    ['ArrowLeft', 0],
    ['ArrowRight', 1],
    ['End', 168]
  ] as const) {
    await page.keyboard.press(key);
    await expect(plot).toHaveAttribute('aria-valuenow', String(now));
    await expect(pick).toHaveText((await plot.getAttribute('aria-valuetext')) as string);
  }
  await expect(pick).toContainText('（途中）');
  const box = await plot.boundingBox();
  if (!box) throw new Error('no graph');
  await page.mouse.move(box.x + 1, box.y + 50);
  await expect(plot).toHaveAttribute('aria-valuenow', '0');
  await expect(pick).toHaveText(/^12\/20 14時: /);
});

test('names from posts are text: no HTML, no turned direction, no broken layout', async ({ page, app }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  const week = period('7d');
  const names = ['<img src=x onerror=alert(1)>', 'abc\u202edef', 'x'.repeat(300), 'שלום', 'two words', 'nos*'];
  week.hashtags = names.map((n, i) => [n, 90 - i]);
  week.clients.top = names.map((n, i) => [n, 90 - i]);
  week.languages.top = [
    ['ja', 5],
    ['not a code!', 4]
  ];
  week.kinds.push([9999, 1]);
  await mock(page, () => json({ periods: [week] }));
  await page.goto(`${app.origin}/stats`);
  await expect(rows(page, 'clients').first()).toContainText('<img src=x onerror=alert(1)>');
  await expect(page.locator('main img')).toHaveCount(0);
  await expect(rows(page, 'hashtags').nth(1)).toContainText('#abc⟨U+202E⟩def');
  await expect(rows(page, 'hashtags').nth(2).locator('bdi')).toHaveText(`#${'x'.repeat(60)}…`);
  await expect(rows(page, 'languages').nth(1)).toContainText('not a code!');
  await expect(rows(page, 'kinds').last()).toContainText('kind 9999');
  expect(await overflow(page)).toBeLessThanOrEqual(0);
  await expect(rows(page, 'hashtags').last()).toContainText('#nos*');
  await expect(rows(page, 'hashtags').last().getByRole('link')).toHaveCount(0);
  // the link has the whole name
  await page.getByRole('link', { name: '#two words' }).click();
  await expect(searchBox(page)).toHaveValue('t:"two words"');
});

test('the link beside the topics, the language of both pages, and the way back', async ({ page, app }) => {
  await mock(page, () => json(answer()));
  await app.goto(page);
  await page.getByTestId('stats-link').click();
  await expect(page).toHaveURL(`${app.origin}/stats`);
  await expect(page).toHaveTitle('投稿の統計 — Argus');
  await page.getByTestId('lang').selectOption('en');
  await expect(page.getByTestId('lang')).toBeFocused();
  await expect(page).toHaveTitle('Post statistics — Argus');
  await page.getByRole('link', { name: 'Back to search' }).click();
  await expect(page.getByTestId('stats-link')).toHaveText('Statistics');
});

test('a server without statistics: no link and no page', async ({ page }) => {
  const off = (await startStack({ secondary: true, stats: 'off' })) as Stack;
  try {
    const nip11 = await fetch(`${off.origin}/`, { headers: { accept: 'application/nostr+json' } });
    expect(((await nip11.json()) as { limitation: { stats: boolean } }).limitation.stats).toBe(false);
    for (const path of ['/stats', '/api/stats']) expect((await fetch(`${off.origin}${path}`)).status).toBe(404);
    await page.goto(`${off.origin}/`);
    await expect(page.getByTestId('topics-toggle')).toBeVisible();
    await expect(page.getByTestId('stats-link')).toHaveCount(0);
  } finally {
    await off.stop();
  }
});

test('the real numbers of the server', async ({ page, app }) => {
  const get = () => fetch(`${app.origin}/api/stats`);
  await expect
    .poll(async () => ((await (await get()).json()) as { periods?: unknown[] }).periods?.length, { timeout: 40_000 })
    .toBe(4);
  const { periods } = (await (await get()).json()) as ReturnType<typeof answer>;
  await page.goto(`${app.origin}/stats`);
  await expect(page.getByTestId('periods').getByRole('button')).toHaveCount(4);
  await expect(page.getByTestId('missing')).toBeHidden();
  const week = periods.find((p) => p.range === '7d');
  expect(week?.total).toBeGreaterThan(0);
  await expect(page.getByTestId('total')).toContainText(new Intl.NumberFormat('ja-JP').format(week?.total ?? -1));
  // nobody in the made-up posts is one of 11 with the same hashtag
  await expect(rows(page, 'hashtags')).toHaveCount(0);
  expect(await axe(page)).toEqual([]);
});
