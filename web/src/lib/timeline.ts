// NIP-50 over rx-nostr (docs/history/v3-ui-design.md §2): one forward REQ per search gives the initial
// results, EOSE, then live events on the same subscription. rx-nostr owns the socket, the
// reconnect backoff, the re-sent REQ (its lazy `since` is evaluated again) and CLOSE; this file owns
// what the page needs on top: which phase an event belongs to, what a CLOSED reason means, and
// older pages (`until`).
//
// Events are taken from the raw frames, in the order they arrived: rx-nostr's own event stream runs
// through an asynchronous verifier step, so its events can come after the EOSE that followed them
// and their phase (initial / live) would be wrong. The same `uniq` rule (first id wins) is applied
// to the frames here.

import {
  createRxBackwardReq,
  createRxForwardReq,
  createRxNostr,
  noopVerifier,
  type ConnectionState,
  type IWebSocket,
  type IWebSocketConstructor,
  type LazyFilter,
  type RxNostr
} from 'rx-nostr';
import { Subscription } from 'rxjs';
import { validEvent } from './relay';
import type { Day, Expr, Nostr } from './types';

export type State = 'idle' | 'connecting' | 'syncing' | 'live' | 'backoff' | 'paused' | 'stopped' | 'failed';
export type StopReason = 'limit' | 'invalid' | 'unsupported' | 'mismatch' | 'unknown' | 'attempts' | 'timeout';
export type Phase = 'initial' | 'live' | 'recovery';

/**
 * Reason the server gives after EOSE when a REQ does not stay open: relevance order or an `offset:`
 * page (a one-shot search). A newest-order REQ stays open until this client sends CLOSE.
 */
export const ONCE_REASON = 'live updates only in newest order without offset:';
/**
 * A newest-order search answered in full that the server could not keep open: no live slot was
 * left (`... subscription limit`) or its index is behind (`... search index behind`).
 */
export const UNAVAILABLE_PREFIX = 'live updates unavailable: ';
/** Why an answered search could not stay open: no live slot, the index behind, or too many live word prefixes. */
export type Unavailable = 'limit' | 'behind' | 'prefix';
const LIVE_UPDATES = 'live updates ';
/** On a reconnect the REQ asks again from this long before the newest post held; `uniq` drops the overlap. */
export const RESUME_OVERLAP_S = 600;
/** Automatic reconnects in a row before the page offers a manual one. */
export const MAX_RETRIES = 8;
/**
 * How long after it was written a post can still come into a search: the longest `until:-1h` (or
 * negated `since:-1h`), in seconds. The `since` of a REQ sent again goes back by it too, or it would
 * shut out posts that are yet to come. What a `feed:` holds is not known here.
 */
export function comesOfAge(e: Expr | null, negated = false): number {
  if (!e || e.type === 'raw') return 0;
  if (e.type === 'not') return comesOfAge(e.child, !negated);
  if (e.type !== 'predicate') return Math.max(0, ...e.children.map((c) => comesOfAge(c, negated)));
  const { type, value } = e.predicate;
  if (type !== (negated ? 'since' : 'until')) return 0;
  const day = value as Day;
  if (day.type !== 'relative') return 0;
  return parseInt(day.value.slice(1)) * { m: 60, h: 3600, d: 86400, w: 604800 }[day.value.at(-1) as 'm'];
}
const PAUSE_MS = 60_000;
/** Server-side capacity (not this client's rate): retried with the backoff, never paused. */
const CAPACITY = 'rate-limited: initial request capacity';
/** Spreads clients over time: a whole audience must not come back in the same second. */
const spread = (ms: number): number => Math.round(ms * (1 + Math.random() * 0.5));
/** A socket with no subscription on it is closed after this long (the next REQ opens a new one). */
export const IDLE_CLOSE_MS = 30_000;
/** The server closes a socket with 1008 when it sent too much (message rate, sizes): wait like rate-limited. */
const POLICY = 1008;
/**
 * The first results of a search must arrive within this long (connecting, reconnects and CLOSED
 * retries included; a rate-limit pause starts it again). After that the search fails with a retry
 * button instead of waiting silently.
 */
