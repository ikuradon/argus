// The page's texts in the reader's language. One dictionary per language (dict/<code>.ts), each a
// chunk of its own: only the one in use is loaded. `dict/ja.ts` gives the shape; every other file is
// typed `Dict`, so a missing or extra key fails `svelte-check`. Adding a language is adding its file.
// How to add a text: docs/webui-text.md.

import type { Dict } from './dict/ja';

export type { Dict };

const FILES = import.meta.glob<Dict>('./dict/*.ts', { import: 'default' });
const pathOf = (code: string): string => `./dict/${code}.ts`;

/** The languages there is a dictionary for. */
export const LANGS: string[] = Object.keys(FILES).map((p) => p.slice('./dict/'.length, -'.ts'.length));
const FALLBACK = 'en';

/** A language's own name (`日本語`, `English`). */
export function langName(code: string): string {
  return new Intl.DisplayNames([code], { type: 'language' }).of(code) ?? code;
}

/**
 * The language of a first visit: the reader's earlier choice, else the first of the browser's
 * languages there is a dictionary for (`ja-JP` takes `ja`), else English.
 */
export function pickLang(stored: string | null, browser: readonly string[]): string {
  if (stored !== null && LANGS.includes(stored)) return stored;
  for (const wanted of browser) {
    const base = wanted.toLowerCase().split('-')[0] as string;
    if (LANGS.includes(base)) return base;
  }
  return FALLBACK;
}

let dict = $state.raw<Dict>();
let code = $state(FALLBACK);
let asked = 0;

/** The texts in the current language. Read it where the text is shown, so that a switch reaches it. */
export function t(): Dict {
  if (!dict) throw new Error('no dictionary loaded');
  return dict;
}
export const lang = (): string => code;

/** Loads a language and switches to it. False when it could not be loaded (the texts stay as they are). */
export async function setLang(next: string): Promise<boolean> {
  asked += 1;
  const at = asked;
  let loaded: Dict | undefined;
  try {
    loaded = await FILES[pathOf(next)]?.();
  } catch {
    loaded = undefined;
  }
  // a later switch wins, whichever dictionary arrives first (and whether or not this one did)
  if (at !== asked) return true;
  if (!loaded) return false;
  dict = loaded;
  code = next;
  if (typeof document !== 'undefined') applyDocument(loaded, next);
  return true;
}

/** `<html lang>`, title and description. The served page is Japanese, and a card link's title names its search. */
function applyDocument(d: Dict, next: string): void {
  const root = document.documentElement;
  if (root.lang === next) return;
  root.lang = next;
  document.title = d.meta.title;
  document.querySelector('meta[name="description"]')?.setAttribute('content', d.meta.description);
}

/** Shown when not even a dictionary could be loaded, so in no language in particular. */
export const LOAD_FAILED = '読み込めませんでした。再読み込みしてください。 / Could not load the page. Please reload.';
