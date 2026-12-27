// localStorage: saved searches, a few preferences and the feeds opened on this device only (docs/history/s5-design.md §7.3, §10.6).
// No history, no events, no cursors. Everything read is validated.

export interface Saved {
  id: string;
  name: string;
  q: string;
  /** Grammar version the expression was written for; 1 (or missing) is confirmed before use. */
  g: number;
  createdAt: number;
}
export interface Prefs {
  limit: 20 | 50 | 100;
  score: boolean;
  bom: boolean;
  hiddenPause: boolean;
  shortcuts: boolean;
  /** Read author names (kind 0) over the page's WebSocket. */
  names: boolean;
  /** Newest order keeps receiving new posts after the first results (false: stop at EOSE). */
  live: boolean;
  /** Load avatars, banners and image previews from the authors' image hosts. */
  images: boolean;
  /** Read the posts a result answers or quotes (by id, over the page's WebSocket). */
  context: boolean;
}

/**
 * Grammar the client writes (saved searches carry it). 3 dropped the relative date words, which
 * the client now resolves itself (lib/dates.ts), so a saved grammar-2 expression still runs as
 * written; only grammar 1 (`live:` read as a word) asks first. 4 added `language:` (`lang:`),
 * `following:`, `include:spam` and `nsfw:` and stopped counting modifiers as operators; a saved
 * grammar-3 expression runs as written unless it used those keys (`include:spam` or `nsfw:` under
 * a negation or as an OR branch of its own, or a value other than the new keys accept). 5 added
 * `is:reply`, `thread:`, `"A B"~N`, NIP-05 in `to:`/`mention:`, bare domains and capitals in NIP-05
 * values, and `since:`/`until:` instants and relative times (`-7d`); grammar-4 text means the same,
 * except a NIP-05 value with capitals (refused before, now folded). 6 added `A AROUND n B` with
 * groups, `A BEFORE B`, `A -AROUND n B`, word and hashtag prefixes (`nost*`, `t:nos*`) and
 * `similar:`, made `t:` case-insensitive and `"A B"~N` order-free; a saved grammar-5 expression
 * runs as written (`nost*`, a standalone `BEFORE` or `similar:` now read as the new forms).
 */
export const GRAMMAR = 10;
/** 1,024 bytes of expression can need up to 3x as percent-encoded text (+ "#q="): a valid share link must round-trip. */
export const MAX_HASH = 3200;
export const MAX_SAVED = 100;
export const MAX_IMPORT_BYTES = 256 * 1024;
const SAVED_KEY = 'argus.v2.saved';
const PREFS_KEY = 'argus.v2.prefs';
/** The display language chosen on this device; absent until the reader chooses one. Beside the preferences, whose format it leaves alone. */
export const LANG_KEY = 'argus.v2.lang';
/** Named feeds opened on this device: their address and title, newest first. */
const FEEDS_KEY = 'argus.v2.feeds';
export const MAX_FEEDS = 30;
export interface OpenedFeed {
  naddr: string;
  title: string;
}
export const DEFAULT_PREFS: Prefs = {
  limit: 20,
  score: false,
  bom: true,
  hiddenPause: true,
  shortcuts: true,
  names: true,
  live: true,
  images: true,
  context: true
};

const enc = new TextEncoder();

export interface Store {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
  removeItem(k: string): void;
}

export function browserStore(): Store | null {
  try {
    const s = window.localStorage;
    s.getItem('argus.probe');
    return s;
  } catch {
    return null;
  }
}

export function validSaved(v: unknown): Saved | null {
  if (!v || typeof v !== 'object') return null;
  const o = v as Record<string, unknown>;
  if (typeof o.q !== 'string' || typeof o.name !== 'string') return null;
  if (enc.encode(o.q).length > 1024 || o.q.trim() === '' || o.name.length > 80) return null;
  const g = typeof o.g === 'number' ? o.g : 1; // missing version = old format
  const id = typeof o.id === 'string' && /^[\w-]{1,40}$/.test(o.id) ? o.id : '';
  const createdAt = typeof o.createdAt === 'number' && Number.isFinite(o.createdAt) ? o.createdAt : 0;
  return { id, name: o.name || o.q.slice(0, 40), q: o.q, g, createdAt };
}

function newId(): string {
  return Math.random().toString(36).slice(2, 10) + Date.now().toString(36).slice(-4);
}