export const FIRST_EOSE_MS = 45_000;
/**
 * A subscription that stayed open this long after its EOSE was healthy: CLOSED retries count from
 * zero again. A server that answers and then closes again and again is backed off and given up on.
 */
export const STABLE_MS = 60_000;

const LIMITS = new Set([
  'error: subscription limit',
  'error: client subscription limit',
  'error: connection subscription limit',
  'error: subscription memory limit',
  'error: subscription output limit'
]);

export type ClosedAction =
  | { type: 'complete'; unavailable?: Unavailable }
  | { type: 'retry' }
  | { type: 'pause' }
  | { type: 'stop'; reason: StopReason };

/**
 * What a CLOSED reason means for a subscription. `eose` = its EOSE has arrived. Every reason that
 * starts with `live updates ` ends a search that was answered in full (relevance order, an `offset:`
 * page, an `until` in the past, or no live slot): a completion after EOSE, never before it.
 */
export function classifyClosed(reason: string, ctx: { eose: boolean }): ClosedAction {
  if (reason.startsWith(LIVE_UPDATES)) {
    if (!ctx.eose) return { type: 'stop', reason: 'mismatch' };
    if (!reason.startsWith(UNAVAILABLE_PREFIX)) return { type: 'complete' };
    const unavailable = reason.endsWith('index behind')
      ? 'behind'
      : reason.endsWith('prefix limit')
        ? 'prefix'
        : 'limit';
    return { type: 'complete', unavailable };
  }
  if (LIMITS.has(reason)) return { type: 'stop', reason: 'limit' };
  // every initial search slot of the server is taken (many clients came back at once): try again soon
  if (reason === CAPACITY) return { type: 'retry' };
  if (reason.startsWith('rate-limited')) return { type: 'pause' };
  if (reason.startsWith('invalid:')) return { type: 'stop', reason: 'invalid' };
  if (reason.startsWith('unsupported:')) return { type: 'stop', reason: 'unsupported' };
  // busy, index behind, initial worker unavailable, live delivery interrupted, ...
  if (reason.startsWith('error:')) return { type: 'retry' };
  return { type: 'stop', reason: 'unknown' };
}

export interface TimelineOptions {
  url: () => string;
  /** Test seam: a WebSocket constructor (rx-nostr's minimal interface). */
  websocketCtor?: IWebSocketConstructor;
  /** A new event of the current subscription (validated, de-duplicated by id). */
  onEvent: (event: Nostr, phase: Phase) => void;
  /** EOSE of the current subscription. `count` = events of this phase; `limit` = what was asked. */
  onEose: (info: { phase: Phase; count: number; limit: number }) => void;
  onState: (state: State, info: StateInfo) => void;
  /** The server asked this client to slow down (rate-limited CLOSED, close 1008): every request waits. */
  onPause?: (ms: number) => void;
  /** An event frame that failed validation was dropped. */
  onDropped?: () => void;
  /** Milliseconds to wait before a REQ may be sent (the shared request budget); answering 0 spends a token. */
  reqDelay?: () => number;
}

export interface StateInfo {
  stop?: StopReason;
  /** The relay's own words for `stop`: compared with the reasons the page knows, never shown. */
  closed?: string;
  retryInMs?: number;
  /** The search was answered but the server could not keep it open: no new posts will come. */
  unavailable?: Unavailable;
}

export interface Query {
  /** The executed expression (newest order; never with `live:`, which the server ignores). */
  search: string;
  limit: number;
  /**
   * Keep the subscription after EOSE. The server keeps every newest-order REQ open until CLOSE: a
   * search without it is closed by this client at its EOSE.
   */
  live: boolean;
  /** `comesOfAge` of the expression. */
  age?: number;
}

