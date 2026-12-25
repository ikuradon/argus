// Help for a search that found nothing: operators that were read as plain words (a typo, capitals,
// a full-width colon), a lower-case "or", conditions that can be dropped one at a time, the other
// order. Pure: everything comes from the parsed expression and the text in the box.

import { t } from './i18n/index.svelte';
import { chipsOf, replaceAt, sortOf, withSort } from './queryops';
import { serialize } from './serialize';
import type { Expr, Synonyms, UnknownOperator } from './types';

export const OPERATOR_KEYS = [
  'from',
  'following',
  'to',
  'mention',
  'reply',
  'thread',
  'is',
  'kind',
  'since',
  'until',
  'has',
  'site',
  'language',
  'lang',
  'sort',
  'mode',
  'include',
  'nsfw',
  'offset',
  'similar',
  'title',
  'quote',
  'len',
  'images',
  'url',
  'client',
  'geo',
  'label',
  'emoji',
  'via',
  'pow',
  'per_author',
  'likes',
  'reposts',
  'zaps',
  'replies',
  'feed',
  'in',
  'me'
];

export interface Spelling {
  written: string;
  fixed: string;
  /** The whole expression with this word fixed. */
  text: string;
}
export interface ZeroHelp {
  spelling: Spelling[];
  /** Words that look like operators of unknown keys and have no fix to offer. */
  unknown: string[];
  /** A lower-case `or` was read as a word. */
  lowerOr: boolean;
  /** The expression without one condition each. */
  drops: { label: string; text: string }[];
  /** The expression in the other order. */
  sort: { value: 'newest' | 'relevance'; text: string } | null;
}

/** Edit distance where swapping two neighbours counts as one edit (`form` → `from`). */
function distance(a: string, b: string): number {
  const d: number[][] = Array.from({ length: a.length + 1 }, (_, i) =>
    Array.from({ length: b.length + 1 }, (_, j) => (i === 0 ? j : j === 0 ? i : 0))
  );
  for (let i = 1; i <= a.length; i += 1)
    for (let j = 1; j <= b.length; j += 1) {
      const row = d[i] as number[];
      const up = d[i - 1] as number[];
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      row[j] = Math.min((up[j] as number) + 1, (row[j - 1] as number) + 1, (up[j - 1] as number) + cost);
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1])
        row[j] = Math.min(row[j] as number, ((d[i - 2] as number[])[j - 2] as number) + 1);
    }
  return (d[a.length] as number[])[b.length] as number;
}

/**
 * What the page says about a word that looks like an operator of an unknown key (add-ons C):
 * `autor: isn't an operator. Did you mean from:?`.
 */
export function unknownNote(u: UnknownOperator): string {
  return t().results.unknownOperator(u.key, u.planned === true, u.suggestion);
}

/** The input with the key of `u` replaced by its suggestion (spans are UTF-16 in that input). */
export function withSuggestion(input: string, u: UnknownOperator): string {
  return input.slice(0, u.span.start) + u.suggestion + ':' + input.slice(u.span.end);
}

/** The input with the word of `s` quoted, which finds that word alone. */
export function asWritten(input: string, s: Synonyms): string {
  return `${input.slice(0, s.span.start)}"${input.slice(s.span.start, s.span.end)}"${input.slice(s.span.end)}`;
}

/** The operator a word was probably meant to be (`From:x`, `from：x`, `form:x`), or null. */
export function misspelled(word: string): string | null {
  const m = /^([A-Za-z_]{2,12})[:：](.+)$/u.exec(word);
  if (!m) return null;
  const typed = (m[1] as string).toLowerCase();
  const rest = m[2] as string;
  if (OPERATOR_KEYS.includes(typed)) return `${typed}:${rest}`;
  let best: string | null = null;
  let bestD = 99;
  for (const k of OPERATOR_KEYS) {
    const d = distance(typed, k);
    const allowed = k.length >= 6 ? 2 : k.length >= 4 ? 1 : 0;
    if (d <= allowed && d < bestD) {
      best = k;
      bestD = d;
    }
  }
  return best ? `${best}:${rest}` : null;
}

/** A JST day, a time before now (`-7d`) or an instant with an offset (grammar 5). */
const DATE_VALUE = /^(?:\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}(?::\d{2})?(?:Z|[+-]\d{2}:\d{2}))?|-[1-9]\d{0,4}[mhdw])$/u;

const RANGE = /^(?:(?:>=|<=|>|<)?\d{1,9}|\d{1,9}\.\.\d{1,9})$/u;

/** The counts the server knows (argus-query `REACTION_STEPS`). */
const STEP = /^(?:>=|<)(?:[1235]0{0,3}|[12]0000)$/u;