/** De-duplicates ids, drops invalid entries and keeps at most MAX_SAVED. Returns the dropped count. */
export function normalizeSaved(list: unknown): { items: Saved[]; dropped: number } {
  if (!Array.isArray(list)) return { items: [], dropped: 0 };
  const items: Saved[] = [];
  const ids = new Set<string>();
  let dropped = 0;
  for (const raw of list) {
    const s = validSaved(raw);
    if (!s || items.length >= MAX_SAVED) {
      dropped += 1;
      continue;
    }
    let id = s.id;
    while (!id || ids.has(id)) id = newId();
    ids.add(id);
    items.push({ ...s, id });
  }
  return { items, dropped };
}

export class Persist {
  constructor(private readonly store: Store | null) {}
  get available(): boolean {
    return this.store !== null;
  }

  loadSaved(): { items: Saved[]; dropped: number } {
    try {
      return normalizeSaved(JSON.parse(this.store?.getItem(SAVED_KEY) ?? '[]'));
    } catch {
      return { items: [], dropped: 0 };
    }
  }

  saveSaved(items: Saved[]): boolean {
    try {
      this.store?.setItem(SAVED_KEY, JSON.stringify(items.slice(0, MAX_SAVED)));
      return this.store !== null;
    } catch {
      return false;
    }
  }

  loadPrefs(): Prefs {
    try {
      const o = JSON.parse(this.store?.getItem(PREFS_KEY) ?? '{}') as Record<string, unknown>;
      return {
        limit: o.limit === 50 || o.limit === 100 ? o.limit : 20,
        score: o.score === true,
        bom: o.bom !== false,
        hiddenPause: o.hiddenPause !== false,
        shortcuts: o.shortcuts !== false,
        names: o.names !== false,
        live: o.live !== false,
        images: o.images !== false,
        context: o.context !== false
      };
    } catch {
      return DEFAULT_PREFS;
    }
  }

  savePrefs(p: Prefs): void {
    try {
      this.store?.setItem(PREFS_KEY, JSON.stringify(p));
    } catch {
      /* unavailable */
    }
  }

  loadFeeds(): OpenedFeed[] {
    try {
      const list: unknown = JSON.parse(this.store?.getItem(FEEDS_KEY) ?? '[]');
      if (!Array.isArray(list)) return [];
      return (list as Partial<OpenedFeed>[])
        .filter((f) => typeof f?.naddr === 'string' && /^naddr1[a-z0-9]{1,1000}$/.test(f.naddr))
        .map((f) => ({ naddr: f.naddr as string, title: typeof f.title === 'string' ? f.title.slice(0, 100) : '' }))
        .slice(0, MAX_FEEDS);
    } catch {
      return [];
    }
  }

  saveFeeds(feeds: OpenedFeed[]): void {
    try {
      this.store?.setItem(FEEDS_KEY, JSON.stringify(feeds.slice(0, MAX_FEEDS)));
    } catch {
      /* unavailable */
    }
  }

  loadLang(): string | null {
    try {
      return this.store?.getItem(LANG_KEY) ?? null;
    } catch {
      return null;
    }
  }

  saveLang(code: string): void {
    try {
      this.store?.setItem(LANG_KEY, code);
    } catch {
      /* unavailable */
    }
  }

  clearAll(): void {
    try {
      this.store?.removeItem(SAVED_KEY);
      this.store?.removeItem(PREFS_KEY);
      this.store?.removeItem(LANG_KEY);
      this.store?.removeItem(FEEDS_KEY);
    } catch {
      /* ignore */
    }
  }
}

/** Import: size is checked on the raw text before parsing. */
export function parseImport(text: string): { items: Saved[]; dropped: number } | { error: 'too_big' | 'not_json' } {
  if (enc.encode(text).length > MAX_IMPORT_BYTES) return { error: 'too_big' };
  try {
    const v: unknown = JSON.parse(text);
    return normalizeSaved(Array.isArray(v) ? v : (v as { saved?: unknown })?.saved);
  } catch {
    return { error: 'not_json' };
  }
}

export function makeSaved(name: string, q: string): Saved {
  return { id: newId(), name: name.slice(0, 80) || q.slice(0, 40), q, g: GRAMMAR, createdAt: Date.now() };
}

/** Hash state: the expression only. Decoding failures and large values are ignored. */
export function readHash(hash: string): string | null {
  if (!hash.startsWith('#q=') || hash.length > MAX_HASH) return null;
  try {
    const q = decodeURIComponent(hash.slice(3));
    return enc.encode(q).length <= 1024 ? q : null;
  } catch {
    return null;
  }
}
export const hashFor = (q: string): string => `#q=${encodeURIComponent(q)}`;
