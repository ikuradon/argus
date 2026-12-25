// Grammar 8 in the page: reaction counts and the orders by them.

import { describe, expect, it } from 'vitest';
import { complete } from '../src/lib/complete';
import { applyForm, formText, toForm } from '../src/lib/form';
import { chipsOf, sortOf, withSort } from '../src/lib/queryops';
import { countOperators, serialize } from '../src/lib/serialize';
import type { Expr, Predicate } from '../src/lib/types';
import { zeroHelp } from '../src/lib/zerohelp';

const p = (predicate: Predicate): Expr => ({ type: 'predicate', predicate });
const all: Expr = {
  type: 'and',
  children: [
    p({ type: 'word', value: '猫' }),
    p({ type: 'reactions', value: { count: 'likes', at_least: true, step: 10 } }),
    p({ type: 'reactions', value: { count: 'replies', at_least: false, step: 3 } }),
    p({ type: 'sort', value: 'hot' })
  ]
};

describe('grammar 8 in the page', () => {
  it('writes, counts and labels the reaction terms', () => {
    expect(serialize(all)).toBe('猫 likes:>=10 replies:<3 sort:hot');
    expect(countOperators(all)).toBe(2);
    expect(chipsOf(all).map((c) => c.label)).toEqual(['語', 'いいね', '返信した人', 'sort']);
    expect(sortOf(all)).toBe('hot');
    expect(serialize(withSort(all, 'top') as Expr)).toBe('猫 likes:>=10 replies:<3 sort:top');
    expect(serialize(withSort(all, 'newest') as Expr)).toBe('猫 likes:>=10 replies:<3');
  });

  it('keeps them in the form and writes another count', () => {
    const { form, opaque } = toForm(all);
    expect(opaque).toBe(1);
    expect(formText(applyForm(all, form))).toBe(serialize(all));
    form.likes[0] = { ...form.likes[0], text: '>=100' };
    form.sort.length = 0;
    expect(formText(applyForm(all, form))).toBe('猫 likes:>=100 replies:<3');
  });

  it('completes the steps and corrects only a count the server knows', () => {
    expect(complete('likes:>=1', 9)?.items.map((i) => i.insert)).toContain('likes:>=10');
    const fixed = (w: string) => zeroHelp(p({ type: 'word', value: w }), w).spelling[0]?.fixed;
    expect(fixed('Likes:>=20000')).toBe('likes:>=20000');
    for (const bad of ['Likes:>=12', 'Likes:10', 'Likes:>=30000']) expect(fixed(bad)).toBeUndefined();
  });

  it('offers nothing of the counts where the server has none', () => {
    const offered = (text: string, counts: boolean) =>
      (complete(text, text.length, new Map(), new Date(), counts)?.items ?? []).map((i) => i.label);
    expect(offered('like', false)).toEqual([]);
    expect(offered('like', true)).toEqual(['likes:']);
    expect(offered('sort:', false)).toEqual(['sort:newest', 'sort:relevance']);
    expect(offered('sort:', true)).toContain('sort:top');
  });
});
