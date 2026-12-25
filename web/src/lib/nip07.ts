// The reader's signer: a browser extension that offers `window.nostr` (NIP-07). The page asks it
// for the public key and for signatures, only after a click, and never sees or asks for a private key.

import { isHex64 } from './bech32';
import type { Nostr } from './types';

export interface Unsigned {
  kind: number;
  created_at: number;
  tags: string[][];
  content: string;
}
interface Signer {
  getPublicKey(): Promise<unknown>;
  signEvent(e: Unsigned): Promise<unknown>;
}

/** What went wrong: no extension, the reader (or the extension) said no, or it answered another event. */
export type SignFailure = 'none' | 'refused' | 'changed';

function signer(): Signer | null {
  const n = (globalThis as { nostr?: Partial<Signer> }).nostr;
  return n && typeof n.getPublicKey === 'function' && typeof n.signEvent === 'function' ? (n as Signer) : null;
}

/** The key the extension answered in this visit; kept in memory only. */
let known: string | null = null;
export const viewer = (): string | null => known;

/** Asks the extension for the reader's public key. */
export async function connect(): Promise<{ pubkey: string } | { failure: SignFailure }> {
  const s = signer();
  if (!s) return { failure: 'none' };
  try {
    const pubkey = await s.getPublicKey();
    if (typeof pubkey !== 'string' || !isHex64(pubkey)) return { failure: 'refused' };
    known = pubkey;
    return { pubkey };
  } catch {
    return { failure: 'refused' };
  }
}

async function idOf(e: Unsigned, pubkey: string): Promise<string | null> {
  // only pages served over https (or from localhost) have it; the relay checks the id in any case
  if (!globalThis.crypto?.subtle) return null;
  const text = JSON.stringify([0, pubkey, e.created_at, e.kind, e.tags, e.content]);
  const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text));
  return Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, '0')).join('');
}

/**
 * Has the extension sign `e` as `pubkey`. The answer must be that event with nothing but an id, the
 * key and a signature added: an extension that signs something else never gets it published here.
 */
export async function sign(e: Unsigned, pubkey: string): Promise<{ event: Nostr } | { failure: SignFailure }> {
  const s = signer();
  if (!s) return { failure: 'none' };
  let got: Partial<Nostr> | null;
  try {
    got = (await s.signEvent({ ...e, tags: e.tags.map((x) => [...x]) })) as Partial<Nostr> | null;
  } catch {
    return { failure: 'refused' };
  }
  const same =
    got !== null &&
    typeof got === 'object' &&
    got.pubkey === pubkey &&
    got.kind === e.kind &&
    got.created_at === e.created_at &&
    got.content === e.content &&
    JSON.stringify(got.tags) === JSON.stringify(e.tags) &&
    typeof got.id === 'string' &&
    isHex64(got.id) &&
    typeof got.sig === 'string' &&
    /^[0-9a-f]{128}$/.test(got.sig);
  if (!same) return { failure: 'changed' };
  const id = await idOf(e, pubkey);
  if (id !== null && id !== got?.id) return { failure: 'changed' };
  return { event: { ...e, id: got?.id as string, pubkey, sig: got?.sig as string } };
}
