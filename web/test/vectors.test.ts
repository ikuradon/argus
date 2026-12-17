import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { applyForm, toForm } from '../src/lib/form';
import {
  checkLimits,
  forHttp,
  getAt,
  hasLive,
  replaceAt,
  topChildren,
  utf8ToUtf16,
  withLive
} from '../src/lib/queryops';
import { countOperators, serialize } from '../src/lib/serialize';
import type { Expr } from '../src/lib/types';

const vectors = JSON.parse(readFileSync(new URL('../../tests/query-vectors.json', import.meta.url), 'utf8')) as {
  grammar_version: number;
  valid: { q: string; ast: Expr; canonical: string; warnings: string[] }[];
  invalid: { q: string; code: string; span: { start: number; end: number } }[];
};

describe('shared query vectors (T1, T2)', () => {
  it('uses the grammar version this UI expects', () => {
    expect(vectors.grammar_version).toBe(3);
  });

  it.each(vectors.valid.map((v) => [v.q, v] as const))('serialize(ast) is the canonical text: %s', (_q, v) => {
    expect(serialize(v.ast)).toBe(v.canonical);
  });

  it.each(vectors.valid.map((v) => [v.q, v] as const))(
    'decomposing into chips and rebuilding keeps the canonical text: %s',
    (_q, v) => {
      const kids = topChildren(v.ast);
      const rebuilt: Expr = kids.length === 1 ? (kids[0] as Expr) : { type: 'and', children: kids };
      expect(serialize(rebuilt)).toBe(v.canonical);
      // removing and restoring one node by path leaves everything else in place
      if (v.ast.type === 'and') {
        const node = getAt(v.ast, [0]) as Expr;
        const without = replaceAt(v.ast, [0], null);
        expect(without === null || serialize(without) !== v.canonical || v.ast.children.length === 1).toBe(true);
        const back = replaceAt(v.ast, [0], node);
        expect(back && serialize(back)).toBe(v.canonical);
      }
    }
  );

  it.each(vectors.valid.map((v) => [v.q, v] as const))(
    'opening and applying an untouched form never changes the text: %s',
    (_q, v) => {
      const { form } = toForm(v.ast);
      const applied = applyForm(v.ast, form);
      expect(applied && serialize(applied)).toBe(v.canonical);
    }
  );

  it('every invalid vector has a code the UI can show, and spans convert to UTF-16', () => {
    for (const v of vectors.invalid) {
      const start = utf8ToUtf16(v.q, v.span.start);
      const end = utf8ToUtf16(v.q, v.span.end);
      expect(start).toBeGreaterThanOrEqual(0);
      expect(end).toBeGreaterThanOrEqual(start);
      expect(end).toBeLessThanOrEqual(v.q.length);
    }
    expect(new Set(vectors.invalid.map((v) => v.code))).toEqual(
      new Set([
        'invalid_date',
        'invalid_live_placement',
        'invalid_live_value',
        'invalid_offset_placement',
        'invalid_mode_placement',
        'invalid_sort_placement',
        'invalid_value',
        'positive_required',
        'syntax',
        'unsupported_has_zap',
        'unsupported_mode'
      ])
    );
  });

  it('counts operators like the grammar for the vectors that fit', () => {
    for (const v of vectors.valid) {
      if (v.q === v.canonical) expect(countOperators(v.ast)).toBeLessThanOrEqual(5);
    }
  });
});

const ast = (q: string): Expr => (vectors.valid.find((v) => v.q === q) as { ast: Expr }).ast;

describe('live generation (T5)', () => {
  it('keeps a root OR inside parentheses', () => {
    const out = withLive(ast('foo OR bar baz'), true) as Expr;
    expect(serialize(out)).toBe('(foo OR bar baz) live:true');
  });
  it('replaces an existing live:false and removes live when turned off', () => {
    const base = ast('(猫 live:false)');
    expect(serialize(withLive(base, true) as Expr)).toBe('猫 live:true');
    expect(serialize(withLive(withLive(base, true), false) as Expr)).toBe('猫');
    expect(hasLive(withLive(base, true))).toBe(true);
    expect(hasLive(withLive(base, false))).toBe(false);
  });
  it('reads and moves a modifier written inside an OR branch (it applies to the whole query)', () => {
    const branch = ast('foo OR bar live:true');
    expect(hasLive(branch)).toBe(true);
    expect(serialize(withLive(branch, true) as Expr)).toBe('(foo OR bar) live:true');
    expect(serialize(withLive(branch, false) as Expr)).toBe('foo OR bar');
    expect(forHttp(branch)).toBe('foo OR bar');
  });
  it('never duplicates live and flattens nested ones', () => {
    expect(serialize(withLive(ast('(foo (bar live:true))'), true) as Expr)).toBe('foo bar live:true');
  });
  it('forHttp removes live leaves but keeps a quoted "live:true"', () => {
    expect(forHttp(ast('(foo OR bar) live:true mode:keyword'))).toBe('(foo OR bar) mode:keyword');
    expect(forHttp(ast('foo "live:true"'))).toBe('foo "live:true"');
    expect(forHttp({ type: 'predicate', predicate: { type: 'live', value: true } })).toBeNull();
    expect(forHttp(null)).toBeNull();
  });
});

const word = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const kind = (value: number): Expr => ({ type: 'predicate', predicate: { type: 'kind', value } });

describe('grammar limits of generated expressions (T6)', () => {
  it('four keyed terms plus live is exactly five operators', () => {
    const base: Expr = { type: 'and', children: [kind(1), kind(2), kind(3), kind(4)] };
    expect(checkLimits(withLive(base, true)).operators).toBe(5);
    expect(checkLimits(withLive(base, true)).ok).toBe(true);
  });
  it('a root OR gains a parenthesis pair: 3 ORs + parens + live = 5 passes, 4 ORs = 6 fails', () => {
    const or = (n: number): Expr => ({ type: 'or', children: Array.from({ length: n }, (_, i) => word(`w${i}`)) });
    expect(checkLimits(withLive(or(4), true))).toMatchObject({ operators: 5, ok: true });
    expect(checkLimits(withLive(or(5), true))).toMatchObject({ operators: 6, ok: false, reason: 'operators' });
  });
  it('counts characters as Unicode scalars and bytes separately', () => {
    const astral = (n: number): Expr => word('\u{1F600}'.repeat(n));
    expect(checkLimits(astral(256))).toMatchObject({ chars: 256, bytes: 1024, ok: true });
    expect(checkLimits(astral(257))).toMatchObject({ chars: 257, ok: false, reason: 'chars' });
    expect(checkLimits(word('あ'.repeat(256)))).toMatchObject({ chars: 256, bytes: 768, ok: true });
  });
});
