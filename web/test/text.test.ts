import { describe, expect, it } from 'vitest';
import { cell, toCsv } from '../src/lib/csv';
import { linkify, profileText, safeUrl, sanitize } from '../src/lib/text';

const RLO = String.fromCodePoint(0x202e);
const ZWSP = String.fromCodePoint(0x200b);
const BEL = String.fromCodePoint(0x07);

describe('display safety (T25, T47)', () => {
  it('replaces bidi, zero-width and control characters visibly', () => {
    const out = sanitize(`a${RLO}b${ZWSP}c${BEL}d\ne`);
    for (const c of [RLO, ZWSP, BEL]) expect(out).not.toContain(c);
    expect(out).toContain('⟨U+202E⟩');
    expect(out).toContain('\n');
  });
  it('only http(s) without user info becomes a link', () => {
    expect(safeUrl('javascript:alert(1)')).toBeNull();
    expect(safeUrl('data:text/html,x')).toBeNull();
    expect(safeUrl('https://user:pw@example.org/')).toBeNull();
    expect(safeUrl(`https://exa${RLO}mple.org/`)).toBeNull();
    expect(safeUrl('https://example.org/' + 'a'.repeat(3000))).toBeNull();
    expect(safeUrl('https://example.org/a?b=1')).toEqual({ href: 'https://example.org/a?b=1', host: 'example.org' });
    expect(safeUrl('https://ｅｘａｍｐｌｅ.org/')?.host).toBe('example.org');
  });
  it('linkify keeps surrounding text and trims trailing punctuation', () => {
    const segs = linkify(
      'see https://example.org/x, and <img src=x onerror=alert(1)> nostr:npub1abc javascript:alert(1)'
    );
    expect(segs.filter((s) => s.kind === 'link').map((s) => s.href)).toEqual(['https://example.org/x']);
    expect(segs.map((s) => s.text).join('')).toContain('<img src=x onerror=alert(1)>');
  });
  it('profile text only takes bounded strings', () => {
    expect(profileText('not json')).toEqual({});
    // pictures are upgraded to https; other schemes are dropped
    expect(profileText(JSON.stringify({ name: 'n', about: `a${RLO}`, picture: 'http://x.example' }))).toEqual({
      name: 'n',
      about: 'a⟨U+202E⟩',
      picture: 'https://x.example/'
    });
    expect(
      profileText(JSON.stringify({ name: 'n', picture: 'javascript:alert(1)', banner: 'data:image/png;base64,AA' }))
    ).toEqual({
      name: 'n'
    });
    expect(profileText('[1]')).toEqual({});
  });
});

describe('CSV injection (T13)', () => {
  it.each([
    '=1+1',
    '+1',
    '-1',
    '@SUM(A1)',
    '|cmd',
    '%x',
    ' =1',
    '\n=1',
    '\t=1',
    `${ZWSP}=1`,
    ' +1',
    '＝1',
    '＋1',
    '－1',
    '＠x'
  ])('neutralises %j', (v) => {
    expect(cell(v)).toBe(`"'${v.replace(/"/g, '""')}"`);
  });
  it('leaves normal text and quotes embedded quotes and newlines', () => {
    expect(cell('hello "x"\nworld')).toBe('"hello ""x""\nworld"');
    expect(cell(5)).toBe('"5"');
    expect(cell('猫')).toBe('"猫"');
  });
  it('adds a BOM only when asked and bounds the size', () => {
    const hit = {
      score: 1,
      event: {
        id: 'a'.repeat(64),
        pubkey: 'b'.repeat(64),
        created_at: 1700000000,
        kind: 1,
        tags: [['t', '=x']],
        content: '=cmd',
        sig: 'c'.repeat(128)
      }
    };
    expect(toCsv([hit], true).text.startsWith(String.fromCodePoint(0xfeff))).toBe(true);
    expect(toCsv([hit], false).text.startsWith('"id"')).toBe(true);
    expect(toCsv([hit], false).text).toContain(`"'=cmd"`);
    const big = { ...hit, event: { ...hit.event, content: 'x'.repeat(1_000_000) } };
    const r = toCsv(
      Array.from({ length: 20 }, () => big),
      false
    );
    expect(r.truncated).toBe(true);
    expect(r.included).toBeLessThan(20);
  });
  it('writes an empty score cell for a hit without a score', () => {
    const hit = {
      score: null,
      event: {
        id: 'a'.repeat(64),
        pubkey: 'b'.repeat(64),
        created_at: 1700000000,
        kind: 1,
        tags: [],
        content: 'x',
        sig: 'c'.repeat(128)
      }
    };
    const row = toCsv([hit], false).text.split('\r\n')[1] ?? '';
    expect(row.split(',')[6]).toBe('""');
    expect(row).not.toContain('null');
  });
});
