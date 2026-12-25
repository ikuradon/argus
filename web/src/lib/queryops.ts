import { t } from './i18n/index.svelte';
import { countOperators, renderValue, serialize, uncounted } from './serialize';
import type { Expr, Order, Predicate } from './types';

export type Path = number[];

/** `chars`: without the values of `feed:`, `in:` and `me:`; `total`: with them. */
export const LIMITS = { chars: 256, total: 1024, bytes: 1024, operators: 8 } as const;

const pred = (predicate: Predicate): Expr => ({ type: 'predicate', predicate });
const isLive = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'live';

/**
 * A modifier (`live:`, `sort:`, `mode:`) applies to the whole query wherever it is written, also as
 * an AND term inside an OR branch (`a OR b live:true`, docs/query-grammar.md "修飾子の位置"). The
 * first one outside a negation, or undefined.
 */
function findModifier(e: Expr, is: (x: Expr) => boolean): Expr | undefined {
  if (is(e)) return e;
  if (e.type === 'and' || e.type === 'or') {
    for (const c of e.children) {
      const found = findModifier(c, is);
      if (found) return found;
    }
  }
  return undefined;
}

/** Removes every leaf `is` matches outside a negation; a group left with one child collapses. */
function stripModifier(e: Expr, is: (x: Expr) => boolean): Expr | null {
  if (is(e)) return null;
  if (e.type === 'and' || e.type === 'or') {
    const kids = e.children.map((c) => stripModifier(c, is)).filter((c): c is Expr => c !== null);
    if (kids.length === 0) return null;
    return kids.length === 1 ? (kids[0] as Expr) : { ...e, children: kids };
  }
  return e;
}

/** Children of the top-level AND (a lone expression counts as one child). */
export function topChildren(e: Expr): Expr[] {
  return e.type === 'and' ? e.children : [e];
}

export function fromChildren(children: Expr[]): Expr | null {
  if (children.length === 0) return null;
  return children.length === 1 ? (children[0] as Expr) : { type: 'and', children };
}

/**
 * Sets live on an AST. Existing live leaves (true or false, at the top level) are removed
 * first; the new one is appended to the top-level AND. A root OR is kept inside parentheses
 * by the serializer: `(a OR b) live:true`. Plain text appending is never used.
 */
export function withLive(ast: Expr | null, on: boolean): Expr | null {
  const base = ast ? stripModifier(ast, isLive) : null;
  const rest = base ? topChildren(base) : [];
  if (on) rest.push(pred({ type: 'live', value: true }));
  return fromChildren(rest);
}

export function hasLive(ast: Expr | null): boolean {
  const live = ast ? findModifier(ast, isLive) : undefined;
  return live?.type === 'predicate' && live.predicate.type === 'live' && live.predicate.value;
}

/**
 * The expression for HTTP search: every live leaf removed (`live:` is abolished, and HTTP answers
 * 422 for live:true and live:false). A quoted "live:true" is a quote predicate and stays. Returns null when
 * nothing searchable is left.
 */
export function forHttp(ast: Expr | null): string | null {
  if (!ast) return null;
  const strip = (e: Expr): Expr | null => {
    if (isLive(e)) return null;
    if (e.type === 'and' || e.type === 'or') {
      const kids = e.children.map(strip).filter((c): c is Expr => c !== null);
      if (kids.length === 0) return null;
      return kids.length === 1 ? (kids[0] as Expr) : { ...e, children: kids };
    }
    if (e.type === 'not') {
      const kid = strip(e.child);
      return kid ? { type: 'not', child: kid } : null;
    }
    return e;
  };
  const out = strip(ast);
  return out ? serialize(out) : null;
}

export interface LimitReport {
  ok: boolean;
  chars: number;
  bytes: number;
  operators: number;
  reason?: 'chars' | 'bytes' | 'operators';
}

/** Pre-check of the grammar limits for a generated expression. parse API is authoritative. */
export function checkLimits(ast: Expr | null): LimitReport {
  const text = ast ? serialize(ast) : '';
  const chars = Array.from(text).length;
  const bytes = new TextEncoder().encode(text).length;
  const operators = ast ? countOperators(ast) : 0;
  let reason: LimitReport['reason'];
  const free = ast ? uncounted(ast) : 0;
  if (chars - free > LIMITS.chars || chars > LIMITS.total) reason = 'chars';
  else if (bytes - free > LIMITS.bytes) reason = 'bytes';
  else if (operators > LIMITS.operators) reason = 'operators';
  return { ok: !reason, chars, bytes, operators, reason };
}

const isOffset = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'offset';

/** The `offset:` written in the expression (0 when none). */
export function offsetOf(ast: Expr | null): number {
  const found = ast ? findModifier(ast, isOffset) : undefined;
  return found?.type === 'predicate' && found.predicate.type === 'offset' ? found.predicate.value : 0;
}

