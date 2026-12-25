// Named feeds (kind 31890, NIP-FE): reading a definition for the page, writing one, and the two
// things the feed page does on the page's own WebSocket: ask once, and publish. What a feed means
// is decided by the server (argus-query `feed.rs`); this file only shows and writes the simple form.
// Everything in a feed is a stranger's text: it is cut, made visible (`sanitize`) and shown as text.

import { feedToNaddr } from './bech32';
import type { Unsigned } from './nip07';
import { browserSocket, validEvent, type Socket, type SocketFactory } from './relay';
import { listsIn } from './lists';
import { cut, sanitize } from './text';
import type { Nostr } from './types';

/** Loaded together with this file: one chunk. */
export { Lists } from './lists';

export const FEED_KIND = 31890;
export const MAX_TITLE = 80;
export const MAX_DESCRIPTION = 300;
/** The server refuses a longer definition. */
const MAX_DEFINITION = 8 * 1024;

export interface Feed {
  event: Nostr;
  d: string;
  naddr: string;
  title: string;
  description: string;
  /** The search of a feed that is one search, which this page can edit; null for any other. */
  query: string | null;
  /** What the feed asks for, as text: the search, or the definition as it was written. */
  definition: string;
  /** The lists of people it names (`30000:<hex>:<d>`). */
  lists: string[];
  /** The feed is about its reader: it needs `me:`. */
  usesMe: boolean;
  /** The order the search asks for. The page has to know it before it asks for a page of results. */
  sort: 'relevance' | 'top' | 'hot' | null;
}

const tag = (e: Nostr, name: string): string | undefined => e.tags.find((x) => x[0] === name)?.[1];

/** The name and the description as their author wrote them: for the form, never to show elsewhere. */
export const written = (e: Nostr) => ({
  title: tag(e, 'title') ?? '',
  // Coracle writes the description in a tag, NIP-FE in the content
  description: tag(e, 'description') || e.content
});

/** The text without what stands in quotes. */
const unquoted = (q: string): string => q.replace(/"(?:\\.|[^"\\])*"?/gu, '""');

function parse(text: string | undefined): unknown {
  if (text === undefined || text.length > MAX_DEFINITION) return null;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return null;
  }
}

/** Every list inside a definition, itself included; what is too deep for the server is left out. */
function lists(v: unknown, depth = 0): unknown[][] {
  if (!Array.isArray(v) || depth > 8) return [];
  return [v, ...v.flatMap((x) => lists(x, depth + 1))];
}

/** The search of `["search", q]`, alone or in an intersection with `["global"]` or this relay. */
function single(v: unknown, ownRelay: string | null): string | null {
  if (!Array.isArray(v)) return null;
  if (v[0] === 'search') return v.length === 2 && typeof v[1] === 'string' ? v[1] : null;
  if (v[0] !== 'intersection') return null;
  const parts = v.slice(1).filter((p) => {
    if (!Array.isArray(p)) return true;
    const own = p[0] === 'relay' && p.length === 2 && ownRelay !== null && p[1] === ownRelay;
    return !own && !(p[0] === 'global' && p.length === 1);
  });
  return parts.length === 1 ? single(parts[0], ownRelay) : null;
}

/** The feed an event defines; null when it is not a feed the page can name. */
export function readFeed(event: Nostr, ownRelay: string | null): Feed | null {
  const d = tag(event, 'd');
  const naddr = d === undefined ? null : feedToNaddr(event.pubkey, d);
  if (event.kind !== FEED_KIND || d === undefined || naddr === null) return null;
  const text = tag(event, 'feed');
  const definition = parse(text);
  const query = single(definition, ownRelay);
  const all = lists(definition);
  const texts = all
    .filter((x) => x[0] === 'search')
    .flatMap((x) => x.slice(1))
    .filter((x) => typeof x === 'string');
  const searches = texts.map(unquoted);
  const sort = query === null ? null : /(?:^|[\s(])sort:(relevance|top|hot)(?![^\s)])/u.exec(unquoted(query))?.[1];
  const { title, description } = written(event);
  return {
    event,
    d,
    naddr,
    title: cut(title, MAX_TITLE),
    description: cut(description, MAX_DESCRIPTION),
    query,
    definition: sanitize(query ?? text ?? '', MAX_DEFINITION),
    lists: listsIn(all, texts),
    usesMe:
      all.some((x) => x[0] === 'scope' && (x.includes('self') || x.includes('follows'))) ||
      searches.some((q) => /(?:^|[\s(-])(?:from|to|mention|following):me(?![^\s)])/iu.test(q)),
    sort: (sort as Feed['sort'] | undefined) ?? null
  };
}

export interface Draft {
  title: string;
  description: string;
  query: string;
}

/**
 * The relay URL of the server's public address, which other apps know and the server takes for its
 * own. `url`: the page's in its link preview; it may itself be open under another name.
 */
export function publicRelay(url: string | undefined): string | null {
  return url ? `${new URL(url).origin.replace(/^http/u, 'ws')}/` : null;
}

/** Twelve random letters: the `d` of a new feed says nothing about it. */
function newId(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(12)), (b) => String.fromCharCode(97 + (b % 26))).join('');
}

