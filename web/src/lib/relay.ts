// NIP-50 client for the live subscription (docs/s5-design.md §5.3, §10.3).
// A browser WebSocket exposes only open / error / close(code) and messages, so failed
// upgrades (400 / 426 / 503) are not distinguishable and are all treated as "connection failed".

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

export type State = 'idle' | 'connecting' | 'syncing' | 'live' | 'backoff' | 'paused' | 'stopped' | 'failed';
export type StopReason = 'limit' | 'invalid' | 'unsupported' | 'mismatch' | 'unknown' | 'attempts' | 'visibility';

export type ClosedAction =
  | { type: 'complete' } // one-shot search finished (EOSE already seen)
  | { type: 'mismatch' } // that reason on a live REQ
  | { type: 'reconnect-now' }
  | { type: 'resubscribe' }
  | { type: 'retry' }
  | { type: 'pause' }
  | { type: 'stop'; reason: StopReason };

const LIMITS = new Set([
  'error: subscription limit',
  'error: client subscription limit',
  'error: connection subscription limit',
  'error: subscription memory limit',
  'error: subscription output limit'
]);

export const ONCE_REASON = 'live updates require live:true';

/** Classification of a CLOSED reason. `live` = the REQ asked for live:true. */
export function classifyClosed(reason: string, ctx: { live: boolean; eose: boolean }): ClosedAction {
  if (reason === ONCE_REASON) return ctx.live || !ctx.eose ? { type: 'mismatch' } : { type: 'complete' };
  if (reason.startsWith('error: connection lifetime reached')) return { type: 'reconnect-now' };
  if (reason.startsWith('error: live delivery interrupted')) return { type: 'resubscribe' };
  if (LIMITS.has(reason)) return { type: 'stop', reason: 'limit' };
  if (reason.startsWith('error: initial search worker unavailable')) return { type: 'retry' };
  if (reason.startsWith('rate-limited')) return { type: 'pause' };
  if (reason.startsWith('invalid:')) return { type: 'stop', reason: 'invalid' };
  if (reason.startsWith('unsupported:')) return { type: 'stop', reason: 'unsupported' };
  if (reason.startsWith('error:')) return { type: 'retry' };
  return { type: 'stop', reason: 'unknown' };
}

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

export interface LiveOptions {
  url: () => string;
  factory?: SocketFactory;
  maxLimit: () => number;
  maxSubId: () => number;
  maxMessage: () => number;
  /** A new event for the current subscription (already de-duplicated by id). */
  onEvent: (event: Nostr, phase: 'initial' | 'live') => void;
  /** EOSE for the current subscription. `recovery` is true after a reconnect. */
  onEose: (recovery: boolean) => void;
  onState: (state: State, info: { stop?: StopReason; attempt?: number; retryInMs?: number }) => void;
  onDropped?: () => void;
  /** Milliseconds to wait before a REQ may be sent (the shared per-IP request budget); answering 0 spends a token. */
  reqDelay?: () => number;
}

const WINDOW_MS = 10 * 60_000;
const MAX_ATTEMPTS = 8;
const PAUSE_MS = 60_000;
const MIN_REQ_GAP_MS = 1000;

export class LiveClient {
  private socket: Socket | null = null;
  private query: string | null = null;
  private version = 0;
  private subId: string | null = null;
  private eose = false;
  private everLive = false;
  private recovery = false;
  private seen = new Set<string>();
  private attempts: number[] = [];
  private timer: ReturnType<typeof setTimeout> | null = null;
  private reqTimer: ReturnType<typeof setTimeout> | null = null;
  private lastReq = 0;
  private state: State = 'idle';
  private streak = 0;
  private readonly factory: SocketFactory;

  constructor(private readonly o: LiveOptions) {
    this.factory = o.factory ?? browserSocket;
  }

  get current(): State {
    return this.state;
  }

  private set(state: State, info: { stop?: StopReason; attempt?: number; retryInMs?: number } = {}): void {
    this.state = state;
    this.o.onState(state, info);
  }

