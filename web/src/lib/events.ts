// Posts a card shows before its own text (what it answers or quotes, lib/context.ts): read by id
// with ONE one-shot NIP-50 REQ per batch over the page's own WebSocket origin
// (`{ids, search:"since:2000-01-01"}`: the relay answers only REQs with a search, and a pure
// attribute search is allowed). No other relay is contacted. Best effort: a post the index does not
// have (or a failure) shows as "not found" with its link.

import { browserSocket, validEvent, type Socket, type SocketFactory } from './relay';
import { showable } from './kinds';
import type { Nostr } from './types';

export interface EventOptions {
  url: () => string;
  factory?: SocketFactory;
  /** Whether a request may be sent now (the shared rate budget); false skips this batch. */
  allow?: () => boolean;
  timeoutMs?: number;
  onchange?: () => void;
  onrated?: (ms: number) => void;
}

/** Matches every indexed post: the REQ's `ids` does the selecting. */
export const ANY = 'since:2000-01-01';
/** Ids per REQ (the relay caps `limit` at 100). */
export const BATCH = 100;
const MAX_KNOWN = 2000;

export type Looked =
  | { state: 'loading' }
  | { state: 'missing' }
  | { state: 'failed' }
  | { state: 'found'; event: Nostr };

/** Lookups of an id that could not be made (refused by the rate budget, no answer) before it shows as failed. */
export const TRIES = 3;
/** Wait before the next try: this times the number of failed tries. */
export const RETRY_MS = 5_000;

export class Events {
  private known = new Map<string, Nostr | null>();
  private asked = new Set<string>();
  private queue = new Set<string>();
  private scheduled = false;
  private serial = 0;
  private sockets = new Set<Socket>();
  /** Failed tries per id; at TRIES the id is given up for this session. */
  private tries = new Map<string, number>();
  private retry: ReturnType<typeof setTimeout> | undefined;
  private readonly factory: SocketFactory;

  constructor(private readonly o: EventOptions) {
    this.factory = o.factory ?? browserSocket;
  }

  get(id: string): Looked {
    const e = this.known.get(id);
    if (e) return { state: 'found', event: e };
    if (e === null) return { state: 'missing' };
    return (this.tries.get(id) ?? 0) >= TRIES ? { state: 'failed' } : { state: 'loading' };
  }

  /** Remembers posts that came by other means (the results themselves). */
  learn(e: Nostr): void {
    if (!this.known.get(e.id)) this.remember(e.id, e);
  }

  want(ids: Iterable<string>): void {
    for (const id of ids)
      if (!this.asked.has(id) && !this.known.has(id) && (this.tries.get(id) ?? 0) < TRIES) this.queue.add(id);
    if (this.queue.size === 0 || this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      this.flush();
    });
  }

  dispose(): void {
    for (const s of this.sockets) this.close(s);
    this.sockets.clear();
    this.queue.clear();
    clearTimeout(this.retry);
    this.retry = undefined;
  }

  private remember(id: string, e: Nostr | null): void {
    // a long session must not grow without bound: forget the oldest answers
    if (this.known.size >= MAX_KNOWN) {
      const first = this.known.keys().next().value as string;
      this.known.delete(first);
      this.asked.delete(first);
    }
    this.known.set(id, e);
  }

  private flush(): void {
    const list = [...this.queue];
    this.queue.clear();
    for (let i = 0; i < list.length; i += BATCH) {
      // refused by the budget: not asked, tried again shortly (and by a later page)
      if (this.o.allow && !this.o.allow()) {
        this.failed(list.slice(i));
        return;
      }
      this.lookup(list.slice(i, i + BATCH));
    }
  }

  /** Counts a failed try and asks again later; after TRIES the card says it could not be read. */
  private failed(ids: string[]): void {
    let again = false;
    let gaveUp = false;
    let most = 0;
    for (const id of ids) {
      if (this.known.has(id)) continue;
      const n = (this.tries.get(id) ?? 0) + 1;
      // bounded like `known`: the oldest counts go first
      if (!this.tries.has(id) && this.tries.size >= MAX_KNOWN)
        this.tries.delete(this.tries.keys().next().value as string);
      this.tries.set(id, n);
      if (n < TRIES) {
        again = true;
        most = Math.max(most, n);
      } else gaveUp = true;
    }
    if (gaveUp) this.o.onchange?.();
    if (!again || this.retry !== undefined) return;
    this.retry = setTimeout(() => {
      this.retry = undefined;
      const ids = [...this.tries].filter(([id, n]) => n < TRIES && !this.known.has(id) && !this.asked.has(id));
      this.want(ids.map(([id]) => id));
    }, RETRY_MS * most);
  }

  private close(s: Socket): void {
    s.onopen = s.onmessage = s.onclose = s.onerror = null;
    try {
      s.close(1000);
    } catch {
      /* ignore */
    }
  }

  private lookup(ids: string[]): void {
    for (const id of ids) this.asked.add(id);
    const wanted = new Set(ids);
    const sub = `argus-context-${++this.serial}`;
    let socket: Socket;
    try {
      socket = this.factory(this.o.url());
    } catch {
      for (const id of ids) this.asked.delete(id);
      this.failed(ids);
      return;
    }
    this.sockets.add(socket);
    let done = false;
    const finish = (answered = false) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      // answered: what did not come is not in the index; otherwise a later page may ask again
      const unanswered: string[] = [];
      for (const id of ids)
        if (!this.known.has(id)) {
          if (answered) this.remember(id, null);
          else {
            this.asked.delete(id);
            unanswered.push(id);
          }
        }
      if (unanswered.length) this.failed(unanswered);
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
        socket.send(JSON.stringify(['REQ', sub, { ids, search: ANY, limit: Math.min(BATCH, ids.length) }]));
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
      if (frame[0] === 'EVENT' && validEvent(frame[2]) && wanted.has(frame[2].id) && showable(frame[2].kind))
        this.remember(frame[2].id, frame[2]);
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
