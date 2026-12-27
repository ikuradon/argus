// The page /stats: what it reads from the server, and that its own copies follow the search page.
import { readFileSync } from 'node:fs';
import { afterEach, describe, expect, it, vi } from 'vitest';
import en from '../src/lib/i18n/dict/en';
import ja from '../src/lib/i18n/dict/ja';
import { pickLang } from '../src/lib/i18n/index.svelte';
import { pickStatsLang, STATS_TEXTS } from '../src/lib/i18n/stats';
import { squeezeTables } from '../scripts/plain-tables.mjs';
import { parseMarkdown } from '../src/lib/markdown';
import { readHash } from '../src/lib/storage';
import { axisTop, jst, loadStats, percent, perDay, readStats, tagLink } from '../src/stats/data';
import { answer, NOW, period } from '../e2e/stats-data';

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');

afterEach(() => vi.unstubAllGlobals());

describe('the answer', () => {
  it('is read as it is', () => {
    expect(readStats(answer())).toEqual(answer().periods);
    expect(readStats(answer(0, ['7d']))?.[0]?.hashtags).toEqual([]);
    expect(readStats(answer(20, ['24h']))?.[0]?.hashtags).toBeUndefined();
  });

  it('a period that cannot be read is left out, the others stay', () => {
    const good = period('30d');
    for (const bad of [
      null,
      {},
      { ...good, range: '2d' },
      { ...good, total: -1 },
      { ...good, total: '5' },
      { ...good, times: [] },
      { ...good, times: [[1, 2, 3]] },
      { ...good, kinds: [['1', 2]] },
      { ...good, hashtags: [[7, 2]] },
      { ...good, hashtags: null },
      { ...good, languages: { top: [], other: 1 } },
      { ...good, media: undefined },
      { ...good, bucket: 'month' }
    ]) {
      expect(readStats({ periods: [bad, good] }), JSON.stringify(bad)?.slice(0, 60)).toEqual([good]);
      expect(readStats({ periods: [bad] })).toBeNull();
    }
    for (const none of [null, 7, [], {}, { periods: {} }, { periods: [] }]) expect(readStats(none)).toBeNull();
  });

  it('says why there is none', async () => {
    const reply = (status: number, body: string) => vi.stubGlobal('fetch', async () => new Response(body, { status }));
    const problem = (code: string) => JSON.stringify({ code, message: 'error: x' });
    for (const [status, body, expected] of [
      [503, problem('stats_loading'), 'loading'],
      [503, problem('stats_unavailable'), 'unavailable'],
      [503, problem('busy'), 'failed'],
      [404, problem('not_found'), 'unavailable'],
      [429, problem('rate_limited'), 'busy'],
      [502, '<html>', 'failed'],
      [200, '<html>', 'failed'],
      [200, '{"periods":[]}', 'failed']
    ] as const) {
      reply(status, body);
      expect(await loadStats(), `${status} ${body}`).toBe(expected);
    }
    reply(200, JSON.stringify(answer()));
    expect(await loadStats()).toEqual(answer().periods);
    vi.stubGlobal('fetch', async () => Promise.reject(new TypeError('offline')));
    expect(await loadStats()).toBe('failed');
  });
});

describe('the numbers of the graphs', () => {
  it('the axis ends at or above the highest bar, and its middle is a whole number', () => {
    for (const max of [0, 1, 2, 3, 5, 9, 10, 11, 99, 100, 101, 421, 999, 51_234, 80_001, 1_000_000]) {
      const top = axisTop(max);
      expect(top, String(max)).toBeGreaterThanOrEqual(max);
      expect(top % 2, String(max)).toBe(0);
      if (max > 5) expect(top, String(max)).toBeLessThanOrEqual(max * 2);
    }
  });
  it('shares and days', () => {
    expect(percent(1, 3)).toBe('33.3%');
    expect(percent(0, 0)).toBe('0.0%');
    // 168 hours and 15 minutes of the last bar
    const week = { ...period('7d'), total: 7_010 };
    expect(perDay(week)).toBe(1_000);
    expect(perDay({ ...period('24h'), at: 0, total: 5 })).toBe(5);
    expect(jst(NOW)).toEqual({ year: 2026, month: 12, day: 27, hour: 14, minute: 24 });
  });
  it('a hashtag opens its search, quoted when it is not one plain word', () => {
    const q = (tag: string) => readHash((tagLink(tag) ?? '').slice(1));
    expect(tagLink('猫')).toMatch(/^\/#q=/);
    expect(q('猫')).toBe('t:猫');
    expect(q('foo_1')).toBe('t:foo_1');
    expect(q('two words')).toBe('t:"two words"');
    expect(q('a"b\\c')).toBe('t:"a\\"b\\\\c"');
    expect(q('a)OR(b')).toBe('t:"a)OR(b"');
    expect(q('a*b')).toBe('t:"a*b"');
    // even quoted, a `*` at the end asks for every tag that starts so
    expect(tagLink('nos*')).toBeNull();
  });
});

describe('what the page shares with the search page', () => {
  it('the colours are those of app.css', () => {
    const tokens = (css: string, dark: boolean) => {
      const at = css.indexOf('@media (prefers-color-scheme: dark)');
      const part = dark ? css.slice(at, css.indexOf('\n}', at)) : css.slice(0, css.indexOf('\n}'));
      return new Map([...part.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)].map((m) => [m[1], m[2]]));
    };
    const own = read('../src/stats/stats.css');
    const app = read('../src/app.css');
    for (const dark of [false, true]) {
      const colours = tokens(own, dark);
      expect(colours.size).toBeGreaterThan(10);
      for (const [name, value] of colours) expect(value, `${name} ${dark}`).toBe(tokens(app, dark).get(name));
    }
  });
  it('the names of the kinds and the choice of the language', () => {
    for (const [dict, own] of [
      [ja, STATS_TEXTS.ja],
      [en, STATS_TEXTS.en]
    ] as const)
      for (const [kind, name] of Object.entries(own.kindNames))
        expect(name).toBe((dict.kinds as Record<string, string>)[kind]);
    for (const [stored, browser] of [
      [null, ['ja-JP']],
      [null, ['fr', 'JA']],
      [null, ['fr']],
      [null, []],
      ['en', ['ja']],
      ['xx', ['ja']]
    ] as [string | null, string[]][])
      expect(pickStatsLang(stored, browser)).toBe(pickLang(stored, browser));
  });
  it('the English texts hold no Japanese', () => {
    const all = JSON.stringify(STATS_TEXTS.en, (_, v: unknown) => (typeof v === 'function' ? String(v) : v));
    expect(all).not.toMatch(/[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u);
  });
});

describe('the API guide in the page', () => {
  it('says the same without the spaces that align its tables', () => {
    for (const file of ['../src/public-api.md', '../src/public-api.en.md']) {
      const text = read(file);
      const squeezed = squeezeTables(text);
      expect(squeezed.length).toBeLessThan(text.length * 0.9);
      expect(parseMarkdown(squeezed)).toEqual(parseMarkdown(text));
    }
    expect(squeezeTables('```\n| a   | b |\n```\n| a   | b |')).toBe('```\n| a   | b |\n```\n| a| b|');
  });
});
