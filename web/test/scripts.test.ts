import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { describe, expect, it, vi } from 'vitest';
// @ts-expect-error plain JS helpers
import { verifyDist } from '../scripts/dist-format.mjs';
// @ts-expect-error plain JS helpers
import { licenseOk } from '../scripts/licenses.mjs';
// @ts-expect-error plain JS helpers
import { scanSource, stringLiterals } from '../scripts/safety.mjs';
import { toJson } from '../src/lib/csv';
import { quoteV1Live } from '../src/lib/queryops';
import { RateGate } from '../src/lib/ratelimit';
import { MAX_HASH, hashFor, readHash } from '../src/lib/storage';

describe('safety scan finds URL literals where the old regexes missed them (6)', () => {
  const scan = (text: string, rel = 'src/lib/x.ts') => scanSource(rel, text) as string[];
  it('flags a URL string, a template literal and a URL after `//` inside a string', () => {
    expect(scan("export const a = 'https://example.test/x';")).toHaveLength(1);
    expect(scan('export const a = `wss://example.test/${1}`;')).toHaveLength(1);
    expect(scan("export const a = 'x // https://example.test/y';")).toHaveLength(1);
    expect(scan('const a = 1; /* c */ const b = "http://evil.example";')).toHaveLength(1);
  });
  it('does not flag comments, regexes or allowed hosts', () => {
    expect(scan('// see https://example.test/x\nconst a = 1;')).toEqual([]);
    expect(scan('/* https://example.test */ const a = 1;')).toEqual([]);
    expect(scan('const re = /https?:\\/\\/[^\\s]+/g;')).toEqual([]);
    expect(scan("const a = 'http://localhost:8080/'; const b = 'http://127.0.0.1/';")).toEqual([]);
  });
  it('allows the link-only client host in its one file, and nowhere else', () => {
    expect(scan("export const C = 'https://njump.me/';", 'src/lib/content.ts')).toEqual([]);
    expect(scan("export const C = 'https://njump.me/';")).toHaveLength(1);
    expect(scan("export const C = 'https://evil.example/';", 'src/lib/content.ts')).toHaveLength(1);
    expect(scan('<a href="https://njump.me/x">x</a>', 'src/a.svelte')).toHaveLength(1);
    // the API document may name the public host in its examples, and only that host
    expect(scan("curl 'https://search.yabu.me/api/search'", 'src/public-api.md')).toEqual([]);
    expect(scan("curl 'https://search.yabu.me/api/search'", 'src/lib/x.ts')).toHaveLength(1);
    expect(scan("see 'https://example.org/'", 'src/public-api.md')).toHaveLength(1);
  });
  it('reads the script and the markup of a .svelte file, and ignores HTML comments', () => {
    expect(scan('<a href="https://example.test/">x</a>', 'src/a.svelte')).toHaveLength(1);
    expect(scan('<script>const u = "https://example.test";</script>', 'src/a.svelte')).toHaveLength(1);
    expect(scan('<!-- https://example.test -->\n<p>x</p>', 'src/a.svelte')).toEqual([]);
  });
  it('keeps the injection-sink and storage bans', () => {
    expect(scan('el.innerHTML = x;')).toHaveLength(1);
    expect(scan('localStorage.getItem("a")')).toHaveLength(1);
    expect(scan('localStorage.getItem("a")', 'src/lib/storage.ts')).toEqual([]);
  });
  it('the lexer returns string contents only', () => {
    expect(stringLiterals("const a = 'x'; // 'no'\nconst b = `y${'z'}`;")).toEqual(['x', 'y', 'z']);
  });
});

describe('license expressions (SPDX)', () => {
  it('AND needs every side, OR needs one, WITH follows the license', () => {
    expect(licenseOk('MIT')).toBe(true);
    expect(licenseOk('(MIT OR GPL-3.0-only)')).toBe(true);
    expect(licenseOk('MIT AND GPL-3.0-only')).toBe(false);
    expect(licenseOk('MIT AND (Apache-2.0 OR GPL-2.0-only)')).toBe(true);
    expect(licenseOk('GPL-3.0-only')).toBe(false);
    expect(licenseOk('Apache-2.0 WITH LLVM-exception')).toBe(true);
    expect(licenseOk('UNKNOWN')).toBe(false);
    expect(licenseOk(undefined)).toBe(false);
    expect(licenseOk('MIT OR')).toBe(false);
  });
});