/**
 * The REQ `search` of one relevance page (v3 §5): the expression without its `offset:`, then
 * ` offset:N` when N > 0. A modifier may end the last OR branch (`a OR b offset:20` pages the whole
 * query), so no parentheses (an operator) are added. Null when that text is over the length limits
 * (`offset:` is not an operator).
 */
export function pageSearch(ast: Expr | null, offset: number): string | null {
  const base = ast ? stripModifier(ast, isOffset) : null;
  if (!base) return null;
  const text = offset > 0 ? `${serialize(base)} offset:${offset}` : serialize(base);
  return Array.from(text).length <= LIMITS.chars && new TextEncoder().encode(text).length <= LIMITS.bytes ? text : null;
}

export function getAt(root: Expr, path: Path): Expr | undefined {
  let node: Expr | undefined = root;
  for (const i of path) {
    if (!node) return undefined;
    if (node.type === 'and' || node.type === 'or') node = node.children[i];
    else if (node.type === 'not' && i === 0) node = node.child;
    else return undefined;
  }
  return node;
}

function collapse(e: Expr): Expr {
  if ((e.type === 'and' || e.type === 'or') && e.children.length === 1) return collapse(e.children[0] as Expr);
  return e;
}

/** Replaces (or, with null, removes) only the node at `path`; every other node keeps its place. */
export function replaceAt(root: Expr, path: Path, next: Expr | null): Expr | null {
  if (path.length === 0) return next;
  const [i, ...rest] = path as [number, ...number[]];
  if (root.type === 'and' || root.type === 'or') {
    const child = root.children[i];
    if (!child) return root;
    const replaced = replaceAt(child, rest, next);
    const children = root.children.slice();
    if (replaced) children[i] = replaced;
    else children.splice(i, 1);
    if (children.length === 0) return null;
    return collapse({ ...root, children });
  }
  if (root.type === 'not' && i === 0) {
    const replaced = replaceAt(root.child, rest, next);
    return replaced ? { type: 'not', child: replaced } : null;
  }
  return root;
}

export function rawFragment(text: string): Expr {
  return { type: 'raw', text };
}

/** A value fragment such as `from:` + value, quoted when the lexer would split it. */
export function keyed(key: string, value: string): string {
  return `${key}:${renderValue(value.trim(), false)}`;
}

/** A free word as typed in the form: quoted (changing its meaning to a raw phrase) when it cannot be written bare. */
export function wordFragment(text: string): { fragment: string; quoted: boolean } {
  const word = text.trim();
  const bare = renderValue(word, false);
  const risky = bare !== word || word === 'OR' || word.startsWith('-') || /^[a-z_]+:/.test(word);
  return risky ? { fragment: renderValue(word, true), quoted: true } : { fragment: word, quoted: false };
}

export interface Chip {
  path: Path;
  kind: string;
  label: string;
  text: string;
  negated: boolean;
  ignored: boolean;
  /** The list of `in:` (`30000:<hex>:<d>`), which is shown by its name. */
  list?: string;
  /** Branches of an OR group, each removable on its own. */
  branches?: Chip[];
  /** Nodes the chips cannot represent are shown as one read-only "expression" chip. */
  opaque?: boolean;
}

const IGNORED = new Set(['sentiment', 'domain']);

/** The server warns about these (`include:` other than `spam`, `nsfw:false`); the modifiers are accepted. */
function ignoredPredicate(predicate: Predicate): boolean {
  if (predicate.type === 'include') return predicate.value !== 'spam';
  if (predicate.type === 'nsfw') return !predicate.value;
  return IGNORED.has(predicate.type);
}

export function chipsOf(ast: Expr | null): Chip[] {
  if (!ast) return [];
  const text = t().chips;
  const make = (node: Expr, path: Path, negated: boolean): Chip => {
    if (node.type === 'predicate') {
      const type = node.predicate.type;
      return {
        path,
        kind: type,
        label:
          type === 'is'
            ? ((text.is as Record<string, string>)[node.predicate.value] ?? type)
            : type === 'reactions'
              ? text.reactions[node.predicate.value.count]
              : ((text.labels as Record<string, string>)[type] ?? type),
        text: serialize(node),
        negated,
        ignored: ignoredPredicate(node.predicate),
        ...(node.predicate.type === 'in' ? { list: node.predicate.value } : {})
      };
    }
    if (node.type === 'or') {
      return {
        path,
        kind: 'or',
        label: text.either,
        text: serialize(node),
        negated,
        ignored: false,
        branches: node.children.map((c, j) => make(c, [...path, j], false))
      };
    }
    if (node.type === 'not') {
      const inner = make(node.child, [...path, 0], true);
      return { ...inner, path, negated: true, label: text.not(inner.label), text: serialize(node) };
    }
    return { path, kind: 'expr', label: text.expression, text: serialize(node), negated, ignored: false, opaque: true };
  };
  return topChildren(ast).map((c, i) => make(c, topChildren(ast).length === 1 && ast.type !== 'and' ? [] : [i], false));
}

