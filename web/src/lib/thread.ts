// "Show the thread" in the detail sheet: `thread:` (the root and every post under it) when the
// server's grammar has it, else the replies to the root with today's `reply:`.

import { hexToNote } from './bech32';
import { rootOf } from './context';
import { t } from './i18n/index.svelte';
import type { Expr, Nostr } from './types';

/** An id that is never a real post: the probe only asks how the server reads the key. */
const PROBE = `thread:${'0'.repeat(64)}`;

/**
 * True when the server parses `thread:` as a key (the grammar after add-ons A), false when it reads
 * a word, null when the server could not be asked (network, rate limit, server error): ask again later.
 */
export async function threadSupported(
  parse: (q: string) => Promise<{ ast: Expr }>,
  onerror?: (error: unknown) => void
): Promise<boolean | null> {
  try {
    const r = await parse(PROBE);
    return r.ast.type === 'predicate' && (r.ast.predicate as { type: string }).type === 'thread';
  } catch (error) {
    onerror?.(error);
    return null;
  }
}

export function threadSearch(e: Nostr, supported: boolean): { label: string; query: string } | null {
  if (e.kind !== 1 && e.kind !== 1111) return null;
  const note = hexToNote(rootOf(e));
  if (!note) return null;
  return supported
    ? { label: t().detail.thread, query: `thread:${note}` }
    : { label: t().detail.threadReplies, query: `reply:${note}` };
}
