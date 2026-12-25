// The display languages: every dictionary is complete, the page holds no text of its own, and the
// language changes what is shown, never what is searched.
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { parse } from 'svelte/compiler';
import { afterEach, describe, expect, it } from 'vitest';
import { bucketLabel } from '../src/lib/aggregate';
import { complete, KEYS } from '../src/lib/complete';
import { dateValue, resolveDates } from '../src/lib/dates';
import en from '../src/lib/i18n/dict/en';
import ja from '../src/lib/i18n/dict/ja';
import { LANGS, langName, pickLang, setLang, t } from '../src/lib/i18n/index.svelte';
import { rich } from '../src/lib/i18n/rich';
import { showCode } from '../src/lib/messages';
import { chipsOf } from '../src/lib/queryops';
import { Persist, type Store } from '../src/lib/storage';
import { relative } from '../src/lib/text';

// letters, and the punctuation and full-width forms that come with them
const JAPANESE = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}\u3000-\u303F\u30FB\uFF00-\uFF65]/u;
const root = new URL('../', import.meta.url).pathname;

afterEach(async () => {
  await setLang('ja');
});

/** `a.b.c` → what is there: a text, or the kind of value. */
function leaves(value: unknown, path = ''): Map<string, string> {
  const out = new Map<string, string>();
  if (value !== null && typeof value === 'object')
    for (const [k, v] of Object.entries(value))
      for (const [p, x] of leaves(v, path ? `${path}.${k}` : k)) out.set(p, x);
  else out.set(path, typeof value === 'string' ? value : typeof value);
  return out;
}

describe('dictionaries', () => {
  const shape = leaves(ja);
  for (const code of LANGS.filter((l) => l !== 'ja'))
    it(`${code} has every text of ja, and no other`, async () => {
      expect(await setLang(code)).toBe(true);
      const own = leaves(t());
      expect([...own.keys()].sort()).toEqual([...shape.keys()].sort());
      for (const [path, text] of shape) if (text === 'function') expect(own.get(path), path).toBe('function');
      const missing = [...shape].filter(([path, text]) => text !== '' && path !== 'apiDoc' && own.get(path) === '');
      // the text before the coloured part of the title may be empty in either
      expect(missing.map(([path]) => path)).toEqual([]);
    });

  it('the English texts hold Japanese only where Japanese is the point', () => {
    const found = [...leaves(en)].filter(([, text]) => JAPANESE.test(text)).map(([path]) => path);
    expect(found).toEqual(['help.synonyms']);
  });

  it('every operator and value the box suggests has its key in the dictionary', () => {
    const values = ja.complete.values as Record<string, Record<string, string>>;
    expect(KEYS.map((k) => k.key).sort()).toEqual(Object.keys(ja.complete.keys).sort());
    for (const k of KEYS)
      if (Array.isArray(k.values)) expect(Object.keys(values[k.key] ?? {}).sort(), k.key).toEqual([...k.values].sort());
  });
});

describe('texts in the source', () => {
  // words that are the same in every language, and values of the grammar
  const SAME = new Set([
    'Argus',
    'JSON',
    'CSV',
    'NIP',
    'kind',
    'score',
    'mode',
    'keyword',
    'hybrid',
    'semantic',
    'HTTP'
  ]);
  const SHOWN = new Set(['aria-label', 'title', 'placeholder', 'alt', 'label']);
  const files = (readdirSync(join(root, 'src'), { recursive: true }) as string[])
    .map((f) => f.replaceAll('\\', '/'))
    .filter((f) => /\.(svelte|ts)$/.test(f) && !f.startsWith('lib/i18n/'));

  /** Texts written in a file: Japanese in any literal, words of any language in what a template shows. */
  function written(source: string, isSvelte: boolean): string[] {
    const found: string[] = [];
    const words = (text: string) => (text.match(/\p{L}{2,}/gu) ?? []).some((w) => !SAME.has(w));
    const visit = (node: unknown, shown: boolean): void => {
      if (Array.isArray(node)) return node.forEach((n) => visit(n, shown));
      if (node === null || typeof node !== 'object') return;
      const n = node as Record<string, unknown> & { type?: string };
      if (n.type === 'Literal' && typeof n.value === 'string' && JAPANESE.test(n.value)) found.push(n.value);
      if (n.type === 'TemplateElement') {
        const raw = (n.value as { raw: string }).raw;
        if (JAPANESE.test(raw)) found.push(raw);
      }
      if (n.type === 'Text') {
        const text = String(n.data);
        if (JAPANESE.test(text) || (shown && words(text))) found.push(text.trim());
      }
      let inside = shown;
      if (n.type === 'Attribute') inside = SHOWN.has(String(n.name));
      else if (n.type === 'RegularElement') inside = !['code', 'kbd', 'style'].includes(String(n.name));
      for (const [key, child] of Object.entries(n))
        if (!['loc', 'leadingComments', 'trailingComments', 'comments', 'css', 'parent'].includes(key))
          visit(child, inside);
    };
    const ast = parse(isSvelte ? source : `<script lang="ts">${source}</script>`, { modern: true });
    visit(ast, true);
    return found;
  }

  it('finds a hard-coded text, in a template, an attribute or a script', () => {
    expect(written('<p>検索</p>', true)).toEqual(['検索']);
    expect(written('<p>Search now</p>', true)).toEqual(['Search now']);
    expect(written('<button aria-label="Close" class="big">×</button>', true)).toEqual(['Close']);
    expect(written('<script lang="ts">const a = `${1} 件`; // 件</script><code>since:</code>', true)).toEqual([' 件']);
    expect(written("export const a: string = '検索'; // 検索", false)).toEqual(['検索']);
  });

  it('no component or module has a text of its own (put it in lib/i18n/dict/)', () => {
    const found = files.flatMap((f) =>
      written(readFileSync(join(root, 'src', f), 'utf8'), f.endsWith('.svelte')).map((text) => `${f}: ${text}`)
    );
    // the date words the box understands are input, not display (lib/dates.ts)
    expect(found.filter((x) => !x.startsWith('lib/dates.ts: '))).toEqual([]);
    expect(found.filter((x) => x.startsWith('lib/dates.ts: '))).toHaveLength(10);
  });
});

