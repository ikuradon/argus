// Search controller: one "search version" binds search, paging, retries, export and live frames
// (docs/history/s5-design.md §10.2, §10.3). Every await re-checks the version before touching state.
// Newest order runs over one NIP-50 REQ that stays open (docs/history/v3-ui-design.md §2); relevance order
// is one-shot REQs, one per page with `offset:` (§5). Searches never use the HTTP API; only the
// parse (chips, form) does.

import { showable } from './kinds';
import { ApiError, loadLimitation, parseQuery } from './api';
import { applyForm, toForm, type FormModel } from './form';
import { PageError, TimelineClient, type Phase, type State, type StateInfo, type StopReason } from './timeline';
import type { IWebSocketConstructor } from 'rx-nostr';
import { RateGate } from './ratelimit';
import { forHttp, hasLive, hasOffset, liveFits, offsetOf, pageSearch, sortOf, utf8ToUtf16, withLive } from './queryops';
import { serialize } from './serialize';
import { resolveDates, resolveDatesMapped } from './dates';
import { GRAMMAR } from './storage';
import { CountClient, type Total } from './count';
import { CLOSED_TEXT, showCode, type Shown } from './messages';
import type { Expr, Hit, Limitation, Nostr } from './types';

/** The server's depth (`offset:` + limit stay below it): the most a relevance search can list. */
export const MAX_HITS = 1000;
/** Posts the newest-order list holds (initial, older pages and live); the oldest fall off the end. */
export const MAX_LIST = 1000;
export const MAX_FRESH = 500;
/** Estimated bytes the page keeps for not-yet-shown live posts; older ones are dropped (and reported). */
export const MAX_FRESH_BYTES = 16 * 1024 * 1024;
export const AUTO_RETRIES = 2;
export const LONG_RETRY_MS = 30_000;
/** A rate-limited REQ: the relay asks for a minute (like the timeline's pause). */
const CLOSED_PAUSE_MS = 60_000;

/** Fixed relay CLOSED reasons -> the API error code and status they correspond to. */
const CLOSED_CODES: Record<string, [string, number]> = {
  'rate-limited: retry later': ['rate_limited', 429],
  'rate-limited: client table full': ['rate_limited', 429],
  'rate-limited: initial request capacity': ['busy', 503],
  'error: search busy': ['busy', 503],
  'error: initial search busy': ['busy', 503],
  'error: initial search worker unavailable': ['busy', 503],
  'error: search unavailable': ['search_unavailable', 503],
  'error: search index behind': ['search_index_behind', 503],
  'error: snapshot unavailable': ['snapshot_unavailable', 503],
  'error: subscription limit': ['busy', 503],
  'error: client subscription limit': ['busy', 503],
  'error: connection subscription limit': ['busy', 503],
  'error: subscription memory limit': ['busy', 503],
  'error: query too expensive': ['query_too_expensive', 422],
  'error: result too large': ['result_too_large', 422],
  'unsupported: search mode': ['unsupported_mode', 422],
  'unsupported: has:zap requires zap receipts': ['unsupported_has_zap', 422],
  'invalid: query syntax': ['syntax', 400],
  'invalid: positive query term required': ['positive_required', 400],
  'invalid: query term has no tokens': ['empty_analysis', 400],
  'invalid: query value or limit': ['invalid_value', 400],
  'invalid: since: and until: take a date as YYYY-MM-DD (JST)': ['invalid_date', 400],
  'invalid: NIP-05 could not be resolved': ['nip05_unresolved', 422]
};

/**
 * A page REQ that ended without EOSE, as the API error the HTTP search would have given: the same
 * texts, automatic retries and countdowns. Unknown reasons are classed by their prefix and never
 * shown verbatim.
 */
export function closedError(e: PageError): ApiError {
  if (e.reason === 'timeout')
    return new ApiError(408, 'request_timeout', undefined, undefined, showCode('request_timeout', 408));
  // the socket ended under the page (the server closes it on purpose when busy, out of request
  // budget, at its lifetime or on shutdown): retried automatically like a busy answer, each try on
  // a fresh socket; shown as a connection failure if it keeps failing
  if (e.reason === 'unreachable')
    return new ApiError(503, undefined, undefined, undefined, { title: '接続できませんでした。', retry: 'manual' });
  const known = CLOSED_CODES[e.reason];
  const [code, status] = known ??
    ([
      [undefined, e.reason.startsWith('rate-limited:') ? 429 : 0],
      [undefined, e.reason.startsWith('error:') ? 503 : 0],
      [undefined, e.reason.startsWith('unsupported:') ? 422 : 0],
      [undefined, e.reason.startsWith('invalid:') ? 400 : 0]
    ].find(([, s]) => s !== 0) as [undefined, number] | undefined) ?? [undefined, 0];
  return new ApiError(status, code, undefined, status === 429 ? CLOSED_PAUSE_MS : undefined, showCode(code, status));
}

