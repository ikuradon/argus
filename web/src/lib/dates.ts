// Grammar 3 takes `since:`/`until:` as a JST day (YYYY-MM-DD) only. The relative words of
// grammar 2 (今日・昨日・N日前・今週・先週) stay usable in the box, the form presets, saved searches
// and shared links: the client turns them into days right before a query is parsed or run.

import { t } from './i18n/index.svelte';

const JST_MS = 9 * 3_600_000;
const DAY_MS = 86_400_000;

/** The relative words of grammar 2: input the box understands, the same in every display language. */
export const DATE_WORDS = {
  today: '今日',
  yesterday: '昨日',
  thisWeek: '今週',
  lastWeek: '先週',
  days7: '7日前',
  days30: '30日前'
} as const;
export type DateWord = keyof typeof DATE_WORDS;

/**
 * What a date button or suggestion writes for a word: the word itself where the reader's language
 * uses it (`dateWords` in the dictionary), else the JST day it means now.
 */
export function dateValue(word: DateWord, field: 'since' | 'until', nowMs: number = Date.now()): string {
  const written = DATE_WORDS[word];
  return t().dateWords ? written : (relativeDay(written, field, nowMs) ?? written);
}

/** `YYYY-MM-DD` of a JST calendar day, given as ms at that day's JST midnight (shifted to UTC). */
function iso(shifted: number): string {
  const d = new Date(shifted);
  const y = String(d.getUTCFullYear()).padStart(4, '0');
  const m = String(d.getUTCMonth() + 1).padStart(2, '0');
  const day = String(d.getUTCDate()).padStart(2, '0');
  return `${y}-${m}-${day}`;
}

/**
 * The day a relative word names for `field`: the first day of its period for `since`, the last
 * for `until` (weeks run Monday to Sunday, JST). `undefined` when `word` is not a relative word.
 */
export function relativeDay(word: string, field: 'since' | 'until', nowMs: number = Date.now()): string | undefined {
  const today = Math.floor((nowMs + JST_MS) / DAY_MS) * DAY_MS;
  const monday = today - ((new Date(today).getUTCDay() + 6) % 7) * DAY_MS;
  const week = (start: number) => iso(field === 'since' ? start : start + 6 * DAY_MS);
  switch (word) {
    case '今日':
      return iso(today);
    case '昨日':
      return iso(today - DAY_MS);
    case '今週':
      return week(monday);
    case '先週':
      return week(monday - 7 * DAY_MS);
  }
  const days = /^(\d{1,4})日前$/.exec(word);
  if (!days) return undefined;
  const n = Number(days[1]);
  return n <= 3650 ? iso(today - n * DAY_MS) : undefined;
}

// the keys and their synonyms (add-ons C) in any case, with an ASCII or a full-width colon
const KEY = /^(since|until|after|before)[:：]/i;

/** A field key may start here: at the start, after whitespace or `(`, or after a `-` that may. */
function boundary(text: string, at: number): boolean {
  if (at === 0) return true;
  const before = text[at - 1] as string;
  if (/[\s({]/u.test(before)) return true;
  return before === '-' && boundary(text, at - 1);
}

/** End (exclusive) of a quoted value starting at `at` (the opening `"`), or -1 when unclosed. */
function quoteEnd(text: string, at: number): number {
  for (let i = at + 1; i < text.length; i++) {
    if (text[i] === '\\') i += 1;
    else if (text[i] === '"') return i + 1;
  }
  return -1;
}

/**
 * Rewrites `since:`/`until:` values (also `after:`/`before:`, any case, a full-width colon) that are
 * grammar-2 relative words into JST days, written with the canonical key. Everything
 * else, including words inside quotes, is left as written.
 */
export function resolveDates(text: string, nowMs: number = Date.now()): string {
  return resolveDatesMapped(text, nowMs).text;
}

/** One rewritten `since:`/`until:` term: its UTF-16 range in the input and in the output. */
interface Edit {
  inStart: number;
  inEnd: number;
  outStart: number;
  outEnd: number;
}

/**
 * `resolveDates` with a way back: `back(i, end)` maps a UTF-16 offset of the resolved text to the
 * typed text (an offset inside a rewritten term maps to its start, or its end for `end`). Error
 * positions the server gives for the resolved text then point at what the reader typed.
 */
export function resolveDatesMapped(
  text: string,
  nowMs: number = Date.now()
): { text: string; back: (i: number, end?: boolean) => number } {
  const edits: Edit[] = [];
  let out = '';
  let i = 0;
  while (i < text.length) {
    const c = text[i] as string;
    if (c === '"') {
      const end = quoteEnd(text, i);
      const stop = end < 0 ? text.length : end;
      out += text.slice(i, stop);
      i = stop;
      continue;
    }
    const key = boundary(text, i) ? KEY.exec(text.slice(i, i + 7)) : null;
    if (!key) {
      out += c;
      i += 1;
      continue;
    }
    const typed = (key[1] as string).toLowerCase();
    const field = typed === 'after' ? 'since' : typed === 'before' ? 'until' : (typed as 'since' | 'until');
    const start = i + key[0].length;
    let end: number;
    let value: string;
    if (text[start] === '"') {
      end = quoteEnd(text, start);
      value = end < 0 ? '' : text.slice(start + 1, end - 1);
    } else {
      end = start;
      while (end < text.length && !/[\s()"\p{Cc}]/u.test(text[end] as string)) end += 1;
      value = text.slice(start, end);
    }
    const day = end < 0 ? undefined : relativeDay(value, field, nowMs);
    if (day === undefined) {
      out += text.slice(i, start);
      i = start;
      continue;
    }
    const outStart = out.length;
    out += `${field}:${day}`;
    edits.push({ inStart: i, inEnd: end, outStart, outEnd: out.length });
    i = end;
  }
  const back = (at: number, isEnd = false): number => {
    let shift = 0;
    for (const e of edits) {
      // an exclusive end at the start of a rewritten term ends before it (`(since:今日`: the `(`)
      if (at < e.outStart || (isEnd && at === e.outStart)) break;
      if (at < e.outEnd || (isEnd && at === e.outEnd)) return isEnd ? e.inEnd : e.inStart;
      shift = e.inEnd - e.outEnd;
    }
    return at + shift;
  };
  return { text: out, back };
}
