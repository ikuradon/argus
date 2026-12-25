// Named feeds in the page: addresses, definitions, what is signed, and what is never shared.
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { addressToNaddr, feedToNaddr, naddrToFeed } from '../src/lib/bech32';
import { complete, typedValues } from '../src/lib/complete';
import { closedError } from '../src/lib/controller.svelte';
import {
  ask,
  deleteEvent,
  FEED_KIND,
  feedEvent,
  publish,
  publicRelay,
  readFeed,
  wordsSearch,
  written,
  type Wire
} from '../src/lib/feeds';
import { connect, sign, type Unsigned } from '../src/lib/nip07';
import { feedsOf, withoutMe } from '../src/lib/queryops';
import type { Socket } from '../src/lib/relay';
import { Persist, type Store } from '../src/lib/storage';
import type { Nostr } from '../src/lib/types';
import { positive, zeroHelp } from '../src/lib/zerohelp';

const A = 'a'.repeat(64);
const event = (tags: string[][], content = ''): Nostr => ({
  id: '1'.repeat(64),
  pubkey: A,
  created_at: 1_000,
  kind: FEED_KIND,
  tags: [['d', 'x'], ...tags],
  content,
  sig: 'b'.repeat(128)
});
const defined = (definition: unknown, own: string | null = null) =>
  readFeed(event([['feed', typeof definition === 'string' ? definition : JSON.stringify(definition)]]), own);

describe('the address of a feed', () => {
  it('round-trips, with any d', () => {
    for (const d of ['', 'abc', '名前 :"', 'x'.repeat(255)]) {
      const naddr = feedToNaddr(A, d) as string;
      expect(naddrToFeed(naddr)).toEqual({ pubkey: A, d });
      expect(addressToNaddr(`31890:${A}:${d}`)).toBe(naddr);
    }
    expect(feedToNaddr(A, 'x'.repeat(256))).toBeNull();
    expect(feedToNaddr('A', 'x')).toBeNull();
  });
  it('another kind, a damaged one and other addresses are none', () => {
    expect(naddrToFeed('naddr1qqqqqqqq')).toBeNull();
    expect(naddrToFeed('npub1' + 'q'.repeat(58))).toBeNull();
    expect(addressToNaddr(`30023:${A}:x`)).toBeNull();
    const good = feedToNaddr(A, 'x') as string;
    expect(naddrToFeed(good.slice(0, -1) + (good.endsWith('q') ? 'p' : 'q'))).toBeNull();
  });
});

describe('reading a feed', () => {
  const own = 'wss://search.example.com/';
  it('one search can be edited, alone or meant for this relay', () => {
    expect(defined(['search', '猫 -犬'])?.query).toBe('猫 -犬');
    expect(defined(['intersection', ['search', '猫'], ['relay', own]], own)?.query).toBe('猫');
    expect(defined(['intersection', ['search', '猫'], ['global']])?.query).toBe('猫');
  });
  it('anything else is shown as it was written and not edited', () => {
    for (const other of [
      ['search', 'a', 'b'],
      ['union', ['search', 'a'], ['search', 'b']],
      ['intersection', ['search', 'a'], ['relay', 'wss://other.example.com/']],
      ['intersection', ['search', 'a'], ['kind', 1]],
      ['scope', 'self']
    ]) {
      const feed = defined(other, own);
      expect(feed?.query).toBeNull();
      expect(feed?.definition).toBe(JSON.stringify(other));
    }
    expect(defined('not json')).toMatchObject({ query: null, definition: 'not json' });
    expect(readFeed(event([]), null)).toMatchObject({ query: null, definition: '' });
    expect(defined('['.repeat(4_000))?.query).toBeNull();
  });
  it('knows when it is about its reader', () => {
    expect(defined(['search', '猫 following:me'])?.usesMe).toBe(true);
    expect(defined(['search', '(-from:me 猫)'])?.usesMe).toBe(true);
    expect(defined(['union', ['kind', 1], ['scope', 'follows']])?.usesMe).toBe(true);
    expect(defined(['search', '"from:me" 猫 from:me@example.com'])?.usesMe).toBe(false);
  });
  it('knows the order the search asks for', () => {
    expect(defined(['search', '猫 sort:relevance'])?.sort).toBe('relevance');
    expect(defined(['search', '猫 "sort:top"'])?.sort).toBeNull();
    expect(defined(['search', '猫 sort:newest'])?.sort).toBeNull();
  });
  it('cuts long texts and makes hidden characters visible; an image is ignored', () => {
    const feed = readFeed(
      event([
        ['title', `<b>${'長'.repeat(200)}`],
        ['description', `a${String.fromCodePoint(0x202e)}b${'z'.repeat(400)}`],
        ['image', 'https://example.org/x.png'],
        ['feed', '["search","猫"]']
      ]),
      null
    );
    expect(Array.from(feed?.title ?? '')).toHaveLength(81);
    expect(feed?.title.startsWith('<b>')).toBe(true);
    expect(feed?.description).toContain('⟨U+202E⟩');
    expect(Array.from(feed?.description ?? '')).toHaveLength(301);
    // only the event itself still names the image
    expect(JSON.stringify({ ...feed, event: null })).not.toContain('x.png');
  });
  it('takes the description from the tag (Coracle), else from the content (NIP-FE)', () => {
    expect(readFeed(event([['description', 'tag']], 'content'), null)?.description).toBe('tag');
    expect(readFeed(event([], 'content'), null)?.description).toBe('content');
  });
  it('an event of another kind or without a d is no feed', () => {
    expect(readFeed({ ...event([]), kind: 1 }, null)).toBeNull();
    expect(readFeed({ ...event([]), tags: [] }, null)).toBeNull();
  });
});