export class TimelineClient {
  private rx: RxNostr | null = null;
  private relay = '';
  private sub: Subscription | null = null;
  private side: Subscription | null = null;
  private query: Query | null = null;
  private subId: string | null = null;
  private generation = 0;
  private phase: Phase = 'initial';
  private eose = false;
  private count = 0;
  private newest = 0;
  /**
   * `since` may be sent: the first EOSE of this search was seen (or it resumes a list). Before that a
   * re-sent REQ must ask for the whole first page again, not only what came after the posts held.
   */
  private anchored = false;
  /** Close the subscription at its EOSE (not live, the switch went off, or the tab was hidden, while loading). */
  private closeAtEose = false;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private deadline: ReturnType<typeof setTimeout> | null = null;
  /** rx-nostr's connection state of the current client (null: no client). */
  private connState: ConnectionState | null = null;
  private state: State = 'idle';
  private retries = 0;
  /** Date.now() of the last EOSE (0: none in this subscription). */
  private eoseAt = 0;
  /** Ids delivered by the current subscription (rx-nostr's `uniq`: the first frame of an id wins). */
  private seen = new Set<string>();
  /** Older-page requests waiting for their EOSE, by subscription id. */
  private pages = new Map<string, { events: Nostr[]; settle: (error: PageError | null) => void }>();

  constructor(private readonly o: TimelineOptions) {}

  get current(): State {
    return this.state;
  }

  private set(state: State, info: StateInfo = {}): void {
    this.state = state;
    this.o.onState(state, info);
  }

  private client(): RxNostr {
    const url = this.o.url();
    // after its last reconnect attempt rx-nostr only queues what it is sent: build a new client
    const dead = this.connState === 'error' || this.connState === 'rejected';
    if (this.rx && this.relay === url && !dead) return this.rx;
    this.dropClient();
    this.relay = url;
    // rx-nostr retries every close code but 4000 at once with its backoff; a 1008 must wait a minute
    // instead. Our listener runs before rx-nostr's (it is added first), drops the client and rx-nostr
    // then sees itself terminated and does not retry.
    const Base = this.o.websocketCtor ?? (globalThis.WebSocket as unknown as IWebSocketConstructor);
    const policyClose = (): void => this.policyClose();
    const Ctor = class extends (Base as new (url: string) => IWebSocket) {
      constructor(u: string) {
        super(u);
        this.addEventListener('close', (e: unknown) => {
          if ((e as { code?: number } | undefined)?.code === POLICY) policyClose();
        });
      }
    } as unknown as IWebSocketConstructor;
    this.rx = createRxNostr({
      // the server checked every signature when it indexed the event; verifying again costs CPU only
      verifier: noopVerifier,
      skipFetchNip11: true, // the page reads NIP-11 itself
      // the socket closes 30 s after the last subscription ends (a one-shot search, a page, a pause).
      // 'lazy-keep' would reconnect after every server close, also the 300 s idle close of a socket
      // with nothing on it: an open tab would hold a socket forever.
      connectionStrategy: 'lazy',
      disconnectTimeout: IDLE_CLOSE_MS,
      // rx-nostr's backoff has no jitter: the first delay is drawn once per client (1–5 s) so that
      // the clients of a restarted serve do not all reconnect in the same second
      retry: { strategy: 'exponential', maxCount: MAX_RETRIES, initialDelay: 1000 + Math.round(Math.random() * 4000) },
      websocketCtor: Ctor
    });
    this.rx.setDefaultRelays([url]);
    this.side = new Subscription();
    this.side.add(this.rx.createConnectionStateObservable().subscribe(({ state }) => this.connection(state)));
    this.side.add(this.rx.createAllMessageObservable().subscribe((p) => this.frame(p.message as unknown[])));
    return this.rx;
  }

