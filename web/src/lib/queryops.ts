import { countOperators, renderValue, serialize } from './serialize';
import type { Expr, Predicate } from './types';

export type Path = number[];

export const LIMITS = { chars: 256, bytes: 1024, operators: 5 } as const;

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
 * The expression for HTTP search: every live leaf removed (HTTP answers 422 for live:true and
 * live:false). A quoted "live:true" is a quote predicate and stays. Returns null when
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
  if (chars > LIMITS.chars) reason = 'chars';
  else if (bytes > LIMITS.bytes) reason = 'bytes';
  else if (operators > LIMITS.operators) reason = 'operators';
  return { ok: !reason, chars, bytes, operators, reason };
}

const isOffset = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'offset';

/** The expression asks for one page of a ranked list (`offset:`). */
export function hasOffset(ast: Expr | null): boolean {
  return !!ast && findModifier(ast, isOffset) !== undefined;
}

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

/**
 * Whether `<expression> live:true` (the REQ of a newest-order search that stays open) is within the
 * grammar limits: `live:` is one more operator and a few more characters.
 */
export function liveFits(ast: Expr | null): boolean {
  if (!ast) return false;
  // `offset:` asks for one page of the first results: such a REQ cannot stay open
  if (hasOffset(ast)) return false;
  const text = `${serialize(ast)} live:true`;
  return (
    Array.from(text).length <= LIMITS.chars &&
    new TextEncoder().encode(text).length <= LIMITS.bytes &&
    countOperators(ast) + 1 <= LIMITS.operators
  );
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
  const risky = bare !== word || word === 'OR' || word.startsWith('-') || /^[a-z]+:/.test(word);
  return risky ? { fragment: renderValue(word, true), quoted: true } : { fragment: word, quoted: false };
}

export function utf8ToUtf16(text: string, byteOffset: number): number {
  const enc = new TextEncoder();
  let bytes = 0;
  let units = 0;
  for (const ch of text) {
    if (bytes >= byteOffset) break;
    bytes += enc.encode(ch).length;
    units += ch.length;
  }
  return units;
}

export interface Chip {
  path: Path;
  kind: string;
  label: string;
  text: string;
  negated: boolean;
  ignored: boolean;
  /** Branches of an OR group, each removable on its own. */
  branches?: Chip[];
  /** Nodes the chips cannot represent are shown as one read-only "expression" chip. */
  opaque?: boolean;
}

const LABELS: Record<string, string> = {
  word: '語',
  quote: 'フレーズ',
  from: '投稿者',
  mention: '宛先',
  reply: '返信先',
  kind: 'kind',
  tag: 'タグ',
  since: '開始',
  until: '終了',
  has: '含む',
  site: 'サイト',
  mode: 'mode',
  live: 'リアルタイム',
  include: '無視',
  language: '無視',
  nsfw: '無視',
  sentiment: '無視',
  domain: '無視'
};
const IGNORED = new Set(['include', 'language', 'nsfw', 'sentiment', 'domain']);

export function chipsOf(ast: Expr | null): Chip[] {
  if (!ast) return [];
  const make = (node: Expr, path: Path, negated: boolean): Chip => {
    if (node.type === 'predicate') {
      const t = node.predicate.type;
      return { path, kind: t, label: LABELS[t] ?? t, text: serialize(node), negated, ignored: IGNORED.has(t) };
    }
    if (node.type === 'or') {
      return {
        path,
        kind: 'or',
        label: 'いずれか',
        text: serialize(node),
        negated,
        ignored: false,
        branches: node.children.map((c, j) => make(c, [...path, j], false))
      };
    }
    if (node.type === 'not') {
      const inner = make(node.child, [...path, 0], true);
      return { ...inner, path, negated: true, label: `除外: ${inner.label}`, text: serialize(node) };
    }
    return { path, kind: 'expr', label: '式', text: serialize(node), negated, ignored: false, opaque: true };
  };
  return topChildren(ast).map((c, i) => make(c, topChildren(ast).length === 1 && ast.type !== 'and' ? [] : [i], false));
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

const isSort = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'sort';

/** The order a top-level `sort:` asks for; newest when there is none. */
export function sortOf(ast: Expr | null): 'newest' | 'relevance' {
  const s = ast ? findModifier(ast, isSort) : undefined;
  return s?.type === 'predicate' && s.predicate.type === 'sort' ? s.predicate.value : 'newest';
}

/** Sets the order: top-level `sort:` leaves are removed, and `sort:relevance` is appended when asked for (newest is the default). */
export function withSort(ast: Expr | null, value: 'newest' | 'relevance'): Expr | null {
  const base = ast ? stripModifier(ast, isSort) : null;
  const rest = base ? topChildren(base) : [];
  if (value === 'relevance') rest.push(pred({ type: 'sort', value }));
  return fromChildren(rest);
}
