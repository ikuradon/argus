// Made-up numbers in the shape of `GET /api/stats`, for the tests and pictures of the page /stats.
import type { Period, Range, Row } from '../src/stats/data';

const HOUR = 3600;
const DAY = 86_400;
const JST = 9 * HOUR;
/** 2026-12-27 14:24 JST, a Sunday. */
export const NOW = Date.UTC(2026, 11, 27, 5, 24) / 1000;
/** 2025-12-22 0:00 JST, a Monday. */
const MONDAY = Date.UTC(2025, 11, 22) / 1000 - JST;

const TAGS =
  'おはよう 写真 猫 ごはん 音楽 読書 散歩 天気 ゲーム 料理 コーヒー 自転車 花 空 鉄道 映画 日記 庭 手芸 星'.split(' ');
const CLIENTS = 'ABCDEFGHIJKLMNOPQRST'.split('').map((c) => `Client ${c}`);

const noise = (i: number): number => {
  const x = Math.sin(i * 127.1 + 7) * 43_758.5453;
  return x - Math.floor(x);
};
function series(first: number, step: number, count: number, base: number): Row<number>[] {
  return Array.from({ length: count }, (_, i) => {
    const t = first + i * step;
    const daily = step === HOUR ? 0.55 + 0.45 * Math.sin((((t / HOUR + 9) % 24) - 15) * (Math.PI / 12)) : 1;
    const part = i === count - 1 ? 0.4 : 1;
    return [t, Math.round(base * daily * (0.85 + 0.3 * noise(i)) * part)];
  });
}
/** `names` with falling counts, and what is left of `whole`. */
function split(whole: number, names: string[], share: number, fall: number): { top: Row<string>[]; other: number } {
  const top = names.map((name, i): Row<string> => [name, Math.round(whole * share * fall ** i)]);
  return { top, other: Math.max(0, whole - top.reduce((sum, [, n]) => sum + n, 0)) };
}

export function period(range: Range, hashtags = 20): Period {
  const midnight = Math.floor((NOW + JST) / DAY) * DAY - JST;
  const hour = Math.floor(NOW / HOUR) * HOUR;
  const [bucket, times] = (
    {
      '24h': ['hour', series(hour - 24 * HOUR, HOUR, 25, 420)],
      '7d': ['hour', series(hour - 168 * HOUR, HOUR, 169, 400)],
      '30d': ['day', series(midnight - 30 * DAY, DAY, 31, 7_600)],
      '1y': ['week', series(MONDAY, 7 * DAY, 53, 51_000)]
    } as const
  )[range];
  const total = times.reduce((sum, [, n]) => sum + n, 0);
  const part = (share: number): number => Math.round(total * share);
  const others = [part(0.06), part(0.02), part(0.01), part(0.005)] as const;
  return {
    range,
    at: NOW - 9 * 60,
    bucket,
    total,
    times,
    kinds: [
      [1, total - others.reduce((a, b) => a + b, 0)],
      [1111, others[0]],
      [42, others[1]],
      [20, others[2]],
      [30023, others[3]]
    ],
    languages: {
      ...split(total - part(0.14), ['ja', 'en', 'zh', 'es', 'de', 'pt', 'ko', 'fr'], 0.6, 0.38),
      none: part(0.14)
    },
    clients: { ...split(total - part(0.62), CLIENTS.slice(0, 12), 0.33, 0.66), none: part(0.62) },
    // as the server: no hashtags for 24 hours
    ...(range === '24h' ? {} : { hashtags: split(total, TAGS.slice(0, hashtags), 0.021, 0.86).top }),
    media: { image: part(0.21), video: part(0.03), none: part(0.77) },
    bots: part(0.05)
  };
}

export const answer = (hashtags = 20, ranges: Range[] = ['24h', '7d', '30d', '1y']): { periods: Period[] } => ({
  periods: ranges.map((r) => period(r, hashtags))
});
