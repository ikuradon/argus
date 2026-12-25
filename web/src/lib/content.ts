// Note content as display segments (docs/history/s5-design.md §5.4). Everything is plain text for the
// template: links carry a validated http(s) href and nothing is ever rendered as HTML. Media URLs
// stay links in the text; image previews are a separate list (src/lib/media.ts).

import { bech32Decode } from './bech32';
import type { Extra } from './kinds';
import { emojiMap, linkify } from './text';
import type { Expr } from './types';

export type Part =
  | { kind: 'text'; text: string }
  | { kind: 'mark'; text: string }
  | { kind: 'link'; text: string; href: string; host: string; media: 'image' | 'video' | null }
  | { kind: 'tag'; text: string; tag: string }
  | { kind: 'ref'; text: string; href: string }
  // NIP-30 custom emoji: `:shortcode:` with an https image from the event's own `emoji` tag
  | { kind: 'emoji'; text: string; src: string };

/** Link target for a NIP-19 entity in a web client. Navigation only; the page never fetches it. */
export const CLIENT_ORIGIN = 'https://njump.me/';

export const clientLink = (bech32: string): string => CLIENT_ORIGIN + bech32;

const IMAGE = /\.(?:jpe?g|png|gif|webp|avif|svg|bmp|heic)$/i;
const VIDEO = /\.(?:mp4|webm|mov|m4v|ogv)$/i;

export function mediaOf(href: string): 'image' | 'video' | null {
  let path: string;
  try {
    path = new URL(href).pathname;
  } catch {
    return null;
  }
  return IMAGE.test(path) ? 'image' : VIDEO.test(path) ? 'video' : null;
}

