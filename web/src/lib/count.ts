// NIP-45 COUNT of a search (docs/history/v3-ui-design.md §4). rx-nostr has no COUNT, so this keeps its
// own small socket to the same relay: opened on the first count, closed when it has been idle for
// a while. The server answers an approximate count (`{"count": N, "approximate": true}`).

import type { IWebSocket, IWebSocketConstructor } from 'rx-nostr';

export interface Total {
  count: number;
  approximate: boolean;
}

/** The relay refused the COUNT (CLOSED with this reason), or no answer came. */
export class CountError extends Error {}

const IDLE_MS = 30_000;
const OPEN = 1;

interface Waiting {
  resolve: (total: Total) => void;
  reject: (error: CountError) => void;
  timer: ReturnType<typeof setTimeout>;
}

export class CountClient {
  private ws: IWebSocket | null = null;
  private queue: string[] = [];
  private waiting = new Map<string, Waiting>();
  private idle: ReturnType<typeof setTimeout> | null = null;
  private next = 0;

  constructor(
    private readonly url: () => string,
    private readonly ctor: IWebSocketConstructor = globalThis.WebSocket as unknown as IWebSocketConstructor
  ) {}

  /** Counts what `search` matches. Rejects with CountError on CLOSED, a closed socket or a timeout. */
  count(search: string, timeoutMs = 15_000): Promise<Total> {
    this.next += 1;
    const id = `count-${this.next}`;
    return new Promise<Total>((resolve, reject) => {
      const timer = setTimeout(() => this.settle(id, new CountError('timeout')), timeoutMs);
      this.waiting.set(id, { resolve, reject, timer });
      this.send(JSON.stringify(['COUNT', id, { search }]));
    });
  }

  private send(frame: string): void {
    if (this.idle) clearTimeout(this.idle);
    this.idle = null;
    const ws = this.socket();
    if (ws.readyState === OPEN) ws.send(frame);
    else this.queue.push(frame);
  }

  private socket(): IWebSocket {
    if (this.ws) return this.ws;
    const ws = new this.ctor(this.url());
    this.ws = ws;
    ws.addEventListener('open', () => {
      for (const frame of this.queue.splice(0)) ws.send(frame);
    });
    ws.addEventListener('message', (e: { data: unknown }) => this.message(e.data));
    ws.addEventListener('close', () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.queue = [];
      for (const id of [...this.waiting.keys()]) this.settle(id, new CountError('closed'));
    });
    return ws;
  }

  private message(data: unknown): void {
    let m: unknown;
    try {
      m = JSON.parse(String(data));
    } catch {
      return;
    }
    if (!Array.isArray(m) || typeof m[1] !== 'string' || !this.waiting.has(m[1])) return;
    const body = m[2] as { count?: unknown; approximate?: unknown } | undefined;
    if (m[0] === 'COUNT' && typeof body?.count === 'number' && Number.isSafeInteger(body.count) && body.count >= 0)
      this.settle(m[1], { count: body.count, approximate: body.approximate === true });
    else if (m[0] === 'CLOSED') this.settle(m[1], new CountError(String(m[2] ?? '')));
  }

  private settle(id: string, outcome: Total | CountError): void {
    const w = this.waiting.get(id);
    if (!w) return;
    this.waiting.delete(id);
    clearTimeout(w.timer);
    if (outcome instanceof CountError) w.reject(outcome);
    else w.resolve(outcome);
    if (this.waiting.size === 0 && this.ws && !this.idle) {
      const ws = this.ws;
      this.idle = setTimeout(() => {
        this.idle = null;
        if (this.ws === ws && this.waiting.size === 0) this.close();
      }, IDLE_MS);
    }
  }

  private close(): void {
    const ws = this.ws;
    this.ws = null;
    this.queue = [];
    ws?.close();
  }

  dispose(): void {
    if (this.idle) clearTimeout(this.idle);
    this.idle = null;
    for (const id of [...this.waiting.keys()]) this.settle(id, new CountError('disposed'));
    if (this.idle) clearTimeout(this.idle);
    this.idle = null;
    this.close();
  }
}
