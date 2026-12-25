import AxeBuilder from '@axe-core/playwright';
import { mkdirSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, searchBox, test } from './fixtures';

// Add-ons C against the real stack: synonyms and Gmail-style forms show as the canonical chips and
// share link; words that look like operators of unknown keys are explained next to the box and in
// the zero-hit help (fixture: the 写真 posts of e2e/fixture.mjs, synthetic). With ARGUS_ADDON_SHOTS
// set, the new parts also leave screenshots there.
const shots = process.env.ARGUS_ADDON_SHOTS;
if (shots) mkdirSync(shots, { recursive: true });
const shot = async (page: Page, name: string) => {
  if (shots) await page.screenshot({ path: `${shots}/${name}.png` });
};

async function search(page: Page, q: string) {
  await searchBox(page).fill(q);
  await searchBox(page).press('Enter');
  await expect(page.getByTestId('count')).toHaveText(/件を表示|見つかりません|0 件/);
}

test.describe('add-ons C', () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 900 });
  });

  test('a synonym runs as its canonical key: chip, share link and hits', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '写真 Hashtag：#nostr after:-1d');
    const labels = (await page.getByTestId('chip').allTextContents()).join(' ');
    expect(labels).toContain('t:nostr');
    expect(labels).toContain('since:-1d');
    expect(labels).not.toContain('hashtag');
    await expect(page.getByTestId('result-item').first()).toContainText('写真');
    expect(decodeURIComponent(page.url())).toContain('#q=写真 t:nostr since:-1d');
    await expect(page.getByTestId('unknown-operator')).toHaveCount(0);
    await shot(page, '13-synonym');
  });

  test('Gmail-style forms show as their canonical chips', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '+写真 AND {nostr photo} newer_than:1d');
    const labels = (await page.getByTestId('chip').allTextContents()).join(' ');
    expect(labels).toContain('"写真"');
    expect(labels).toContain('since:-1d');
    expect(decodeURIComponent(page.url())).toContain('#q="写真" (nostr OR photo) since:-1d');
  });

  test('an unknown key is read as a word and explained, with a fix', async ({ page, app }) => {
    await app.goto(page);
    await searchBox(page).fill('写真 -colour:red hashtagg:nostr');
    const notes = page.getByTestId('unknown-operator');
    await expect(notes).toHaveCount(2);
    await expect(notes.nth(0)).toHaveText(/colour: は演算子ではありません。語として探します。/);
    await expect(notes.nth(1)).toContainText('hashtagg: は演算子ではありません。t: のことですか？');
    // the negated word still runs as a word (no behaviour change)
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('count')).toHaveText(/件を表示|見つかりません|0 件/);
    await shot(page, '14-unknown-operator');
    await notes.nth(1).getByRole('button', { name: 't: に直す' }).click();
    await expect(searchBox(page)).toHaveValue('写真 -colour:red t:nostr');
    await expect(page.getByTestId('unknown-operator')).toHaveCount(1);
  });

  test('the zero-hit help names unknown keys and offers the suggestion', async ({ page, app }) => {
    await app.goto(page);
    await search(page, '写真 colour:red bookmarks:9');
    const help = page.getByTestId('zero-help');
    await expect(help.getByTestId('zero-unknown')).toHaveText([
      'colour: は演算子ではありません。語として探します。',
      'bookmarks: は演算子ではありません。語として探します。'
    ]);
    await search(page, '写真 tagg:nostr');
    await expect(help.getByTestId('zero-spelling')).toContainText('tagg:nostr');
    await shot(page, '15-zero-unknown');
    await help.getByTestId('zero-spelling').getByRole('button').click();
    await expect(searchBox(page)).toHaveValue('写真 t:nostr');
    await expect(page.getByTestId('result-item').first()).toContainText('写真');
  });

  test('axe finds no violations with the notes shown (light and dark)', async ({ page, app }) => {
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await app.goto(page);
      await searchBox(page).fill('写真 colour:red autor:x');
      await expect(page.getByTestId('unknown-operator')).toHaveCount(2);
      const violations = (
        await new AxeBuilder({ page }).withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice']).analyze()
      ).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);
      expect(violations, scheme).toEqual([]);
    }
  });
});