export interface ErrorView extends Shown {
  code?: string;
  status?: number;
  retryInMs?: number;
}
export interface ParseView {
  ast: Expr | null;
  canonical: string;
  warnings: string[];
  error: ErrorView | null;
  /** UTF-16 range of the error inside the input. */
  span: { start: number; end: number } | null;
}

type Status = 'idle' | 'loading' | 'ready' | 'error';

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) return reject(new DOMException('aborted', 'AbortError'));
    const t = setTimeout(resolve, ms);
    signal.addEventListener(
      'abort',
      () => {
        clearTimeout(t);
        reject(new DOMException('aborted', 'AbortError'));
      },
      { once: true }
    );
  });
}

export class Controller {
  input = $state('');
  parse = $state<ParseView>({ ast: null, canonical: '', warnings: [], error: null, span: null });
  status = $state<Status>('idle');
  error = $state<ErrorView | null>(null);
  hits = $state<Hit[]>([]);
  ended = $state(false);
  notice = $state<string | null>(null);
  /** Relevance order: the server's depth (MAX_HITS) is reached; no further page. */
  capped = $state(false);
  limit = $state(20);
  limitation = $state<Limitation | null>(null);
  nip11Ok = $state(true);
  /** Newest order keeps the REQ open after EOSE and shows new posts (the only live switch). */
  keepLive = $state(true);
  /** The executed search is the newest-order REQ (false: relevance over HTTP). */
  timeline = $state(false);
  liveState = $state<State>('idle');
  liveStop = $state<StopReason | null>(null);
  liveNote = $state<string | null>(null);
  /** New posts held back while the reader is scrolled down ("新着 N 件"). */
  fresh = $state<Nostr[]>([]);
  /** The reader is at the top of the list: new posts go straight into it. */
  atTop = true;
  gapUncertain = $state(false);
  dropped = $state(0);
  /** Newest order: older posts may exist below the list (a page came back full). */
  olderLeft = $state(false);
  /** NIP-45 COUNT of the executed search ("約 N 件"); null until answered or when it failed. */
  total = $state<Total | null>(null);
  executedQuery = $state('');
  /** Counts executions (searches and live switches); the share hash is rewritten on each, even for the same text. */
  executions = $state(0);
  retrying = $state<{ inMs: number; attempt: number } | null>(null);
  busyMore = $state(false);
  /** Live posts were dropped (count or byte budget): the list may be incomplete. */
  freshTruncated = $state(false);
  /** Milliseconds an explicit action is held back by a server-requested pause (0 = not held). */
  held = $state(0);
  /** Absolute end (ms since the epoch) of the server-requested pause; the UI counts down to it. Display only. */
  pauseUntil = $state(0);
  /** Version of the input text the current `parse` answers; the chips and the form are only valid when equal to `inputVersion`. */
  inputVersion = $state(0);
  parsedAt = $state(-1);

  private version = 0;
  private freshBytes = 0;
  private abort = new AbortController();
  private parseAbort: AbortController | null = null;
  private parseTimer: ReturnType<typeof setTimeout> | null = null;
  /** Relevance order: the next page's `offset:` (results the server ranked before it). */
  private relOffset = 0;
  private executedAst: Expr | null = null;
  private lock = false;
  readonly gate: RateGate;
  private live: TimelineClient;
  private counter: CountClient;
  composing = false;

  constructor(
    opts: {
      websocketCtor?: IWebSocketConstructor;
      /** Test seam for the COUNT socket (default: `websocketCtor`). */
      countWebsocketCtor?: IWebSocketConstructor;
      gate?: RateGate;
      wsUrl?: () => string;
    } = {}
  ) {
    this.gate = opts.gate ?? new RateGate();
    this.gate.onPause = (until) => {
      this.pauseUntil = until;
    };
    const wsUrl = opts.wsUrl ?? (() => `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/`);
    this.counter = new CountClient(wsUrl, opts.countWebsocketCtor ?? opts.websocketCtor);
    this.live = new TimelineClient({
      url: wsUrl,
      ...(opts.websocketCtor ? { websocketCtor: opts.websocketCtor } : {}),
      onEvent: (e, phase) => this.onTimelineEvent(e, phase),
      onEose: (info) => this.onTimelineEose(info),
      onState: (s, info) => this.onTimelineState(s, info),
      // the server said rate-limited: every request waits, and the page shows the same countdown as for a 429
      onPause: (ms) => this.gate.pause(ms),
      onDropped: () => {
        this.dropped += 1;
      },
      reqDelay: () => {
        const wait = this.gate.delay('user');
        if (wait > 0) return Math.max(50, wait);
        this.gate.take('user');
        return 0;
      }
    });
  }