describe('the language of a visit', () => {
  it("the first of the browser's languages there is a dictionary for, else English", () => {
    expect(pickLang(null, ['ja-JP', 'en-US'])).toBe('ja');
    expect(pickLang(null, ['en-US', 'ja'])).toBe('en');
    expect(pickLang(null, ['fr-FR', 'ja', 'en'])).toBe('ja');
    expect(pickLang(null, ['fr-FR', 'de'])).toBe('en');
    expect(pickLang(null, [])).toBe('en');
  });
  it('an earlier choice wins; one there is no dictionary for does not', () => {
    expect(pickLang('en', ['ja'])).toBe('en');
    expect(pickLang('ja', ['en'])).toBe('ja');
    expect(pickLang('xx', ['ja'])).toBe('ja');
  });
  it('languages are listed in their own names', () => {
    expect(LANGS.map(langName)).toEqual(['English', '日本語']);
  });
  it('the choice has a key of its own, and "delete all" removes it', () => {
    const data = new Map<string, string>();
    const store: Store = {
      getItem: (k) => data.get(k) ?? null,
      setItem: (k, v) => void data.set(k, v),
      removeItem: (k) => void data.delete(k)
    };
    const p = new Persist(store);
    expect(p.loadLang()).toBeNull();
    p.saveLang('en');
    expect(p.loadLang()).toBe('en');
    expect([...data.keys()]).toEqual(['argus.v2.lang']);
    p.clearAll();
    expect(data.size).toBe(0);
  });
  it('a language that cannot be loaded leaves the texts as they are', async () => {
    expect(await setLang('xx')).toBe(false);
    expect(t()).toBe(ja);
  });
  it('of two quick switches the later one holds', async () => {
    await Promise.all([setLang('en'), setLang('ja')]);
    expect(t()).toBe(ja);
  });
});

describe('in English', () => {
  // 2026-12-23 (Wednesday) 10:00 JST
  const now = Date.parse('2026-12-23T10:00:00+09:00');

  it('a failure shown before the switch follows it, by its code', async () => {
    const shown = showCode('positive_required', 400);
    expect(shown.title).toBe('検索語、または肯定の条件が必要です。');
    await setLang('en');
    expect(shown.title).toBe(en.errors.positive_required.title);
    expect(showCode('nobody_knows', 503).title).toBe('The server is busy.');
    // the page's own keys are not server codes
    expect(showCode('page_wait', 422).key).toBe('page_unprocessable');
    expect(showCode('constructor', 400).key).toBe('invalid_request');
  });

  it('date buttons and suggestions write JST days the server takes; Japanese keeps its words', async () => {
    expect(dateValue('thisWeek', 'until', now)).toBe('今週');
    await setLang('en');
    expect(dateValue('today', 'since', now)).toBe('2026-12-23');
    expect(dateValue('thisWeek', 'since', now)).toBe('2026-12-21');
    expect(dateValue('thisWeek', 'until', now)).toBe('2026-12-27');
    const items = complete('since:', 6, new Map(), new Date(now))?.items ?? [];
    expect(items.map((i) => i.insert)).toEqual([
      'since:2026-12-23',
      'since:2026-12-22',
      'since:2026-12-21',
      'since:2026-12-14',
      'since:2026-12-16',
      'since:-24h'
    ]);
    expect(items.slice(0, 5).every((i) => i.hint.includes('JST'))).toBe(true);
    // the words stay input in either language: a query means the same
    expect(resolveDates('猫 since:昨日', now)).toBe('猫 since:2026-12-22');
  });

  it('times and numbers follow the language', async () => {
    await setLang('en');
    const at = (iso: string) => relative(Date.parse(iso) / 1000, now);
    expect(at('2026-12-23T09:59:30+09:00')).toBe('just now');
    expect(at('2026-12-23T07:00:00+09:00')).toBe('3 hr ago');
    expect(at('2026-12-01T00:30:00+09:00')).toBe('Dec 1 (JST)');
    expect(at('2025-12-01T00:30:00+09:00')).toBe('Dec 1, 2025 (JST)');
    expect(bucketLabel(Date.parse('2026-12-20T09:00:00+09:00') / 1000, 'hour')).toBe('Dec 20, 09:00');
    expect(t().app.results(1)).toBe('1 post');
    expect(t().app.total(12345, true)).toBe(' of about 12,345');
  });

  it('chips say what a term means and keep its text', async () => {
    await setLang('en');
    const [chip] = chipsOf({ type: 'not', child: { type: 'predicate', predicate: { type: 'word', value: '猫' } } });
    expect(chip).toMatchObject({ label: 'Not: Word', text: '-猫' });
  });
});

describe('texts with markup', () => {
  it('code and keys are split; a value is never read as markup', () => {
    expect(rich('a `si` b [[Esc]]')).toEqual([
      { kind: 'text', text: 'a ' },
      { kind: 'code', text: 'si' },
      { kind: 'text', text: ' b ' },
      { kind: 'kbd', text: 'Esc' }
    ]);
    expect(rich('`{w}`: {w} {other}', { w: '`x` [[y]]' })).toEqual([
      { kind: 'code', text: '`x` [[y]]' },
      { kind: 'text', text: ': `x` [[y]] {other}' }
    ]);
  });
});
