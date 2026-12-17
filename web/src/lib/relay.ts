// The small WebSocket seam of the author-name lookups (profiles.ts) and the event check shared with
// the timeline (timeline.ts). Searches and live run over rx-nostr (timeline.ts).

import { isHex64 } from './bech32';
import type { Nostr } from './types';

export interface Socket {
  send(data: string): void;
  close(code?: number): void;
  onopen: (() => void) | null;
  onmessage: ((data: string) => void) | null;
  onclose: ((code: number) => void) | null;
  onerror: (() => void) | null;
}
export type SocketFactory = (url: string) => Socket;

export const browserSocket: SocketFactory = (url) => {
  const ws = new WebSocket(url);
  const s: Socket = {
    send: (d) => ws.send(d),
    close: (c) => ws.close(c ?? 1000),
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null
  };
  ws.onopen = () => s.onopen?.();
  ws.onmessage = (e) => {
    if (typeof e.data === 'string') s.onmessage?.(e.data);
  };
  ws.onclose = (e) => s.onclose?.(e.code);
  ws.onerror = () => s.onerror?.();
  return s;
};

export function validEvent(v: unknown): v is Nostr {
  if (!v || typeof v !== 'object') return false;
  const e = v as Record<string, unknown>;
  return (
    typeof e.id === 'string' &&
    isHex64(e.id) &&
    typeof e.pubkey === 'string' &&
    isHex64(e.pubkey) &&
    typeof e.kind === 'number' &&
    Number.isInteger(e.kind) &&
    typeof e.created_at === 'number' &&
    Number.isFinite(e.created_at) &&
    typeof e.content === 'string' &&
    Array.isArray(e.tags) &&
    e.tags.every((t) => Array.isArray(t) && t.every((x) => typeof x === 'string')) &&
    typeof e.sig === 'string'
  );
}