  async init(): Promise<void> {
    const r = await loadLimitation();
    this.limitation = r.limitation;
    this.nip11Ok = r.ok;
    this.limit = Math.min(this.limit, r.limitation.max_limit);
  }

  // ---- draft input and parse -------------------------------------------------------------

  setInput(text: string): void {
    this.input = text;
    this.inputVersion += 1;
    if (this.parseTimer) clearTimeout(this.parseTimer);
    if (this.composing) return;
    this.parseTimer = setTimeout(() => {
      this.parseTimer = null;
      void this.parseNow('background');
    }, 400);
  }

  private typedSpan(
    sent: string,
    span: { start: number; end: number },
    back: (i: number, end?: boolean) => number
  ): { start: number; end: number } {
    const s = this.spanToUtf16(sent, span);
    return { start: back(s.start), end: back(s.end, true) };
  }

  private spanToUtf16(text: string, span: { start: number; end: number }): { start: number; end: number } {
    return { start: utf8ToUtf16(text, span.start), end: utf8ToUtf16(text, span.end) };
  }

  /** Parses the current draft. Stale answers (input changed meanwhile) are dropped. */
  async parseNow(priority: 'user' | 'background'): Promise<ParseView | null> {
    const text = this.input;
    const at = this.inputVersion;
    if (text.trim() === '') {
      this.parse = { ast: null, canonical: '', warnings: [], error: null, span: null };
      this.parsedAt = at;
      return this.parse;
    }
    this.parseAbort?.abort();
    const ctl = (this.parseAbort = new AbortController());
    // relative date words (grammar 2) are resolved here; the server takes days only
    const resolved = resolveDatesMapped(text);
    const sent = resolved.text;
    try {
      await this.waitGate(priority, ctl.signal);
      const r = await parseQuery(sent, ctl.signal);
      if (at !== this.inputVersion) return null;
      if (r.grammar_version !== GRAMMAR)
        throw new ApiError(0, 'grammar_version', undefined, undefined, {
          title: 'サーバの検索文法の版がこの画面と合いません。',
          retry: 'none'
        });
      this.parse = { ast: r.ast, canonical: r.canonical, warnings: r.warnings, error: null, span: null };
      this.parsedFor = text;
      this.parsedAt = at;
      return this.parse;
    } catch (e) {
      if (ctl.signal.aborted || at !== this.inputVersion) return null;
      if (e instanceof ApiError) {
        if (e.status === 429) this.gate.pause(e.retryAfterMs ?? 10_000);
        this.parse = {
          ast: null,
          canonical: '',
          warnings: [],
          // the server's position is in the resolved text: map it back to what was typed
          span: e.span ? this.typedSpan(sent, e.span, resolved.back) : null,
          error: { ...e.shown, ...(e.code ? { code: e.code } : {}), status: e.status }
        };
        this.parsedAt = at;
        return this.parse;
      }
      return null;
    }
  }

  private async waitGate(priority: 'user' | 'background', signal: AbortSignal): Promise<void> {
    for (;;) {
      if (this.gate.take(priority)) {
        this.held = 0;
        return;
      }
      const wait = this.gate.delay(priority);
      if (priority === 'user' && wait > 1000) this.held = wait;
      try {
        await sleep(Math.max(50, wait), signal);
      } catch (e) {
        this.held = 0;
        throw e;
      }
    }
  }

  // ---- search ------------------------------------------------------------------------------

  /**
   * The only way to change the search version: aborts what the old version owned (fetches, timers
   * via the abort signal), releases the paging lock and the retry banner, and never leaves
   * "loading" behind for a search that was cut off.
   */
  private bumpVersion(): number {
    this.version += 1;
    this.abort.abort();
    this.abort = new AbortController();
    this.lock = false;
    this.moreRun = null;
    this.busyMore = false;
    this.retrying = null;
    this.held = 0;
    if (this.status === 'loading') this.status = this.hits.length > 0 ? 'ready' : 'idle';
    return this.version;
  }