/** The tags this page writes; on an edit every other tag is kept. */
const WRITTEN = new Set(['title', 'description', 'feed', 'alt']);

/**
 * The event to sign for a new feed, or for the next version of `edited`. `ownRelay`: the relay's own
 * public URL, so other apps know where the search is meant for.
 */
export function feedEvent(draft: Draft, ownRelay: string | null, now: number, edited?: Nostr): Unsigned {
  const search = ['search', draft.query];
  const definition = ownRelay === null ? search : ['intersection', search, ['relay', ownRelay]];
  const kept = edited ? edited.tags.filter((x) => !WRITTEN.has(x[0] ?? '')) : [['d', newId()]];
  return {
    kind: FEED_KIND,
    // the newer version wins, also within the same second
    created_at: Math.max(now, (edited?.created_at ?? 0) + 1),
    // another text than the description belongs to the app that wrote it
    content: edited && edited.content !== written(edited).description ? edited.content : draft.description,
    tags: [
      ...kept,
      ['title', draft.title],
      ['description', draft.description],
      ['feed', JSON.stringify(definition)],
      ['alt', `Feed: ${draft.title}`]
    ]
  };
}

/** The deletion request (NIP-09) of a feed: this version by id, and every earlier one by address. */
export function deleteEvent(feed: Feed, now: number): Unsigned {
  return {
    kind: 5,
    created_at: Math.max(now, feed.event.created_at),
    content: '',
    tags: [
      ['e', feed.event.id],
      ['a', `${FEED_KIND}:${feed.event.pubkey}:${feed.d}`],
      ['k', String(FEED_KIND)]
    ]
  };
}

/** What the reader typed as plain words: each one quoted, so nothing in it is read as an operator. */
export function wordsSearch(text: string): string {
  return text
    .split(/\s+/u)
    .map((w) => w.replaceAll('"', '').replaceAll('\\', ''))
    .filter(Boolean)
    .map((w) => `"${w}"`)
    .join(' ');
}

export interface Wire {
  url: () => string;
  factory?: SocketFactory;
  timeoutMs?: number;
}

/** One connection: sends `frame`, gives every answer to `on`, and ends with what `on` returns. */
function exchange<T>(w: Wire, frame: unknown[], on: (frame: unknown[]) => T | undefined): Promise<T | null> {
  return new Promise((resolve) => {
    let socket: Socket;
    try {
      socket = (w.factory ?? browserSocket)(w.url());
    } catch {
      resolve(null);
      return;
    }
    const finish = (value: T | null) => {
      clearTimeout(timer);
      socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
      try {
        socket.close(1000);
      } catch {
        /* closed already */
      }
      resolve(value);
    };
    const timer = setTimeout(() => finish(null), w.timeoutMs ?? 10_000);
    socket.onopen = () => {
      try {
        socket.send(JSON.stringify(frame));
      } catch {
        finish(null);
      }
    };
    socket.onmessage = (data) => {
      let got: unknown;
      try {
        got = JSON.parse(data);
      } catch {
        return;
      }
      const value = Array.isArray(got) ? on(got) : undefined;
      if (value !== undefined) finish(value);
    };
    socket.onclose = () => finish(null);
  });
}

export type Asked = { events: Nostr[] } | { failure: 'limited' | 'refused' | 'unreachable' };

let serial = 0;
/** One REQ, answered until EOSE: events of `kinds` only, feeds unless others are asked for. */
export async function ask(w: Wire, filters: Record<string, unknown>[], kinds = [FEED_KIND]): Promise<Asked> {
  const sub = `argus-feeds-${++serial}`;
  const events: Nostr[] = [];
  const done = await exchange<Asked>(w, ['REQ', sub, ...filters.map((f) => ({ kinds, ...f }))], (f) => {
    if (f[1] !== sub) return undefined;
    if (f[0] === 'EVENT' && validEvent(f[2]) && kinds.includes(f[2].kind)) events.push(f[2]);
    else if (f[0] === 'EOSE') return { events };
    else if (f[0] === 'CLOSED')
      return { failure: typeof f[2] === 'string' && f[2].startsWith('rate-limited') ? 'limited' : 'refused' };
    return undefined;
  });
  return done ?? { failure: 'unreachable' };
}

/** The standard prefixes of a relay's refusal (NIP-01, NIP-42); any other text is not shown. */
const REASONS = ['blocked', 'rate-limited', 'invalid', 'pow', 'restricted', 'auth-required', 'mute', 'error'];

export type Published = { ok: true } | { ok: false; reason: string | null };

/** Sends a signed event to this relay. `reason` null: no answer, so it may or may not have arrived. */
export async function publish(w: Wire, event: Nostr): Promise<Published> {
  const done = await exchange<Published>(w, ['EVENT', event], (f) => {
    if (f[0] !== 'OK' || f[1] !== event.id) return undefined;
    if (f[2] === true) return { ok: true };
    const reason = typeof f[3] === 'string' ? REASONS.find((r) => (f[3] as string).startsWith(`${r}:`)) : undefined;
    return { ok: false, reason: reason ?? 'error' };
  });
  return done ?? { ok: false, reason: null };
}
