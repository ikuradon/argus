import { describe, expect, it } from 'vitest';
import { applyForm, toForm } from '../src/lib/form';
import { chipsOf, replaceAt, wordFragment } from '../src/lib/queryops';
import { serialize } from '../src/lib/serialize';
import type { Expr } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const kind = (value: number): Expr => ({ type: 'predicate', predicate: { type: 'kind', value } });
const lang = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'language', value } });
const domain = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'domain', value } });
const not = (child: Expr): Expr => ({ type: 'not', child });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });
const or = (...children: Expr[]): Expr => ({ type: 'or', children });

// What the server would send for these expressions (no source spans: the document is the AST).
describe('form edits keep what the form cannot represent (T10)', () => {
  it('a root OR with a compound branch is one opaque node; added conditions wrap it in parentheses', () => {
    const ast = or(w('foo'), and(w('bar'), w('baz')));
    const { form, opaque } = toForm(ast);
    expect(opaque).toBe(1);
    form.kinds.push({ text: '1' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('(foo OR bar baz) kind:1');
  });

  it('editing one field leaves a negated group, its position and the other terms untouched', () => {
    const ast = and(w('猫'), not(or(w('犬'), w('鳥'))), kind(1));
    const { form } = toForm(ast);
    expect(form.kinds).toHaveLength(1);
    (form.kinds[0] as { text: string }).text = '42';
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 -(犬 OR 鳥) kind:42');
  });

  it('an ignored extension stays in its place while an OR group of words is edited', () => {
    const ast = and(or(w('猫'), w('犬')), domain('example.org'), w('写真'));
    const { form } = toForm(ast);
    expect(form.anyOf.map((i) => i.text)).toEqual(['猫', '犬']);
    form.anyOf.splice(0, 1); // remove 猫 -> the group collapses to a plain word, position kept
    expect(serialize(applyForm(ast, form) as Expr)).toBe('犬 domain:example.org 写真');
    const again = toForm(ast).form;
    again.anyOf.push({ text: '鳥' });
    expect(serialize(applyForm(ast, again) as Expr)).toBe('(猫 OR 犬 OR 鳥) domain:example.org 写真');
  });

  it('the language is one form field: kept in place, changed, removed or added (grammar 4)', () => {
    const ast = and(w('猫'), lang('ja'), kind(1));
    const { form } = toForm(ast);
    expect(form.language.map((i) => i.text)).toEqual(['ja']);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 language:ja kind:1');
    (form.language[0] as { text: string }).text = 'en';
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 language:en kind:1');
    form.language.splice(0, 1);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 kind:1');
    const plain = toForm(and(w('猫'), kind(1))).form;
    plain.language.push({ text: 'ko' });
    expect(serialize(applyForm(and(w('猫'), kind(1)), plain) as Expr)).toBe('猫 kind:1 language:ko');
  });

  it('removing a negated word and adding new conditions puts additions after the last owned slot', () => {
    const ast = and(w('猫'), not(w('犬')), domain('example.org'));
    const { form } = toForm(ast);
    form.exclude.splice(0, 1);
    form.tags.push({ text: 'nostr' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 t:nostr domain:example.org');
  });

  it('an empty form field is dropped, and a lone remaining term needs no wrapper', () => {
    const ast = and(w('猫'), kind(1));
    const { form } = toForm(ast);
    form.kinds.splice(0, 1);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫');
    form.all.splice(0, 1);
    expect(applyForm(ast, form)).toBeNull();
  });

  it('words that would change meaning are quoted explicitly, never silently', () => {
    expect(wordFragment('OR')).toEqual({ fragment: '"OR"', quoted: true });
    expect(wordFragment('-foo')).toEqual({ fragment: '"-foo"', quoted: true });
    expect(wordFragment('from:abc')).toEqual({ fragment: '"from:abc"', quoted: true });
    expect(wordFragment('a(b')).toEqual({ fragment: '"a(b"', quoted: true });
    expect(wordFragment('猫')).toEqual({ fragment: '猫', quoted: false });
    expect(wordFragment('12:30')).toEqual({ fragment: '12:30', quoted: false });
  });
});

describe('chips edit only their own node (T11)', () => {
  it('removing a branch of an OR group keeps the group and the rest; the last two branches collapse', () => {
    const ast = and(or(w('a'), w('b'), w('c')), kind(1));
    const chips = chipsOf(ast);
    expect(chips.map((c) => c.kind)).toEqual(['or', 'kind']);
    const branch = chips[0]?.branches?.[1];
    const next = replaceAt(ast, branch?.path ?? [], null) as Expr;
    expect(serialize(next)).toBe('(a OR c) kind:1');
    const last = replaceAt(next, [0, 0], null) as Expr;
    expect(serialize(last)).toBe('c kind:1');
  });

  it('a negated chip is edited as a negation and a root OR path is []', () => {
    const ast = or(w('x'), w('y'));
    expect(chipsOf(ast)[0]?.path).toEqual([]);
    expect(serialize(replaceAt(ast, [1], { type: 'raw', text: 'z' }) as Expr)).toBe('x OR z');
    const neg = and(w('a'), not(w('b')));
    expect(serialize(replaceAt(neg, [1], { type: 'raw', text: '-c' }) as Expr)).toBe('a -c');
  });

  it('accepted modifiers are not shown as ignored; other values of their keys are', () => {
    const p = (predicate: object): Expr => ({ type: 'predicate', predicate }) as Expr;
    const chips = chipsOf(
      and(
        w('a'),
        p({ type: 'include', value: 'spam' }),
        p({ type: 'include', value: 'bots' }),
        p({ type: 'nsfw', value: true }),
        p({ type: 'nsfw', value: false })
      )
    );
    expect(chips.map((c) => c.ignored)).toEqual([false, false, true, false, true]);
  });

  it('a raw fragment containing OR is parenthesised when it joins an AND', () => {
    const ast = and(w('a'), w('b'));
    expect(serialize(replaceAt(ast, [1], { type: 'raw', text: 'b OR c' }) as Expr)).toBe('a (b OR c)');
  });
});

describe('following', () => {
  it('a following: term is its own field and round-trips', () => {
    const p = (predicate: object): Expr => ({ type: 'predicate', predicate }) as Expr;
    const hex = 'ab'.repeat(32);
    const ast = {
      type: 'and',
      children: [
        { type: 'predicate', predicate: { type: 'word', value: '猫' } },
        p({ type: 'following', value: { type: 'nip05', value: { name: 'alice', domain: 'example.org' } } }),
        p({ type: 'following', value: { type: 'pubkey', value: hex } })
      ]
    } as Expr;
    const { form } = toForm(ast);
    expect(form.following.map((i) => i.text)).toEqual(['alice@example.org', expect.stringMatching(/^npub1/)]);
    form.following.splice(0, 1);
    expect(serialize(applyForm(ast, form) as Expr)).toBe(`猫 following:${hex}`);
    expect(chipsOf(ast)[1]?.ignored).toBe(false);
  });
});