  /** Runs one operation with a total auto-retry budget (429/503/408 mixed). */
  private async op<T>(
    version: number,
    priority: 'user' | 'background',
    fn: (signal: AbortSignal) => Promise<T>
  ): Promise<T> {
    const signal = this.abort.signal;
    let retries = 0;
    for (;;) {
      await this.waitGate(priority, signal);
      if (version !== this.version) throw new DOMException('stale', 'AbortError');
      try {
        const out = await fn(signal);
        if (version !== this.version) throw new DOMException('stale', 'AbortError');
        this.retrying = null;
        return out;
      } catch (e) {
        if (signal.aborted || version !== this.version) throw new DOMException('stale', 'AbortError');
        if (!(e instanceof ApiError)) throw e;
        if (e.status === 429) this.gate.pause(e.retryAfterMs ?? 10_000);
        const transient = e.status === 429 || e.status === 503 || e.status === 408;
        const wait = e.retryAfterMs ?? (e.status === 503 ? 1000 * 2 ** retries : 3000);
        if (!transient || retries >= AUTO_RETRIES || wait > LONG_RETRY_MS) {
          this.retrying = null;
          throw e;
        }
        retries += 1;
        this.retrying = { inMs: wait, attempt: retries };
        // jitter only adds to the wait: the server's Retry-After is a lower bound
        await sleep(wait + wait * Math.random() * 0.1, signal);
      }
    }
  }

  private fail(e: unknown): void {
    if (e instanceof DOMException && e.name === 'AbortError') return;
    if (e instanceof ApiError) {
      this.error = { ...e.shown, ...(e.code ? { code: e.code } : {}), status: e.status };
    } else {
      this.error = { title: '予期しないエラーが起きました。', retry: 'manual' };
    }
    this.status = 'error';
  }

  /** Explicit search (Enter / button / saved search). The draft becomes the executed query. */
  async search(): Promise<void> {
    const version = this.bumpVersion();
    // what runs is what the box shows: relative date words become JST days at submit
    const resolved = resolveDates(this.input);
    if (resolved !== this.input) {
      this.input = resolved;
      this.inputVersion += 1;
    }
    const text = this.input;
    this.status = 'loading';
    this.error = null;
    this.notice = null;
    this.liveBlocked = null;
    this.liveAfterLoad = false;
    this.pageUntil = 0;
    this.total = null;
    this.live.stop();
    this.timeline = false;
    this.fresh = [];
    this.freshBytes = 0;
    this.gapUncertain = false;
    this.freshTruncated = false;
    this.olderLeft = false;
    this.ended = false;
    this.capped = false;
    this.relOffset = 0;
    try {
      if (this.parseTimer) {
        clearTimeout(this.parseTimer);
        this.parseTimer = null;
      }
      let view: ParseView | null =
        this.parse.ast && this.parse.canonical !== '' && this.parsedFor === text ? this.parse : null;
      if (!view) view = await this.parseNow('user');
      if (version !== this.version) return;
      if (!view || !view.ast) {
        this.error = view?.error ?? { title: '検索語を入力してください。', retry: 'none' };
        this.status = 'error';
        return;
      }
      // `live:` written in the box sets the switch; the executed expression never carries it
      const typed = findLive(view.ast);
      if (typed !== null) this.keepLive = typed;
      const ast = withLive(view.ast, false);
      this.executedAst = ast;
      if (!ast || !forHttp(ast)) {
        this.status = 'error';
        this.error = { title: '検索語を入力してください（リアルタイムの指定だけでは検索できません）。', retry: 'none' };
        return;
      }
      this.executedQuery = serialize(ast);
      this.executions += 1;
      // the total is asked once the search itself has gone out and answered (it must not take the
      // request budget before the search does)
      this.countFor = version;
      if (sortOf(ast) === 'newest') {
        this.timeline = true;
        this.hits = [];
        this.startTimeline(version);
        return;
      }
      // relevance order: one-shot REQ pages; a typed `offset:` is where the list starts
      this.hits = [];
      this.relOffset = offsetOf(ast);
      await this.relevancePage(version, true);
      this.startCount(version);
    } catch (e) {
      this.fail(e);
    }
  }

