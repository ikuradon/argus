// Completion of operators and their values in the search box. Pure: the box passes its text, the
// caret and what the reader typed before (saved searches, this tab's searches); nothing is looked
// up anywhere (no profiles, no index).

import { dateValue, type DateWord } from './dates';
import { t, type Dict } from './i18n/index.svelte';
import { KINDS, kindLabel } from './kinds';

export interface Suggestion {
  /** What the token becomes. */
  insert: string;
  label: string;
  hint: string;
  /** A key without its value: the list stays open for the values. */
  key?: boolean;
}
export interface Completion {
  /** UTF-16 range of the token being completed. */
  start: number;
  end: number;
  items: Suggestion[];
}

type KeyName = keyof Dict['complete']['keys'];
interface Key {
  key: KeyName;
  /** Values to offer; what each means is in the dictionary (`complete.values`). */
  values?: string[] | ((now: Date) => [string, string][]);
  /** Values come from the reader's own earlier text. */
  typed?: boolean;
}

const jstDay = (d: Date): string => new Date(d.getTime() + 9 * 3600_000).toISOString().slice(0, 10);
const dates =
  (field: 'since' | 'until') =>
  (now: Date): [string, string][] => {
    const hints = t().complete.dates;
    const day = (word: Exclude<DateWord, 'days30'>): [string, string] => [
      dateValue(word, field, now.getTime()),
      hints[word]
    ];
    const list: [string, string][] = [
      day('today'),
      day('yesterday'),
      day('thisWeek'),
      day('lastWeek'),
      day('days7'),
      ['-24h', hints.hours24],
      [jstDay(now), hints.day]
    ];
    // written as days, two words can mean the same one (on a Monday, today and this week)
    return list.filter(([v], i) => list.findIndex(([w]) => w === v) === i);
  };
const PEOPLE = ['>=1', '>=10', '>=100'];

export const KEYS: Key[] = [
  { key: 'from:', typed: true },
  { key: 'following:', typed: true },
  { key: 'to:', typed: true },
  { key: 'mention:', typed: true },
  { key: 'reply:', typed: true },
  { key: 'thread:', typed: true },
  { key: 'is:', values: ['reply', 'bot', 'quote', 'bridged'] },
  { key: 'kind:', values: () => KINDS.map((k) => [String(k), kindLabel(k)]) },
  { key: 't:', typed: true },
  { key: 'feed:', typed: true },
  { key: 'in:', typed: true },
  { key: 'me:', typed: true },
  { key: 'since:', values: dates('since') },
  { key: 'until:', values: dates('until') },
  { key: 'has:', values: ['image', 'video', 'url', 'audio', 'cw', 'emoji', 'hashtag'] },
  { key: 'site:', typed: true },
  { key: 'url:', typed: true },
  { key: 'title:', typed: true },
  { key: 'quote:', typed: true },
  { key: 'len:', values: ['>=280', '<=20', '100..500'] },
  { key: 'images:', values: ['>=2', '1'] },
  { key: 'geo:', typed: true },
  { key: 'client:', typed: true },
  { key: 'emoji:', typed: true },
  { key: 'label:', typed: true },
  { key: 'via:', typed: true },
  { key: 'pow:', values: ['>=20'] },
  { key: 'per_author:', values: ['1', '2', '3'] },
  { key: 'likes:', values: PEOPLE },
  { key: 'reposts:', values: PEOPLE },
  { key: 'replies:', values: PEOPLE },
  { key: 'zaps:', values: PEOPLE },
  { key: 'similar:', typed: true },
  { key: 'language:', values: ['ja', 'en', 'ko', 'zh'] },
  { key: 'sort:', values: ['newest', 'relevance', 'top', 'hot'] },
  { key: 'mode:', values: ['keyword', 'hybrid', 'semantic'] },
  { key: 'include:', values: ['spam'] },
  { key: 'nsfw:', values: ['false', 'true'] }
];

/** The values of a key with what they mean. */
function valuesOf(k: Key, now: Date): [string, string][] {
  if (typeof k.values === 'function') return k.values(now);
  const hints = (t().complete.values as Record<string, Record<string, string>>)[k.key];
  return (k.values ?? []).map((v) => [v, hints?.[v] ?? '']);
}

