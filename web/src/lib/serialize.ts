import type { Expr, Predicate, RelativeDate } from './types';

/** Mirrors `word_char` of crates/argus-query: no controls, whitespace, `"`, `(`, `)`. */
export function isWordChar(c: string): boolean {
  return !/[\p{Cc}\s"()]/u.test(c);
}

export function renderValue(value: string, quoted: boolean): string {
  if (!quoted && value.length > 0 && Array.from(value).every(isWordChar)) return value;
  return '"' + value.replace(/["\\]/g, (c) => '\\' + c) + '"';
}

export function dateText(date: RelativeDate): string {
  switch (date.type) {
    case 'iso': {
      const { year, month, day } = date.value;
      return `${String(year).padStart(4, '0')}-${String(month).padStart(2, '0')}-${String(day).padStart(2, '0')}`;
    }
    case 'days_ago':
      return date.value === 0 ? '今日' : date.value === 1 ? '昨日' : `${date.value}日前`;
    case 'this_week':
      return '今週';
    case 'last_week':
      return '先週';
  }
}

function reference(p: Extract<Predicate, { type: 'mention' | 'reply' }>): string {
  const r = p.value;
  if (r.type === 'pubkey') return p.type === 'mention' ? r.value : `p:${r.value}`;
  if (r.type === 'event') return p.type === 'reply' ? r.value : `e:${r.value}`;
  return `${r.type === 'address' ? 'a' : 'i'}:${r.value}`;
}

export function predicateText(p: Predicate): string {
  switch (p.type) {
    case 'word':
      return p.value;
    case 'quote':
      return renderValue(p.value, true);
    case 'from':
      return (
        'from:' +
        renderValue(p.value.type === 'pubkey' ? p.value.value : `${p.value.value.name}@${p.value.value.domain}`, false)
      );
    case 'mention':
      return 'to:' + renderValue(reference(p), false);
    case 'reply':
      return 'reply:' + renderValue(reference(p), false);
    case 'kind':
      return `kind:${p.value}`;
    case 'tag':
      return 't:' + renderValue(p.value, false);
    case 'since':
    case 'until':
      return `${p.type}:${dateText(p.value)}`;
    case 'has':
      return `has:${p.value}`;
    case 'live':
      return `live:${p.value}`;
    default:
      return `${p.type}:` + renderValue(String(p.value), false);
  }
}

function precedence(e: Expr): number {
  switch (e.type) {
    case 'or':
      return 1;
    case 'and':
      return 2;
    case 'not':
      return 3;
    case 'raw':
      return /\sOR\s/.test(e.text) ? 1 : 4;
    default:
      return 4;
  }
}

function render(e: Expr, parent: number): string {
  const p = precedence(e);
  let out: string;
  switch (e.type) {
    case 'or':
    case 'and':
      out = e.children.map((c) => render(c, p)).join(p === 1 ? ' OR ' : ' ');
      break;
    case 'not':
      out = '-' + render(e.child, p + 1);
      break;
    case 'raw':
      out = e.text;
      break;
    case 'predicate':
      out = predicateText(e.predicate);
      break;
  }
  return p < parent ? `(${out})` : out;
}

/** Canonical text of an AST (docs/query-grammar.md "上限と正規形"). */
export function serialize(e: Expr): string {
  return render(e, 0);
}

/** Operators as counted by the grammar: keyed terms, OR, unary NOT, one pair of parentheses, live. */
export function countOperators(e: Expr): number {
  const walk = (node: Expr, parent: number): number => {
    const p = precedence(node);
    let n = p < parent ? 1 : 0;
    switch (node.type) {
      case 'or':
      case 'and':
        n += node.children.reduce((sum, c) => sum + walk(c, p), 0);
        if (node.type === 'or') n += Math.max(0, node.children.length - 1);
        return n;
      case 'not':
        return n + 1 + walk(node.child, p + 1);
      case 'raw':
        return n + (node.text.startsWith('-') ? 1 : 0) + (/^-?[a-z]+:/.test(node.text) ? 1 : 0);
      case 'predicate':
        return n + (node.predicate.type === 'word' || node.predicate.type === 'quote' ? 0 : 1);
    }
  };
  return walk(e, 0);
}