  /**
   * Relevance order: one page as a one-shot REQ from `relOffset` (v3 §5). The server may skip
   * results it rechecks away and fill from further down, so pages can overlap: ids already shown
   * are dropped. Returns how many posts were added.
   */
  private async relevancePage(version: number, first: boolean): Promise<number> {
    const start = this.relOffset;
    const ask = Math.min(this.limit, MAX_HITS - start);
    const text = pageSearch(this.executedAst, start);
    if (text === null) {
      // ` offset:N` would take the expression over the length limit: no further page
      this.olderLeft = false;
      this.notice = '式が長いため、続きの結果は読み込めません。';
      if (first) this.status = 'ready';
      return 0;
    }
    const events = await this.op(version, 'user', () => this.reqPage(text, ask));
    if (version !== this.version) return 0;
    // ids shown so far (a plain record: this is not reactive state)
    const seen: Record<string, true> = {};
    if (!first) for (const h of this.hits) seen[h.event.id] = true;
    const add: Hit[] = [];
    for (const event of events) {
      if (!showable(event.kind) || seen[event.id]) continue;
      seen[event.id] = true;
      add.push({ event, score: null });
    }
    this.relOffset = start + ask;
    this.hits = first ? add : [...this.hits, ...add];
    const full = events.length >= ask;
    this.olderLeft = full && this.relOffset < MAX_HITS;
    this.capped = full && this.relOffset >= MAX_HITS;
    this.ended = !full;
    this.status = 'ready';
    return add.length;
  }

  /** One page REQ; a CLOSED or a timeout becomes the API error the HTTP search would have given. */
  private async reqPage(search: string, limit: number): Promise<Nostr[]> {
    try {
      return await this.live.page(search, null, limit);
    } catch (e) {
      throw e instanceof PageError ? closedError(e) : e;
    }
  }

  private parsedFor = '';

  /** The search version whose total is still to be asked (-1: none). */
  private countFor = -1;

  /** Asks the total of the executed search once, after its first page has been answered. */
  private startCount(version: number): void {
    if (version !== this.version || this.countFor !== version) return;
    this.countFor = -1;
    void this.loadCount(version, this.executedQuery);
  }

  /**
   * The total to show next to the list: none once the list is complete (the list itself is the
   * answer) and none below what is shown (the count is an upper bound taken once; live posts and
   * per-document checks make the two differ).
   */
  get shownTotal(): Total | null {
    const t = this.total;
    if (!t || (this.ended && !this.full) || t.count < this.hits.length) return null;
    return t;
  }

  /** "約 N 件": one COUNT per executed search, behind the user's own requests in the shared budget. */
  private async loadCount(version: number, search: string): Promise<void> {
    try {
      await this.waitGate('background', this.abort.signal);
      if (version !== this.version) return;
      const total = await this.counter.count(search);
      if (version === this.version) this.total = total;
    } catch {
      // no count (refused, busy, an older server): the page shows none
    }
  }

  /** Whether "もっと見る" has something to load. */
  get hasMore(): boolean {
    // a full newest-order list (MAX_LIST) offers no older page: it would be cut off again
    return this.olderLeft && !this.full;
  }

  /**
   * "もっと見る": a single operation at a time, on the executed query. A call while a page is
   * loading returns that page's request (an export waits for it instead of stopping early).
   */
  more(): Promise<void> {
    if (this.moreRun) return this.moreRun;
    const run = this.timeline ? this.older() : this.relevanceMore();
    if (!this.lock) return run;
    this.moreRun = run;
    void run.finally(() => {
      if (this.moreRun === run) this.moreRun = null;
    });
    return run;
  }

  /** The page request "もっと見る" has in flight (null: none). */
  private moreRun: Promise<void> | null = null;

  private async relevanceMore(): Promise<void> {
    if (this.lock || !this.olderLeft || this.status === 'loading' || !this.executedAst) return;
    const version = this.version;
    this.lock = true;
    this.busyMore = true;
    this.error = null;
    try {
      // a page made only of posts already shown (pages overlap): read on once more
      for (let step = 0; step < 2; step += 1) {
        const added = await this.relevancePage(version, false);
        if (version !== this.version || added > 0 || !this.olderLeft) break;
      }
    } catch (e) {
      if (version !== this.version) return;
      this.fail(e);
      if (this.hits.length > 0 && this.status === 'error') this.status = 'ready';
    } finally {
      if (version === this.version) {
        this.lock = false;
        this.busyMore = false;
      }
    }
  }