describe('writing a feed', () => {
  const draft = { title: '猫', description: '説明', query: '猫 "a\\"b"' };
  it('is read back as it was written', () => {
    const own = 'wss://search.example.com/';
    const e = feedEvent(draft, own, 5_000);
    expect(e.tags.find((x) => x[0] === 'd')?.[1]).toMatch(/^[a-z]{12}$/);
    const feed = readFeed({ ...e, id: '2'.repeat(64), pubkey: A, sig: '' }, own);
    expect(feed).toMatchObject(draft);
    expect(e.tags).toContainEqual(['alt', 'Feed: 猫']);
  });
  it('an edit keeps the address and foreign tags, and is newer than what it replaces', () => {
    const old = {
      ...event([
        ['title', 'old'],
        ['image', 'x'],
        ['feed', '[]']
      ]),
      created_at: 9_000
    };
    const e = feedEvent(draft, null, 5_000, old);
    expect(e.created_at).toBe(9_001);
    expect(e.tags.slice(0, 2)).toEqual([
      ['d', 'x'],
      ['image', 'x']
    ]);
    expect(e.tags.filter((x) => x[0] === 'title')).toEqual([['title', '猫']]);
  });
  it('an edit starts from the text as it was written, not as it is shown', () => {
    const name = '👩\u200d🌾 畑';
    const text = `${'あ'.repeat(400)}\n二行目`;
    const old = event([['description', text]], 'a note of another app');
    old.tags.push(['title', name]);
    expect(readFeed(old, null)?.title).toContain('U+200D');
    expect(written(old)).toEqual({ title: name, description: text });
    const e = feedEvent({ ...draft, ...written(old) }, null, 5_000, old);
    expect(e.tags).toContainEqual(['title', name]);
    expect(e.tags).toContainEqual(['description', text]);
    expect(e.content).toBe('a note of another app');
  });
  it('names the relay by its public address', () => {
    expect(publicRelay('https://search.example.com/?q=x')).toBe('wss://search.example.com/');
    expect(publicRelay('http://127.0.0.1:8080/')).toBe('ws://127.0.0.1:8080/');
    expect(publicRelay(undefined)).toBeNull();
  });
  it('a deletion names the version and the address', () => {
    const feed = readFeed(event([]), null);
    const e = deleteEvent(feed as NonNullable<typeof feed>, 500);
    expect(e).toMatchObject({ kind: 5, created_at: 1_000 });
    expect(e.tags).toEqual([
      ['e', '1'.repeat(64)],
      ['a', `31890:${A}:x`],
      ['k', '31890']
    ]);
  });
});

