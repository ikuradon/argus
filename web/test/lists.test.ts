// Lists of people in the page (`in:`): addresses, pasting, names, chips, and what a feed names.
import { describe, expect, it, vi } from 'vitest';
import { bech32Encode, feedToNaddr, listToNaddr, naddrToFeed, pastedList } from '../src/lib/bech32';
import { complete } from '../src/lib/complete';
import { closedError } from '../src/lib/controller.svelte';
import { FEED_KIND, readFeed, type Asked } from '../src/lib/feeds';
import { Lists, readList } from '../src/lib/lists';
import { checkLimits, chipsOf, listsOf } from '../src/lib/queryops';
import { serialize } from '../src/lib/serialize';
import { PageError } from '../src/lib/timeline';
import type { Expr, Nostr } from '../src/lib/types';

const A = 'a'.repeat(64);
const B = 'b'.repeat(64);
const event = (kind: number, tags: string[][], created_at = 1_000): Nostr => ({
  id: '1'.repeat(64),
  pubkey: A,
  created_at,
  kind,
  tags,
  content: '',
  sig: 'c'.repeat(128)
});
const inList = (d: string, kind = 30000): Expr => ({
  type: 'predicate',
  predicate: { type: 'in', value: `${kind}:${A}:${d}` }
});
const bytes = (hex: string) => hex.match(/../g)?.map((x) => parseInt(x, 16)) ?? [];
/** Lets the lookups under way finish: they wait for nothing but each other. */
const settle = async () => {
  for (let i = 0; i < 50; i += 1) await Promise.resolve();
};

describe('the address of a list', () => {
  it('a pasted address becomes a search, without its relay hints', () => {
    for (const kind of [30000, 39089]) {
      const naddr = listToNaddr(`${kind}:${A}:x`) as string;
      expect(pastedList(naddr)).toBe(`in:${naddr}`);
      expect(pastedList(` nostr:${naddr}\n`)).toBe(`in:${naddr}`);
      const hint = Array.from('wss://r.example', (c) => c.charCodeAt(0));
      const k = [24, 16, 8, 0].map((s) => (kind >>> s) & 255);
      const hinted = bech32Encode('naddr', [0, 1, 120, 1, hint.length, ...hint, 2, 32, ...bytes(A), 3, 4, ...k]);
      expect(pastedList(hinted)).toBe(`in:${naddr}`);
    }
  });
  it('anything else stays as it was typed', () => {
    const naddr = listToNaddr(`30000:${A}:x`) as string;
    const mute = listToNaddr(`30000:${A}:mute`) as string;
    for (const text of [
      '',
      '猫',
      `猫 ${naddr}`,
      `in:${naddr}`,
      naddr.slice(0, -1),
      mute,
      feedToNaddr(A, 'x') as string
    ])
      expect(pastedList(text)).toBeNull();
    expect(naddrToFeed(naddr)).toBeNull();
    expect(listToNaddr(`30023:${A}:x`)).toBeNull();
  });
});

describe('in: in an expression', () => {
  const both: Expr = { type: 'and', children: [inList('x'), { type: 'not', child: inList('y', 39089) }] };
  it('is written as the server writes it, and its value is not counted', () => {
    expect(serialize(both)).toBe(`in:a:30000:${A}:x -in:a:39089:${A}:y`);
    expect(serialize(inList('a b'))).toBe(`in:"a:30000:${A}:a b"`);
    const many: Expr = { type: 'or', children: ['1', '2', '3', '4'].map((d) => inList(d)) };
    expect(Array.from(serialize(many)).length).toBeGreaterThan(256);
    expect(checkLimits(many).ok).toBe(true);
  });
  it('names its lists, in chips too', () => {
    expect(listsOf(both)).toEqual([`30000:${A}:x`, `39089:${A}:y`]);
    expect(chipsOf(both)).toMatchObject([
      { kind: 'in', label: 'リスト', list: `30000:${A}:x`, negated: false },
      { kind: 'in', list: `39089:${A}:y`, negated: true }
    ]);
  });
  it('is offered only where the server has lists', () => {
    const keys = (lists: boolean) =>
      complete('i', 1, new Map(), new Date(), true, true, lists)?.items.map((i) => i.label) ?? [];
    expect(keys(true)).toContain('in:');
    expect(keys(false)).not.toContain('in:');
  });
  it('the reasons of a refused REQ are the errors of the HTTP search', () => {
    const of = (message: string) => closedError(new PageError(message, { type: 'retry' })).code;
    expect(of('invalid: list not found')).toBe('list_not_found');
    expect(of('invalid: the list names nobody in public')).toBe('list_empty');
    expect(of('invalid: too many lists (8) or people in them (40000) in one request')).toBe('list_too_large');
  });
});

