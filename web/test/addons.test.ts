// Add-ons B: custom emoji, completion, article excerpts, replies and quotes, the thread action,
// zero-hit help, the API page's Markdown and the public API document. Synthetic data only.
import { readFileSync } from 'node:fs';
import { describe, expect, it, vi } from 'vitest';
import { hexToNevent, hexToNote } from '../src/lib/bech32';
import { accept, complete, typedValues, type Completion, type Suggestion } from '../src/lib/complete';
import { emojiMap, emojify, marked, parts, type Part } from '../src/lib/content';
import { refsOf, replyOf, rootOf } from '../src/lib/context';
import { ANY, Events, RETRY_MS, TRIES } from '../src/lib/events';
import { EXCERPT_SOURCE, articleExcerpt, plainMarkdown } from '../src/lib/kinds';
import { joinLines, parseMarkdown, slug } from '../src/lib/markdown';
import type { Socket } from '../src/lib/relay';
import { DEFAULT_PREFS, Persist, type Store } from '../src/lib/storage';
import { profileOf } from '../src/lib/text';
import { threadSearch, threadSupported } from '../src/lib/thread';
import type { Expr, Nostr } from '../src/lib/types';
import { misspelled, positive, zeroHelp } from '../src/lib/zerohelp';

const P = 'a'.repeat(64);
const id = (c: string) => c.repeat(64);
const ev = (o: Partial<Nostr>): Nostr => ({
  id: id('e'),
  pubkey: P,
  created_at: 100,
  kind: 1,
  tags: [],
  content: '',
  sig: '0'.repeat(128),
  ...o
});
const word = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });

describe('custom emoji (NIP-30)', () => {
  it('reads emoji tags: valid shortcodes, https images, first wins', () => {
    const m = emojiMap([
      ['emoji', 'neko_1', 'https://img.example/neko.png'],
      ['emoji', 'neko_1', 'https://img.example/other.png'],
      ['emoji', 'bad code', 'https://img.example/x.png'],
      ['emoji', 'plain', 'http://img.example/plain.png'],
      ['emoji', 'local', 'https://localhost/x.png'],
      ['emoji', 'js', 'javascript:alert(1)'],
      ['emoji', 'missing']
    ]);
    expect([...m]).toEqual([
      ['neko_1', 'https://img.example/neko.png'],
      ['plain', 'https://img.example/plain.png']
    ]);
  });

  it('turns only known shortcodes in text into emoji parts', () => {
    const map = new Map([['neko', 'https://img.example/n.png']]);
    const out = parts(':neko: と :unknown: と https://example.org/:neko: #tag:neko:', [], map);
    // twice: on its own and after a hashtag (the tag ends at the colon)
    expect(out.filter((p) => p.kind === 'emoji')).toEqual([
      { kind: 'emoji', text: ':neko:', src: 'https://img.example/n.png' },
      { kind: 'emoji', text: ':neko:', src: 'https://img.example/n.png' }
    ]);
    // inside a link the shortcode stays part of the URL
    expect(out.some((p) => p.kind === 'link' && p.href.endsWith('/:neko'))).toBe(true);
    // without a map (images off) nothing changes
    expect(parts(':neko:', [], undefined)).toEqual([{ kind: 'text', text: ':neko:' }]);
  });

  it('keeps highlights around emoji in names', () => {
    const map = new Map([['star', 'https://img.example/s.png']]);
    expect(marked('ねこ:star:ねこ', ['ねこ'], map)).toEqual<Part[]>([
      { kind: 'mark', text: 'ねこ' },
      { kind: 'emoji', text: ':star:', src: 'https://img.example/s.png' },
      { kind: 'mark', text: 'ねこ' }
    ]);
    expect(emojify([{ kind: 'mark', text: ':star:' }], map)).toEqual([{ kind: 'mark', text: ':star:' }]);
  });

  it('gives a profile its emoji from the kind 0 tags', () => {
    const p = profileOf('{"name":"合成:wave:"}', [['emoji', 'wave', 'https://img.example/w.png']]);
    expect(p?.name).toBe('合成:wave:');
    expect(p?.emoji?.get('wave')).toBe('https://img.example/w.png');
    expect(profileOf('{"name":"x"}')?.emoji).toBeUndefined();
  });
});

