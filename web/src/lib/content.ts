// Note content as display segments (docs/history/s5-design.md §5.4). Everything is plain text for the
// template: links carry a validated http(s) href and nothing is ever rendered as HTML. Media URLs
// stay links in the text; image previews are a separate list (src/lib/media.ts).

import { bech32Decode } from './bech32';
import { linkify } from './text';
import type { Expr } from './types';

export type Part =
  | { kind: 'text'; text: string }
  | { kind: 'mark'; text: string }
  | { kind: 'link'; text: string; href: string; host: string; media: 'image' | 'video' | null }
  | { kind: 'tag'; text: string; tag: string }
  | { kind: 'ref'; text: string; href: string };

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

function tokens(text: string, terms: string[]): Part[] {
  const out: Part[] = [];
  let last = 0;
  const plain = (s: string) => {
    if (s) out.push(...marks(s, terms));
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

/** Splits text at case-insensitive occurrences of the terms (longest first). */
export function marks(text: string, terms: string[]): Part[] {
  const wanted = [...new Set(terms.map((t) => t.toLowerCase()).filter((t) => t.length > 0))].sort(
    (a, b) => b.length - a.length
  );
  if (wanted.length === 0) return [{ kind: 'text', text }];
  const lower = text.toLowerCase();
  // toLowerCase can change lengths (rare: İ); then positions do not line up and nothing is marked
  if (lower.length !== text.length) return [{ kind: 'text', text }];
  const out: Part[] = [];
  let last = 0;
  let i = 0;
  while (i < text.length) {
    const hit = wanted.find((t) => lower.startsWith(t, i));
    if (!hit) {
      i += 1;
      continue;
    }
    if (i > last) out.push({ kind: 'text', text: text.slice(last, i) });
    out.push({ kind: 'mark', text: text.slice(i, i + hit.length) });
    i += hit.length;
    last = i;
  }
  if (last < text.length) out.push({ kind: 'text', text: text.slice(last) });
  return out;
}

/** Display parts of (already sanitized) note text. */
export function parts(text: string, terms: string[] = []): Part[] {
  const out: Part[] = [];
  for (const s of linkify(text)) {
    if (s.kind === 'link' && s.href && s.host)
      out.push({ kind: 'link', text: s.text, href: s.href, host: s.host, media: mediaOf(s.href) });
    else out.push(...tokens(s.text, terms));
  }
  return out;
}

/** The words and phrases of the expression that a match contains (negated ones excluded). */
export function positiveTerms(ast: Expr | null): string[] {
  const out: string[] = [];
  const walk = (e: Expr): void => {
    if (e.type === 'and' || e.type === 'or') e.children.forEach(walk);
    else if (e.type === 'predicate' && (e.predicate.type === 'word' || e.predicate.type === 'quote'))
      out.push(e.predicate.value);
  };
  if (ast) walk(ast);
  return out;
}
