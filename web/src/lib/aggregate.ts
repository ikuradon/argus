// The count graph: post counts of the executed search over time and by kind, from
// `POST /api/aggregate` (grammar 5). Asked while the graph is open: when it opens, when its range
// changes and when the executed search changes; each ask takes one token of the shared rate budget.

import { ApiError, post } from './api';
import { t } from './i18n/index.svelte';
import { showCode } from './messages';

export type Bucket = 'hour' | 'day';

export interface Counts {
  bucket: Bucket;
  /** Unix seconds, inclusive. */
  since: number;
  until: number;
  /** Every bucket of the range in order, empty ones as 0: [start (unix seconds), posts]. */
  times: [number, number][];
  /** Most posts first, at most 20: [kind, posts]. */
  kinds: [number, number][];
  otherKinds: number;
  warnings: string[];
}

export interface Range {
  id: '24h' | '7d' | '30d' | '1y';
  seconds: number;
  bucket: Bucket;
}

/** Hour buckets up to 14 days, day buckets up to 400 (the server's limits). */
export const RANGES: Range[] = [
  { id: '24h', seconds: 86_400, bucket: 'hour' },
  { id: '7d', seconds: 7 * 86_400, bucket: 'hour' },
  { id: '30d', seconds: 30 * 86_400, bucket: 'day' },
  { id: '1y', seconds: 365 * 86_400, bucket: 'day' }
];

const pair = (x: unknown): x is [number, number] =>
  Array.isArray(x) && x.length === 2 && Number.isSafeInteger(x[0]) && Number.isSafeInteger(x[1]) && x[1] >= 0;

/** Checks the answer's shape; null when it is not one (a misbehaving server shows an error, never a wrong graph). */
export function readCounts(json: unknown): Counts | null {
  if (!json || typeof json !== 'object') return null;
  const o = json as Record<string, unknown>;
  if (o.bucket !== 'hour' && o.bucket !== 'day') return null;
  if (!Number.isSafeInteger(o.since) || !Number.isSafeInteger(o.until)) return null;
  if (!Array.isArray(o.times) || o.times.length < 1 || o.times.length > 500 || !o.times.every(pair)) return null;
  if (!Array.isArray(o.kinds) || !o.kinds.every(pair) || o.kinds.length > 20) return null;
  const other = Number.isSafeInteger(o.other_kinds) ? (o.other_kinds as number) : 0;
  const warnings = Array.isArray(o.warnings) ? o.warnings.filter((w): w is string => typeof w === 'string') : [];
  return {
    bucket: o.bucket,
    since: o.since as number,
    until: o.until as number,
    times: o.times as [number, number][],
    kinds: o.kinds as [number, number][],
    otherKinds: Math.max(0, other),
    warnings
  };
}

/**
 * Asks the counts of `q` over the last `range`. `until` is left to the server (its own now), so a
 * client clock behind the server still gets the newest hours. A clock far ahead can put `since`
 * after the server's now: then the server's default range (7 days) is asked once instead, and the
 * graph labels show the range the server answered. Errors are `ApiError`s, as in lib/api.ts.
 */
export async function loadCounts(q: string, range: Range, signal: AbortSignal, nowMs = Date.now()): Promise<Counts> {
  const since = Math.floor(nowMs / 1000) - range.seconds + 1;
  let json: unknown;
  try {
    json = await post<unknown>('/api/aggregate', { q, bucket: range.bucket, since }, signal);
  } catch (error) {
    if (!(error instanceof ApiError) || error.code !== 'aggregate_range') throw error;
    json = await post<unknown>('/api/aggregate', { q }, signal);
  }
  const counts = readCounts(json);
  if (!counts) throw new ApiError(200, 'bad_json', undefined, undefined, showCode(undefined, 0));
  return counts;
}

const JST_MS = 9 * 3600_000;
const two = (n: number) => String(n).padStart(2, '0');

/** A bucket's start as JST text: `12/20 10時` for hours, `2026/12/20` for days (in Japanese). */
export function bucketLabel(start: number, bucket: Bucket): string {
  const d = new Date(start * 1000 + JST_MS);
  const [month, day] = [d.getUTCMonth() + 1, d.getUTCDate()];
  return bucket === 'hour'
    ? t().date.bucketHour(month, day, d.getUTCHours())
    : t().date.bucketDay(d.getUTCFullYear(), month, day);
}

/** The instant a bucket starts, as a grammar-5 `since:` value (`2026-12-20T10:00:00+09:00`). */
export function bucketInstant(start: number): string {
  const d = new Date(start * 1000 + JST_MS);
  return (
    `${String(d.getUTCFullYear()).padStart(4, '0')}-${two(d.getUTCMonth() + 1)}-${two(d.getUTCDate())}` +
    `T${two(d.getUTCHours())}:${two(d.getUTCMinutes())}:${two(d.getUTCSeconds())}+09:00`
  );
}

/** A rounded axis top at or above `max` (1, 2, 5 × 10^n), so the scale is readable. */
export function niceMax(max: number): number {
  if (max <= 0) return 1;
  const p = 10 ** Math.floor(Math.log10(max));
  for (const m of [1, 2, 5, 10]) if (m * p >= max) return m * p;
  return 10 * p;
}