  /** Newest order: the page before the oldest post shown (`until`, inclusive; known ids are dropped). */
  private async older(): Promise<void> {
    if (this.lock || !this.olderLeft || this.status === 'loading' || this.hits.length === 0) return;
    const version = this.version;
    // a typed `offset:` places the first page only: older pages go on from `until` without it
    const q = pageSearch(this.executedAst, 0) ?? this.executedQuery;
    this.lock = true;
    this.busyMore = true;
    this.error = null;
    try {
      // the oldest post of the first and older pages: a live post dated long ago (a late-indexed
      // event) is shown but must not move the cursor past posts that were never read
      let until = this.pageUntil || Math.min(...this.hits.map((h) => h.event.created_at));
      for (let step = 0; step < 2; step += 1) {
        // `until` is inclusive: ask for as many more as the posts of that second already shown
        const shown = this.hits.filter((h) => h.event.created_at === until).length;
        const ask = Math.min(this.limitation?.max_limit ?? 100, this.limit + shown);
        await this.waitGate('user', this.abort.signal);
        const events = await this.olderPage(q, until, ask, version);
        if (version !== this.version) return;
        this.pageUntil = events.reduce((m, e) => Math.min(m, e.created_at), until);
        const add = events.filter((e) => showable(e.kind) && !this.known(e.id));
        this.hits = [...this.hits, ...add.map((event) => ({ event, score: null }))].sort(byNewest).slice(0, MAX_LIST);
        this.olderLeft = events.length >= ask && this.hits.length < MAX_LIST;
        this.ended = !this.olderLeft;
        // a full page of posts all already shown (one crowded second): step past that second once
        if (add.length > 0 || !this.olderLeft) break;
        until -= 1;
        this.pageUntil = until;
      }
    } catch (e) {
      if (version !== this.version || (e instanceof DOMException && e.name === 'AbortError')) return;
      // rate-limited: the shared pause holds every request and shows the countdown
      if (e instanceof PageError && e.action.type === 'pause') this.gate.pause(60_000);
      this.error = { title: '続きを読み込めませんでした。', retry: 'manual' };
    } finally {
      if (version === this.version) {
        this.lock = false;
        this.busyMore = false;
      }
    }
  }

  /** One older page; once more on a fresh socket if the socket ended under it. */
  private async olderPage(q: string, until: number, ask: number, version: number): Promise<Nostr[]> {
    try {
      return await this.live.page(q, until, ask);
    } catch (e) {
      if (!(e instanceof PageError) || e.reason !== 'unreachable') throw e;
      await sleep(1000 + Math.random() * 100, this.abort.signal);
      if (version !== this.version) throw new DOMException('stale', 'AbortError');
      await this.waitGate('user', this.abort.signal);
      return this.live.page(q, until, ask);
    }
  }

  /** The current search version; an export remembers it and is abandoned when it changes. */
  get currentVersion(): number {
    return this.version;
  }

  /**
   * Loads the rest (within the server's depth) for export and returns the hits of THIS search
   * version. If the version changed meanwhile the result is `stale` and carries no hits.
   */
  async loadAll(): Promise<{ complete: boolean; loaded: number; stale: boolean; hits: Hit[] }> {
    const version = this.version;
    while (this.hasMore && version === this.version && this.hits.length < MAX_HITS) {
      const before = this.hits.length;
      await this.more();
      if (this.hits.length === before || this.notice || this.error) break;
    }
    if (version !== this.version) return { complete: false, loaded: 0, stale: true, hits: [] };
    return {
      complete: !this.hasMore && !this.notice,
      loaded: this.hits.length,
      stale: false,
      hits: [...this.hits]
    };
  }

  /** "Start over" for the search that is on screen (not the draft in the input box). */
  async restart(): Promise<void> {
    if (this.executedQuery) this.setInput(this.executedQuery);
    await this.search();
  }

  /** Manual retry: continue the shown search, or repeat it; the draft is not used. */
  async retry(): Promise<void> {
    if (this.hits.length > 0 && this.hasMore) await this.more();
    else await this.restart();
  }

  // ---- newest-order timeline ----------------------------------------------------------------

  get liveAllowed(): boolean {
    const l = this.limitation;
    return !!l && l.search_live_opt_in && l.search_live_access === 'anyone';
  }

  /** The subscription keeps running after EOSE (newest order, the switch on, the server allows it). */
  get liveOn(): boolean {
    return this.timeline && this.liveWanted;
  }

  /** Newest order can stay open: the switch, the server and the grammar limits all allow it. */
  private get liveWanted(): boolean {
    return this.keepLive && this.liveAllowed && liveFits(this.executedAst);
  }

