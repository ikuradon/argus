// v3 §5: the WebUI searches only over REQ. Relevance pages carry `offset:`; CLOSED reasons map to
// the error texts and retries the HTTP search had.
import { describe, expect, it } from 'vitest';
import { closedError } from '../src/lib/controller.svelte';
import { offsetOf, pageSearch } from '../src/lib/queryops';
import { PageError } from '../src/lib/timeline';
import type { Expr } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const offset = (value: number): Expr => ({ type: 'predicate', predicate: { type: 'offset', value } });

describe('relevance page search text', () => {
  it('appends offset:N to the expression without its own offset:, also after an OR (no parentheses)', () => {
    expect(pageSearch(w('猫'), 0)).toBe('猫');
    expect(pageSearch(w('猫'), 20)).toBe('猫 offset:20');
    const or: Expr = { type: 'or', children: [w('猫'), w('犬')] };
    expect(pageSearch(or, 40)).toBe('猫 OR 犬 offset:40');
    const typed: Expr = { type: 'and', children: [w('猫'), offset(5)] };
    expect(offsetOf(typed)).toBe(5);
    expect(offsetOf(w('猫'))).toBe(0);
    expect(pageSearch(typed, 25)).toBe('猫 offset:25');
  });

  it('is null when offset:N would go over the length limit (256 characters)', () => {
    const long = w('あ'.repeat(250));
    expect(pageSearch(long, 0)).not.toBeNull();
    expect(pageSearch(long, 20)).toBeNull();
  });
});

describe('CLOSED reasons of a page REQ', () => {
  const as = (reason: string) => {
    const e = closedError(new PageError(reason, { type: 'retry' }));
    return { status: e.status, code: e.code, wait: e.retryAfterMs, title: e.shown.title };
  };
  it('known reasons become the API codes, with their texts and retries', () => {
    expect(as('rate-limited: retry later')).toMatchObject({ status: 429, code: 'rate_limited', wait: 60_000 });
    expect(as('rate-limited: initial request capacity')).toMatchObject({ status: 503, code: 'busy' });
    expect(as('error: search busy')).toMatchObject({ status: 503, code: 'busy' });
    expect(as('unsupported: search mode')).toMatchObject({ status: 422, code: 'unsupported_mode' });
    expect(as('invalid: query term has no tokens')).toMatchObject({ status: 400, code: 'empty_analysis' });
    expect(as('timeout')).toMatchObject({ status: 408, code: 'request_timeout' });
    expect(as('invalid: the follow list is too large')).toMatchObject({ status: 400, code: 'following_too_large' });
    expect(as('invalid: too many follow lists in one request')).toMatchObject({
      status: 400,
      code: 'following_too_large'
    });
    // the reason serve gives for a fifth is:bot (bots.rs BOTS_TOO_MANY)
    expect(as('invalid: is:bot more than 4 times in one request')).toMatchObject({
      status: 400,
      code: 'too_many_bot_filters',
      title: 'is:bot は 1 回の検索で 4 つまでです。'
    });
  });
  it('unknown reasons are classed by their prefix and never shown', () => {
    expect(as('error: <b>x</b>')).toMatchObject({ status: 503, code: undefined });
    expect(as('unsupported: <b>x</b>').title).toBe('この検索は実行できません。');
    expect(as('rate-limited: soon')).toMatchObject({ status: 429, wait: 60_000 });
    expect(as('disposed')).toMatchObject({ status: 0, title: '接続できませんでした。' });
  });
});