  /** Starts (or replaces) the live subscription for `query`, which must already contain live:true. */
  start(query: string, version: number, recovery = false): void {
    this.clearTimers();
    this.closeSub();
    this.query = query;
    this.version = version;
    this.seen.clear();
    // a start that follows a stop (hidden tab) is a recovery: it overlaps the gap like a reconnect
    this.recovery = recovery;
    this.everLive = false;
    if (this.state === 'stopped' || this.state === 'failed' || this.state === 'paused') this.set('idle');
    this.ensureSocket();
  }

  /** Manual restart after `stopped` / `failed` / attempts exhausted. */
  restart(): void {
    if (!this.query) return;
    this.attempts = [];
    this.clearTimers();
    this.closeSocket();
    this.ensureSocket();
  }

  stop(): void {
    this.clearTimers();
    this.closeSub();
    this.query = null;
    this.closeSocket();
    this.set('idle');
  }

  private closeSub(): void {
    if (this.socket && this.subId) {
      try {
        this.socket.send(JSON.stringify(['CLOSE', this.subId]));
      } catch {
        /* socket gone */
      }
    }
    this.subId = null;
    this.eose = false;
  }

  private closeSocket(): void {
    const s = this.socket;
    this.socket = null;
    if (s) {
      s.onopen = s.onmessage = s.onclose = s.onerror = null;
      try {
        s.close(1000);
      } catch {
        /* ignore */
      }
    }
  }

  private clearTimers(): void {
    if (this.timer) clearTimeout(this.timer);
    if (this.reqTimer) clearTimeout(this.reqTimer);
    this.timer = this.reqTimer = null;
  }

  private ensureSocket(): void {
    if (!this.query) return;
    if (this.socket) {
      this.sendReq();
      return;
    }
    this.set('connecting', { attempt: this.attempts.length });
    let socket: Socket;
    try {
      socket = this.factory(this.o.url());
    } catch {
      this.reconnect(this.backoff());
      return;
    }
    this.socket = socket;
    socket.onopen = () => {
      if (this.socket === socket) this.sendReq();
    };
    socket.onmessage = (data) => {
      if (this.socket === socket) this.message(data);
    };
    socket.onerror = () => {
      /* followed by close */
    };
    socket.onclose = (code) => {
      if (this.socket === socket) this.closed(code);
    };
  }

  private sendReq(): void {
    if (!this.socket || !this.query || this.subId) return;
    let wait = this.lastReq + MIN_REQ_GAP_MS - Date.now();
    // Only when the gap has passed: the callback takes a token when it answers 0.
    if (wait <= 0) wait = this.o.reqDelay?.() ?? 0;
    if (wait > 0) {
      if (!this.reqTimer)
        this.reqTimer = setTimeout(() => {
          this.reqTimer = null;
          this.sendReq();
        }, wait);
      return;
    }
    const subId = `argus-${this.version}-${Math.random().toString(36).slice(2, 10)}`.slice(0, this.o.maxSubId());
    const limit = this.recovery ? Math.min(this.o.maxLimit(), 50) : 0;
    const frame = JSON.stringify(['REQ', subId, { search: this.query, limit }]);
    if (frame.length > this.o.maxMessage()) {
      this.set('stopped', { stop: 'invalid' });
      return;
    }
    this.subId = subId;
    this.eose = false;
    this.lastReq = Date.now();
    this.set('syncing');
    this.socket.send(frame);
  }

  private message(data: string): void {
    let m: unknown;
    try {
      m = JSON.parse(data);
    } catch {
      return;
    }
    if (!Array.isArray(m) || typeof m[0] !== 'string') return;
    if (m[0] === 'EVENT' && m[1] === this.subId) {
      if (!validEvent(m[2])) {
        this.o.onDropped?.();
        return;
      }
      if (this.seen.has(m[2].id)) return;
      this.seen.add(m[2].id);
      if (this.seen.size > 5000) this.seen.delete(this.seen.values().next().value as string);
      this.o.onEvent(m[2], this.eose ? 'live' : 'initial');
    } else if (m[0] === 'EOSE' && m[1] === this.subId) {
      this.eose = true;
      this.everLive = true;
      this.streak = 0;
      this.set('live');
      this.o.onEose(this.recovery);
      this.recovery = true;
    } else if (m[0] === 'CLOSED' && m[1] === this.subId && typeof m[2] === 'string') {
      this.subId = null;
      this.onClosed(m[2]);
    }
  }

