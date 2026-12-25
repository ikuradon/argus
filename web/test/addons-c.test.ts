// Add-ons C: words that look like operators of unknown keys (`unknown_operators` of the parse
// answer) are explained next to the box and in the zero-hit help, with the server's suggestion.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Controller } from '../src/lib/controller.svelte';
import { RateGate } from '../src/lib/ratelimit';
import type { Expr, Synonyms, UnknownOperator } from '../src/lib/types';
import { resolveDates, resolveDatesMapped } from '../src/lib/dates';
import { asWritten, unknownNote, withSuggestion, zeroHelp } from '../src/lib/zerohelp';
import { fakeSockets } from './fakews';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });

describe('unknown operators (add-ons C)', () => {
  it('says the key is no operator and names the suggestion, or that it is planned', () => {
    expect(unknownNote({ key: 'autor', span: { start: 0, end: 6 }, suggestion: 'from' })).toBe(
      'autor: は演算子ではありません。from: のことですか？'
    );
    expect(unknownNote({ key: 'colour', span: { start: 0, end: 7 } })).toBe(
      'colour: は演算子ではありません。語として探します。'
    );
    expect(unknownNote({ key: 'likes', span: { start: 0, end: 6 }, planned: true })).toBe(
      'likes: はまだ使えません。語として探します。'
    );
  });

  it('replaces the key at its span by the suggestion', () => {
    const u: UnknownOperator = { key: 'autor', span: { start: 2, end: 8 }, suggestion: 'from' };
    expect(withSuggestion('猫 autor:x', u)).toBe('猫 from:x');
    expect(withSuggestion('-autor:x 猫', { ...u, span: { start: 1, end: 7 } })).toBe('-from:x 猫');
  });

  it('the zero-hit help offers the server suggestion and lists the rest', () => {
    const ast = and(w('猫'), w('autor:x'), { type: 'not', child: w('colour:red') }, w('likes:9'));
    const unknown: UnknownOperator[] = [
      { key: 'autor', span: { start: 2, end: 8 }, suggestion: 'from' },
      { key: 'colour', span: { start: 11, end: 18 } },
      { key: 'likes', span: { start: 23, end: 29 }, planned: true }
    ];
    const input = '猫 autor:x -colour:red likes:9';
    const help = zeroHelp(ast, input, unknown);
    expect(help.spelling).toEqual([{ written: 'autor:x', fixed: 'from:x', text: '猫 from:x -colour:red likes:9' }]);
    expect(help.unknown).toEqual([
      'colour: は演算子ではありません。語として探します。',
      'likes: はまだ使えません。語として探します。'
    ]);
    // without the server's list, the page's own guess still works
    expect(zeroHelp(and(w('猫'), w('form:x')), '猫 form:x').spelling[0]?.fixed).toBe('from:x');
  });
});

