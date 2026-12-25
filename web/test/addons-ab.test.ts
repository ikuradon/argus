// Add-ons A+B: the WebUI on grammar 5 and the count graph.

import { afterEach, describe, expect, it, vi } from 'vitest';
import { RANGES, bucketInstant, bucketLabel, loadCounts, niceMax, readCounts } from '../src/lib/aggregate';
import { ApiError } from '../src/lib/api';
import { complete } from '../src/lib/complete';
import { applyForm, formText, toForm } from '../src/lib/form';
import { positiveTerms } from '../src/lib/content';
import { chipsOf, withRange } from '../src/lib/queryops';
import { countOperators, serialize } from '../src/lib/serialize';
import type { Expr } from '../src/lib/types';
import { misspelled, positive, zeroHelp } from '../src/lib/zerohelp';

const pred = (predicate: unknown): Expr => ({ type: 'predicate', predicate }) as Expr;
const and = (...children: Expr[]): Expr => ({ type: 'and', children });
const word = (value: string) => pred({ type: 'word', value });
const answer = {
  grammar_version: 10,
  bucket: 'hour',
  since: 1797692400,
  until: 1797699599,
  times: [
    [1797692400, 12],
    [1797696000, 0]
  ],
  kinds: [
    [1, 10],
    [42, 2]
  ],
  other_kinds: 0,
  warnings: []
};

describe('grammar 5 in the page', () => {
  const near = pred({ type: 'near', value: { text: '東京 タワー', slop: 3 } });
  const since = pred({ type: 'since', value: { type: 'relative', value: '-7d' } });
  const until = pred({ type: 'until', value: { type: 'instant', value: '2026-12-20T01:00:00Z' } });
  const to = pred({ type: 'mention', value: { type: 'nip05', value: { name: '_', domain: 'example.org' } } });
  const isReply = pred({ type: 'is', value: 'reply' });
  const thread = pred({ type: 'thread', value: 'ab'.repeat(32) });

  it('writes the new nodes in canonical form and counts them like the server', () => {
    const ast = and(word('猫'), near, since, until, to, isReply, thread);
    expect(serialize(ast)).toBe(
      `猫 "東京 タワー"~3 since:-7d until:2026-12-20T01:00:00Z to:_@example.org is:reply thread:${'ab'.repeat(32)}`
    );
    // near, since, until, to, is, thread: one each
    expect(countOperators(ast)).toBe(6);
    expect(countOperators({ type: 'not', child: isReply })).toBe(2);
  });

  it('shows them as chips, keeps them through the form, and reads dates of every form there', () => {
    const ast = and(word('猫'), near, since, until, to, isReply);
    expect(chipsOf(ast).map((c) => c.label)).toEqual(['語', '近接', '開始', '終了', '宛先', '返信']);
    const { form } = toForm(ast);
    expect(form.since[0]?.text).toBe('-7d');
    expect(form.until[0]?.text).toBe('2026-12-20T01:00:00Z');
    expect(form.to[0]?.text).toBe('_@example.org');
    expect(formText(applyForm(ast, form))).toBe(serialize(ast));
  });

  it('zero-hit help knows the new keys and values', () => {
    expect(misspelled('Is:reply')).toBe('is:reply');
    expect(misspelled('thraed:note1x')).toBe('thread:note1x');
    expect(zeroHelp(and(word('猫'), word('Since:-7d')), '猫 Since:-7d').spelling[0]?.text).toBe('猫 since:-7d');
    expect(zeroHelp(and(word('猫'), word('Is:yes')), '猫 Is:yes').spelling).toEqual([]);
    // either can go: a proximity quote and is:reply are both positive
    expect(zeroHelp(and(near, isReply), '"東京 タワー"~3 is:reply').drops.map((d) => d.text)).toEqual([
      'is:reply',
      '"東京 タワー"~3'
    ]);
    expect(positive({ type: 'not', child: isReply })).toBe(false);
  });

  it('completion offers is:, thread: and relative times', () => {
    expect(complete('i', 1)?.items.map((i) => i.label)).toContain('is:');
    expect(complete('is:', 3)?.items.map((i) => i.label)).toEqual(['is:reply', 'is:bot', 'is:quote', 'is:bridged']);
    expect(complete('th', 2)?.items.map((i) => i.label)).toContain('thread:');
    expect(complete('since:-', 7)?.items.map((i) => i.label)).toEqual(['since:-24h']);
  });
});