describe('the name of a list', () => {
  it('is cut and made visible; people count once, and only in public', () => {
    const tags = [
      ['d', 'x'],
      ['title', `\u202e${'長'.repeat(200)}`],
      ['p', A],
      ['p', A],
      ['p', B, 'wss://r'],
      ['p', 'z']
    ];
    const list = readList(event(30000, tags));
    expect(list.people).toBe(2);
    expect(list.title).not.toContain('\u202e');
    expect(Array.from(list.title)).toHaveLength(81);
    expect(readList(event(39089, [['d', 'cats']])).title).toBe('cats');
    expect(readList(event(30000, [])).title).toBe('');
  });

  const reader = (answer: (d: string[]) => Asked) => {
    const read = vi.fn(async (f: Record<string, unknown>[], _kinds: number[]) =>
      answer(f.flatMap((x) => x['#d'] as string[]))
    );
    let now = 0;
    const onchange = vi.fn();
    return { read, onchange, lists: new Lists({ read, onchange, now: () => now }), later: (ms: number) => (now += ms) };
  };
  it('is asked for once, all lists in one REQ, by address and without a search', async () => {
    const { read, lists, onchange } = reader((ds) => ({
      events: ds.map((d) =>
        event(30000, [
          ['d', d],
          ['title', `T${d}`],
          ['p', B]
        ])
      )
    }));
    const filter = (d: string) => ({ kinds: [30000], authors: [A], '#d': [d], limit: 1 });
    lists.want([`30000:${A}:x`, `30000:${A}:x`, 'nonsense', `30000:${A}:y`]);
    lists.want([`30000:${A}:x`, `30000:${A}:z`]);
    await settle();
    expect(read.mock.calls.map((c) => c[0])).toEqual([[filter('x'), filter('y')], [filter('z')]]);
    expect(lists.get(`30000:${A}:y`)).toEqual({ title: 'Ty', people: 1 });
    expect(onchange).toHaveBeenCalledTimes(2);
    lists.want([`30000:${A}:x`]);
    await settle();
    expect(read).toHaveBeenCalledTimes(2);
  });
  it('an answer about something else names nothing, and a failure is asked again only later', async () => {
    const other = reader(() => ({
      events: [
        event(30000, [
          ['d', 'other'],
          ['title', 'wrong']
        ])
      ]
    }));
    other.lists.want([`30000:${A}:x`]);
    await settle();
    expect(other.lists.get(`30000:${A}:x`)).toBeUndefined();
    const failing = reader(() => ({ failure: 'unreachable' }));
    for (const wait of [0, 1_000, 60_000]) {
      failing.later(wait);
      failing.lists.want([`30000:${A}:x`]);
      await settle();
    }
    expect(failing.read).toHaveBeenCalledTimes(2);
  });
});

it('a feed names its lists once each, and only lists', () => {
  const x = `30000:${A}:x`;
  const definition = [
    'intersection',
    ['list', { addresses: [x, x, `3:${A}:`, `30000:${A}:mute`, 7] }, { addresses: [`39089:${B}:y`] }, null, 'z'],
    ['search', '猫']
  ];
  const feed = readFeed(
    event(FEED_KIND, [
      ['d', 'f'],
      ['feed', JSON.stringify(definition)]
    ]),
    null
  );
  expect(feed?.lists).toEqual([x, `39089:${B}:y`]);
  // a feed this page wrote from a search with in:
  const typed = [
    'search',
    `猫 -in:a:${x} (in:"a:39089:${B}:a b" OR in:${listToNaddr(`39089:${B}:z`)}) "in:a:39089:${B}:no" win:a:39089:${B}:no`
  ];
  const searched = readFeed(
    event(FEED_KIND, [
      ['d', 'f'],
      ['feed', JSON.stringify(typed)]
    ]),
    null
  );
  expect(searched?.lists).toEqual([x, `39089:${B}:a b`, `39089:${B}:z`]);
  // braces, capitals and a full-width colon, as the server reads them
  const braces = ['search', `{in:a:${x} In:a:39089:${B}:y} in：a:39089:${B}:z`];
  const braced = readFeed(
    event(FEED_KIND, [
      ['d', 'f'],
      ['feed', JSON.stringify(braces)]
    ]),
    null
  );
  expect(braced?.lists).toEqual([x, `39089:${B}:y`, `39089:${B}:z`]);
});
