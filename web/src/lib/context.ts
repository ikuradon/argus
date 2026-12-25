// What a post answers or quotes (NIP-10, NIP-22, NIP-18, NIP-21): the ids of the posts the card
// shows first, folded. Only event ids are followed; addresses (naddr, `a` tags) stay links.

import { eventIdOf, isHex64 } from './bech32';
import type { Nostr } from './types';

export interface Refs {
  /** The post this one answers. */
  reply?: string;
  /** Posts it quotes (at most two), never the reply itself. */
  quotes: string[];
}

const NOSTR_REF = /nostr:((?:note|nevent)1[02-9ac-hj-np-z]{6,})/g;

const hex = (v: unknown): string | undefined =>
  typeof v === 'string' && isHex64(v.toLowerCase()) ? v.toLowerCase() : undefined;

/** The parent of a reply, by kind: NIP-22 `e` for comments, NIP-10 markers (or the old positions) otherwise. */
export function replyOf(e: Nostr): string | undefined {
  const es = e.tags.filter((t) => t[0] === 'e' && hex(t[1]));
  if (e.kind === 1111) return hex(es[0]?.[1]);
  if (e.kind !== 1 && e.kind !== 42) return undefined;
  const marked = (m: string) => hex(es.find((t) => t[3] === m)?.[1]);
  const reply = marked('reply');
  if (reply) return reply;
  // a kind 42 root is its channel (kind 40), not a post
  if (e.kind === 42) return undefined;
  const root = marked('root');
  if (root) return root;
  // deprecated positional form: no markers at all, the last `e` is the parent
  if (es.some((t) => t[3] === 'mention')) return undefined;
  return es.length > 0 && es.every((t) => !t[3]) ? hex(es[es.length - 1]?.[1]) : undefined;
}

/** The root of the thread a post belongs to (the post itself when it is not a reply). */
export function rootOf(e: Nostr): string {
  const es = e.tags.filter((t) => (t[0] === 'e' || t[0] === 'E') && hex(t[1]));
  if (e.kind === 1111) return hex(es.find((t) => t[0] === 'E')?.[1]) ?? e.id;
  if (e.kind !== 1) return e.id;
  const root = hex(es.find((t) => t[0] === 'e' && t[3] === 'root')?.[1]);
  if (root) return root;
  if (es.some((t) => t[3])) return hex(es.find((t) => t[3] === 'reply')?.[1]) ?? e.id;
  return hex(es.find((t) => t[0] === 'e')?.[1]) ?? e.id;
}

const cache = new WeakMap<Nostr, Refs>();

export function refsOf(e: Nostr): Refs {
  let r = cache.get(e);
  if (!r) {
    r = readRefs(e);
    cache.set(e, r);
  }
  return r;
}

function readRefs(e: Nostr): Refs {
  // a profile's content is JSON and its card shows no context
  if (e.kind === 0) return { quotes: [] };
  const reply = replyOf(e);
  const quotes: string[] = [];
  const add = (id: string | undefined) => {
    if (id && id !== reply && id !== e.id && !quotes.includes(id) && quotes.length < 2) quotes.push(id);
  };
  for (const t of e.tags) if (t[0] === 'q') add(hex(t[1]));
  for (const m of e.content.slice(0, 20_000).matchAll(NOSTR_REF)) {
    add(eventIdOf(m[1] as string) ?? undefined);
  }
  return reply ? { reply, quotes } : { quotes };
}