/**
 * The expression limited to one time range (the count graph's "narrow to this bucket"): `offset:`
 * removed, `since:`/`until:` terms of the top-level AND replaced, the new pair ANDed to the whole
 * expression (a root OR is parenthesised by the serializer). Null when the result is over the
 * grammar's limits.
 */
export function withRange(ast: Expr | null, since: string, until: string): Expr | null {
  const base = ast ? stripModifier(ast, isOffset) : null;
  const dated = (e: Expr) => e.type === 'predicate' && (e.predicate.type === 'since' || e.predicate.type === 'until');
  const rest = base ? topChildren(base).filter((e) => !dated(e)) : [];
  const at = (type: 'since' | 'until', value: string): Expr => ({
    type: 'predicate',
    predicate: { type, value: { type: 'instant', value } }
  });
  const next = fromChildren([...rest, at('since', since), at('until', until)]) as Expr;
  return checkLimits(next).ok ? next : null;
}

/** Adds an AND term to the expression; a root OR is parenthesised by the serializer. */
export function addTerm(ast: Expr | null, text: string): Expr {
  const term = rawFragment(text);
  return fromChildren([...(ast ? topChildren(ast) : []), term]) as Expr;
}

/**
 * v1 treated `live:...` as a plain word. Turns each such token (outside double quotes) into an
 * explicit quote so it keeps meaning "the text live:true". Handles parentheses, negation and
 * quoted phrases; `Live:true` is a plain word in v2 already and is left alone.
 */
export function quoteV1Live(text: string): string {
  let out = '';
  let inQuote = false;
  let i = 0;
  while (i < text.length) {
    const ch = text.charAt(i);
    if (inQuote) {
      out += ch;
      if (ch === '\\' && i + 1 < text.length) {
        out += text.charAt(i + 1);
        i += 2;
        continue;
      }
      if (ch === '"') inQuote = false;
      i += 1;
      continue;
    }
    if (ch === '"') {
      inQuote = true;
      out += ch;
      i += 1;
      continue;
    }
    const boundary = i === 0 || /[\s(-]/.test(text.charAt(i - 1));
    const m = boundary ? /^live:[^\s()"]*/.exec(text.slice(i)) : null;
    if (m) {
      out += `"${m[0]}"`;
      i += m[0].length;
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

/**
 * The text without `me:` (grammar 9), which names the reader: what is shared must not. It stands
 * once, never negated and never alone as an OR branch, so dropping the word leaves a valid query.
 */
export function withoutMe(text: string): string {
  const parts = text.split(/((?:[^\s()"]|"(?:\\.|[^"\\])*"?)+)/u);
  const kept = parts.filter((p) => !/^me[:：]/iu.test(p));
  if (kept.length === parts.length) return text;
  return kept
    .join('')
    .replace(/\(\s*\)/gu, '')
    .replace(/\s+/gu, ' ')
    .trim();
}

function addressesOf(ast: Expr | null, type: 'feed' | 'in'): string[] {
  if (!ast) return [];
  if (ast.type === 'and' || ast.type === 'or') return [...new Set(ast.children.flatMap((c) => addressesOf(c, type)))];
  if (ast.type === 'not') return addressesOf(ast.child, type);
  return ast.type === 'predicate' && ast.predicate.type === type ? [ast.predicate.value as string] : [];
}
/** The addresses of the feeds an expression names (`31890:<hex>:<d>`). */
export const feedsOf = (ast: Expr | null): string[] => addressesOf(ast, 'feed');
/** The addresses of the lists of people an expression names (`30000:<hex>:<d>`). */
export const listsOf = (ast: Expr | null): string[] => addressesOf(ast, 'in');

const isSort = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'sort';

const isSimilar = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'similar';

/** The expression has `similar:` (grammar 6): a one-shot search in relevance order, never counted. */
export function hasSimilar(ast: Expr | null): boolean {
  return ast ? findModifier(ast, isSimilar) !== undefined : false;
}

const isPerAuthor = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'per_author';

/** The expression has `per_author:` (grammar 7): pages may come back short, and counts ignore it. */
export function hasPerAuthor(ast: Expr | null): boolean {
  return ast ? findModifier(ast, isPerAuthor) !== undefined : false;
}

/** The order a top-level `sort:` asks for; when there is none, relevance with `similar:`, else newest. */
export function sortOf(ast: Expr | null): Order {
  const s = ast ? findModifier(ast, isSort) : undefined;
  if (s?.type === 'predicate' && s.predicate.type === 'sort') return s.predicate.value;
  return hasSimilar(ast) ? 'relevance' : 'newest';
}

/** Sets the order: top-level `sort:` leaves are removed, and another than newest (the default) is appended. */
export function withSort(ast: Expr | null, value: Order): Expr | null {
  const base = ast ? stripModifier(ast, isSort) : null;
  const rest = base ? topChildren(base) : [];
  if (value !== 'newest') rest.push(pred({ type: 'sort', value }));
  return fromChildren(rest);
}