describe('the parse view keeps unknown operators in UTF-16 of the typed text', () => {
  let answer: unknown;
  beforeEach(() => {
    vi.stubGlobal('location', { protocol: 'http:', host: 'x' });
    vi.stubGlobal(
      'fetch',
      async () => new Response(JSON.stringify(answer), { status: 200, headers: { 'content-type': 'application/json' } })
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  const make = () =>
    new Controller({
      gate: new RateGate(1000, 1000, undefined, null),
      websocketCtor: fakeSockets().ctor,
      countWebsocketCtor: fakeSockets().ctor,
      wsUrl: () => 'ws://x/'
    });

  it('names the synonyms of a word and quotes it to turn them off', async () => {
    const c = make();
    answer = {
      grammar_version: 10,
      ast: and(w('猫'), w('寿司')),
      canonical: '猫 寿司',
      warnings: [],
      synonyms: [{ span: { start: 4, end: 10 }, words: ['鮨', 'sushi'] }]
    };
    c.setInput('猫 寿司');
    const view = await c.parseNow('user');
    expect(view?.synonyms).toEqual([{ span: { start: 2, end: 4 }, words: ['鮨', 'sushi'] }]);
    expect(asWritten(c.input, view?.synonyms[0] as Synonyms)).toBe('猫 "寿司"');
  });

  it('maps UTF-8 spans to UTF-16, also after a resolved relative date', async () => {
    const c = make();
    // 猫 is 3 bytes and 1 UTF-16 unit; `昨日` is sent as a JST day (10 characters)
    answer = {
      grammar_version: 10,
      ast: and(w('猫'), w('autor:x')),
      canonical: '猫 autor:x',
      warnings: ['unknown_operator'],
      unknown_operators: [{ key: 'autor', span: { start: 4, end: 10 }, suggestion: 'from' }]
    };
    c.setInput('猫 autor:x');
    const view = await c.parseNow('user');
    expect(view?.unknown).toEqual([{ key: 'autor', span: { start: 2, end: 8 }, suggestion: 'from' }]);
    expect(withSuggestion(c.input, view?.unknown[0] as UnknownOperator)).toBe('猫 from:x');

    const typed = 'since:昨日 autor:x';
    const sent = typed.replace('昨日', '2026-12-19');
    answer = {
      grammar_version: 10,
      ast: and(w('autor:x')),
      canonical: sent,
      warnings: ['unknown_operator'],
      unknown_operators: [{ key: 'autor', span: { start: 17, end: 23 }, suggestion: 'from' }]
    };
    c.setInput(typed);
    const second = await c.parseNow('user');
    expect(second?.unknown[0]?.span).toEqual({ start: 9, end: 15 });
    expect(typed.slice(9, 15)).toBe('autor:');
  });

  it('an older server without the list gives none', async () => {
    const c = make();
    answer = { grammar_version: 10, ast: w('猫'), canonical: '猫', warnings: [] };
    c.setInput('猫');
    expect((await c.parseNow('user'))?.unknown).toEqual([]);
  });
});

describe('relative day words with the synonyms of since:/until: (add-ons C)', () => {
  // Monday 2024-03-04 00:00 JST
  const MONDAY = Date.UTC(2024, 2, 3, 15, 0, 0);
  it('after:/before:, any case and a full-width colon become since:/until: days', () => {
    const cases: [string, string][] = [
      ['猫 after:昨日', '猫 since:2024-03-03'],
      ['猫 Before：3日前', '猫 until:2024-03-01'],
      ['猫 Since:今日', '猫 since:2024-03-04'],
      ['猫 since：先週', '猫 since:2024-02-26'],
      ['猫 -AFTER:今週', '猫 -since:2024-03-04'],
      ['{after:昨日 x}', '{since:2024-03-03 x}'],
      ['猫 after:-1d before:2024-03-01', '猫 after:-1d before:2024-03-01'],
      ['猫 "after:昨日"', '猫 "after:昨日"'],
      ['猫 xafter:昨日', '猫 xafter:昨日']
    ];
    for (const [input, output] of cases) expect(resolveDates(input, MONDAY), input).toBe(output);
  });

  it('maps positions after a rewritten synonym back to the typed text', () => {
    const typed = 'Before：3日前 autor:x';
    const { text, back } = resolveDatesMapped(typed, MONDAY);
    expect(text).toBe('until:2024-03-01 autor:x');
    const at = text.indexOf('autor:');
    expect(typed.slice(back(at), back(at + 6, true))).toBe('autor:');
    // a position inside the rewritten term maps to the whole typed term
    expect([back(3), back(10, true)]).toEqual([0, 10]);
  });

  it('the zero-hit help accepts the synonym values of the server suggestion', () => {
    const ast = and(w('猫'), w('hass:photos'));
    const help = zeroHelp(ast, '猫 hass:photos', [{ key: 'hass', span: { start: 2, end: 7 }, suggestion: 'has' }]);
    expect(help.spelling[0]?.text).toBe('猫 has:photos');
  });
});