  private startTimeline(version: number, resume = false): void {
    if (version !== this.version || !this.executedQuery) return;
    // resume from the newest post the subscription held, clamped to the time it arrived (a post
    // dated in the future must not move `since` past the posts written after it arrived); the list
    // itself (clamped to now) only when the timeline held none
    const now = Math.floor(Date.now() / 1000);
    const newest =
      this.live.newestSeen || this.hits.reduce((m, h) => Math.max(m, Math.min(h.event.created_at, now)), 0);
    const live = this.liveWanted;
    this.liveBlocked =
      this.keepLive && this.liveAllowed && !live
        ? hasOffset(this.executedAst)
          ? 'ページの指定（offset:）があるため、新着は受け取れません。'
          : '条件が多いため、新着は受け取れません（演算子は5個まで・式の長さにも上限があります）。'
        : null;
    this.live.start(
      { search: this.executedQuery, limit: this.limit, live },
      resume && newest > 0 ? { since: newest } : undefined
    );
  }

  /** Why the newest-order search could not stay open although the switch is on (shown with the state). */
  private liveBlocked: string | null = null;
  /** The switch went on while a one-shot REQ was loading: subscribe after its EOSE. */
  private liveAfterLoad = false;
  /** Oldest created_at of the first and older pages (0: none): where "もっと見る" goes on. */
  private pageUntil = 0;

  private onTimelineEvent(e: Nostr, phase: Phase): void {
    if (!this.timeline) return;
    if (phase === 'initial') this.pageUntil = this.pageUntil ? Math.min(this.pageUntil, e.created_at) : e.created_at;
    if (!showable(e.kind) || this.known(e.id)) return;
    if (phase === 'initial') {
      this.hits = [...this.hits, { event: e, score: null }].sort(byNewest).slice(0, MAX_LIST);
      return;
    }
    this.addLive(e);
  }

  private onTimelineEose(info: { phase: Phase; count: number; limit: number }): void {
    if (!this.timeline) return;
    if (info.phase === 'initial') {
      this.olderLeft = info.count >= info.limit;
      this.ended = !this.olderLeft;
    } else if (info.phase === 'recovery' && info.count >= info.limit) {
      // the REQ re-sent after a reconnect came back full (posts already held are not counted):
      // posts between may be missing
      this.gapUncertain = true;
    }
    if (this.status !== 'ready') {
      // the first EOSE of this search, also one that came after a failure and a manual reconnect
      if (info.phase !== 'initial') {
        this.olderLeft = this.hits.length > 0;
        this.ended = !this.olderLeft;
      }
      this.status = 'ready';
      this.error = null;
      this.startCount(this.version);
    }
    if (this.liveAfterLoad) {
      this.liveAfterLoad = false;
      // the switch went on while the one-shot REQ loaded: subscribe now, from the posts it brought
      if (this.liveWanted && !this.live.keeps) this.startTimeline(this.version, true);
    }
  }

  private onTimelineState(s: State, info: StateInfo): void {
    const stop = info.stop ?? null;
    this.liveState = s;
    this.liveStop = stop;
    this.liveNote = stop
      ? (CLOSED_TEXT[stop] ??
        (stop === 'attempts'
          ? '再接続を繰り返したため停止しました。'
          : stop === 'timeout'
            ? 'サーバから応答がありません。'
            : null))
      : this.liveBlocked;
    // the server has no live slot left: the client already asked again without live:true, so the
    // search goes on; the note stays while that one-shot search is shown
    if (info.fellBack && this.timeline) {
      this.liveBlocked = CLOSED_TEXT.limit ?? null;
      return;
    }
    // a subscription that ends before its first EOSE is the search failing
    if (stop && this.timeline && this.status === 'loading') {
      this.error = {
        title:
          stop === 'invalid'
            ? '検索式を受け付けられませんでした。'
            : stop === 'limit'
              ? 'サーバが混み合っています。しばらくしてから再度お試しください。'
              : stop === 'timeout' || stop === 'attempts'
                ? 'サーバに接続できないか、応答がありません。'
                : '検索できませんでした。',
        retry: stop === 'invalid' || stop === 'unsupported' ? 'none' : 'manual'
      };
      this.status = 'error';
    }
  }

  /** The reader scrolled: at the top, new posts go straight into the list. */
  setAtTop(top: boolean): void {
    this.atTop = top;
  }

  /** A live post: into the list when the reader is at the top (and nothing waits), else behind "新着 N 件". */
  private addLive(e: Nostr): void {
    if (this.atTop && this.fresh.length === 0) {
      this.insert([e]);
      return;
    }
    const size = (x: Nostr): number => x.content.length * 3 + JSON.stringify(x.tags).length * 3 + 400;
    const next = [...this.fresh, e];
    let bytes = this.freshBytes + size(e);
    while (next.length > MAX_FRESH || bytes > MAX_FRESH_BYTES) {
      const dropped = next.shift();
      if (!dropped) break;
      bytes -= size(dropped);
      this.freshTruncated = true;
      this.gapUncertain = true;
    }
    this.fresh = next;
    this.freshBytes = bytes;
  }