describe('the extension', () => {
  afterEach(() => vi.unstubAllGlobals());
  const e: Unsigned = { kind: FEED_KIND, created_at: 1, tags: [['d', 'x']], content: 'c' };
  const id = createHash('sha256')
    .update(JSON.stringify([0, A, e.created_at, e.kind, e.tags, e.content]))
    .digest('hex');
  const with_ = (signEvent: (e: Unsigned) => unknown) =>
    vi.stubGlobal('nostr', {
      getPublicKey: () => Promise.resolve(A),
      signEvent: (x: Unsigned) => Promise.resolve(signEvent(x))
    });
  it('none, or one that says no', async () => {
    expect(await connect()).toEqual({ failure: 'none' });
    vi.stubGlobal('nostr', { getPublicKey: () => Promise.reject(new Error('no')), signEvent: () => null });
    expect(await connect()).toEqual({ failure: 'refused' });
  });
  it('signs exactly what it was given', async () => {
    with_((x) => ({ ...x, pubkey: A, id, sig: 'c'.repeat(128), extra: 1 }));
    expect(await connect()).toEqual({ pubkey: A });
    expect(await sign(e, A)).toEqual({ event: { ...e, pubkey: A, id, sig: 'c'.repeat(128) } });
  });
  it.each([
    ['content', { content: 'other' }],
    ['tags', { tags: [] }],
    ['kind', { kind: 1 }],
    ['time', { created_at: 2 }],
    ['key', { pubkey: 'c'.repeat(64) }],
    ['id', { id: '0'.repeat(64) }],
    ['signature', { sig: '' }]
  ])('another %s is not published', async (_what, other) => {
    with_((x) => ({ ...x, pubkey: A, id, sig: 'c'.repeat(128), ...other }));
    expect(await sign(e, A)).toEqual({ failure: 'changed' });
  });
});

describe('the wire', () => {
  function wire(answer: (frame: unknown[]) => unknown[][] | null): Wire {
    return {
      url: () => 'ws://relay.example/',
      timeoutMs: 20,
      factory: () => {
        const s: Socket = {
          send: (d) => {
            const frames = answer(JSON.parse(d) as unknown[]);
            for (const f of frames ?? []) s.onmessage?.(JSON.stringify(f));
          },
          close: () => undefined,
          onopen: null,
          onmessage: null,
          onclose: null,
          onerror: null
        };
        queueMicrotask(() => s.onopen?.());
        return s;
      }
    };
  }
  const feed = event([]);
  it('asks for feeds only and drops what is none', async () => {
    let asked: unknown;
    const got = await ask(
      wire((f) => {
        asked = f[2];
        return [
          ['EVENT', f[1], feed],
          ['EVENT', f[1], { ...feed, kind: 1 }],
          ['EVENT', 'other', feed],
          ['EVENT', f[1], { id: 'x' }],
          ['EOSE', f[1]]
        ];
      }),
      [{ search: 'x' }]
    );
    expect(asked).toEqual({ search: 'x', kinds: [FEED_KIND] });
    expect(got).toEqual({ events: [feed] });
  });
  it('tells a rate limit, a refusal and silence apart', async () => {
    const closed = (reason: string) => wire((f) => [['CLOSED', f[1], reason]]);
    expect(await ask(closed('rate-limited: x'), [{}])).toEqual({ failure: 'limited' });
    expect(await ask(closed('invalid: x'), [{}])).toEqual({ failure: 'refused' });
    expect(
      await ask(
        wire(() => null),
        [{}]
      )
    ).toEqual({ failure: 'unreachable' });
  });
  it('a refusal of the relay is named by its prefix only', async () => {
    const ok = (yes: boolean, text: string) => wire(() => [['OK', feed.id, yes, text]]);
    expect(await publish(ok(true, 'duplicate:'), feed)).toEqual({ ok: true });
    expect(await publish(ok(false, 'blocked: <b>secret</b>'), feed)).toEqual({ ok: false, reason: 'blocked' });
    expect(await publish(ok(false, 'secret'), feed)).toEqual({ ok: false, reason: 'error' });
    expect(
      await publish(
        wire(() => [['OK', '0'.repeat(64), true, '']]),
        feed
      )
    ).toEqual({ ok: false, reason: null });
  });
  it('words are searched as words', () => {
    expect(wordsSearch(' 猫 OR -from:x "a\\ ')).toBe('"猫" "OR" "-from:x" "a"');
    expect(wordsSearch(' " ')).toBe('');
  });
});

