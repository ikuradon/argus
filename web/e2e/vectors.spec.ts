import { readFileSync } from 'node:fs';
import { serialize } from '../src/lib/serialize';
import { utf8ToUtf16 } from '../src/lib/queryops';
import type { Expr } from '../src/lib/types';
import { expect, test } from './fixtures';

// The TypeScript serializer and the Rust parser must agree (docs/history/s5-design.md §4.4, T3).
// This talks to the real `argus serve` of a stack started with a high rate limit, so the many
// parse calls never touch the public-rate fixtures of other tests.
const vectors = JSON.parse(readFileSync(new URL('../../tests/query-vectors.json', import.meta.url), 'utf8')) as {
  valid: { q: string; ast: Expr; canonical: string; warnings: string[] }[];
  invalid: { q: string; code: string; span: { start: number; end: number } }[];
};

interface Parsed {
  ast: Expr;
  canonical: string;
  grammar_version: number;
}

test.describe('vectors against the real parser (T3)', () => {
  test('every valid vector parses to the shared AST and canonical text, and serialize(ast) re-parses identically', async ({
    request,
    app
  }) => {
    const parse = async (q: string): Promise<Parsed> => {
      const r = await request.post(`${app.origin}/api/query/parse`, { data: { q } });
      expect(r.status(), q).toBe(200);
      return (await r.json()) as Parsed;
    };
    for (const v of vectors.valid) {
      const got = await parse(v.q);
      expect(got.grammar_version).toBe(3);
      expect(got.ast, v.q).toEqual(v.ast);
      expect(got.canonical, v.q).toBe(v.canonical);
      const again = await parse(serialize(v.ast));
      expect(again.ast, `re-parse of ${v.q}`).toEqual(v.ast);
      expect(again.canonical).toBe(v.canonical);
    }
  });

  test('every invalid vector gets its code and a span that maps onto UTF-16', async ({ request, app }) => {
    for (const v of vectors.invalid) {
      const r = await request.post(`${app.origin}/api/query/parse`, { data: { q: v.q } });
      expect(r.status(), v.q).toBeGreaterThanOrEqual(400);
      const body = (await r.json()) as { code: string; span?: { start: number; end: number } };
      expect(body.code, v.q).toBe(v.code);
      expect(body.span, v.q).toEqual(v.span);
      expect(utf8ToUtf16(v.q, v.span.end)).toBeLessThanOrEqual(v.q.length);
    }
  });

  test('seeded random expressions: serialize(server ast) is the server canonical text', async ({ request, app }) => {
    let seed = 20261206;
    const rnd = (n: number) => {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      return seed % n;
    };
    const words = ['猫', '犬', 'cat', 'foo', 'ねこ', 'a-b', '12:30', 'Re:ゼロ', 'OR:', 'ＯＲ', '😀', 'x_y'];
    const keyed = [
      'kind:1',
      'kind:42',
      't:nostr',
      't:"猫 写真"',
      'since:2026-12-14',
      'until:2026-12-10',
      'has:image',
      'site:example.org',
      'from:' + 'ab'.repeat(32),
      'language:ja'
    ];
    const atom = (): string => {
      const k = rnd(6);
      if (k === 0) return `"${words[rnd(words.length)]} ${words[rnd(words.length)]}"`;
      if (k === 1) return keyed[rnd(keyed.length)] as string;
      return words[rnd(words.length)] as string;
    };
    const build = (depth: number): string => {
      const parts: string[] = [];
      for (let i = 0, n = 1 + rnd(3); i < n; i++) {
        let t = depth > 0 && rnd(4) === 0 ? `(${build(depth - 1)})` : atom();
        if (rnd(5) === 0) t = `-${t.startsWith('-') ? `(${t})` : t}`;
        parts.push(t);
      }
      return parts.join(rnd(3) === 0 ? ' OR ' : ' ');
    };
    let checked = 0;
    for (let i = 0; i < 400; i++) {
      const q = build(2);
      const r = await request.post(`${app.origin}/api/query/parse`, { data: { q } });
      if (r.status() !== 200) continue; // limits and positive-condition rules reject some random shapes
      const got = (await r.json()) as Parsed;
      expect(serialize(got.ast), q).toBe(got.canonical);
      const again = await request.post(`${app.origin}/api/query/parse`, { data: { q: got.canonical } });
      expect(again.status(), got.canonical).toBe(200);
      expect(((await again.json()) as Parsed).canonical, q).toBe(got.canonical);
      checked += 1;
    }
    expect(checked).toBeGreaterThan(100);
  });
});