describe('the count graph', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('reads only well-formed answers', () => {
    expect(readCounts(answer)).toEqual({
      bucket: 'hour',
      since: 1797692400,
      until: 1797699599,
      times: answer.times,
      kinds: answer.kinds,
      otherKinds: 0,
      warnings: []
    });
    for (const bad of [
      null,
      { ...answer, bucket: 'week' },
      { ...answer, times: [[1, -1]] },
      { ...answer, times: [[1, 1.5]] },
      { ...answer, kinds: Array.from({ length: 21 }, (_, i) => [i, 1]) },
      { ...answer, since: '1' }
    ])
      expect(readCounts(bad), JSON.stringify(bad)).toBeNull();
  });

  it('asks for the chosen range up to now, and turns errors into codes', async () => {
    const calls: unknown[] = [];
    let reply = new Response(JSON.stringify(answer), { status: 200 });
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      calls.push([url, JSON.parse(String(init.body))]);
      return reply;
    });
    const range = RANGES.find((r) => r.id === '7d');
    if (!range) throw new Error('7d');
    const now = 1797778799_000;
    await loadCounts('猫', range, new AbortController().signal, now);
    // until is the server's now
    expect(calls).toEqual([['/api/aggregate', { q: '猫', bucket: 'hour', since: 1797778799 - 7 * 86400 + 1 }]]);
    // a client clock ahead of the server: the server's default range, asked once more
    calls.length = 0;
    const replies = [
      new Response(JSON.stringify({ code: 'aggregate_range', message: 'x' }), { status: 400 }),
      new Response(JSON.stringify(answer), { status: 200 })
    ];
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      calls.push([url, JSON.parse(String(init.body))]);
      return replies.shift();
    });
    expect((await loadCounts('猫', range, new AbortController().signal, now + 30 * 86400_000)).since).toBe(1797692400);
    expect(calls).toEqual([
      ['/api/aggregate', { q: '猫', bucket: 'hour', since: 1797778799 + 23 * 86400 + 1 }],
      ['/api/aggregate', { q: '猫' }]
    ]);
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      calls.push([url, JSON.parse(String(init.body))]);
      return reply;
    });
    for (const [status, code, retry] of [
      [503, 'aggregate_busy', undefined],
      [422, 'query_too_expensive', undefined],
      [429, 'rate_limited', 5000]
    ] as const) {
      reply = new Response(JSON.stringify({ code, message: 'x' }), { status });
      const e = await loadCounts('猫', range, new AbortController().signal, now).catch((x: unknown) => x);
      expect(e).toBeInstanceOf(ApiError);
      expect((e as ApiError).code).toBe(code);
      expect((e as ApiError).retryAfterMs).toBe(retry);
      expect((e as ApiError).shown.title).not.toBe('');
    }
    reply = new Response('{"bucket":"hour"}', { status: 200 });
    expect(
      ((await loadCounts('猫', range, new AbortController().signal, now).catch((x: unknown) => x)) as ApiError).code
    ).toBe('bad_json');
  });

  it('labels buckets in JST and narrows with grammar-5 instants', () => {
    // 2026-12-20T00:00:00+09:00
    const midnight = Date.UTC(2026, 11, 19, 15) / 1000;
    expect(bucketLabel(midnight, 'day')).toBe('2026/12/20');
    expect(bucketLabel(midnight + 10 * 3600, 'hour')).toBe('12/20 10時');
    expect(bucketInstant(midnight + 10 * 3600)).toBe('2026-12-20T10:00:00+09:00');
    expect(bucketInstant(midnight + 11 * 3600 - 1)).toBe('2026-12-20T10:59:59+09:00');
  });

  it('narrows through the expression: a root OR keeps its parentheses, offset and old dates go', () => {
    const S = '2026-12-20T10:00:00+09:00';
    const U = '2026-12-20T10:59:59+09:00';
    const range = (e: Expr) => {
      const r = withRange(e, S, U);
      return r ? serialize(r) : null;
    };
    const or: Expr = { type: 'or', children: [word('猫'), word('犬')] };
    expect(range(or)).toBe(`(猫 OR 犬) since:${S} until:${U}`);
    const old = and(
      word('猫'),
      pred({ type: 'since', value: { type: 'relative', value: '-7d' } }),
      pred({ type: 'offset', value: 20 })
    );
    expect(range(old)).toBe(`猫 since:${S} until:${U}`);
    // a negated date stays (it is a condition of its own)
    const neg = and(word('猫'), {
      type: 'not',
      child: pred({ type: 'until', value: { type: 'relative', value: '-1d' } })
    });
    expect(range(neg)).toBe(`猫 -until:-1d since:${S} until:${U}`);
    // over 8 operators: refused, not sent
    const busy = and(
      word('猫'),
      pred({ type: 'is', value: 'reply' }),
      pred({ type: 'has', value: 'image' }),
      pred({ type: 'kind', value: 1 }),
      pred({ type: 'kind', value: 42 }),
      pred({ type: 'tag', value: 'x' }),
      pred({ type: 'tag', value: 'y' }),
      pred({ type: 'tag', value: 'z' })
    );
    expect(range(busy)).toBeNull();
  });

  it('highlights the words of a proximity quote', () => {
    expect(positiveTerms(and(word('猫'), pred({ type: 'near', value: { text: '東京 タワー', slop: 3 } })))).toEqual([
      '猫',
      '東京',
      'タワー'
    ]);
  });

  it('rounds the axis top', () => {
    expect([0, 1, 3, 7, 12, 99, 101, 4500].map(niceMax)).toEqual([1, 1, 5, 10, 20, 100, 200, 5000]);
  });

  it('stays inside the server limits', () => {
    for (const r of RANGES) expect(r.seconds).toBeLessThanOrEqual(r.bucket === 'hour' ? 14 * 86400 : 400 * 86400);
  });
});