describe('me: is not shared', () => {
  it.each([
    ['feed:naddr1x me:npub1y', 'feed:naddr1x'],
    ['me:npub1y 猫 "me:npub1z"', '猫 "me:npub1z"'],
    ['(猫 OR 犬) me:npub1y sort:relevance', '(猫 OR 犬) sort:relevance'],
    ['(me:npub1y) 猫', '猫'],
    ['feed:"a:31890:x:a me:b" me:"a@example.com"', 'feed:"a:31890:x:a me:b"'],
    ['theme:x from:me', 'theme:x from:me'],
    ['"開いた引用 me:x', '"開いた引用 me:x'],
    ['猫 ME:npub1x 犬', '猫 犬'],
    ['猫 me：npub1x', '猫']
  ])('%s', (text, kept) => expect(withoutMe(text)).toBe(kept));
});

describe('the search box', () => {
  const feed = { type: 'predicate' as const, predicate: { type: 'feed' as const, value: `31890:${A}:x` } };
  const me = {
    type: 'predicate' as const,
    predicate: { type: 'me' as const, value: { type: 'pubkey' as const, value: A } }
  };
  it('finds the feeds of an expression once each', () => {
    expect(feedsOf({ type: 'or', children: [feed, { type: 'not', child: feed }] })).toEqual([`31890:${A}:x`]);
    expect(feedsOf(me)).toEqual([]);
  });
  it('feed: is suggested only where the server has feeds, with the values typed before', () => {
    expect(complete('fee', 3)?.items.map((i) => i.insert)).toEqual(['feed:']);
    expect(complete('fee', 3, new Map(), new Date(), true, false)).toBeNull();
    const typed = typedValues(['feed:naddr1abc 猫 me:npub1y']);
    expect(complete('feed:', 5, typed)?.items[0]?.insert).toBe('feed:naddr1abc');
    expect(complete('me:', 3, typed)?.items[0]?.insert).toBe('me:npub1y');
  });
  it('me: alone selects nothing and is never offered as a condition to drop', () => {
    expect(positive(me)).toBeNull();
    const help = zeroHelp({ type: 'and', children: [feed, me] }, '');
    expect(help.drops).toEqual([]);
  });
});

it('every refusal of the server about feeds has its own text', () => {
  const lib = readFileSync(new URL('../../crates/argus-serve/src/lib.rs', import.meta.url), 'utf8');
  const codes = ['feed_not_found', 'invalid_feed', 'unsupported_feed', 'feed_too_large', 'feed_too_deep', 'feed_cycle'];
  for (const code of [...codes, 'me_required', 'invalid_me_placement']) {
    const m = new RegExp(`"${code}" => \\(\\s*(\\d+),\\s*"([^"]+)"`).exec(lib);
    const shown = closedError({ reason: m?.[2] } as Parameters<typeof closedError>[0]);
    expect([shown.code, shown.status, shown.shown.key]).toEqual([code, Number(m?.[1]), code]);
  }
});

it('feeds opened on this device are kept, checked when read, and deleted with the rest', () => {
  const data = new Map<string, string>();
  const store: Store = {
    getItem: (k) => data.get(k) ?? null,
    setItem: (k, v) => void data.set(k, v),
    removeItem: (k) => void data.delete(k)
  };
  const p = new Persist(store);
  p.saveFeeds([{ naddr: 'naddr1abc', title: 't' }]);
  expect(p.loadFeeds()).toEqual([{ naddr: 'naddr1abc', title: 't' }]);
  store.setItem('argus.v2.feeds', '[{"naddr":"javascript:x","title":"t"},null,{"naddr":"naddr1b","title":5}]');
  expect(p.loadFeeds()).toEqual([{ naddr: 'naddr1b', title: '' }]);
  store.setItem('argus.v2.feeds', '{');
  expect(p.loadFeeds()).toEqual([]);
  p.clearAll();
  expect(data.size).toBe(0);
});