  private frame(m: unknown[]): void {
    const page = typeof m[1] === 'string' ? this.pages.get(m[1]) : undefined;
    if (page) {
      if (m[0] === 'EVENT' && validEvent(m[2])) page.events.push(m[2]);
      else if (m[0] === 'EOSE') page.settle(null);
      else if (m[0] === 'CLOSED') {
        const reason = String(m[2] ?? '');
        page.settle(new PageError(reason, classifyClosed(reason, { eose: false })));
      }
      return;
    }
    if (m[1] !== this.subId || this.subId === null) return;
    if (m[0] === 'EVENT') this.onFrameEvent(m[2]);
    else if (m[0] === 'EOSE') this.onEose();
    else if (m[0] === 'CLOSED') this.onClosed(String(m[2] ?? ''));
  }

  private onFrameEvent(v: unknown): void {
    if (!validEvent(v)) {
      this.o.onDropped?.();
      return;
    }
    if (this.seen.has(v.id)) return;
    this.seen.add(v.id);
    if (this.seen.size > 20_000) this.seen.delete(this.seen.values().next().value as string);
    this.count += 1;
    // a post dated in the future (the server takes up to 15 min) must not move `since` past now
    const at = Math.min(v.created_at, Math.floor(Date.now() / 1000));
    if (at > this.newest) this.newest = at;
    this.o.onEvent(v, this.eose ? 'live' : this.phase);
  }

  private connection(state: ConnectionState): void {
    this.connState = state;
    // the socket failed: pages waiting on it end now ("接続できませんでした", retry by hand) instead
    // of at their timeout
    if (state === 'waiting-for-retrying' || state === 'error' || state === 'rejected')
      for (const page of [...this.pages.values()]) page.settle(new PageError('unreachable', { type: 'retry' }));
    // only an outstanding forward REQ moves the state: an older page on a new or reconnected socket
    // must not turn a stopped or one-shot timeline into "syncing"
    if (!this.query || this.subId === null) return;
    switch (state) {
      case 'connecting':
      case 'retrying':
        this.set('connecting');
        break;
      case 'connected':
        // rx-nostr re-sends the REQ right after this: what arrives until EOSE fills the gap
        if (this.eose) {
          this.phase = 'recovery';
          this.eose = false;
          this.count = 0;
        }
        this.retries = 0;
        this.set('syncing');
        break;
      case 'waiting-for-retrying':
        this.retries += 1;
        this.set('backoff');
        break;
      case 'error':
        this.subId = null;
        this.set('stopped', { stop: 'attempts' });
        break;
      case 'rejected':
        this.subId = null;
        this.set('failed', { stop: 'unknown' });
        break;
      default:
        break;
    }
  }

  /** Starts (or replaces) the subscription. `resume` asks only from shortly before `since` (a tab coming back). */
  start(query: Query, resume?: { since: number }): void {
    this.stopSub();
    // an explicit search does not wait for rx-nostr's next reconnect attempt (up to minutes away)
    if (this.connState === 'waiting-for-retrying') this.dropClient();
    this.query = query;
    this.generation += 1;
    this.phase = resume ? 'recovery' : 'initial';
    this.eose = false;
    this.count = 0;
    this.newest = resume?.since ?? 0;
    this.anchored = resume !== undefined;
    this.closeAtEose = !query.live;
    this.retries = 0;
    this.eoseAt = 0;
    // resuming the same list: what the page already holds is neither new nor counted toward `limit`
    if (!resume) this.seen.clear();
    this.send(this.generation);
  }

