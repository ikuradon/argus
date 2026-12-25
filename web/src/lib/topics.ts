// Recent topics (add-ons D, `/api/topics`): the words that stand out in a random sample of the
// posts of a range. Read-only and light: a fixed range, at most 20 words, cached by the server for
// a minute.

import { ApiError, post } from './api';
import { showCode } from './messages';

export const TOPIC_RANGES = ['1h', '6h', '24h', '7d'] as const;
export type TopicRange = (typeof TOPIC_RANGES)[number];

export interface Topic {
  text: string;
  /** Sampled posts holding it. */
  count: number;
}
export interface Topics {
  range: TopicRange;
  /** Posts sampled (at most 200). */
  sampled: number;
  topics: Topic[];
}

/** The server's answer, checked; null when it is not one. */
export function readTopics(json: unknown): Topics | null {
  if (typeof json !== 'object' || json === null) return null;
  const o = json as Record<string, unknown>;
  if (!TOPIC_RANGES.some((r) => r === o.range) || typeof o.sampled !== 'number' || !Array.isArray(o.topics))
    return null;
  const topics: Topic[] = [];
  // an entry the page cannot show is skipped, the others still are
  for (const t of o.topics as unknown[]) {
    if (typeof t !== 'object' || t === null) continue;
    const { text, count } = t as Record<string, unknown>;
    if (typeof text !== 'string' || text.length === 0 || text.length > 64 || typeof count !== 'number') continue;
    topics.push({ text, count });
  }
  return { range: o.range as TopicRange, sampled: o.sampled, topics };
}

export async function loadTopics(range: TopicRange, signal: AbortSignal): Promise<Topics> {
  const topics = readTopics(await post<unknown>('/api/topics', { range, size: 12 }, signal));
  if (!topics) throw new ApiError(200, 'bad_json', undefined, undefined, showCode(undefined, 0));
  return topics;
}

/** The search of a topic: the word, quoted when the grammar would read it as something else. */
export function topicQuery(text: string): string {
  return /^[\p{L}\p{N}_]+$/u.test(text) && !/^(OR|AND|AROUND|BEFORE)$/u.test(text)
    ? text
    : `"${text.replaceAll('"', '')}"`;
}