describe('dist verification (5)', () => {
  const make = () => {
    const dir = mkdtempSync('/var/tmp/argus-web-dist-test-');
    cpSync(new URL('../dist', import.meta.url).pathname, dir, { recursive: true });
    return dir;
  };
  it('accepts the real build, and rejects garbage, swapped and truncated compressed data', () => {
    const dir = make();
    try {
      expect(verifyDist(dir)).toEqual([]);
      const original = readFileSync(`${dir}/index.html.br`);
      writeFileSync(`${dir}/index.html.br`, 'not brotli data');
      expect((verifyDist(dir) as string[]).join()).toContain('index.html.br');
      writeFileSync(`${dir}/index.html.br`, readFileSync(`${dir}/favicon.svg.br`));
      expect((verifyDist(dir) as string[]).join()).toContain('index.html.br');
      writeFileSync(`${dir}/index.html.br`, original.subarray(0, original.length - 3));
      expect((verifyDist(dir) as string[]).join()).toContain('index.html.br');
      writeFileSync(`${dir}/index.html.br`, original);
      expect(verifyDist(dir)).toEqual([]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('v1 live words (4)', () => {
  it.each([
    ['live:true 猫', '"live:true" 猫'],
    ['(live:true)', '("live:true")'],
    ['猫 (live:false OR 犬)', '猫 ("live:false" OR 犬)'],
    ['-live:true', '-"live:true"'],
    ['"a live:true" live:true', '"a live:true" "live:true"'],
    ['"live:true"', '"live:true"'],
    ['Live:true 猫', 'Live:true 猫'],
    ['xlive:true', 'xlive:true'],
    ['live:TRUE', '"live:TRUE"'],
    ['"esc \\" live:true" live:true', '"esc \\" live:true" "live:true"']
  ])('%s -> %s', (input, expected) => {
    expect(quoteV1Live(input)).toBe(expected);
  });
});

describe('share link and export sizes', () => {
  it('a 1,024-byte expression of multibyte text round-trips through the hash limit', () => {
    const q = '猫'.repeat(341) + 'a';
    expect(new TextEncoder().encode(q).length).toBeLessThanOrEqual(1024);
    const hash = hashFor(q);
    expect(hash.length).toBeLessThanOrEqual(MAX_HASH);
    expect(readHash(hash)).toBe(q);
    expect(readHash(`#q=${'%E7'.repeat(2000)}`)).toBeNull();
  });
  it('the JSON text is exactly the pretty JSON of the included hits', () => {
    const hits = Array.from({ length: 3 }, (_, i) => ({
      score: i,
      event: {
        id: String(i).padStart(64, '0'),
        pubkey: 'a'.repeat(64),
        created_at: i,
        kind: 1,
        tags: [['t', 'x']],
        content: 'あ'.repeat(5),
        sig: 'b'.repeat(128)
      }
    }));
    const r = toJson(hits);
    expect(r.text).toBe(JSON.stringify(hits, null, 1));
    expect(toJson([]).text).toBe('[]');
  });
});

describe('RateGate across tabs (3)', () => {
  it('a 429 pause announced by one tab holds the explicit actions of another', async () => {
    const a = new RateGate(10, 1, undefined, 'argus-rate-test');
    const b = new RateGate(10, 1, undefined, 'argus-rate-test');
    a.pause(5000);
    await vi.waitFor(() => expect(b.delay('user')).toBeGreaterThan(0));
    a.close();
    b.close();
  });
});

describe('part 3.3 external URLs in CSS are found', () => {
  const scan = (text: string, rel: string) => scanSource(rel, text) as string[];
  it('an unquoted url() in a .css file and in a Svelte <style>', () => {
    expect(scan('.a { background: url(https://example.test/x.png); }', 'src/a.css')).toHaveLength(1);
    expect(
      scan(
        '<p class="a">x</p>\n<style>\n  .a { background: url(https://example.test/x.png); }\n</style>',
        'src/a.svelte'
      )
    ).toHaveLength(1);
  });
  it('quoted, protocol-relative, @import and font-face forms', () => {
    expect(scan(".a { background: url('https://example.test/x'); }", 'src/a.css')).toHaveLength(1);
    expect(scan('.a { background: url(//example.test/x.png); }', 'src/a.css')).toHaveLength(1);
    expect(scan('@import url(//example.test/x.css);', 'src/a.css')).toHaveLength(1);
    expect(scan('@import "https://example.test/x.css";', 'src/a.css')).toHaveLength(1);
    expect(scan('@font-face { src: url( https://example.test/f.woff2 ) format("woff2"); }', 'src/a.css')).toHaveLength(
      1
    );
    expect(scan('<style>.a{background:url(//example.test/x)}</style>', 'src/a.svelte')).toHaveLength(1);
  });
  it('relative, data: and commented URLs are fine', () => {
    expect(scan('.a { background: url(/img/x.png); }', 'src/a.css')).toEqual([]);
    expect(scan('.a { background: url(data:image/svg+xml;base64,AAAA); }', 'src/a.css')).toEqual([]);
    expect(scan('/* url(https://example.test/x) */ .a { color: red; }', 'src/a.css')).toEqual([]);
    expect(scan('<style>.a { color: red; } /* https://example.test */</style>', 'src/a.svelte')).toEqual([]);
  });
});

describe('part 4.3 resource attributes of generated HTML, including protocol-relative URLs', () => {
  const scan = (text: string, rel = 'dist/index.html') => scanSource(rel, text) as string[];
  it('flags //host in src, href, srcset, poster and in Svelte markup', () => {
    expect(scan('<link rel="stylesheet" href="//example.test/a.css">')).toHaveLength(1);
    expect(scan("<script type='module' src=//example.test/a.js></script>")).toHaveLength(1);
    expect(scan('<img srcset="/a.png 1x, //example.test/b.png 2x">')).toHaveLength(1);
    expect(scan('<video poster="//example.test/p.png"></video>')).toHaveLength(1);
    expect(scan('<iframe SRC = "//example.test/"></iframe>')).toHaveLength(1);
    expect(scan('<a href="//example.test/x">x</a>', 'src/a.svelte')).toHaveLength(1);
    expect(scan('<link rel="stylesheet" href="https://example.test/a.css">')).toHaveLength(1);
  });
  it('allows relative paths, allowed hosts, plain text and comments', () => {
    expect(scan('<link rel="stylesheet" href="/assets/a.css"><script src="./a.js"></script>')).toEqual([]);
    expect(scan('<img src="a/b.png"><a href="#top">x</a><a href="?q=1">y</a>')).toEqual([]);
    expect(scan('<link href="//localhost:8080/a.css"><link href="//127.0.0.1/b.css">')).toEqual([]);
    expect(scan('<!-- <link href="//example.test/a.css"> --><p>a // b</p>')).toEqual([]);
    expect(scan('<p>see //example.test in text</p>')).toEqual([]);
  });
});

describe('RateGate tells the display about pauses (F1)', () => {
  it("reports the absolute end of an own pause and of another tab's, without changing sending", async () => {
    const seen: number[] = [];
    const a = new RateGate(10, 1, undefined, 'argus-rate-f1');
    const b = new RateGate(10, 1, undefined, 'argus-rate-f1');
    b.onPause = (until) => seen.push(until);
    a.pause(180_000);
    await vi.waitFor(() => expect(seen.length).toBe(1));
    expect((seen[0] as number) - Date.now()).toBeGreaterThan(170_000);
    expect(b.delay('user')).toBe(b.pausedFor());
    a.close();
    b.close();
  });
});
