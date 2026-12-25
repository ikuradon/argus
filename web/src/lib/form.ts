import { hexToNpub } from './bech32';
import { fromChildren, keyed, rawFragment, topChildren, wordFragment } from './queryops';
import { authorText, dateText, serialize } from './serialize';
import type { Expr, Predicate } from './types';

export type FieldName =
  | 'all'
  | 'anyOf'
  | 'phrases'
  | 'exclude'
  | 'from'
  | 'following'
  | 'to'
  | 'reply'
  | 'kinds'
  | 'tags'
  | 'since'
  | 'until'
  | 'has'
  | 'site'
  | 'url'
  | 'title'
  | 'quote'
  | 'len'
  | 'geo'
  | 'client'
  | 'language'
  | 'bots'
  | 'likes'
  | 'perAuthor'
  | 'sort';

export interface Item {
  text: string;
  /** Index in the top-level AND this item came from. Absent for items added in the form. */
  slot?: number;
  /** The original node; reused untouched when the text did not change. */
  node?: Expr;
  /** The text the item had when the form was opened. */
  original?: string;
}

export type FormModel = Record<FieldName, Item[]>;

export const SINGLE: FieldName[] = ['since', 'until', 'site', 'len', 'language', 'bots', 'likes', 'perAuthor', 'sort'];
/** Fields whose items are the branches of one OR group (several kinds AND-ed would match nothing). */
export const GROUPED: FieldName[] = ['anyOf', 'kinds'];
export const ORDER: FieldName[] = [
  'all',
  'anyOf',
  'phrases',
  'exclude',
  'from',
  'following',
  'to',
  'reply',
  'kinds',
  'tags',
  'since',
  'until',
  'has',
  'site',
  'url',
  'title',
  'quote',
  'len',
  'geo',
  'client',
  'language',
  'bots',
  'likes',
  'perAuthor',
  'sort'
];

export function emptyForm(): FormModel {
  return Object.fromEntries(ORDER.map((f) => [f, [] as Item[]])) as FormModel;
}

const word = (e: Expr): string | null =>
  e.type === 'predicate' && e.predicate.type === 'word' ? e.predicate.value : null;
/** `is:bot` (the field's `only`), the field's `exclude` under a negation. */
const isBot = (e: Expr): boolean => e.type === 'predicate' && e.predicate.type === 'is' && e.predicate.value === 'bot';
const kindOf = (e: Expr): string | null =>
  e.type === 'predicate' && e.predicate.type === 'kind' ? String(e.predicate.value) : null;

function refText(p: Extract<Predicate, { type: 'mention' | 'reply' | 'quoting' }>): string {
  const r = p.value;
  if (r.type === 'me') return 'me';
  if (r.type === 'nip05') return `${r.value.name}@${r.value.domain}`;
  return r.type === 'pubkey' || r.type === 'event' ? r.value : `${r.type === 'address' ? 'a' : 'i'}:${r.value}`;
}

/** Splits the top-level AND into form-owned atoms and untouched (opaque) nodes. */
export function toForm(ast: Expr | null): { form: FormModel; opaque: number } {
  const form = emptyForm();
  let opaque = 0;
  const taken = new Set<string>();
  const kids = ast ? topChildren(ast) : [];
  kids.forEach((node, slot) => {
    const put = (field: FieldName, text: string, single = SINGLE.includes(field)): boolean => {
      if (single && taken.has(field)) return false;
      taken.add(field);
      form[field].push({ text, original: text, slot, node });
      return true;
    };
    let owned = false;
    if (node.type === 'predicate') {
      const p = node.predicate;
      switch (p.type) {
        case 'word':
          owned = put('all', p.value);
          break;
        case 'quote':
          owned = put('phrases', p.value);
          break;
        case 'from':
          owned = put(
            'from',
            p.value.type === 'pubkey' ? (hexToNpub(p.value.value) ?? p.value.value) : authorText(p.value)
          );
          break;
        case 'following':
          owned = put(
            'following',
            p.value.type === 'pubkey' ? (hexToNpub(p.value.value) ?? p.value.value) : authorText(p.value)
          );
          break;
        case 'mention':
          owned = put('to', refText(p));
          break;
        case 'reply':
          owned = put('reply', refText(p));
          break;
        case 'kind':
          owned = put('kinds', String(p.value), true);
          break;
        case 'tag':
          owned = put('tags', p.value);
          break;
        case 'since':
          owned = put('since', dateText(p.value));
          break;
        case 'until':
          owned = put('until', dateText(p.value));
          break;
        case 'has':
          owned = put('has', p.value);
          break;
        case 'site':
          owned = put('site', p.value);
          break;
        case 'url':
        case 'title':
        case 'client':
          owned = put(p.type, p.value);
          break;
        case 'quoting':
          owned = put('quote', refText(p));
          break;
        case 'len':
        case 'geo':
          // the value as the expression writes it (`>=280`, `xn76u~5km`)
          owned = put(p.type, serialize(node).slice(p.type.length + 1));
          break;
        case 'reactions':
          if (p.value.count === 'likes') owned = put('likes', serialize(node).slice(6));
          break;
        case 'per_author':
          owned = put('perAuthor', String(p.value));
          break;
        case 'language':
          owned = put('language', p.value);
          break;
        case 'sort':
          owned = put('sort', p.value);
          break;
        case 'is':
          if (p.value === 'bot') owned = put('bots', 'only');
          break;
        default:
          break;
      }
    } else if (node.type === 'not') {
      const w = word(node.child);
      if (w !== null) {
        form.exclude.push({ text: w, original: w, slot, node });
        owned = true;
      } else if (isBot(node.child)) {
        owned = put('bots', 'exclude');
      }
    } else if (node.type === 'or') {
      for (const [field, read] of [
        ['anyOf', word],
        ['kinds', kindOf]
      ] as const) {
        if (owned || taken.has(field) || !node.children.every((c) => read(c) !== null)) continue;
        taken.add(field);
        for (const c of node.children) {
          const text = read(c) as string;
          form[field].push({ text, original: text, slot, node: c });
        }
        owned = true;
      }
    }
    if (!owned) opaque += 1;
  });
  return { form, opaque };
}

