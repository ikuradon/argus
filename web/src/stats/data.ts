// The answer of `GET /api/stats`, checked, and what the graphs need of it. No text and no page here.

import { hashFor } from '../lib/storage';

export const RANGES = ['24h', '7d', '30d', '1y'] as const;
export type Range = (typeof RANGES)[number];
export type Bucket = 'hour' | 'day' | 'week';
/** A name and its count, or a kind and its count. */
export type Row<K> = [K, number];

export interface Named {
  top: Row<string>[];
  other: number;
  none: number;
}
export interface Period {
  range: Range;
  /** When it was counted (Unix seconds). */
  at: number;
  bucket: Bucket;
  total: number;
  /** Start of a bar and its count, oldest first; the last bar is not over yet. */
  times: Row<number>[];
  kinds: Row<number>[];
  languages: Named;
  clients: Named;
  /** Absent where hashtags are not listed (24 hours). */
  hashtags?: Row<string>[];
  media: { image: number; video: number; none: number };
  bots: number;
}

const isCount = (v: unknown): v is number => typeof v === 'number' && Number.isSafeInteger(v) && v >= 0;
const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null;

function rows<K extends string | number>(v: unknown, key: (k: unknown) => k is K): v is Row<K>[] {
  return Array.isArray(v) && v.every((r) => Array.isArray(r) && r.length === 2 && key(r[0]) && isCount(r[1]));
}
const isName = (v: unknown): v is string => typeof v === 'string' && v.length > 0;
const isNamed = (v: unknown): v is Named => isRecord(v) && rows(v.top, isName) && isCount(v.other) && isCount(v.none);

function isPeriod(v: unknown): v is Period {
  return (
    isRecord(v) &&
    RANGES.some((r) => r === v.range) &&
    isCount(v.at) &&
    (v.bucket === 'hour' || v.bucket === 'day' || v.bucket === 'week') &&
    isCount(v.total) &&
    rows(v.times, isCount) &&
    v.times.length > 0 &&
    rows(v.kinds, isCount) &&
    isNamed(v.languages) &&
    isNamed(v.clients) &&
    (v.hashtags === undefined || rows(v.hashtags, isName)) &&
    isRecord(v.media) &&
    isCount(v.media.image) &&
    isCount(v.media.video) &&
    isCount(v.media.none) &&
    isCount(v.bots)
  );
}

/** The periods of an answer, shortest first; null when it holds none that can be read. */
export function readStats(json: unknown): Period[] | null {
  if (!isRecord(json) || !Array.isArray(json.periods)) return null;
  const periods = (json.periods as unknown[]).filter(isPeriod);
  return periods.length ? periods : null;
}

/** Why there is nothing to show. */
export type Problem = 'loading' | 'unavailable' | 'busy' | 'failed';

export async function loadStats(): Promise<Period[] | Problem> {
  try {
    const reply = await fetch('/api/stats', { credentials: 'omit', signal: AbortSignal.timeout(20_000) });
    if (reply.ok) return readStats(await reply.json()) ?? 'failed';
    if (reply.status === 429) return 'busy';
    if (reply.status === 404) return 'unavailable';
    const { code } = (await reply.json()) as { code?: unknown };
    return code === 'stats_loading' ? 'loading' : code === 'stats_unavailable' ? 'unavailable' : 'failed';
  } catch {
    return 'failed';
  }
}

/** The end of the axis: at least `max`, with a whole number at its middle. */
export function axisTop(max: number): number {
  if (max <= 2) return 2;
  const power = 10 ** Math.floor(Math.log10(max));
  return ([1, 2, 4, 6, 8].find((m) => m * power >= max && (m * power) % 2 === 0) ?? 10) * power;
}

export const percent = (n: number, of: number): string => `${(of > 0 ? (n / of) * 100 : 0).toFixed(1)}%`;

/** Posts per day over the time the bars cover. */
export const perDay = (p: Period): number =>
  Math.round(p.total / Math.max(1, (p.at - (p.times[0] as Row<number>)[0]) / 86_400));

export interface JstTime {
  year: number;
  month: number;
  day: number;
  hour: number;
  minute: number;
}
export function jst(seconds: number): JstTime {
  const d = new Date((seconds + 9 * 3600) * 1000);
  return {
    year: d.getUTCFullYear(),
    month: d.getUTCMonth() + 1,
    day: d.getUTCDate(),
    hour: d.getUTCHours(),
    minute: d.getUTCMinutes()
  };
}

/**
 * The search for a hashtag: quoted unless it is plain letters, digits and `_`. None for a tag that ends
 * in `*`: even quoted, `t:"nos*"` means every tag that starts with `nos`.
 */
export function tagLink(tag: string): string | null {
  if (tag.endsWith('*')) return null;
  const value = /^[\p{L}\p{N}_]+$/u.test(tag) ? tag : `"${tag.replace(/["\\]/g, '\\$&')}"`;
  return `/${hashFor(`t:${value}`)}`;
}