  private onClosed(reason: string): void {
    const action = classifyClosed(reason, { live: true, eose: this.eose });
    switch (action.type) {
      case 'reconnect-now':
        this.recovery = true;
        this.reconnect(Math.random() * 2000, false);
        break;
      case 'resubscribe':
        this.recovery = true;
        this.reconnect(this.backoff());
        break;
      case 'retry':
        this.reconnect(this.backoff());
        break;
      case 'pause':
        this.pause();
        break;
      case 'complete':
      case 'mismatch':
        this.set('failed', { stop: 'mismatch' });
        this.closeSocket();
        break;
      case 'stop':
        this.set(action.reason === 'limit' ? 'stopped' : 'failed', { stop: action.reason });
        this.closeSocket();
        break;
    }
  }

  private closed(code: number): void {
    this.socket = null;
    this.subId = null;
    if (!this.query) return;
    if (code === 1008) {
      this.pause();
      return;
    }
    if (this.everLive) this.recovery = true;
    this.reconnect(this.backoff());
  }

  private pause(): void {
    this.closeSocket();
    this.clearTimers();
    this.set('paused', { retryInMs: PAUSE_MS });
    this.timer = setTimeout(() => {
      this.timer = null;
      this.ensureSocket();
    }, PAUSE_MS);
  }

  private backoff(): number {
    const now = Date.now();
    this.attempts = this.attempts.filter((t) => now - t < WINDOW_MS);
    this.attempts.push(now);
    this.streak += 1;
    const base = Math.min(30_000, 1000 * 2 ** Math.min(this.streak - 1, 5));
    return base * (0.5 + Math.random() * 0.5);
  }

  /** One pending reconnect at most: a CLOSED followed by the 1001 of the same socket schedules once. */
  private reconnect(delay: number, counted = true): void {
    if (this.timer) return;
    this.closeSocket();
    if (counted && this.attempts.length > MAX_ATTEMPTS) {
      this.set('stopped', { stop: 'attempts' });
      return;
    }
    this.set('backoff', { attempt: this.attempts.length, retryInMs: Math.round(delay) });
    this.timer = setTimeout(() => {
      this.timer = null;
      this.ensureSocket();
    }, delay);
  }
}

/** One-shot NIP-50 search over WebSocket. Success = EVENT* EOSE then CLOSED "live updates require live:true". */
export function searchOnce(
  url: string,
  q: string,
  limit: number,
  factory: SocketFactory = browserSocket,
  timeoutMs = 10_000
): Promise<Nostr[]> {
  return new Promise((resolve, reject) => {
    const events: Nostr[] = [];
    const subId = `argus-once-${Math.random().toString(36).slice(2, 10)}`;
    let eose = false;
    let done = false;
    const socket = factory(url);
    const finish = (fn: () => void): void => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      socket.onclose = socket.onmessage = socket.onerror = null;
      try {
        socket.close(1000);
      } catch {
        /* ignore */
      }
      fn();
    };
    const timer = setTimeout(() => finish(() => reject(new Error('timeout'))), timeoutMs);
    socket.onopen = () => socket.send(JSON.stringify(['REQ', subId, { search: q, limit }]));
    socket.onerror = () => finish(() => reject(new Error('connection')));
    socket.onclose = () => finish(() => reject(new Error('closed')));
    socket.onmessage = (data) => {
      let m: unknown;
      try {
        m = JSON.parse(data);
      } catch {
        return;
      }
      if (!Array.isArray(m) || m[1] !== subId) return;
      if (m[0] === 'EVENT' && validEvent(m[2])) events.push(m[2]);
      else if (m[0] === 'EOSE') eose = true;
      else if (m[0] === 'CLOSED' && typeof m[2] === 'string') {
        const action = classifyClosed(m[2], { live: false, eose });
        if (action.type === 'complete') finish(() => resolve(events));
        else finish(() => reject(new Error(action.type === 'stop' ? action.reason : action.type)));
      }
    };
  });
}