const ALIASES: Record<string, string> = { 'lang:': 'language:', 'subject:': 'title:' };
const MAX_ITEMS = 8;
/** Of use only where the server counts reactions. */
const COUNT_KEYS = ['likes:', 'reposts:', 'replies:', 'zaps:'];

/** Values the reader already typed for the keys that take people, tags or sites (newest first). */
export function typedValues(texts: Iterable<string>): Map<string, string[]> {
  const out = new Map<string, string[]>();
  const keys = KEYS.filter((k) => k.typed).map((k) => k.key);
  for (const text of texts) {
    for (const token of text.split(/[\s()]+/)) {
      const term = token.replace(/^-/, '');
      const key = keys.find((k) => term.startsWith(k));
      if (!key) continue;
      const value = term.slice(key.length);
      if (!value || value.startsWith('"') || value.length > 200) continue;
      const list = out.get(key) ?? [];
      if (!list.includes(value)) list.push(value);
      out.set(key, list);
    }
  }
  return out;
}

/** True when the caret is inside an unclosed quote. */
function inQuote(text: string, caret: number): boolean {
  let open = false;
  for (let i = 0; i < caret; i += 1) {
    const ch = text[i];
    if (ch === '\\' && open) i += 1;
    else if (ch === '"') open = !open;
  }
  return open;
}

/**
 * Suggestions for the token at the caret: keys that start with what is typed (at least one letter),
 * or the values of a known key. `counts`: the server counts reactions; `feeds`: it has named feeds;
 * `lists`: it has lists of people. Null when there is nothing to offer.
 */
export function complete(
  text: string,
  caret: number,
  typed: Map<string, string[]> = new Map(),
  now: Date = new Date(),
  counts = true,
  feeds = true,
  lists = true
): Completion | null {
  if (caret < 0 || caret > text.length || inQuote(text, caret)) return null;
  let start = caret;
  while (start > 0 && !/[\s(]/.test(text[start - 1] as string)) start -= 1;
  let end = caret;
  while (end < text.length && !/[\s)]/.test(text[end] as string)) end += 1;
  const token = text.slice(start, caret);
  const neg = token.startsWith('-') ? '-' : '';
  const body = token.slice(neg.length);
  if (body === '' || body.includes('"')) return null;
  const colon = body.indexOf(':');
  let items: Suggestion[] = [];
  if (colon < 0) {
    // a key is offered only at the end of a word: in the middle (`si|nce:2024-01-01`) it would eat the rest
    if (!/^[a-z_]+$/.test(body) || end !== caret) return null;
    items = KEYS.filter(
      (k) =>
        k.key.startsWith(body) &&
        k.key !== `${body}:` &&
        (counts || !COUNT_KEYS.includes(k.key)) &&
        (feeds || k.key !== 'feed:') &&
        (lists || k.key !== 'in:')
    ).map((k) => ({
      insert: `${neg}${k.key}`,
      label: k.key,
      hint: t().complete.keys[k.key],
      key: true
    }));
  } else {
    const written = body.slice(0, colon + 1);
    const def = KEYS.find((k) => k.key === (ALIASES[written] ?? written));
    if (!def) return null;
    const prefix = body.slice(colon + 1).toLowerCase();
    const values: [string, string][] = def.typed
      ? (typed.get(def.key) ?? []).map((v) => [v, t().complete.typed])
      : valuesOf(def, now);
    items = values
      .filter(([v]) => counts || def.key !== 'sort:' || (v !== 'top' && v !== 'hot'))
      .filter(([v]) => v.toLowerCase().startsWith(prefix) && v.toLowerCase() !== prefix)
      .map(([v, hint]) => ({ insert: `${neg}${written}${v}`, label: `${written}${v}`, hint }));
  }
  items = items.slice(0, MAX_ITEMS);
  return items.length ? { start, end, items } : null;
}

/** The text and caret after choosing a suggestion. A value gets a following space. */
export function accept(text: string, c: Completion, s: Suggestion): { text: string; caret: number } {
  const after = text.slice(c.end);
  const space = s.key || /^\s/.test(after) ? '' : ' ';
  const head = text.slice(0, c.start) + s.insert + space;
  return { text: head + after, caret: head.length };
}
