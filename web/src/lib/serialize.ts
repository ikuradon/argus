import type { Day, Expr, Me, Nip05, Predicate, Proximity, Term } from './types';

/** Mirrors `word_char` of crates/argus-query: no controls, whitespace, `"`, `(`, `)`. */
export function isWordChar(c: string): boolean {
  return !/[\p{Cc}\s"()]/u.test(c);
}

export function renderValue(value: string, quoted: boolean): string {
  if (!quoted && value.length > 0 && Array.from(value).every(isWordChar)) return value;
  return '"' + value.replace(/["\\]/g, (c) => '\\' + c) + '"';
}

export function dateText(date: Day): string {
  if (date.type !== 'iso') return date.value;
  const { year, month, day } = date.value;
  return `${String(year).padStart(4, '0')}-${String(month).padStart(2, '0')}-${String(day).padStart(2, '0')}`;
}

function reference(p: Extract<Predicate, { type: 'mention' | 'reply' | 'quoting' }>): string {
  const r = p.value;
  if (r.type === 'nip05') return `${r.value.name}@${r.value.domain}`;
  if (r.type === 'me') return 'me';
  if (r.type === 'pubkey') return p.type === 'mention' ? r.value : `p:${r.value}`;
  if (r.type === 'event') return p.type === 'mention' ? `e:${r.value}` : r.value;
  return `${r.type === 'address' ? 'a' : 'i'}:${r.value}`;
}

/** The value of `from:`, `following:` and `me:`. */
export function authorText(author: { type: 'pubkey'; value: string } | Nip05 | Me): string {
  if (author.type === 'me') return 'me';
  return author.type === 'pubkey' ? author.value : `${author.value.name}@${author.value.domain}`;
}

function rangeText({ min, max }: { min?: number; max?: number }): string {
  if (min === undefined) return `<=${max}`;
  if (max === undefined) return `>=${min}`;
  return min === max ? String(min) : `${min}..${max}`;
}

function geoText({ cell, radius }: { cell: string; radius?: number }): string {
  if (radius === undefined) return cell;
  return radius % 1000 === 0 ? `${cell}~${radius / 1000}km` : `${cell}~${radius}m`;
}

function proximityText(p: Proximity): string {
  const side = (terms: Term[]) => {
    const text = terms.map((t) => (t.type === 'word' ? t.value : renderValue(t.value, true))).join(' OR ');
    return terms.length > 1 ? `(${text})` : text;
  };
  const r = p.relation;
  const op =
    r.type === 'around'
      ? `AROUND ${r.value}`
      : r.type === 'not_near'
        ? `-AROUND ${r.value}`
        : r.value === null
          ? 'BEFORE'
          : `BEFORE ${r.value}`;
  return `${side(p.left)} ${op} ${side(p.right)}`;
}

export function predicateText(p: Predicate): string {
  switch (p.type) {
    case 'word':
      return p.value;
    case 'quote':
      return renderValue(p.value, true);
    case 'near':
      return `${renderValue(p.value.text, true)}~${p.value.slop}`;
    case 'prefix':
      return `${p.value}*`;
    case 'tag_prefix':
      return 't:' + renderValue(`${p.value}*`, false);
    case 'proximity':
      return proximityText(p.value);
    case 'from':
    case 'following':
    case 'me':
      return `${p.type}:` + renderValue(authorText(p.value), false);
    case 'feed':
    case 'in':
      return `${p.type}:` + renderValue(`a:${p.value}`, false);
    case 'mention':
      return 'to:' + renderValue(reference(p), false);
    case 'reply':
      return 'reply:' + renderValue(reference(p), false);
    case 'quoting':
      return 'quote:' + renderValue(reference(p), false);
    case 'len':
    case 'pow':
    case 'images':
      return `${p.type}:${rangeText(p.value)}`;
    case 'reactions':
      return `${p.value.count}:${p.value.at_least ? '>=' : '<'}${p.value.step}`;
    case 'geo':
      return `geo:${geoText(p.value)}`;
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
    case 'predicate':
      // `a BEFORE b` is several tokens: parenthesised under a negation (grammar 6)
      return e.predicate.type === 'proximity' ? 2 : 4;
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

/** Modifiers (grammar 4): keyed terms that set how the whole query is answered and are not operators. */
export function isModifier(p: Predicate): boolean {
  return (
    ['mode', 'sort', 'offset', 'live', 'nsfw', 'per_author', 'me'].includes(p.type) ||
    (p.type === 'include' && p.value === 'spam')
  );
}

const RAW_MODIFIER = /^-?(?:(?:mode|sort|offset|live|nsfw|per_author|me):|include:(?:spam|"spam")(?:$|[\s()]))/;

/** Characters of the values of `feed:`, `in:` and `me:`, which the limit of a query does not count. */
export function uncounted(e: Expr): number {
  switch (e.type) {
    case 'or':
    case 'and':
      return e.children.reduce((sum, c) => sum + uncounted(c), 0);
    case 'not':
      return uncounted(e.child);
    case 'raw':
      return Array.from(/^-?(?:feed|in|me):(\S+)$/i.exec(e.text)?.[1] ?? '').length;
    case 'predicate': {
      const { type } = e.predicate;
      return type === 'feed' || type === 'in' || type === 'me'
        ? Array.from(predicateText(e.predicate)).length - type.length - 1
        : 0;
    }
  }
}

/** Operators as counted by the grammar: keyed terms, OR, unary NOT, one pair of parentheses (not the modifiers). */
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
        return (
          n +
          (node.text.startsWith('-') ? 1 : 0) +
          (/^-?[a-z_]+:/.test(node.text) && !RAW_MODIFIER.test(node.text) ? 1 : 0)
        );
      case 'predicate': {
        const pr = node.predicate;
        if (pr.type === 'proximity') {
          // the relation, and each OR group's parentheses and ORs
          const side = (terms: Term[]) => (terms.length > 1 ? terms.length : 0);
          return n + 1 + side(pr.value.left) + side(pr.value.right);
        }
        return n + (['word', 'quote'].includes(pr.type) || isModifier(pr) ? 0 : 1);
      }
    }
  };
  return walk(e, 0);
}