describe('operator completion', () => {
  const now = new Date('2026-12-20T03:00:00Z');
  it('offers keys for a typed prefix, keeping a negation', () => {
    const c = complete('猫 si', 4, new Map(), now);
    expect(c?.items.map((i) => i.insert)).toEqual(['since:', 'site:', 'similar:']);
    expect(c && [c.start, c.end]).toEqual([2, 4]);
    expect(complete('猫 -fr', 5)?.items[0]?.insert).toBe('-from:');
    // nothing for an empty token, non-letters, or a complete key
    expect(complete('猫 ', 2)).toBeNull();
    expect(complete('猫', 1)).toBeNull();
    expect(complete('ねこ', 2)).toBeNull();
  });

  it('offers no key in the middle of a word (it would eat the rest)', () => {
    expect(complete('since:2024-01-01', 2)).toBeNull();
    expect(complete('si', 2)?.items.map((i) => i.label)).toContain('since:');
  });

  it('offers values of a known key, filtered by what is typed', () => {
    expect(complete('has:', 4)?.items.map((i) => i.insert)).toEqual([
      'has:image',
      'has:video',
      'has:url',
      'has:audio',
      'has:cw',
      'has:emoji',
      'has:hashtag'
    ]);
    expect(complete('has:v', 5)?.items.map((i) => i.insert)).toEqual(['has:video']);
    expect(complete('has:video', 9)).toBeNull();
    expect(complete('lang:e', 6)?.items.map((i) => i.insert)).toEqual(['lang:en']);
    expect(complete('kind:3', 6)?.items.map((i) => i.label)).toEqual(['kind:30023']);
    const dates = complete('since:', 6, new Map(), now)?.items.map((i) => i.insert);
    expect(dates).toContain('since:2026-12-20');
    expect(dates).toContain('since:今日');
  });

  it('suggests people, tags and sites only from what the reader typed', () => {
    expect(complete('from:', 5)).toBeNull();
    const typed = typedValues(['猫 from:npub1abc', '(from:npub1xyz OR t:写真) -from:npub1abc', 't:"a b"']);
    expect(typed.get('from:')).toEqual(['npub1abc', 'npub1xyz']);
    expect(typed.get('t:')).toEqual(['写真']);
    expect(complete('犬 from:npub1x', 13, typed)?.items.map((i) => i.insert)).toEqual(['from:npub1xyz']);
  });

  it('stays quiet inside a quote and does not count escaped quotes', () => {
    expect(complete('"si', 3)).toBeNull();
    expect(complete('"a\\" si', 7)).toBeNull();
    expect(complete('"a" si', 6)?.items[0]?.insert).toBe('since:');
  });

  it('replaces the whole token and adds a space after a value', () => {
    const text = '猫 ha 犬';
    const c = complete(text, 4);
    expect(c).not.toBeNull();
    if (!c) return;
    const key = accept(text, c, c.items[0] as Suggestion);
    expect(key).toEqual({ text: '猫 has: 犬', caret: 6 });
    const v = complete('has:i', 5) as Completion;
    expect(accept('has:i', v, v.items[0] as Suggestion)).toEqual({ text: 'has:image ', caret: 10 });
    const mid = complete('has:i)', 5) as Completion;
    expect(accept('has:i)', mid, mid.items[0] as Suggestion).text).toBe('has:image )');
  });
});

