// What the page says about failures. Server `message` strings and relay NOTICE text are never shown:
// only fixed codes map to texts (`errors` and `notes` in lib/i18n/dict/). A failure keeps its code,
// not its text, so the text follows a change of the language.

import { t, type Dict } from './i18n/index.svelte';

export type ErrorKey = keyof Dict['errors'];
export type NoteKey = keyof Dict['notes'];
export type Retry = 'manual' | 'restart' | 'none';

/** What the reader can do about each failure. */
const RETRY: Record<ErrorKey, Retry> = {
  syntax: 'none',
  invalid_value: 'none',
  positive_required: 'none',
  invalid_live_placement: 'none',
  invalid_date: 'none',
  invalid_proximity: 'none',
  invalid_around: 'none',
  invalid_prefix: 'none',
  too_many_prefixes: 'none',
  invalid_similar_placement: 'none',
  similar_not_found: 'none',
  unsupported_similar: 'none',
  live_prefix_limit: 'manual',
  aggregate_range: 'none',
  aggregate_busy: 'manual',
  invalid_offset_placement: 'none',
  offset_requires_websocket: 'none',
  invalid_live_value: 'none',
  invalid_mode_placement: 'none',
  invalid_sort_placement: 'none',
  invalid_include_placement: 'none',
  invalid_nsfw_placement: 'none',
  following_too_large: 'none',
  invalid_per_author_placement: 'none',
  per_author_with_offset: 'none',
  unsupported_operator: 'none',
  invalid_step: 'none',
  sort_needs_keywords: 'none',
  too_many_bot_filters: 'none',
  unsupported_has_zap: 'none',
  // a feed just published takes a few seconds to be found
  feed_not_found: 'manual',
  invalid_feed: 'none',
  unsupported_feed: 'none',
  feed_too_large: 'none',
  feed_too_deep: 'none',
  feed_cycle: 'none',
  // a list just published takes a few seconds, like a feed
  list_not_found: 'manual',
  list_empty: 'none',
  list_too_large: 'none',
  me_required: 'none',
  invalid_me_placement: 'none',
  unsupported_mode: 'none',
  invalid_mode: 'none',
  semantic_busy: 'manual',
  semantic_unavailable: 'manual',
  invalid_request: 'none',
  invalid_cursor: 'restart',
  cursor_expired: 'restart',
  cursor_generation_unavailable: 'restart',
  query_too_expensive: 'none',
  result_too_large: 'none',
  live_requires_websocket: 'none',
  rate_limited: 'manual',
  busy: 'manual',
  snapshot_unavailable: 'manual',
  request_timeout: 'manual',
  not_acceptable: 'none',
  page_unprocessable: 'none',
  page_unreachable: 'manual',
  page_grammar: 'none',
  page_unexpected: 'manual',
  page_empty: 'none',
  page_live_only: 'none',
  page_more_failed: 'manual',
  page_refused: 'none',
  page_server_busy: 'manual',
  page_no_answer: 'manual',
  page_search_failed: 'manual',
  page_search_unsupported: 'none',
  page_wait: 'manual',
  page_counts_failed: 'manual',
  page_topics_failed: 'manual'
};

export class Shown {
  constructor(
    readonly key: ErrorKey,
    readonly retry: Retry = RETRY[key]
  ) {}
  get title(): string {
    return t().errors[this.key].title;
  }
  get hint(): string | undefined {
    return (t().errors[this.key] as { title: string; hint?: string }).hint;
  }
}

/** The text of a server code; an unknown code is classed by its HTTP status and never shown as text. */
export function showCode(code: string | undefined, status: number): Shown {
  if (code && !code.startsWith('page_') && Object.hasOwn(RETRY, code)) return new Shown(code as ErrorKey);
  if (status === 429) return new Shown('rate_limited');
  if (status === 503) return new Shown('busy');
  if (status === 408) return new Shown('request_timeout');
  if (status === 422) return new Shown('page_unprocessable');
  if (status >= 400 && status < 500) return new Shown('invalid_request');
  return new Shown('page_unreachable');
}

/** The search was answered but the server could not keep it open for new posts. */
export const UNAVAILABLE_NOTE: Record<'limit' | 'behind' | 'prefix', NoteKey> = {
  prefix: 'unavailable_prefix',
  limit: 'unavailable_limit',
  behind: 'unavailable_behind'
};

/** Why the subscription stopped (timeline.ts `StopReason`). Unknown relay reasons are not shown verbatim. */
export const STOP_NOTE: Record<string, NoteKey> = {
  limit: 'limit',
  invalid: 'invalid',
  unsupported: 'unsupported',
  mismatch: 'mismatch',
  unknown: 'unknown',
  attempts: 'attempts',
  timeout: 'timeout'
};
