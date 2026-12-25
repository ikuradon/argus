// is:bot (grammar 6 addendum): the operator builder's bot choice, the chip, completion and help.
import { describe, expect, it } from 'vitest';
import { complete } from '../src/lib/complete';
import { applyForm, toForm } from '../src/lib/form';
import { chipsOf } from '../src/lib/queryops';
import { serialize } from '../src/lib/serialize';
import type { Expr } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const bot: Expr = { type: 'predicate', predicate: { type: 'is', value: 'bot' } };
const reply: Expr = { type: 'predicate', predicate: { type: 'is', value: 'reply' } };
const not = (child: Expr): Expr => ({ type: 'not', child });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });

describe('is:bot', () => {
  it('the builder reads -is:bot and is:bot into its bot choice and writes them back', () => {
    expect(toForm(and(w('猫'), not(bot))).form.bots.map((i) => i.text)).toEqual(['exclude']);
    expect(toForm(and(w('猫'), bot)).form.bots.map((i) => i.text)).toEqual(['only']);
    // is:reply and -is:reply stay with the expression, not the bot choice
    const other = toForm(and(w('猫'), not(reply)));
    expect(other.form.bots).toEqual([]);
    expect(other.opaque).toBe(1);
    const ast = and(w('猫'));
    const { form } = toForm(ast);
    form.bots.push({ text: 'exclude' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 -is:bot');
    form.bots.splice(0, 1, { text: 'only' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 is:bot');
    // back to "include": the term goes
    const excluded = and(w('猫'), not(bot));
    const back = toForm(excluded).form;
    back.bots.splice(0, 1);
    expect(serialize(applyForm(excluded, back) as Expr)).toBe('猫');
  });

  it('the chip says bot, and completion offers it', () => {
    const chips = chipsOf(and(w('猫'), not(bot)));
    expect(chips[1]?.label).toBe('除外: bot');
    expect(chipsOf(and(w('猫'), reply))[1]?.label).toBe('返信');
    expect(complete('is:bo', 5)?.items.map((i) => i.label)).toEqual(['is:bot']);
  });
});