// `#tag` at the start or after whitespace / an opening bracket; the tag ends at whitespace or
// punctuation. `nostr:` references are NIP-21 URIs of the public NIP-19 entities.
const TOKEN_RE =
  /(?<=^|[\s(（「『【])#([^\s#.,;:!?()[\]{}<>"'、。，．！？「」『』【】（）]{1,64})|nostr:((?:npub|note|nevent|nprofile|naddr)1[02-9ac-hj-np-z]{6,})/gu;

function tokens(text: string, terms: string[], emoji: EmojiMap | undefined): Part[] {
  const out: Part[] = [];
  let last = 0;
  const plain = (s: string) => {
    if (s) out.push(...marked(s, terms, emoji));
  };
  for (const m of text.matchAll(TOKEN_RE)) {
    const at = m.index as number;
    if (m[1] !== undefined) {
      plain(text.slice(last, at));
      out.push({ kind: 'tag', text: m[0], tag: m[1] });
      last = at + m[0].length;
    } else if (m[2] !== undefined && bech32Decode(m[2])) {
      plain(text.slice(last, at));
      out.push({ kind: 'ref', text: shortRef(m[2]), href: clientLink(m[2]) });
      last = at + m[0].length;
    }
  }
  plain(text.slice(last));
  return out;
}

const shortRef = (bech32: string): string =>
  bech32.length > 24 ? `${bech32.slice(0, 14)}…${bech32.slice(-6)}` : bech32;

/** A term of [`marks`] that is a word prefix (`nost*`): the stem after this mark (a control
 * character, never in a query word). */
export const PREFIX_MARK = '\u0000';
const WORD_CHAR = /[a-z0-9]/u;

/** Splits text at case-insensitive occurrences of the terms (longest first). A prefix term
 * ([`PREFIX_MARK`]) marks its stem with the Latin letters and digits that follow it. */
export function marks(text: string, terms: string[]): Part[] {
  const wanted = [...new Set(terms.map((t) => t.toLowerCase()).filter((t) => t.replace(PREFIX_MARK, '').length > 0))]
    .map((t) => ({ text: t.replace(PREFIX_MARK, ''), prefix: t.startsWith(PREFIX_MARK) }))
    .sort((a, b) => b.text.length - a.text.length);
  if (wanted.length === 0) return [{ kind: 'text', text }];
  const lower = text.toLowerCase();
  // toLowerCase can change lengths (rare: İ); then positions do not line up and nothing is marked
  if (lower.length !== text.length) return [{ kind: 'text', text }];
  const out: Part[] = [];
  let last = 0;
  let i = 0;
  while (i < text.length) {
    // a prefix starts a word: not after a Latin letter or digit
    const hit = wanted.find(
      (t) => lower.startsWith(t.text, i) && !(t.prefix && i > 0 && WORD_CHAR.test(lower.charAt(i - 1)))
    );
    if (!hit) {
      i += 1;
      continue;
    }
    let end = i + hit.text.length;
    if (hit.prefix) while (end < text.length && WORD_CHAR.test(lower.charAt(end))) end += 1;
    if (i > last) out.push({ kind: 'text', text: text.slice(last, i) });
    out.push({ kind: 'mark', text: text.slice(i, end) });
    i = end;
    last = i;
  }
  if (last < text.length) out.push({ kind: 'text', text: text.slice(last) });
  return out;
}

/** Display parts of (already sanitized) note text; `emoji` turns its shortcodes into images. */
export function parts(text: string, terms: string[] = [], emoji?: EmojiMap): Part[] {
  const out: Part[] = [];
  for (const s of linkify(text)) {
    if (s.kind === 'link' && s.href && s.host)
      out.push({ kind: 'link', text: s.text, href: s.href, host: s.host, media: mediaOf(s.href) });
    else out.push(...tokens(s.text, terms, emoji));
  }
  return out;
}

/** Plain text (a name, a title) with its custom emoji and the highlighted terms. */
export function marked(text: string, terms: string[], emoji?: EmojiMap): Part[] {
  return emojify([{ kind: 'text', text }], emoji).flatMap((p) => (p.kind === 'text' ? marks(p.text, terms) : [p]));
}

/** The words and phrases of the expression that a match contains (negated ones excluded). */
export function positiveTerms(ast: Expr | null): string[] {
  const out: string[] = [];
  const walk = (e: Expr): void => {
    if (e.type === 'and' || e.type === 'or') e.children.forEach(walk);
    else if (e.type === 'predicate' && (e.predicate.type === 'word' || e.predicate.type === 'quote'))
      out.push(e.predicate.value);
    else if (e.type === 'predicate' && e.predicate.type === 'title') out.push(...words(e.predicate.value));
    // a proximity quote matches its words with others between them: each word on its own
    else if (e.type === 'predicate' && e.predicate.type === 'near') out.push(...words(e.predicate.value.text));
    else if (e.type === 'predicate' && e.predicate.type === 'prefix') out.push(PREFIX_MARK + e.predicate.value);
    // both sides of a proximity (the parts of a quote each match on their own); `-AROUND` only
    // its left side, the right one is what the match does not have near it
    else if (e.type === 'predicate' && e.predicate.type === 'proximity') {
      const { left, right, relation } = e.predicate.value;
      for (const term of relation.type === 'not_near' ? left : [...left, ...right]) out.push(...words(term.value));
    }
  };
  const words = (text: string): string[] => text.split(/\s+/u).filter(Boolean);
  if (ast) walk(ast);
  return out;
}

/** Text as the search compares it, roughly: NFKC, lower case, katakana as hiragana. */
const fold = (text: string): string =>
  text
    .normalize('NFKC')
    .toLowerCase()
    .replace(/[\u30a1-\u30f6]/gu, (c) => String.fromCharCode(c.charCodeAt(0) - 0x60));

const EXTRA_CHARS = 300;

/** `text` cut to a length for a card, around the first match when that is further on. */
function around(text: string, term: string): string {
  const chars = Array.from(text);
  if (chars.length <= EXTRA_CHARS) return text;
  const at = text.toLowerCase().indexOf(term.toLowerCase());
  const start = at < 0 ? 0 : Math.max(0, Array.from(text.slice(0, at)).length - 60);
  const end = start + EXTRA_CHARS;
  return (start > 0 ? '…' : '') + chars.slice(start, end).join('') + (end < chars.length ? '…' : '');
}

/**
 * The texts of [`extraTexts`] (summary, descriptions of images) that hold a searched term the shown
 * text does not: why the post was found (grammar 7 searches them as part of the post).
 */
export function matchedTexts(extra: Extra[], shown: string, terms: string[]): Extra[] {
  const visible = fold(shown);
  const wanted = terms.map((t) => t.replace(PREFIX_MARK, '')).filter((t) => t !== '' && !visible.includes(fold(t)));
  const out: Extra[] = [];
  for (const e of extra) {
    const term = wanted.find((t) => fold(e.text).includes(fold(t)));
    if (term !== undefined && out.length < 3) out.push({ label: e.label, text: around(e.text, term) });
  }
  return out;
}

const EMOJI_RE = /:([A-Za-z0-9_-]{1,64}):/g;
export type EmojiMap = ReadonlyMap<string, string>;
export { emojiMap };

/**
 * Replaces `:shortcode:` in the text parts with emoji parts, for shortcodes the event's own tags
 * define. Unknown shortcodes stay text. Without a map (or with images off) nothing changes.
 */
export function emojify(list: Part[], map: EmojiMap | undefined): Part[] {
  if (!map || map.size === 0) return list;
  const out: Part[] = [];
  for (const p of list) {
    if (p.kind !== 'text') {
      out.push(p);
      continue;
    }
    let last = 0;
    for (const m of p.text.matchAll(EMOJI_RE)) {
      const src = map.get(m[1] as string);
      if (!src) continue;
      const at = m.index as number;
      if (at > last) out.push({ kind: 'text', text: p.text.slice(last, at) });
      out.push({ kind: 'emoji', text: m[0], src });
      last = at + m[0].length;
    }
    if (last === 0) out.push(p);
    else if (last < p.text.length) out.push({ kind: 'text', text: p.text.slice(last) });
  }
  return out;
}