  private send(generation: number): void {
    if (generation !== this.generation || !this.query) return;
    const wait = this.o.reqDelay?.() ?? 0;
    if (wait > 0) {
      this.later(wait, () => this.send(generation));
      return;
    }
    const q = this.query;
    const rx = this.client();
    if (this.phase === 'initial' && !this.deadline) {
      this.deadline = setTimeout(() => {
        this.deadline = null;
        if (generation !== this.generation || this.eose) return;
        this.stopSub();
        this.dropClient();
        this.set('failed', { stop: 'timeout' });
      }, FIRST_EOSE_MS);
    }
    const req = createRxForwardReq(`argus-${generation}`);
    this.subId = `argus-${generation}:0`;
    const filter: LazyFilter = {
      search: q.search,
      limit: q.limit,
      // evaluated again for every REQ rx-nostr re-sends after a reconnect; until a post is held the
      // REQ has no `since` at all (undefined is dropped from the JSON; 0 would be sent as since:0)
      since: (() =>
        this.anchored && this.newest > 0
          ? Math.max(0, this.newest - RESUME_OVERLAP_S - (q.age ?? 0))
          : undefined) as unknown as () => number
    };
    // the subscription lives as long as this is subscribed; events are read from the frames
    this.sub = rx.use(req).subscribe();
    this.set('syncing');
    req.emit(filter);
  }

  private onEose(): void {
    if (!this.query) return;
    const phase = this.phase;
    const generation = this.generation;
    this.clearDeadline();
    this.eose = true;
    this.anchored = true;
    this.phase = 'live';
    // CLOSED retries count again only once the subscription stays open (STABLE_MS): an EOSE alone
    // is not health when every one is followed by a CLOSED
    this.eoseAt = Date.now();
    this.o.onEose({ phase, count: this.count, limit: this.query.limit });
    this.count = 0;
    // the page started something else from its EOSE handler
    if (generation !== this.generation) return;
    if (this.closeAtEose) {
      this.stop();
      return;
    }
    this.set('live');
  }

  /** The current REQ keeps receiving new posts after its EOSE. */
  get keeps(): boolean {
    return this.query !== null && this.query.live && !this.closeAtEose;
  }

  /** Close the subscription at its EOSE instead of now (the first results are still coming). */
  finishAtEose(): void {
    if (!this.query) return;
    if (this.eose) this.stop();
    else this.closeAtEose = true;
  }

  /** Undoes `finishAtEose` before the EOSE (also of a search that started without live). */
  keepAfterEose(): void {
    if (!this.query) return;
    this.query = { ...this.query, live: true };
    this.closeAtEose = false;
  }

  private clearDeadline(): void {
    if (this.deadline) clearTimeout(this.deadline);
    this.deadline = null;
  }

  private onClosed(reason: string): void {
    const q = this.query;
    if (!q) return;
    const generation = this.generation;
    const action = classifyClosed(reason, { eose: this.eose });
    // rx-nostr has already forgotten the subscription: a retry sends a new REQ
    this.sub?.unsubscribe();
    this.sub = null;
    switch (action.type) {
      case 'complete':
        this.subId = null;
        this.clearDeadline();
        this.set('idle', action.unavailable ? { unavailable: action.unavailable } : {});
        break;
      case 'retry': {
        if (this.eose && Date.now() - this.eoseAt >= STABLE_MS) this.retries = 0;
        this.retries += 1;
        if (this.retries > MAX_RETRIES) {
          this.subId = null;
          this.clearDeadline();
          this.set('stopped', { stop: 'attempts' });
          break;
        }
        // full jitter: retries of many clients after one busy moment spread over the whole window
        const delay = Math.min(30_000, 2000 * 2 ** Math.min(this.retries - 1, 4)) * (0.25 + Math.random() * 0.75);
        this.set('backoff', { retryInMs: Math.round(delay) });
        this.resumeAfter(delay, generation);
        break;
      }
      case 'pause':
        {
          // the pause has its own countdown; the first-results deadline starts again after it
          this.clearDeadline();
          const wait = spread(PAUSE_MS);
          this.o.onPause?.(wait);
          this.set('paused', { retryInMs: wait });
          this.resumeAfter(wait, generation);
        }
        break;
      case 'stop':
        this.subId = null;
        this.clearDeadline();
        this.set(action.reason === 'limit' ? 'stopped' : 'failed', { stop: action.reason, closed: reason });
        break;
    }
  }