const VALUES: Record<string, RegExp> = {
  kind: /^\d{1,5}$/u,
  has: /^(image|video|url|images|photos?|pictures?|videos|movies?|links?|audio|cw|emoji|hashtags?)$/u,
  sort: /^(newest|relevance|new|latest|recent|relevant|score|top|hot)$/u,
  mode: /^(keyword|hybrid|semantic)$/u,
  nsfw: /^(true|false)$/u,
  offset: /^\d{1,4}$/u,
  is: /^(repl(y|ies)|bots?|quotes?|bridged)$/u,
  thread: /^(?:[0-9a-f]{64}|e:[0-9a-f]{64}|note1[02-9ac-hj-np-z]{58}|nevent1[02-9ac-hj-np-z]+)$/u,
  len: RANGE,
  pow: RANGE,
  images: RANGE,
  geo: /^[0-9b-hjkmnp-z]{1,12}(?:~\d+(?:\.\d{1,3})?k?m)?$/iu,
  likes: STEP,
  reposts: STEP,
  zaps: STEP,
  replies: STEP,
  per_author: /^(?:[1-9]|10)$/u,
  feed: /^(?:naddr1[02-9ac-hj-np-z]+|a:31890:[0-9a-f]{64}:\S*)$/u,
  in: /^(?:naddr1[02-9ac-hj-np-z]+|a:(?:30000|39089):[0-9a-f]{64}:\S*)$/u,
  since: DATE_VALUE,
  until: DATE_VALUE
};

function plausibleValue(fixed: string): boolean {
  const at = fixed.indexOf(':');
  const re = VALUES[fixed.slice(0, at)];
  return !re || re.test(fixed.slice(at + 1));
}

/** Where `w` stands as a whole bare token (not inside a quoted phrase or a longer word), or -1. */
function tokenAt(input: string, w: string): number {
  let quoted = false;
  let start = -1;
  for (let i = 0; i <= input.length; i += 1) {
    const c = input[i];
    if (c === '"' && input[i - 1] !== '\\') quoted = !quoted;
    const boundary = c === undefined || /[\s()]/u.test(c) || c === '"';
    if (boundary) {
      if (start >= 0 && !quoted) {
        const token = input.slice(start, i);
        if (token === w) return start;
        if (token === `-${w}`) return start + 1;
      }
      start = -1;
    } else if (start < 0 && !quoted) start = i;
  }
  return -1;
}

function words(e: Expr, out: string[]): string[] {
  if (e.type === 'and' || e.type === 'or') e.children.forEach((c) => words(c, out));
  else if (e.type === 'not') words(e.child, out);
  else if (e.type === 'predicate' && e.predicate.type === 'word') out.push(e.predicate.value);
  return out;
}

/** Predicates the server does not match (modifiers and ignored keys): they never make an expression positive. */
function ignored(p: Extract<Expr, { type: 'predicate' }>['predicate']): boolean {
  switch (p.type) {
    case 'mode':
    case 'sort':
    case 'offset':
    case 'per_author':
    case 'live':
    case 'nsfw':
    case 'sentiment':
    case 'domain':
    case 'include':
    case 'me':
      return true;
    default:
      return false;
  }
}

/**
 * Whether the server accepts the expression as searchable: some matched condition that is not
 * negated must remain (argus-query `positive`; `-犬` alone is refused as `positive_required`).
 */
export function positive(e: Expr, polarity = true): boolean | null {
  if (e.type === 'predicate') return ignored(e.predicate) ? null : polarity;
  if (e.type === 'not') return positive(e.child, !polarity);
  if (e.type === 'and' || e.type === 'or') {
    const conjunction = (e.type === 'and') === polarity;
    let out: boolean | null = null;
    for (const c of e.children) {
      const v = positive(c, polarity);
      if (v === null) continue;
      out = out === null ? v : conjunction ? out || v : out && v;
    }
    return out;
  }
  // a raw fragment of text: the server reads it as words
  return polarity;
}

const KEYED_SKIP = new Set(['word', 'quote', 'or', 'not', 'expr', 'sort', 'live', 'offset', 'me']);

export function zeroHelp(ast: Expr | null, input: string, unknown: UnknownOperator[] = []): ZeroHelp {
  const help: ZeroHelp = { spelling: [], unknown: [], lowerOr: false, drops: [], sort: null };
  if (!ast) return help;
  for (const w of words(ast, [])) {
    if (w === 'or') help.lowerOr = true;
    // the server's suggestion (synonyms too: `autor:` → `from:`), else the page's own guess
    const u = unknown.find((x) => w.startsWith(`${x.key}:`));
    const fixed = u?.suggestion ? `${u.suggestion}:${w.slice(u.key.length + 1)}` : misspelled(w);
    // only offer a fix the server reads as that key (a known value, not `kind:abc`)
    if (!fixed || !plausibleValue(fixed) || help.spelling.some((s) => s.written === w)) continue;
    const at = tokenAt(input, w);
    if (at < 0) continue;
    help.spelling.push({ written: w, fixed, text: input.slice(0, at) + fixed + input.slice(at + w.length) });
  }
  // the rest: no fix to offer
  for (const u of unknown) if (!u.suggestion) help.unknown.push(unknownNote(u));
  for (const chip of chipsOf(ast)) {
    if (KEYED_SKIP.has(chip.kind) || chip.opaque || help.drops.length >= 4) continue;
    const next = replaceAt(ast, chip.path, null);
    // a condition that is the whole expression cannot be dropped: nothing would be left to search
    // and what is left must still have a condition that is not negated (`has:image -犬` → `-犬` is refused)
    if (next && positive(next) === true) help.drops.push({ label: chip.text, text: serialize(next) });
  }
  const other = sortOf(ast) === 'newest' ? 'relevance' : 'newest';
  const sorted = withSort(ast, other);
  if (sorted) help.sort = { value: other, text: serialize(sorted) };
  return help;
}