function fragmentFor(field: FieldName, text: string): Expr | null {
  const t = text.trim();
  if (!t) return null;
  const quote = (v: string): string => '"' + v.replace(/["\\]/g, (c) => '\\' + c) + '"';
  switch (field) {
    case 'all':
    case 'anyOf':
      return rawFragment(wordFragment(t).fragment);
    case 'phrases':
      return rawFragment(quote(t));
    case 'exclude':
      return rawFragment('-' + wordFragment(t).fragment);
    case 'from':
      return rawFragment(keyed('from', t));
    case 'following':
      return rawFragment(keyed('following', t));
    case 'to':
      return rawFragment(keyed('to', t));
    case 'reply':
      return rawFragment(keyed('reply', t));
    case 'kinds':
      return rawFragment(keyed('kind', t));
    case 'tags':
      // `#nostr` typed in the hashtag field means the tag `nostr`
      return t.replace(/^#+/, '') ? rawFragment(keyed('t', t.replace(/^#+/, ''))) : null;
    case 'since':
      return rawFragment(keyed('since', t));
    case 'until':
      return rawFragment(keyed('until', t));
    case 'has':
      return rawFragment(keyed('has', t));
    case 'site':
    case 'url':
    case 'title':
    case 'quote':
    case 'client':
      return rawFragment(keyed(field, t));
    case 'len':
    case 'geo':
      // `100 .. 500`, `xn76u ~ 5km`: no spaces inside the value
      return rawFragment(keyed(field, t.replace(/\s+/g, '')));
    case 'likes':
      return rawFragment(keyed('likes', t));
    case 'perAuthor':
      return rawFragment(keyed('per_author', t));
    case 'language':
      return rawFragment(keyed('language', t));
    case 'sort':
      return rawFragment(keyed('sort', t));
    case 'bots':
      return t === 'only' ? rawFragment('is:bot') : t === 'exclude' ? rawFragment('-is:bot') : null;
  }
}

function pick(field: FieldName, item: Item): Expr | null {
  if (item.node && item.slot !== undefined && item.original === item.text) return item.node;
  return fragmentFor(field, item.text);
}

/**
 * Applies the form to the ORIGINAL AST. Non-owned nodes keep their position, AND/OR and
 * negation untouched; owned atoms are replaced in place, removed, or added after the last
 * owned slot. Unchanged items reuse their original node, so applying an untouched form never
 * changes the canonical text.
 */
export function applyForm(ast: Expr | null, form: FormModel): Expr | null {
  const kids = ast ? topChildren(ast) : [];
  const before = toForm(ast).form;
  const owned = new Set<number>();
  for (const f of ORDER) for (const i of before[f]) if (i.slot !== undefined) owned.add(i.slot);
  const bySlot = new Map<number, { field: FieldName; item: Item }[]>();
  const added: { field: FieldName; item: Item }[] = [];
  for (const field of ORDER) {
    for (const item of form[field]) {
      if (item.slot === undefined) added.push({ field, item });
      else bySlot.set(item.slot, [...(bySlot.get(item.slot) ?? []), { field, item }]);
    }
  }
  const out: Expr[] = [];
  let lastOwned = -1;
  // New items of a grouped field join its existing OR group when there is one.
  const groupAdded = new Map<FieldName, Expr[]>(GROUPED.map((f) => [f, []]));
  const groupSlot = new Map<number, FieldName>();
  for (const f of GROUPED) {
    const slot = before[f][0]?.slot;
    if (slot !== undefined) groupSlot.set(slot, f);
  }
  const joined = (branches: Expr[]): Expr | null =>
    branches.length === 0 ? null : branches.length === 1 ? (branches[0] as Expr) : { type: 'or', children: branches };
  // additions in field order; a new group (no existing slot) takes the place of its field
  const extraBy = new Map<FieldName, Expr[]>(ORDER.map((f) => [f, []]));
  for (const { field, item } of added) {
    const f = fragmentFor(field, item.text);
    if (!f) continue;
    (groupAdded.get(field) ?? extraBy.get(field))?.push(f);
  }
  kids.forEach((node, slot) => {
    if (!owned.has(slot)) {
      out.push(node);
      return;
    }
    const entries = bySlot.get(slot);
    const start = out.length;
    const group = groupSlot.get(slot);
    if (group) {
      const next = joined([
        ...(entries ?? []).map((e) => pick(group, e.item)).filter((e): e is Expr => e !== null),
        ...(groupAdded.get(group) ?? [])
      ]);
      if (next) out.push(next);
    } else if (entries) {
      const e = entries[0] as { field: FieldName; item: Item };
      const next = pick(e.field, e.item);
      if (next) out.push(next);
    }
    lastOwned = out.length > start ? out.length - 1 : lastOwned === -1 ? start - 1 : lastOwned;
  });
  for (const f of GROUPED) {
    if (before[f][0]?.slot !== undefined) continue;
    const next = joined(groupAdded.get(f) ?? []);
    if (next) extraBy.get(f)?.push(next);
  }
  const extra = ORDER.flatMap((f) => extraBy.get(f) ?? []);
  const at = lastOwned >= 0 ? lastOwned + 1 : out.length;
  out.splice(at, 0, ...extra);
  return fromChildren(out);
}

export function formText(ast: Expr | null): string {
  return ast ? serialize(ast) : '';
}
