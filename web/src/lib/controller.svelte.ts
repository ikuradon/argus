// Search controller: one "search version" binds search, paging, retries, export and live frames
// (docs/s5-design.md §10.2, §10.3). Every await re-checks the version before touching state.

import { showable } from './kinds';
import { ApiError, loadLimitation, parseQuery, search } from './api';
import { applyForm, toForm, type FormModel } from './form';
import { LiveClient, type SocketFactory, type State, type StopReason } from './relay';
import { RateGate } from './ratelimit';
import { checkLimits, forHttp, hasLive, utf8ToUtf16, withLive } from './queryops';
import { serialize } from './serialize';
import { CLOSED_TEXT, showCode, type Shown } from './messages';
import type { Expr, Hit, Limitation, Nostr, SearchPage } from './types';

export const MAX_HITS = 200; // the server's depth; a consumed-rank cap, not a display promise
export const MAX_FRESH = 500;
/** Estimated bytes the page keeps for not-yet-shown live posts; older ones are dropped (and reported). */
export const MAX_FRESH_BYTES = 16 * 1024 * 1024;
export const AUTO_RETRIES = 2;
export const LONG_RETRY_MS = 30_000;
export const CURSOR_HINT_MS = 120_000;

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
  nextCursor = $state<string | null>(null);
  cursorAt = $state(0);
  ended = $state(false);
  notice = $state<string | null>(null);
  page = $state<SearchPage | null>(null);
  limit = $state(20);
  limitation = $state<Limitation | null>(null);
  nip11Ok = $state(true);
  liveOn = $state(false);
  liveState = $state<State>('idle');
  liveStop = $state<StopReason | null>(null);
  liveNote = $state<string | null>(null);
  fresh = $state<Nostr[]>([]);
  shownFresh = $state<Nostr[]>([]);
  gapUncertain = $state(false);
  dropped = $state(0);
  executedQuery = $state('');
  retrying = $state<{ inMs: number; attempt: number } | null>(null);
  busyMore = $state(false);
  /** Live posts were dropped (count or byte budget): the list may be incomplete. */
  freshTruncated = $state(false);
  /** The overlap could not cover every result, so a gap before the subscription is neither found nor ruled out. */
  gapUnverified = $state(false);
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
  private httpQ: string | null = null;
  private executedAst: Expr | null = null;
  private lock = false;
  readonly gate: RateGate;
  private live: LiveClient;
  composing = false;

  constructor(opts: { factory?: SocketFactory; gate?: RateGate; wsUrl?: () => string } = {}) {
    this.gate = opts.gate ?? new RateGate();
    this.gate.onPause = (until) => {
      this.pauseUntil = until;
    };
    this.live = new LiveClient({
      url: opts.wsUrl ?? (() => `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/`),
      ...(opts.factory ? { factory: opts.factory } : {}),
      maxLimit: () => this.limitation?.max_limit ?? 100,
      maxSubId: () => this.limitation?.max_subid_length ?? 64,
      maxMessage: () => this.limitation?.max_message_length ?? 65536,
      onEvent: (e, phase) => this.onLiveEvent(e, phase),
      onEose: (recovery) => void this.gapCheck(this.version, recovery),
      onState: (s, info) => {
        this.liveState = s;
        this.liveStop = info.stop ?? null;
        this.liveNote = info.stop
          ? (CLOSED_TEXT[info.stop] ?? (info.stop === 'attempts' ? '再接続を繰り返したため停止しました。' : null))
          : null;
      },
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

  get liveAllowed(): boolean {
    const l = this.limitation;
    return !!l && l.search_live_opt_in && l.search_live_access === 'anyone';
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
    try {
      await this.waitGate(priority, ctl.signal);
      const r = await parseQuery(text, ctl.signal);
      if (at !== this.inputVersion) return null;
      if (r.grammar_version !== 2)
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
          span: e.span ? this.spanToUtf16(text, e.span) : null,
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
        const cursorLeft = this.nextCursor ? CURSOR_HINT_MS - (Date.now() - this.cursorAt) : Infinity;
        if (!transient || retries >= AUTO_RETRIES || wait > LONG_RETRY_MS || wait + 5000 > cursorLeft) {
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
    const text = this.input;
    this.status = 'loading';
    this.error = null;
    this.notice = null;
    this.live.stop();
    this.fresh = [];
    this.freshBytes = 0;
    this.shownFresh = [];
    this.gapUncertain = false;
    this.gapUnverified = false;
    this.freshTruncated = false;
    this.ended = false;
    // the previous search's cursor must never be reused if this search fails
    this.nextCursor = null;
    this.httpQ = null;
    this.cursorAt = 0;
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
      this.executedAst = view.ast;
      this.httpQ = forHttp(view.ast);
      this.executedQuery = view.canonical;
      this.liveOn = false;
      if (!this.httpQ) {
        this.status = 'error';
        this.error = { title: '検索語を入力してください（リアルタイムの指定だけでは検索できません）。', retry: 'none' };
        return;
      }
      const q = this.httpQ;
      const page = await this.op(version, 'user', (s) => search(q, this.limit, undefined, s));
      this.applyPage(page, true);
      if (hasLive(view.ast)) {
        // `live:true` was written by hand: the same single decision as every other start
        if (this.startLive(version)) this.liveOn = true;
        else this.notice = 'このサーバではリアルタイムを使えないため、通常の検索だけを実行しました。';
      }
    } catch (e) {
      this.fail(e);
    }
  }

  private parsedFor = '';

  private applyPage(page: SearchPage, first: boolean): void {
    // an id is owned by exactly one list inside a search version: HTTP pages skip ids the live
    // list already holds, and the live list skips ids HTTP already shows
    const add = page.hits.filter((h) => showable(h.event.kind) && (first || !this.known(h.event.id)));
    this.hits = (first ? add : [...this.hits, ...add]).slice(0, MAX_HITS);
    this.nextCursor = page.next_cursor;
    if (first) this.cursorAt = Date.now(); // the 120 s clock starts at the first page and is never extended
    this.ended = page.next_cursor === null;
    this.page = page;
    this.status = 'ready';
  }

  /** "もっと見る": a single operation at a time; same executed query, cursor never edited. */
  async more(): Promise<void> {
    if (this.lock || !this.nextCursor || !this.httpQ || this.status === 'loading') return;
    const version = this.version;
    const q = this.httpQ;
    const cursor = this.nextCursor;
    if (this.cursorExpired()) {
      this.notice = showCode('cursor_expired', 409).title;
      this.nextCursor = null;
      this.ended = false;
      return;
    }
    this.lock = true;
    this.busyMore = true;
    this.error = null;
    try {
      const page = await this.op(version, 'user', (s) => {
        // checked again at the last moment before the request leaves
        if (this.cursorExpired())
          throw new ApiError(409, 'cursor_expired', undefined, undefined, showCode('cursor_expired', 409));
        return search(q, this.limit, cursor, s);
      });
      this.applyPage(page, false);
    } catch (e) {
      if (e instanceof ApiError && e.shown.retry === 'restart') {
        this.notice = e.shown.title;
        this.nextCursor = null;
        this.ended = false;
      } else {
        this.fail(e);
        if (this.hits.length > 0 && this.status === 'error') this.status = 'ready';
      }
    } finally {
      if (version === this.version) {
        this.lock = false;
        this.busyMore = false;
      }
    }
  }

  private cursorExpired(): boolean {
    return Date.now() - this.cursorAt >= CURSOR_HINT_MS;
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
    while (this.nextCursor && version === this.version && this.hits.length < MAX_HITS) {
      const before = this.hits.length;
      await this.more();
      if (this.hits.length === before || this.notice || this.error) break;
    }
    if (version !== this.version) return { complete: false, loaded: 0, stale: true, hits: [] };
    return {
      complete: this.nextCursor === null && !this.notice,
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
    if (this.hits.length > 0 && this.nextCursor) await this.more();
    else await this.restart();
  }

  // ---- live --------------------------------------------------------------------------------

  /** The expression with live applied to the executed AST. Null when over the grammar limits. */
  liveQuery(on: boolean): { text: string | null; reason?: string } {
    const ast = withLive(this.executedAst ?? this.parse.ast, on);
    if (!ast) return { text: null };
    const r = checkLimits(ast);
    if (!r.ok) return { text: null, reason: r.reason ?? 'limits' };
    return { text: serialize(ast) };
  }

  async setLive(on: boolean): Promise<void> {
    if (on && !this.liveAllowed) return;
    const base = this.executedAst ?? this.parse.ast;
    if (!base) {
      this.notice = '先に検索語を入力してください。';
      return;
    }
    const next = this.liveQuery(on);
    if (on && next.text === null) {
      this.notice =
        next.reason === 'operators'
          ? 'リアルタイムを付けると演算子の上限（5個）を超えるため、有効にできません。'
          : 'リアルタイムを付けると式の長さの上限を超えるため、有効にできません。';
      return;
    }
    const ast = withLive(base, on);
    this.notice = null;
    this.executedAst = ast;
    this.liveOn = on;
    this.input = ast ? serialize(ast) : '';
    this.inputVersion += 1;
    if (!this.httpQ) this.httpQ = forHttp(base);
    // a new version: it aborts in-flight pages, releases the paging lock, and makes stale live frames drop
    const version = this.bumpVersion();
    if (on) {
      if (!this.startLive(version)) this.liveOn = false;
    } else {
      this.live.stop();
      this.fresh = [];
      this.freshBytes = 0;
      this.gapUncertain = false;
      this.gapUnverified = false;
      this.freshTruncated = false;
    }
    void this.parseNow('background');
  }

  /**
   * The ONE place that decides whether a live subscription may start: search with a hand-written
   * `live:true`, the switch, a manual restart and a tab coming back all go through here. Without
   * the NIP-11 capability nothing opens and only HTTP is used.
   */
  private startLive(version: number, recovery = false): boolean {
    if (!this.liveAllowed) return false;
    const ast = withLive(this.executedAst, true);
    if (!ast) return false;
    this.live.start(serialize(ast), version, recovery);
    return true;
  }

  pauseLive(): void {
    if (this.liveOn) this.live.stop();
  }
  resumeLive(): void {
    // coming back from a hidden tab is a recovery: limit 50 and the two-page overlap
    if (this.liveOn && this.liveState === 'idle' && !this.startLive(this.version, true)) this.liveOn = false;
  }
  restartLive(): void {
    if (!this.liveOn || !this.liveAllowed) return;
    this.live.restart();
  }

  private known(id: string): boolean {
    return (
      this.hits.some((h) => h.event.id === id) ||
      this.fresh.some((e) => e.id === id) ||
      this.shownFresh.some((e) => e.id === id)
    );
  }

  private onLiveEvent(e: Nostr, _phase: 'initial' | 'live'): void {
    this.addFresh(e);
  }

  /** Adds a live post to the not-yet-shown list within a count and byte budget; drops are reported. */
  private addFresh(e: Nostr): void {
    if (!showable(e.kind) || this.known(e.id)) return;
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

  showFresh(): void {
    const sorted = [...this.fresh].sort((a, b) => b.created_at - a.created_at);
    this.shownFresh = [...sorted, ...this.shownFresh].slice(0, MAX_FRESH);
    this.fresh = [];
    this.freshBytes = 0;
  }

  /**
   * After EOSE: HTTP page 1 (and page 2 on recovery) overlaps the gap before the subscription.
   * Unknown ids join the live list. If a whole checked page is unknown and more results exist, the
   * overlap cannot prove the gap is closed (low-ranked posts may sit outside it): that is reported.
   */
  private async gapCheck(version: number, recovery: boolean): Promise<void> {
    const q = this.httpQ;
    if (!q || version !== this.version) return;
    try {
      const first = await this.op(version, 'background', (s) => search(q, 20, undefined, s));
      const unseen = first.hits.filter((h) => !this.known(h.event.id));
      for (const h of unseen) this.addFresh(h.event);
      // Whether ids on a page are already known says nothing about a gap (the order is relevance, not
      // time); only the last cursor does. The overlap is a bounded relevance-ordered scan. Unless it reached the end of the results
      // (no cursor left) it can neither find nor rule out a post that ranks lower: say "unverified".
      if (first.next_cursor && !recovery) this.gapUnverified = true;
      if (recovery && first.next_cursor) {
        const second = await this.op(version, 'background', (s) => search(q, 20, first.next_cursor as string, s));
        const more = second.hits.filter((h) => !this.known(h.event.id));
        for (const h of more) this.addFresh(h.event);
        if (second.next_cursor) this.gapUnverified = true;
      }
    } catch {
      if (version === this.version) this.gapUncertain = true;
    }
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
    this.setInput(ast ? serialize(ast) : '');
    void this.parseNow('user');
    return true;
  }

  dispose(): void {
    this.bumpVersion();
    this.parseAbort?.abort();
    if (this.parseTimer) clearTimeout(this.parseTimer);
    this.live.stop();
    this.gate.close();
  }
}
