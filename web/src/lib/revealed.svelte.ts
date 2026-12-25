// Posts whose NIP-36 content warning the reader opened in this tab: the card and the detail sheet
// share it, so a post is confirmed once. Not stored; bounded.

import { SvelteSet } from 'svelte/reactivity';

const MAX = 500;
const opened = new SvelteSet<string>();

export function isRevealed(id: string): boolean {
  return opened.has(id);
}

export function reveal(id: string): void {
  if (opened.has(id)) return;
  if (opened.size >= MAX) opened.delete(opened.values().next().value as string);
  opened.add(id);
}
