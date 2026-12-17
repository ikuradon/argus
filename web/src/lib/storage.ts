// localStorage: saved searches and a few preferences only (docs/history/s5-design.md §7.3, §10.6).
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
}

/**
 * Grammar the client writes (saved searches carry it). 3 dropped the relative date words, which
 * the client now resolves itself (lib/dates.ts), so a saved grammar-2 expression still runs as
 * written; only grammar 1 (`live:` read as a word) asks first.
 */
export const GRAMMAR = 3;
/** 1,024 bytes of expression can need up to 3x as percent-encoded text (+ "#q="): a valid share link must round-trip. */
export const MAX_HASH = 3200;
export const MAX_SAVED = 100;
export const MAX_IMPORT_BYTES = 256 * 1024;
const SAVED_KEY = 'argus.v2.saved';
const PREFS_KEY = 'argus.v2.prefs';
export const DEFAULT_PREFS: Prefs = {
  limit: 20,
  score: false,
  bom: true,
  hiddenPause: true,
  shortcuts: true,
  names: true,
  live: true,
  images: true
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
        images: o.images !== false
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

  clearAll(): void {
    try {
      this.store?.removeItem(SAVED_KEY);
      this.store?.removeItem(PREFS_KEY);
    } catch {
      /* ignore */
    }
  }
}

/** Import: size is checked on the raw text before parsing. */
export function parseImport(text: string): { items: Saved[]; dropped: number } | { error: string } {
  if (enc.encode(text).length > MAX_IMPORT_BYTES) return { error: 'ファイルが大きすぎます（256 KiB まで）。' };
  try {
    const v: unknown = JSON.parse(text);
    return normalizeSaved(Array.isArray(v) ? v : (v as { saved?: unknown })?.saved);
  } catch {
    return { error: 'JSON として読み込めませんでした。' };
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
