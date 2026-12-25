// Author names for the result cards: kind 0 events read with ONE one-shot NIP-50 REQ per batch
// of authors over the page's own WebSocket origin (`{kinds:[0], authors, search:"kind:0"}`; the
// relay needs a search, and a pure attribute search is allowed). No other relay and no image is
// contacted. Best effort: any failure leaves the card with the npub.

import { browserSocket, validEvent, type Socket, type SocketFactory } from './relay';
import { profileText, type ProfileText } from './text';
import type { Nostr } from './types';

export interface ProfileOptions {
  url: () => string;
  factory?: SocketFactory;
  /** Whether a request may be sent now (the shared rate budget); false skips this batch. */
  allow?: () => boolean;
  timeoutMs?: number;
  /** Called whenever names arrive. */
  onchange?: () => void;
  /** The relay said `rate-limited`: pause the shared budget this long. */
  onrated?: (ms: number) => void;
}

/** Authors per REQ: the relay caps wire lists at 512 and limit at 100. */
export const BATCH = 100;

export class Profiles {
  private known = new Map<string, { at: number; profile: ProfileText } | null>();
  private asked = new Set<string>();
  private queue = new Set<string>();
  private scheduled = false;
  private serial = 0;
  private sockets = new Set<Socket>();
  private readonly factory: SocketFactory;

  constructor(private readonly o: ProfileOptions) {
    this.factory = o.factory ?? browserSocket;
  }

  /** The profile of an author: undefined while unknown or absent. */
  get(pubkey: string): ProfileText | undefined {
    return this.known.get(pubkey)?.profile;
  }

  /** Asks for the authors not asked for yet; the lookups of one tick go out together. */
  want(pubkeys: Iterable<string>): void {
    for (const p of pubkeys) if (!this.asked.has(p) && !this.known.has(p)) this.queue.add(p);
    if (this.queue.size === 0 || this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      this.flush();
    });
  }

  /** Learns from a kind 0 event that came by other means (a search for kind:0); true when it is news. */
  learn(e: Nostr): boolean {
    if (e.kind !== 0) return false;
    const prev = this.known.get(e.pubkey);
    if (prev && prev.at >= e.created_at) return false;
    this.known.set(e.pubkey, { at: e.created_at, profile: profileText(e.content, e.tags) });
    return true;
  }

  dispose(): void {
    for (const s of this.sockets) this.close(s);
    this.sockets.clear();
    this.queue.clear();
  }

  private flush(): void {
    const list = [...this.queue];
    this.queue.clear();
    for (let i = 0; i < list.length; i += BATCH) {
      if (this.o.allow && !this.o.allow()) return; // not marked as asked: a later page asks again
      this.lookup(list.slice(i, i + BATCH));
    }
  }

  private close(s: Socket): void {
    s.onopen = s.onmessage = s.onclose = s.onerror = null;
    try {
      s.close(1000);
    } catch {
      /* ignore */
    }
  }

  private lookup(authors: string[]): void {
    for (const a of authors) this.asked.add(a);
    const wanted = new Set(authors);
    const sub = `argus-profiles-${++this.serial}`;
    let socket: Socket;
    try {
      socket = this.factory(this.o.url());
    } catch {
      return;
    }
    this.sockets.add(socket);
    let done = false;
    const finish = (answered = false) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      // without an answer (timeout, failed upgrade, CLOSED) a later page may ask again
      if (!answered) for (const a of authors) if (!this.known.has(a)) this.asked.delete(a);
      try {
        socket.send(JSON.stringify(['CLOSE', sub]));
      } catch {
        /* closed already */
      }
      this.close(socket);
      this.sockets.delete(socket);
      this.o.onchange?.();
    };
    const timer = setTimeout(() => finish(), this.o.timeoutMs ?? 8000);
    socket.onopen = () => {
      try {
        socket.send(
          JSON.stringify(['REQ', sub, { kinds: [0], authors, search: 'kind:0', limit: Math.min(100, authors.length) }])
        );
      } catch {
        finish();
      }
    };
    socket.onmessage = (data) => {
      let frame: unknown;
      try {
        frame = JSON.parse(data);
      } catch {
        return;
      }
      if (!Array.isArray(frame) || frame[1] !== sub) return;
      if (frame[0] === 'EVENT' && validEvent(frame[2]) && frame[2].kind === 0 && wanted.has(frame[2].pubkey))
        this.learn(frame[2]);
      else if (frame[0] === 'EOSE') finish(true);
      else if (frame[0] === 'CLOSED') {
        if (typeof frame[2] === 'string' && frame[2].startsWith('rate-limited')) this.o.onrated?.(60_000);
        finish();
      }
    };
    socket.onerror = () => {
      /* followed by close */
    };
    socket.onclose = () => finish();
  }
}
