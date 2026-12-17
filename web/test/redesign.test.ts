import { describe, expect, it, vi } from 'vitest';
import { clientLink, marks, mediaOf, parts, positiveTerms } from '../src/lib/content';
import { applyForm, toForm } from '../src/lib/form';
import { showable } from '../src/lib/kinds';
import { Profiles } from '../src/lib/profiles';
import type { Socket } from '../src/lib/relay';
import { serialize } from '../src/lib/serialize';
import { avatarOf, relative } from '../src/lib/text';
import type { Expr } from '../src/lib/types';

const w = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'word', value } });
const q = (value: string): Expr => ({ type: 'predicate', predicate: { type: 'quote', value } });
const kind = (value: number): Expr => ({ type: 'predicate', predicate: { type: 'kind', value } });
const sort = (value: 'newest' | 'relevance'): Expr => ({ type: 'predicate', predicate: { type: 'sort', value } });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });
const or = (...children: Expr[]): Expr => ({ type: 'or', children });
const not = (child: Expr): Expr => ({ type: 'not', child });

describe('content parts', () => {
  it('keeps hostile markup as text and only makes http(s) links', () => {
    const p = parts('<img src=x onerror=alert(1)> javascript:alert(1) https://example.org/a.png ok');
    expect(p.filter((x) => x.kind === 'link')).toEqual([
      {
        kind: 'link',
        text: 'https://example.org/a.png',
        href: 'https://example.org/a.png',
        host: 'example.org',
        media: 'image'
      }
    ]);
    expect(p.map((x) => x.text).join('')).toBe(
      '<img src=x onerror=alert(1)> javascript:alert(1) https://example.org/a.png ok'
    );
  });

  it('classifies media by the path only', () => {
    expect(mediaOf('https://example.org/v.MP4?x=1')).toBe('video');
    expect(mediaOf('https://example.org/page?img=a.png')).toBeNull();
    expect(mediaOf('https://example.org/a.webp')).toBe('image');
  });

  it('finds hashtags at word starts, not inside words or URLs', () => {
    const p = parts('猫 #nostr と a#b と #写真。 https://example.org/#frag');
    expect(p.filter((x) => x.kind === 'tag').map((x) => (x as { tag: string }).tag)).toEqual(['nostr', '写真']);
    expect(p.some((x) => x.kind === 'link' && x.href === 'https://example.org/#frag')).toBe(true);
  });

  it('turns valid nostr: references into client links and leaves invalid ones as text', () => {
    const npub = 'npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d';
    const p = parts(`see nostr:${npub} and nostr:npub1invalid`);
    const ref = p.find((x) => x.kind === 'ref') as { href: string };
    expect(ref.href).toBe(clientLink(npub));
    expect(p.filter((x) => x.kind === 'ref')).toHaveLength(1);
  });

  it('marks terms case-insensitively, longest first', () => {
    expect(marks('Nostr と nostrich', ['nostr', 'NOSTRICH'])).toEqual([
      { kind: 'mark', text: 'Nostr' },
      { kind: 'text', text: ' と ' },
      { kind: 'mark', text: 'nostrich' }
    ]);
    expect(marks('猫の写真', [])).toEqual([{ kind: 'text', text: '猫の写真' }]);
  });

  it('highlights positive words and phrases only', () => {
    expect(positiveTerms(and(w('猫'), not(w('犬')), q('今日は'), or(w('鳥'), kind(1))))).toEqual([
      '猫',
      '今日は',
      '鳥'
    ]);
    expect(positiveTerms(null)).toEqual([]);
  });
});

