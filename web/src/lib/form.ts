import { hexToNpub } from './bech32';
import { fromChildren, keyed, rawFragment, topChildren, wordFragment } from './queryops';
import { dateText, serialize } from './serialize';
import type { Expr, Predicate } from './types';

export type FieldName =
  | 'all'
  | 'anyOf'
  | 'phrases'
  | 'exclude'
  | 'from'
  | 'to'
  | 'reply'
  | 'kinds'
  | 'tags'
  | 'since'
  | 'until'
  | 'has'
  | 'site';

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

export const SINGLE: FieldName[] = ['since', 'until', 'site'];
export const ORDER: FieldName[] = [
  'all',
  'anyOf',
  'phrases',
  'exclude',
  'from',
  'to',
  'reply',
  'kinds',
  'tags',
  'since',
  'until',
  'has',
  'site'
];

export function emptyForm(): FormModel {
  return Object.fromEntries(ORDER.map((f) => [f, [] as Item[]])) as FormModel;
}

const word = (e: Expr): string | null =>
  e.type === 'predicate' && e.predicate.type === 'word' ? e.predicate.value : null;

function refText(p: Extract<Predicate, { type: 'mention' | 'reply' }>): string {
  const r = p.value;
  return r.type === 'pubkey' || r.type === 'event' ? r.value : `${r.type === 'address' ? 'a' : 'i'}:${r.value}`;
}

/** Splits the top-level AND into form-owned atoms and untouched (opaque) nodes. */
export function toForm(ast: Expr | null): { form: FormModel; opaque: number } {
  const form = emptyForm();
  let opaque = 0;
  const taken = new Set<string>();
  const kids = ast ? topChildren(ast) : [];
  kids.forEach((node, slot) => {
    const put = (field: FieldName, text: string): boolean => {
      if (SINGLE.includes(field) && taken.has(field)) return false;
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
            p.value.type === 'pubkey'
              ? (hexToNpub(p.value.value) ?? p.value.value)
              : `${p.value.value.name}@${p.value.value.domain}`
          );
          break;
        case 'mention':
          owned = put('to', refText(p));
          break;
        case 'reply':
          owned = put('reply', refText(p));
          break;
        case 'kind':
          owned = put('kinds', String(p.value));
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
        default:
          break;
      }
    } else if (node.type === 'not') {
      const w = word(node.child);
      if (w !== null) {
        form.exclude.push({ text: w, original: w, slot, node });
        owned = true;
      }
    } else if (node.type === 'or' && !taken.has('anyOf') && node.children.every((c) => word(c) !== null)) {
      taken.add('anyOf');
      for (const c of node.children)
        form.anyOf.push({ text: word(c) as string, original: word(c) as string, slot, node: c });
      owned = true;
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
    case 'to':
      return rawFragment(keyed('to', t));
    case 'reply':
      return rawFragment(keyed('reply', t));
    case 'kinds':
      return rawFragment(keyed('kind', t));
    case 'tags':
      return rawFragment(keyed('t', t));
    case 'since':
      return rawFragment(keyed('since', t));
    case 'until':
      return rawFragment(keyed('until', t));
    case 'has':
      return rawFragment(keyed('has', t));
    case 'site':
      return rawFragment(keyed('site', t));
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
  const owned = new Set<number>();
  for (const f of ORDER) for (const i of toForm(ast).form[f]) if (i.slot !== undefined) owned.add(i.slot);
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
  // New "any of" words join the existing OR group when there is one.
  const anyOfAdded: Expr[] = [];
  const extra: Expr[] = [];
  for (const { field, item } of added) {
    const f = fragmentFor(field, item.text);
    if (!f) continue;
    (field === 'anyOf' ? anyOfAdded : extra).push(f);
  }
  const anyOfSlot = toForm(ast).form.anyOf[0]?.slot;
  kids.forEach((node, slot) => {
    if (!owned.has(slot)) {
      out.push(node);
      return;
    }
    const entries = bySlot.get(slot);
    const before = out.length;
    if (slot === anyOfSlot) {
      const branches = [
        ...(entries ?? []).map((e) => pick('anyOf', e.item)).filter((e): e is Expr => e !== null),
        ...anyOfAdded
      ];
      if (branches.length === 1) out.push(branches[0] as Expr);
      else if (branches.length > 1) out.push({ type: 'or', children: branches });
    } else if (entries) {
      const e = entries[0] as { field: FieldName; item: Item };
      const next = pick(e.field, e.item);
      if (next) out.push(next);
    }
    lastOwned = out.length > before ? out.length - 1 : lastOwned === -1 ? before - 1 : lastOwned;
  });
  if (anyOfSlot === undefined) {
    if (anyOfAdded.length === 1) extra.push(anyOfAdded[0] as Expr);
    else if (anyOfAdded.length > 1) extra.push({ type: 'or', children: anyOfAdded });
  }
  const at = lastOwned >= 0 ? lastOwned + 1 : out.length;
  out.splice(at, 0, ...extra);
  return fromChildren(out);
}

export function formText(ast: Expr | null): string {
  return ast ? serialize(ast) : '';
}