  /** The server closed the socket for policy (1008): no reconnect for a minute, then the REQ again. */
  private policyClose(): void {
    const generation = this.generation;
    const active = this.query !== null && this.subId !== null;
    this.dropClient();
    const wait = spread(PAUSE_MS);
    // also when only an older page was waiting: no request goes out during the pause
    this.o.onPause?.(wait);
    if (!active) return;
    this.clearDeadline();
    this.set('paused', { retryInMs: wait });
    this.resumeAfter(wait, generation);
  }

  /** Sends the REQ again after `delay`, as a recovery when the initial results were already seen. */
  private resumeAfter(delay: number, generation: number): void {
    this.later(delay, () => {
      if (generation !== this.generation) return;
      if (this.eose || this.phase === 'live') this.phase = 'recovery';
      this.eose = false;
      // the first results resumed: what already arrived of them still counts toward `limit`
      if (this.phase !== 'initial') this.count = 0;
      this.send(generation);
    });
  }

  private later(ms: number, fn: () => void): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = null;
      fn();
    }, ms);
  }

  /** Manual reconnect after `stopped` / `failed`. */
  restart(): void {
    const q = this.query;
    if (!q) return;
    this.start(q, this.newest > 0 ? { since: this.newest } : undefined);
  }

  /** The newest created_at held by the current subscription (0 = none). */
  get newestSeen(): number {
    return this.newest;
  }

  private stopSub(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    this.clearDeadline();
    // unsubscribing a forward REQ sends CLOSE
    this.sub?.unsubscribe();
    this.sub = null;
    this.subId = null;
  }

  stop(): void {
    this.generation += 1;
    this.stopSub();
    this.query = null;
    this.set('idle');
  }

  /**
   * One page as a one-shot REQ: an older page of the newest order (`until` the oldest created_at
   * shown, inclusive; the caller drops ids it holds) or a relevance page (`until` null, the page
   * in `search` as `offset:`). Resolves with the events at EOSE. The server answers within its
   * admission wait (10 s) and search budget (5 s): the default timeout leaves room for both.
   */
  page(search: string, until: number | null, limit: number, timeoutMs = 20_000): Promise<Nostr[]> {
    // a page does not wait for rx-nostr's next reconnect attempt (up to minutes away) either; a live
    // subscription keeps its own backoff
    if (this.connState === 'waiting-for-retrying' && this.subId === null) this.dropClient();
    const rx = this.client();
    const id = `argus-page-${Math.random().toString(36).slice(2, 10)}`;
    const subId = `${id}:0`;
    return new Promise((resolve, reject) => {
      const events: Nostr[] = [];
      let sub: Subscription | null = null;
      const settle = (error: PageError | null): void => {
        if (!this.pages.has(subId)) return;
        this.pages.delete(subId);
        clearTimeout(timer);
        // a backward REQ is closed by rx-nostr at EOSE; unsubscribing covers the other endings
        sub?.unsubscribe();
        if (error) reject(error);
        else resolve(events);
      };
      const timer = setTimeout(() => settle(new PageError('timeout', { type: 'retry' })), timeoutMs);
      this.pages.set(subId, { events, settle });
      const req = createRxBackwardReq(id);
      sub = rx.use(req).subscribe();
      req.emit(until === null ? { search, limit } : { search, until, limit });
      req.over();
    });
  }

  /** Forgets the rx-nostr client (no retries); the next REQ builds a new one. */
  private dropClient(): void {
    this.sub?.unsubscribe();
    this.sub = null;
    this.subId = null;
    for (const page of [...this.pages.values()]) page.settle(new PageError('disposed', { type: 'retry' }));
    this.side?.unsubscribe();
    this.side = null;
    this.rx?.dispose();
    this.rx = null;
    this.relay = '';
    this.connState = null;
  }

  dispose(): void {
    this.stopSub();
    this.dropClient();
  }
}

export class PageError extends Error {
  constructor(
    readonly reason: string,
    readonly action: ClosedAction
  ) {
    super(reason);
  }
}
