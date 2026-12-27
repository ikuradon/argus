import { showCode, type Shown } from './messages';
import type { Limitation, ParseOk } from './types';

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string | undefined,
    readonly span: { start: number; end: number } | undefined,
    readonly retryAfterMs: number | undefined,
    readonly shown: Shown
  ) {
    super(code ?? `http ${status}`);
  }
}

// Only a sanity bound (one day). The display and the automatic retry have their own, lower limits in
// the controller; the time the server said we must wait is never shortened here.
const RETRY_CAP_MS = 24 * 3600 * 1000;

function retryAfter(headers: Headers): number | undefined {
  const raw = headers.get('retry-after');
  if (!raw) return undefined;
  const seconds = Number(raw);
  if (!Number.isFinite(seconds) || seconds < 0) return undefined;
  return Math.min(seconds * 1000, RETRY_CAP_MS);
}

/** A JSON POST to the page's own origin; failures are `ApiError`s with a fixed code. */
export async function post<T>(path: string, body: unknown, signal: AbortSignal): Promise<T> {
  let reply: Response;
  try {
    reply = await fetch(path, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
      signal,
      cache: 'no-store',
      credentials: 'omit',
      referrerPolicy: 'no-referrer'
    });
  } catch (error) {
    if (signal.aborted) throw error;
    throw new ApiError(0, 'network', undefined, undefined, showCode(undefined, 0));
  }
  let json: unknown = null;
  try {
    json = await reply.json();
  } catch {
    json = null;
  }
  if (!reply.ok) {
    const o = (json && typeof json === 'object' ? json : {}) as {
      code?: unknown;
      span?: { start?: unknown; end?: unknown };
    };
    const code = typeof o.code === 'string' ? o.code : undefined;
    const span =
      o.span && typeof o.span.start === 'number' && typeof o.span.end === 'number'
        ? { start: o.span.start, end: o.span.end }
        : undefined;
    throw new ApiError(
      reply.status,
      code,
      span,
      retryAfter(reply.headers) ?? (reply.status === 429 ? 5000 : undefined),
      showCode(code, reply.status)
    );
  }
  if (!json || typeof json !== 'object')
    throw new ApiError(reply.status, 'bad_json', undefined, undefined, showCode(undefined, 0));
  return json as T;
}

export const parseQuery = (q: string, signal: AbortSignal): Promise<ParseOk> => post('/api/query/parse', { q }, signal);

const DEFAULTS: Limitation = {
  max_limit: 100,
  default_limit: 20,
  max_subscriptions: 8,
  max_subid_length: 64,
  max_message_length: 65536,
  search_live_opt_in: false,
  search_live_access: 'unknown',
  ws_max_lifetime: 3600
};

/** NIP-11 from the same origin. Falls back to conservative defaults (live disabled). */
export async function loadLimitation(signal?: AbortSignal): Promise<{ limitation: Limitation; ok: boolean }> {
  try {
    const reply = await fetch('/', {
      headers: { accept: 'application/nostr+json' },
      cache: 'no-store',
      credentials: 'omit',
      ...(signal ? { signal } : {})
    });
    if (!reply.ok) return { limitation: DEFAULTS, ok: false };
    const info = (await reply.json()) as { limitation?: Record<string, unknown> };
    const l = info.limitation ?? {};
    const num = (v: unknown, d: number, lo: number, hi: number): number =>
      typeof v === 'number' && Number.isFinite(v) ? Math.min(hi, Math.max(lo, Math.trunc(v))) : d;
    return {
      ok: true,
      limitation: {
        max_limit: num(l.max_limit, DEFAULTS.max_limit, 1, 100),
        default_limit: num(l.default_limit, DEFAULTS.default_limit, 1, 100),
        max_subscriptions: num(l.max_subscriptions, DEFAULTS.max_subscriptions, 1, 64),
        max_subid_length: num(l.max_subid_length, DEFAULTS.max_subid_length, 16, 256),
        max_message_length: num(l.max_message_length, DEFAULTS.max_message_length, 1024, 4 * 1024 * 1024),
        search_live_opt_in: l.search_live_opt_in === true,
        reaction_counts: l.reaction_counts === true,
        feeds: l.feeds === true,
        lists: l.lists === true,
        stats: l.stats === true,
        search_live_access: typeof l.search_live_access === 'string' ? l.search_live_access : 'unknown',
        ws_max_lifetime: num(l.ws_max_lifetime, DEFAULTS.ws_max_lifetime, 60, 86400)
      }
    };
  } catch {
    return { limitation: DEFAULTS, ok: false };
  }
}
