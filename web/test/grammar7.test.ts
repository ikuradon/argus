// Grammar 7 in the page: chips, the form, completion, the text a post was found by, short pages.

import { describe, expect, it } from 'vitest';
import { complete } from '../src/lib/complete';
import { matchedTexts, positiveTerms } from '../src/lib/content';
import { applyForm, formText, toForm } from '../src/lib/form';
import { extraTexts, postTitle } from '../src/lib/kinds';
import { chipsOf, hasPerAuthor } from '../src/lib/queryops';
import { countOperators, serialize } from '../src/lib/serialize';
import type { Expr, Predicate } from '../src/lib/types';
import { misspelled, positive, zeroHelp } from '../src/lib/zerohelp';

const p = (predicate: Predicate): Expr => ({ type: 'predicate', predicate });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });
const all = and(
  p({ type: 'title', value: '日記 1' }),
  p({ type: 'len', value: { min: 280 } }),
  p({ type: 'quoting', value: { type: 'event', value: 'ab'.repeat(32) } }),
  p({ type: 'geo', value: { cell: 'xn76u', radius: 1500 } }),
  p({ type: 'url', value: 'example.com/a' }),
  p({ type: 'client', value: 'my app' }),
  p({ type: 'per_author', value: 2 })
);
const text = `title:"日記 1" len:>=280 quote:${'ab'.repeat(32)} geo:xn76u~1500m url:example.com/a client:"my app" per_author:2`;

describe('grammar 7 in the page', () => {
  it('writes the new terms, counts them (not per_author:) and labels their chips', () => {
    expect(serialize(all)).toBe(text);
    expect(countOperators(all)).toBe(6);
    expect(chipsOf(all).map((c) => c.label)).toEqual([
      'タイトル',
      '文字数',
      '引用元',
      '場所',
      'URL',
      'クライアント',
      '1 人あたり'
    ]);
    expect(chipsOf(p({ type: 'is', value: 'quote' }))[0]?.label).toBe('引用');
    expect(hasPerAuthor(all)).toBe(true);
    expect(positive(p({ type: 'per_author', value: 2 }))).toBeNull();
  });

  it('opens them in the form, keeps them, and writes edited ones', () => {
    const { form, opaque } = toForm(all);
    expect(opaque).toBe(0);
    expect(formText(applyForm(all, form))).toBe(text);
    expect(form.len[0]?.text).toBe('>=280');
    form.len[0] = { ...form.len[0], text: '100 .. 500' };
    form.geo[0] = { ...form.geo[0], text: 'xn76u ~ 5km' };
    form.perAuthor.length = 0;
    const next = formText(applyForm(all, form));
    expect(next).toContain('len:100..500');
    expect(next).toContain('geo:xn76u~5km');
    expect(next).not.toContain('per_author');
    // a second `len:` stays in the expression as it is
    const two = and(p({ type: 'len', value: { min: 1 } }), p({ type: 'len', value: { max: 9 } }));
    expect(toForm(two).opaque).toBe(1);
  });

  it('completes and corrects the new keys', () => {
    expect(complete('per_', 4)?.items.map((i) => i.insert)).toEqual(['per_author:']);
    expect(complete('per_author:', 11)?.items.map((i) => i.insert)).toContain('per_author:2');
    expect(complete('len:>', 5)?.items.map((i) => i.insert)).toEqual(['len:>=280']);
    expect(misspelled('Title:x')).toBe('title:x');
    expect(misspelled('tilte:x')).toBe('title:x');
    expect(zeroHelp(p({ type: 'word', value: 'Len:abc' }), 'Len:abc').spelling).toEqual([]);
    expect(zeroHelp(p({ type: 'word', value: 'Len:>=9' }), 'Len:>=9').spelling[0]?.fixed).toBe('len:>=9');
  });
});

describe('the text a post was found by', () => {
  const tags = [
    ['subject', '件名'],
    ['summary', 'まとめ'],
    ['alt', '海辺のネコ'],
    ['imeta', 'url https://example.com/1.png', 'alt 白い犬の写真'],
    ['imeta', 'url https://example.com/2.png', 'alt 海辺のネコ']
  ];
  it('reads the title or subject, and every further text once', () => {
    expect(postTitle(tags)).toBe('件名');
    expect(postTitle([['title', '題'], ...tags])).toBe('題');
    expect(extraTexts(tags)).toEqual([
      { label: '概要', text: 'まとめ' },
      { label: '説明', text: '海辺のネコ' },
      { label: '画像の説明', text: '白い犬の写真' }
    ]);
  });
  it('shows only what explains the match', () => {
    const extra = extraTexts(tags);
    expect(matchedTexts(extra, '本文', ['犬'])).toEqual([{ label: '画像の説明', text: '白い犬の写真' }]);
    // kana and width are folded like in the search
    expect(matchedTexts(extra, '本文', ['ねこ'])).toEqual([{ label: '説明', text: '海辺のネコ' }]);
    // the post itself shows the word already
    expect(matchedTexts(extra, '犬と海辺', ['犬'])).toEqual([]);
    expect(matchedTexts(extra, '本文', [])).toEqual([]);
  });
  it('cuts a long description around the match', () => {
    const long = [{ label: '説明', text: `${'あ'.repeat(1000)}犬${'い'.repeat(1000)}` }];
    const shown = matchedTexts(long, '', ['犬'])[0]?.text ?? '';
    expect(Array.from(shown).length).toBeLessThanOrEqual(302);
    expect(shown).toContain('犬');
  });
  it('highlights the words of title:', () => {
    expect(positiveTerms(p({ type: 'title', value: '猫 日記' }))).toEqual(['猫', '日記']);
  });
});