describe('long-form articles', () => {
  it('reads only the start of the body, so hostile Markdown stays cheap', () => {
    for (const unit of ['**a ', '![a', '[a', '![ ', '[a](']) {
      const body = unit.repeat(Math.ceil(20_000 / unit.length));
      const t = performance.now();
      const text = articleExcerpt([], body);
      // generous bound for a slow CI machine; the whole 20,000 characters took ~400 ms
      expect(performance.now() - t, unit).toBeLessThan(100);
      expect(Array.from(text).length).toBeLessThanOrEqual(281);
    }
    expect(articleExcerpt([], `${'x'.repeat(EXCERPT_SOURCE)}後ろ`, 5000)).not.toContain('後ろ');
  });
  it('prefers the summary tag', () => {
    expect(articleExcerpt([['summary', '  要約\nです ']], '# 本文')).toBe('要約 です');
  });
  it('turns Markdown into plain text and cuts it', () => {
    const md = [
      '# 見出し',
      '',
      '**太字**と_斜体_と`code`と[リンク](https://example.org/x)と![画像](https://img.example/a.png)',
      '',
      '```js',
      'secret()',
      '```',
      '- 項目 1',
      '> 引用',
      '<div>html</div>',
      'snake_case_word'
    ].join('\n');
    const text = articleExcerpt([], md);
    expect(text).toBe('見出し 太字と斜体とcodeとリンクと画像 項目 1 引用 html snake_case_word');
    expect(text).not.toContain('secret');
    expect(articleExcerpt([], 'あ'.repeat(300), 10)).toBe(`${'あ'.repeat(10)}…`);
    expect(plainMarkdown('~~消し~~')).toBe('消し');
  });
});

describe('replies and quotes', () => {
  it('finds the parent by NIP-10 markers, then the old positions', () => {
    expect(
      replyOf(
        ev({
          tags: [
            ['e', id('1'), '', 'root'],
            ['e', id('2'), '', 'reply']
          ]
        })
      )
    ).toBe(id('2'));
    expect(replyOf(ev({ tags: [['e', id('1'), '', 'root']] }))).toBe(id('1'));
    expect(
      replyOf(
        ev({
          tags: [
            ['e', id('1')],
            ['e', id('2')]
          ]
        })
      )
    ).toBe(id('2'));
    expect(replyOf(ev({ tags: [['e', id('1'), '', 'mention']] }))).toBeUndefined();
    expect(replyOf(ev({ tags: [['e', 'nothex']] }))).toBeUndefined();
    // NIP-22: the lower-case e is the parent; a channel message's root is its channel
    expect(
      replyOf(
        ev({
          kind: 1111,
          tags: [
            ['E', id('1')],
            ['e', id('3')]
          ]
        })
      )
    ).toBe(id('3'));
    expect(replyOf(ev({ kind: 42, tags: [['e', id('4'), '', 'root']] }))).toBeUndefined();
    expect(replyOf(ev({ kind: 30023, tags: [['e', id('4')]] }))).toBeUndefined();
  });

  it('finds the root of the thread', () => {
    expect(
      rootOf(
        ev({
          tags: [
            ['e', id('1'), '', 'root'],
            ['e', id('2'), '', 'reply']
          ]
        })
      )
    ).toBe(id('1'));
    expect(
      rootOf(
        ev({
          tags: [
            ['e', id('1')],
            ['e', id('2')]
          ]
        })
      )
    ).toBe(id('1'));
    expect(rootOf(ev({}))).toBe(id('e'));
    expect(
      rootOf(
        ev({
          kind: 1111,
          tags: [
            ['E', id('1')],
            ['e', id('3')]
          ]
        })
      )
    ).toBe(id('1'));
  });

  it('collects quotes from q tags and nostr: links, without the parent or itself', () => {
    const note = hexToNote(id('5')) as string;
    const nevent = hexToNevent(id('6'), P) as string;
    const r = refsOf(
      ev({
        content: `見て nostr:${note} と nostr:${nevent} と nostr:${hexToNote(id('2'))}`,
        tags: [
          ['e', id('2'), '', 'reply'],
          ['q', id('7')],
          ['q', id('7')]
        ]
      })
    );
    expect(r).toEqual({ reply: id('2'), quotes: [id('7'), id('5')] });
    expect(refsOf(ev({ content: `nostr:${hexToNote(id('e'))}` }))).toEqual({ quotes: [] });
  });
});

class FakeSocket implements Socket {
  sent: unknown[][] = [];
  closed = false;
  onopen: (() => void) | null = null;
  onmessage: ((d: string) => void) | null = null;
  onclose: ((c: number) => void) | null = null;
  onerror: (() => void) | null = null;
  send(d: string): void {
    this.sent.push(JSON.parse(d) as unknown[]);
  }
  close(): void {
    this.closed = true;
  }
}