  private insert(events: Nostr[]): void {
    const merged = [...events.map((event) => ({ event, score: null })), ...this.hits].sort(byNewest);
    if (merged.length > MAX_LIST) {
      // the oldest fall off the end; a full list offers no "もっと見る" (the page says it is full)
      this.olderLeft = false;
      this.ended = false;
    }
    this.hits = merged.slice(0, MAX_LIST);
  }

  /** "新着 N 件": the held posts join the list (the page scrolls to the top). */
  showFresh(): void {
    const held = this.fresh;
    this.fresh = [];
    this.freshBytes = 0;
    this.insert(held);
  }

  /** The switch: keep receiving new posts after the first results (newest order only). */
  async setLive(on: boolean): Promise<void> {
    this.keepLive = on;
    if (!this.timeline || !this.executedQuery) return;
    if (this.status === 'loading') {
      // the first results are still coming: that REQ is never cut, the switch applies at its EOSE
      this.liveAfterLoad = on;
      if (on) this.live.keepAfterEose();
      else this.live.finishAtEose();
      return;
    }
    if (on && this.liveWanted) this.startTimeline(this.version, true);
    // posts waiting behind "新着 N 件" stay there: the subscription has already counted them as
    // seen, so a later resume would not bring them again
    else this.live.stop();
  }

  pauseLive(): void {
    if (!this.liveOn) return;
    // a hidden tab while the first results load: they still arrive, the subscription ends at EOSE
    if (this.status === 'loading') this.live.finishAtEose();
    else this.live.stop();
  }
  resumeLive(): void {
    if (!this.liveOn) return;
    if (this.status === 'loading') this.live.keepAfterEose();
    // coming back from a hidden tab: ask again from shortly before the newest post held
    else if (this.liveState === 'idle') this.startTimeline(this.version, true);
  }

  /** Newest order: the list holds MAX_LIST posts, the most it shows (no "もっと見る"). */
  get full(): boolean {
    return this.timeline ? this.hits.length >= MAX_LIST : this.capped;
  }
  restartLive(): void {
    if (!this.liveOn) return;
    this.live.restart();
  }

  private known(id: string): boolean {
    return this.hits.some((h) => h.event.id === id) || this.fresh.some((e) => e.id === id);
  }

  // ---- form / chips ------------------------------------------------------------------------

  /** Makes sure `parse` answers the text that is in the box (the form and chips need that). */
  async ensureParsed(): Promise<void> {
    if (this.parsedAt !== this.inputVersion) await this.parseNow('user');
  }

  /** A snapshot of the parse the form is built from: its input version and AST. */
  openForm(): { form: FormModel; opaque: number; token: { at: number; ast: Expr | null } } {
    return { ...toForm(this.parse.ast), token: { at: this.parsedAt, ast: this.parse.ast } };
  }

  /**
   * Applies the form to the AST it was built from, but only if that parse is still the current
   * answer for the text in the box. A newer parse (or edited text) invalidates the form: nothing
   * is written and the caller must rebuild it.
   */
  applyForm(form: FormModel, token?: { at: number; ast: Expr | null }): boolean {
    if (token && (token.at !== this.parsedAt || this.parsedAt !== this.inputVersion)) {
      this.notice = '式が変わったため、詳細検索を開き直してください。';
      return false;
    }
    const ast = applyForm(token ? token.ast : this.parse.ast, form);
    // the date presets (今日・今週 …) become JST days when the form is applied
    this.setInput(ast ? resolveDates(serialize(ast)) : '');
    void this.parseNow('user');
    return true;
  }

  dispose(): void {
    this.bumpVersion();
    this.parseAbort?.abort();
    if (this.parseTimer) clearTimeout(this.parseTimer);
    this.live.dispose();
    this.counter.dispose();
    this.gate.close();
  }
}

/** Newest first; the same second by id (the server's order). */
function byNewest(a: Hit, b: Hit): number {
  return b.event.created_at - a.event.created_at || (a.event.id < b.event.id ? -1 : a.event.id > b.event.id ? 1 : 0);
}

/** The value of a `live:` written anywhere in the expression (outside a negation), or null. */
function findLive(ast: Expr): boolean | null {
  if (hasLive(ast)) return true;
  return withLive(ast, false) !== null && serialize(withLive(ast, false) as Expr) !== serialize(ast) ? false : null;
}