describe('cards', () => {
  const now = Date.UTC(2026, 11, 15, 3, 0, 0);
  it('shows relative time, then the JST date', () => {
    const s = now / 1000;
    expect(relative(s - 10, now)).toBe('たった今');
    expect(relative(s - 125, now)).toBe('2分前');
    expect(relative(s - 3 * 3600, now)).toBe('3時間前');
    expect(relative(s - 2 * 86400, now)).toBe('2日前');
    expect(relative(s - 30 * 86400, now)).toBe('11月15日');
    expect(relative(s - 400 * 86400, now)).toBe('2025年11月10日');
  });

  it('derives a stable avatar', () => {
    expect(avatarOf('ff0000' + '0'.repeat(58), 'テスト太郎')).toEqual({ hue: 0xff0000 % 360, letter: 'テ' });
    expect(avatarOf('0'.repeat(64)).letter).toBe('');
  });

  it('never shows direct messages', () => {
    expect(showable(1)).toBe(true);
    expect(showable(4)).toBe(false);
    expect(showable(1059)).toBe(false);
  });
});

describe('advanced form: kinds and sort', () => {
  it('several kinds become one OR group, never an AND that matches nothing', () => {
    const ast = w('猫');
    const { form } = toForm(ast);
    form.kinds.push({ text: '1' }, { text: '30023' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 (kind:1 OR kind:30023)');
  });

  it('reads an OR of kinds back into the kinds field and edits it in place', () => {
    const ast = and(w('猫'), or(kind(1), kind(42)), w('写真'));
    const { form, opaque } = toForm(ast);
    expect(opaque).toBe(0);
    expect(form.kinds.map((i) => i.text)).toEqual(['1', '42']);
    form.kinds.splice(1, 1);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 kind:1 写真');
    const again = toForm(ast).form;
    again.kinds.push({ text: '0' });
    expect(serialize(applyForm(ast, again) as Expr)).toBe('猫 (kind:1 OR kind:42 OR kind:0) 写真');
  });

  it('an untouched form keeps the text, sort included', () => {
    const ast = and(w('猫'), kind(1), sort('relevance'));
    const { form } = toForm(ast);
    expect(form.sort.map((i) => i.text)).toEqual(['relevance']);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 kind:1 sort:relevance');
    form.sort.splice(0, 1);
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 kind:1');
    form.sort.push({ text: 'relevance' });
    expect(serialize(applyForm(ast, form) as Expr)).toBe('猫 kind:1 sort:relevance');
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

const A = 'a'.repeat(64);
const B = 'b'.repeat(64);
const profile = (pubkey: string, name: string, created_at = 10) => ({
  id: 'c'.repeat(64),
  pubkey,
  created_at,
  kind: 0,
  tags: [],
  content: JSON.stringify({ name }),
  sig: 'd'.repeat(128)
});

describe('profiles', () => {
  it('asks once per batch with a kind 0 search, keeps the newest, closes after EOSE', async () => {
    const sockets: FakeSocket[] = [];
    const changed = vi.fn();
    const p = new Profiles({
      url: () => 'ws://localhost/',
      factory: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      },
      onchange: changed
    });
    p.want([A, B, A]);
    p.want([B]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1);
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    const req = s.sent[0] as [string, string, Record<string, unknown>];
    expect(req[0]).toBe('REQ');
    expect(req[2]).toEqual({ kinds: [0], authors: [A, B], search: 'kind:0', limit: 2 });
    const sub = req[1];
    s.onmessage?.(JSON.stringify(['EVENT', sub, profile(A, 'old', 5)]));
    s.onmessage?.(JSON.stringify(['EVENT', sub, profile(A, '<b>new</b>', 9)]));
    s.onmessage?.(JSON.stringify(['EVENT', sub, profile('e'.repeat(64), 'stranger')]));
    s.onmessage?.(JSON.stringify(['EVENT', 'other', profile(B, 'wrong sub')]));
    s.onmessage?.(JSON.stringify(['EOSE', sub]));
    expect(p.get(A)?.name).toBe('<b>new</b>');
    expect(p.get(B)).toBeUndefined();
    expect(p.get('e'.repeat(64))).toBeUndefined();
    expect(s.closed).toBe(true);
    expect(s.sent[1]).toEqual(['CLOSE', sub]);
    expect(changed).toHaveBeenCalledTimes(1);
    p.want([A, B]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1); // asked already: no second lookup
  });

  it('skips a batch the rate budget refuses and asks again later', async () => {
    let allow = false;
    const sockets: FakeSocket[] = [];
    const p = new Profiles({
      url: () => 'ws://localhost/',
      allow: () => allow,
      factory: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      }
    });
    p.want([A]);
    await Promise.resolve();
    expect(sockets).toHaveLength(0);
    allow = true;
    p.want([A]);
    await Promise.resolve();
    expect(sockets).toHaveLength(1);
  });

  it('gives up quietly on a timeout', async () => {
    vi.useFakeTimers();
    try {
      const sockets: FakeSocket[] = [];
      const p = new Profiles({
        url: () => 'ws://localhost/',
        timeoutMs: 1000,
        factory: () => {
          const s = new FakeSocket();
          sockets.push(s);
          return s;
        }
      });
      p.want([A]);
      await Promise.resolve();
      vi.advanceTimersByTime(1000);
      expect((sockets[0] as FakeSocket).closed).toBe(true);
      expect(p.get(A)).toBeUndefined();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('sort toggle', () => {
  it('replaces the top-level sort and keeps the rest', async () => {
    const { sortOf, withSort } = await import('../src/lib/queryops');
    const ast = and(w('猫'), sort('relevance'), kind(1));
    expect(sortOf(ast)).toBe('relevance');
    expect(serialize(withSort(ast, 'newest') as Expr)).toBe('猫 kind:1');
    expect(serialize(withSort(w('猫'), 'relevance') as Expr)).toBe('猫 sort:relevance');
    expect(serialize(withSort(or(w('猫'), w('犬')), 'relevance') as Expr)).toBe('(猫 OR 犬) sort:relevance');
    expect(sortOf(null)).toBe('newest');
    expect(withSort(null, 'newest')).toBeNull();
    // a sort: inside an OR branch still orders the whole query, and the toggle moves it to the top
    const branch = or(w('猫'), and(w('犬'), sort('relevance')));
    expect(sortOf(branch)).toBe('relevance');
    expect(serialize(withSort(branch, 'newest') as Expr)).toBe('猫 OR 犬');
    expect(serialize(withSort(branch, 'relevance') as Expr)).toBe('(猫 OR 犬) sort:relevance');
  });

  it('counts a typed exclusion as an operator', async () => {
    const { countOperators } = await import('../src/lib/serialize');
    expect(countOperators(and(w('猫'), { type: 'raw', text: '-犬' }, { type: 'raw', text: 'kind:1' }))).toBe(2);
  });

  it('drops the # of a typed hashtag', () => {
    const { form } = toForm(null);
    form.tags.push({ text: '#nostr' }, { text: '#' });
    expect(serialize(applyForm(null, form) as Expr)).toBe('t:nostr');
  });
});

describe('form additions keep the field order', () => {
  it('a new kinds group comes before a new sort', () => {
    const { form } = toForm(null);
    form.all.push({ text: '猫' });
    form.sort.push({ text: 'relevance' });
    form.kinds.push({ text: '1' }, { text: '0' });
    expect(serialize(applyForm(null, form) as Expr)).toBe('猫 (kind:1 OR kind:0) sort:relevance');
  });
});

describe('review 1 fixes', () => {
  it('learn reports news only once; an unanswered lookup may be asked again', async () => {
    const sockets: FakeSocket[] = [];
    const rated = vi.fn();
    const p = new Profiles({
      url: () => 'ws://localhost/',
      onrated: rated,
      factory: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      }
    });
    expect(p.learn(profile(A, 'x', 5) as never)).toBe(true);
    expect(p.learn(profile(A, 'x', 5) as never)).toBe(false);
    p.want([B]);
    await Promise.resolve();
    const s = sockets[0] as FakeSocket;
    s.onopen?.();
    const sub = (s.sent[0] as unknown[])[1];
    s.onmessage?.(JSON.stringify(['CLOSED', sub, 'rate-limited: slow down']));
    expect(rated).toHaveBeenCalledWith(60_000);
    p.want([B]);
    await Promise.resolve();
    expect(sockets).toHaveLength(2);
  });
});
