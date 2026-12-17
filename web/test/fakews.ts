// A scripted WebSocket for rx-nostr (its minimal IWebSocket interface): the test plays the relay.
import type { IWebSocket, IWebSocketConstructor } from 'rx-nostr';

type Listener = (event?: unknown) => void;

export class FakeWS implements IWebSocket {
  readyState = 0;
  sent: unknown[][] = [];
  closedWith: number | null = null;
  private listeners: Record<string, Listener[]> = { open: [], message: [], close: [] };

  constructor(readonly url: string) {}

  // `never`: any of rx-nostr's typed callbacks fits; the fake calls them with the event it builds
  addEventListener(method: string, callback: (event: never) => void): void {
    this.listeners[method]?.push(callback as Listener);
  }
  removeEventListener(method: string, callback: (event: never) => void): void {
    this.listeners[method] = (this.listeners[method] ?? []).filter((c) => c !== (callback as Listener));
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data) as unknown[]);
  }
  close(code = 1000): void {
    this.closedWith = code;
    this.readyState = 3;
  }

  private fire(method: string, event?: unknown): void {
    for (const c of [...(this.listeners[method] ?? [])]) c(event);
  }
  /** The server accepts the upgrade. */
  open(): void {
    this.readyState = 1;
    this.fire('open');
  }
  /** One frame from the server. */
  recv(...message: unknown[]): void {
    this.fire('message', { type: 'message', data: JSON.stringify(message) });
  }
  /** The server ends the socket (1001 = lifetime, idle, live park). */
  drop(code = 1001): void {
    this.readyState = 3;
    this.fire('close', { type: 'close', code, reason: '' });
  }
  /** REQ frames sent so far. */
  reqs(): unknown[][] {
    return this.sent.filter((m) => m[0] === 'REQ');
  }
}

/** A constructor that records every socket rx-nostr opens. */
export function fakeSockets(): { ctor: IWebSocketConstructor; sockets: FakeWS[] } {
  const sockets: FakeWS[] = [];
  const ctor = class extends FakeWS {
    constructor(url: string) {
      super(url);
      sockets.push(this);
    }
  };
  return { ctor, sockets };
}

export const ev = (n: number, createdAt = 1000 + n) => ({
  id: n.toString(16).padStart(64, '0'),
  pubkey: 'a'.repeat(64),
  created_at: createdAt,
  kind: 1,
  tags: [] as string[][],
  content: `c${n}`,
  sig: 'b'.repeat(128)
});

/** Frames of a one-shot answer: the events, then EOSE. */
export const answer = (id: string, events: unknown[]): unknown[][] => [
  ...events.map((e) => ['EVENT', id, e]),
  ['EOSE', id]
];

/**
 * A relay that answers every REQ by itself (the sockets open at once): `respond` gets the filter,
 * the subscription id and the REQ's number and returns the frames to send back (or a promise of
 * them, to hold an answer). `requests` records every REQ filter in order.
 */
export function relaySockets(
  respond: (filter: Record<string, unknown>, id: string, n: number) => unknown[][] | Promise<unknown[][]>
): { ctor: IWebSocketConstructor; sockets: FakeWS[]; requests: Record<string, unknown>[] } {
  const sockets: FakeWS[] = [];
  const requests: Record<string, unknown>[] = [];
  const ctor = class extends FakeWS {
    constructor(url: string) {
      super(url);
      sockets.push(this);
      queueMicrotask(() => this.open());
    }
    // a socket closed by the client (rx-nostr's idle close) reports its close like a browser
    override close(code = 1000): void {
      super.close(code);
      queueMicrotask(() => this.drop(code));
    }
    override send(data: string): void {
      super.send(data);
      const m = JSON.parse(data) as unknown[];
      if (m[0] !== 'REQ') return;
      const id = m[1] as string;
      const filter = m[2] as Record<string, unknown>;
      const n = requests.push(filter) - 1;
      void Promise.resolve(respond(filter, id, n)).then((frames) => {
        for (const f of frames) if (this.readyState === 1) this.recv(...f);
      });
    }
  };
  return { ctor, sockets, requests };
}