describe('reading posts by id', () => {
  const setup = (allow = () => true) => {
    const sockets: FakeSocket[] = [];
    const changed = vi.fn();
    const events = new Events({
      url: () => 'ws://localhost/',
      allow,
      onchange: changed,
      factory: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      }
    });
    return { sockets, changed, events };
  };

  it('asks once per batch with an attribute search, closes after EOSE, remembers what is missing', async () => {
    const { sockets, changed, events } = setup();
    events.want([id('1'), id('2'), id('1')]);
    events.want([id('2')]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    const req = s.sent[0] as [string, string, Record<string, unknown>];
    expect(req[2]).toEqual({ ids: [id('1'), id('2')], search: ANY, limit: 2 });
    expect(events.get(id('1'))).toEqual({ state: 'loading' });
    s.onmessage?.(JSON.stringify(['EVENT', req[1], ev({ id: id('1'), content: '親' })]));
    s.onmessage?.(JSON.stringify(['EVENT', req[1], ev({ id: id('9'), content: '頼んでいない' })]));
    s.onmessage?.(JSON.stringify(['EVENT', req[1], ev({ id: id('2'), kind: 4 })]));
    s.onmessage?.(JSON.stringify(['EOSE', req[1]]));
    expect(events.get(id('1'))).toMatchObject({ state: 'found', event: { content: '親' } });
    expect(events.get(id('2'))).toEqual({ state: 'missing' });
    expect(events.get(id('9'))).toEqual({ state: 'loading' });
    expect(s.sent[1]).toEqual(['CLOSE', req[1]]);
    expect(s.closed).toBe(true);
    expect(changed).toHaveBeenCalledTimes(1);
    events.want([id('1'), id('2')]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1);
  });

  it('knows the results themselves, and asks again after a failure or a refused budget', async () => {
    let ok = false;
    const { sockets, events } = setup(() => ok);
    events.learn(ev({ id: id('3') }));
    events.want([id('3'), id('4')]);
    await Promise.resolve();
    expect(sockets).toHaveLength(0);
    ok = true;
    events.want([id('4')]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1);
    (sockets[0] as FakeSocket).onmessage?.(JSON.stringify(['CLOSED', 'argus-context-1', 'rate-limited: retry later']));
    expect(events.get(id('4'))).toEqual({ state: 'loading' });
    events.want([id('4')]);
    await Promise.resolve();
    expect(sockets).toHaveLength(2);
  });

  it('tries again by itself after a refusal, then says it could not read the post', async () => {
    vi.useFakeTimers();
    try {
      const { sockets, changed, events } = setup(() => false);
      events.want([id('5')]);
      await Promise.resolve();
      expect(events.get(id('5'))).toEqual({ state: 'loading' });
      for (let n = 1; n < TRIES; n += 1) {
        await vi.advanceTimersByTimeAsync(RETRY_MS * n);
      }
      expect(sockets).toHaveLength(0);
      expect(events.get(id('5'))).toEqual({ state: 'failed' });
      expect(changed).toHaveBeenCalled();
      // given up for the session: no more timers, no more asking
      events.want([id('5')]);
      await vi.advanceTimersByTimeAsync(RETRY_MS * 10);
      expect(vi.getTimerCount()).toBe(0);
      events.dispose();
    } finally {
      vi.useRealTimers();
    }
  });

  it('counts a lookup without an answer (timeout) as a failed try, and dispose stops the retry', async () => {
    vi.useFakeTimers();
    try {
      const sockets: FakeSocket[] = [];
      const events = new Events({
        url: () => 'ws://localhost/',
        timeoutMs: 100,
        factory: () => {
          const s = new FakeSocket();
          sockets.push(s);
          return s;
        }
      });
      events.want([id('6')]);
      await Promise.resolve();
      expect(sockets).toHaveLength(1);
      await vi.advanceTimersByTimeAsync(100);
      expect((sockets[0] as FakeSocket).closed).toBe(true);
      expect(events.get(id('6'))).toEqual({ state: 'loading' });
      expect(vi.getTimerCount()).toBe(1);
      events.dispose();
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('pauses the shared budget on a rate-limited CLOSED', async () => {
    const rated = vi.fn();
    const sockets: FakeSocket[] = [];
    const events = new Events({
      url: () => 'ws://localhost/',
      onrated: rated,
      factory: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      }
    });
    events.want([id('7')]);
    await Promise.resolve();
    (sockets[0] as FakeSocket).onmessage?.(JSON.stringify(['CLOSED', 'argus-context-1', 'rate-limited: retry later']));
    expect(rated).toHaveBeenCalledWith(60_000);
    events.dispose();
  });

  it('skips profiles and reads each post once', () => {
    const profile = ev({ kind: 0, content: `{"about":"nostr:${hexToNote(id('1'))}"}`, tags: [['q', id('2')]] });
    expect(refsOf(profile)).toEqual({ quotes: [] });
    const post = ev({ tags: [['q', id('2')]] });
    expect(refsOf(post)).toBe(refsOf(post));
  });
});

describe('the thread action', () => {
  const reply = ev({
    tags: [
      ['e', id('1'), '', 'root'],
      ['e', id('2'), '', 'reply']
    ]
  });
  it('uses thread: when the server has it, else the replies to the root', () => {
    const note = hexToNote(id('1'));
    expect(threadSearch(reply, true)).toEqual({ label: 'スレッド全体を表示', query: `thread:${note}` });
    expect(threadSearch(reply, false)).toEqual({ label: 'このスレッドの返信を表示', query: `reply:${note}` });
    expect(threadSearch(ev({ kind: 0 }), true)).toBeNull();
  });
  it('asks the parser how it reads thread:', async () => {
    const asked: string[] = [];
    const ok = await threadSupported(async (q) => {
      asked.push(q);
      return { ast: { type: 'predicate', predicate: { type: 'thread', value: id('0') } } as unknown as Expr };
    });
    expect(ok).toBe(true);
    expect(asked).toEqual([`thread:${id('0')}`]);
    expect(await threadSupported(async (q) => ({ ast: word(q) }))).toBe(false);
    // a failure decides nothing (asked again on the next sheet), and is reported
    const seen: unknown[] = [];
    expect(
      await threadSupported(
        async () => {
          throw new Error('429');
        },
        (e) => seen.push(e)
      )
    ).toBeNull();
    expect(seen).toHaveLength(1);
  });
});

describe('zero-hit help', () => {
  it('recognises operators read as words', () => {
    expect(misspelled('From:npub1x')).toBe('from:npub1x');
    expect(misspelled('from：npub1x')).toBe('from:npub1x');
    expect(misspelled('form:npub1x')).toBe('from:npub1x');
    expect(misspelled('sinse:2026-01-01')).toBe('since:2026-01-01');
    expect(misspelled('langage:ja')).toBe('language:ja');
    for (const w of ['Re:ゼロ', '12:30', 'https://example.org/', ':smile:', 'to:', 'ha:x', 'abc:def'])
      expect(misspelled(w), w).toBeNull();
  });

  it('offers fixes, drops and the other order', () => {
    const ast = and(
      word('猫'),
      word('Form:npub1x'),
      word('or'),
      { type: 'predicate', predicate: { type: 'has', value: 'image' } },
      { type: 'not', child: { type: 'predicate', predicate: { type: 'kind', value: 0 } } }
    );
    const h = zeroHelp(ast, '猫 Form:npub1x or has:image -kind:0');
    expect(h.spelling).toEqual([
      { written: 'Form:npub1x', fixed: 'from:npub1x', text: '猫 from:npub1x or has:image -kind:0' }
    ]);
    expect(h.lowerOr).toBe(true);
    expect(h.drops.map((d) => d.label)).toEqual(['has:image', '-kind:0']);
    expect(h.drops[0]?.text).toBe('猫 Form:npub1x or -kind:0');
    expect(h.sort).toEqual({ value: 'relevance', text: '猫 Form:npub1x or has:image -kind:0 sort:relevance' });
  });

  it('never leaves only negated or ignored conditions (the server refuses them)', () => {
    const has: Expr = { type: 'predicate', predicate: { type: 'has', value: 'image' } };
    const from: Expr = { type: 'predicate', predicate: { type: 'from', value: { type: 'pubkey', value: P } } };
    const notDog: Expr = { type: 'not', child: word('犬') };
    expect(zeroHelp(and(has, notDog), 'has:image -犬').drops).toEqual([]);
    expect(zeroHelp(and(notDog, from), '-犬 from:npub1x').drops).toEqual([]);
    const sorted = and(has, { type: 'predicate', predicate: { type: 'sort', value: 'newest' } });
    expect(zeroHelp(sorted, 'has:image sort:newest').drops).toEqual([]);
    // with another positive condition left, either can go
    expect(zeroHelp(and(has, from, notDog), 'has:image from:npub1x -犬').drops.map((d) => d.label)).toEqual([
      'has:image',
      `from:${P}`
    ]);
    expect(positive(and(word('猫'), notDog))).toBe(true);
    expect(positive(notDog)).toBe(false);
    // -(-犬 OR 猫) is 犬 -猫: positive; -(猫 OR 犬) is not
    expect(positive({ type: 'not', child: { type: 'or', children: [notDog, word('猫')] } })).toBe(true);
    expect(positive({ type: 'not', child: { type: 'or', children: [word('猫'), word('犬')] } })).toBe(false);
  });

  it('offers a spelling fix only with a value the key takes, and only for a whole word', () => {
    expect(zeroHelp(and(word('猫'), word('Kind:abc')), '猫 Kind:abc').spelling).toEqual([]);
    expect(zeroHelp(and(word('猫'), word('Kind:1')), '猫 Kind:1').spelling[0]?.text).toBe('猫 kind:1');
    // the first textual occurrence is inside a quoted phrase: the bare word is the one fixed
    const ast = and({ type: 'predicate', predicate: { type: 'quote', value: 'Form:a' } }, word('Form:a'));
    expect(zeroHelp(ast, '"Form:a" Form:a').spelling[0]?.text).toBe('"Form:a" from:a');
    expect(zeroHelp(and(word('猫'), { type: 'not', child: word('Form:a') }), '猫 -Form:a').spelling[0]?.text).toBe(
      '猫 -from:a'
    );
  });

  it('never drops the only condition', () => {
    const h = zeroHelp({ type: 'predicate', predicate: { type: 'has', value: 'image' } }, 'has:image');
    expect(h.drops).toEqual([]);
    expect(zeroHelp(null, '')).toEqual({ spelling: [], unknown: [], lowerOr: false, drops: [], sort: null });
  });
});

describe('the API page', () => {
  it('parses the Markdown subset into text blocks', () => {
    const blocks = parseMarkdown(
      [
        '# 題',
        '',
        '日本語の行が',
        '続く。 and English',
        'words here',
        '',
        '| a | b |',
        '| --- | --- |',
        '| `x\\|y` | [in](#1-はじめに) [out](https://search.yabu.me/) [bad](javascript:alert(1)) |',
        '',
        '- 一つ目',
        '  の続き',
        '- **二つ目**',
        '',
        '```json',
        '["REQ"]',
        '```'
      ].join('\n')
    );
    expect(blocks.map((b) => b.kind)).toEqual(['heading', 'para', 'table', 'list', 'code']);
    expect(blocks[1]).toEqual({
      kind: 'para',
      text: [{ kind: 'text', text: '日本語の行が続く。 and English words here' }]
    });
    const table = blocks[2];
    expect(table?.kind === 'table' && table.rows[0]?.[0]).toEqual([{ kind: 'code', text: 'x|y' }]);
    expect(table?.kind === 'table' && table.rows[0]?.[1]).toEqual([
      { kind: 'link', text: 'in', href: '#1-はじめに' },
      { kind: 'text', text: ' ' },
      { kind: 'link', text: 'out', href: 'https://search.yabu.me/' },
      { kind: 'text', text: ' ' },
      { kind: 'text', text: 'bad' },
      { kind: 'text', text: ')' }
    ]);
    expect(blocks[3]).toMatchObject({ kind: 'list', items: [[{ text: '一つ目の続き' }], [{ kind: 'strong' }]] });
    expect(blocks[4]).toEqual({ kind: 'code', text: '["REQ"]' });
    expect(slug('8. 文法の版')).toBe('8-文法の版');
    expect(joinLines('a', 'b')).toBe('a b');
  });

  const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');
  const ja = read('../../docs/public-api.md');
  const en = read('../../docs/public-api.en.md');
  it('the page bundles the same documents (copy docs/public-api*.md to web/src/)', () => {
    expect(read('../src/public-api.md')).toBe(ja);
    expect(read('../src/public-api.en.md')).toBe(en);
  });
  it('the two languages describe the same API: sections, tables, examples and codes', () => {
    const shape = (doc: string) =>
      parseMarkdown(doc).flatMap((b) =>
        b.kind === 'table'
          ? [`table ${b.head.length}x${b.rows.length}`]
          : b.kind === 'heading'
            ? [`${b.level} ${/^[\d.]*/.exec(b.id)?.[0]}`]
            : b.kind === 'code'
              ? ['code']
              : b.kind === 'list'
                ? [`list ${b.items.length}`]
                : []
      );
    expect(shape(en)).toEqual(shape(ja));
    // error codes, warnings and CLOSED reasons
    const codes = (doc: string) =>
      [
        ...new Set(
          [...doc.matchAll(/`([a-z0-9]+(?:_[a-z0-9]+)+|(?:invalid|error|unsupported|live updates)[^`]*)`/g)].map(
            (m) => m[1]
          )
        )
      ].sort();
    expect(codes(en)).toEqual(codes(ja));
  });
  it.each([
    ['ja', ja],
    ['en', en]
  ])('%s: names no host but the public one, and no internal detail', (_, doc) => {
    const hosts = new Set([...doc.matchAll(/\b(?:[a-z0-9-]+\.)+(?:[a-z]{2,})\b/gi)].map((m) => m[0].toLowerCase()));
    expect([...hosts].filter((h) => !['search.yabu.me', 'example.com'].includes(h) && !/^\d/.test(h))).toEqual([]);
    expect(doc).not.toMatch(/\b(?:10|127|172|192)\.\d+\.\d+\.\d+\b/);
    expect(doc).not.toMatch(/\/srv\/|\/var\/|\/home\/|compose|docker|traefik|opensearch|item \d|ledger/i);
  });

  it.each([
    ['ja', ja],
    ['en', en]
  ])('%s: documents every operator of the grammar and every anchor it links to', (_, doc) => {
    for (const key of [
      'from:',
      'following:',
      'title:',
      'url:',
      'quote:',
      'len:',
      'images:',
      'geo:',
      'client:',
      'emoji:',
      'label:',
      'via:',
      'pow:',
      'per_author:',
      'to:',
      'mention:',
      'reply:',
      'kind:',
      't:',
      'since:',
      'until:',
      'has:',
      'site:',
      'language:',
      'lang:',
      'sort:',
      'mode:',
      'offset:',
      'include:spam',
      'nsfw:',
      'live:'
    ])
      expect(doc, key).toContain(`\`${key}`);
    const ids = new Set(parseMarkdown(doc).flatMap((b) => (b.kind === 'heading' ? [b.id] : [])));
    for (const m of doc.matchAll(/\]\(#([^)]+)\)/g)) expect(ids.has(m[1] as string), m[1]).toBe(true);
  });
});

describe('the context preference', () => {
  it('is on by default and stored like the others', () => {
    const data = new Map<string, string>();
    const store: Store = {
      getItem: (k) => data.get(k) ?? null,
      setItem: (k, v) => void data.set(k, v),
      removeItem: (k) => void data.delete(k)
    };
    const p = new Persist(store);
    expect(DEFAULT_PREFS.context).toBe(true);
    expect(p.loadPrefs().context).toBe(true);
    p.savePrefs({ ...DEFAULT_PREFS, context: false });
    expect(p.loadPrefs().context).toBe(false);
  });
});
