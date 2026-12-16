import { describe, expect, it } from 'vitest';
import { parts } from '../src/lib/content';
import { articleTitle, detailTitle } from '../src/lib/kinds';
import { contentWarning, imageSrc, imetaOf, previewsOf, ratioOf } from '../src/lib/media';
import { linkLabel, localHost, profileOf } from '../src/lib/text';

describe('remote image URLs', () => {
  it('takes plain http(s) URLs only and loads them over https', () => {
    expect(imageSrc('https://img.example/a.png')).toBe('https://img.example/a.png');
    expect(imageSrc('http://img.example/a.png')).toBe('https://img.example/a.png');
    for (const bad of [
      'javascript:alert(1)',
      'data:image/png;base64,AA',
      'blob:https://x/1',
      'ftp://img.example/a.png',
      'https://user:pw@img.example/a.png',
      '//img.example/a.png',
      'not a url',
      `https://img.example/${'a'.repeat(2100)}`,
      'https://localhost/a.png',
      'https://router.local/a.png',
      'https://127.0.0.1/a.png',
      'https://192.168.0.1/a.png',
      'https://10.1.2.3/a.png',
      'https://172.20.0.1/a.png',
      'https://169.254.169.254/a.png',
      'https://[::1]/a.png',
      'http://2130706433/a.png',
      42,
      null
    ])
      expect(imageSrc(bad), String(bad)).toBeNull();
  });
});

describe('kind 0 profiles', () => {
  it('reads the profile fields, checked and as text', () => {
    const p = profileOf(
      JSON.stringify({
        display_name: '名前<script>x</script>',
        name: 'n',
        about: 'about',
        nip05: 'a@b.example',
        picture: 'https://img.example/p.png',
        banner: 'http://img.example/b.jpg',
        website: 'https://site.example/me',
        lud16: 'me@pay.example'
      })
    );
    expect(p).toEqual({
      name: '名前<script>x</script>',
      about: 'about',
      nip05: 'a@b.example',
      picture: 'https://img.example/p.png',
      banner: 'https://img.example/b.jpg',
      website: 'https://site.example/me',
      lud16: 'me@pay.example'
    });
  });
  it('drops over-long addresses instead of cutting them to another domain', () => {
    const long = `a@accounts.google.com.${'b'.repeat(120)}.evil.example`;
    expect(profileOf(JSON.stringify({ name: 'n', lud16: long, nip05: long }))).toEqual({ name: 'n' });
    expect(profileOf(JSON.stringify({ name: 'n', lud16: 'me@pay.example' }))?.lud16).toBe('me@pay.example');
    // leading spaces do not count and must not push the domain past the cut
    const padded = `${' '.repeat(40)}a@accounts.google.com.${'b'.repeat(60)}.evil.example`;
    const p = profileOf(JSON.stringify({ name: 'n', lud16: padded, nip05: padded }));
    expect(p?.lud16).toBe(padded.trim());
    expect(p?.nip05).toBe(padded.trim());
  });
  it('drops unsafe or malformed fields and returns null for non-objects', () => {
    expect(
      profileOf(
        JSON.stringify({ name: 'n', website: 'javascript:alert(1)', lud16: 'not an address', picture: 'data:x' })
      )
    ).toEqual({ name: 'n' });
    expect(profileOf('{"name": "broken"')).toBeNull();
    expect(profileOf('[1]')).toBeNull();
    expect(profileOf('"text"')).toBeNull();
    expect(profileOf(JSON.stringify({ name: 'a', display_name: '  ' }))).toEqual({ name: 'a' });
  });
});

describe('local hosts are never loaded', () => {
  it('blocks loopback, private and local names in every written form', () => {
    for (const url of [
      'https://localhost./a.png',
      'https://LOCALHOST/a.png',
      'https://foo.localhost./a.png',
      'https://nas.local./a.png',
      'https://x.internal./a.png',
      'https://printer.lan/a.png',
      'https://box.home/a.png',
      'https://router.home.arpa./a.png',
      'https://router/a.png',
      'https://router./a.png',
      'https://127.0.0.1./a.png',
      'https://0x7f.1/a.png',
      'https://0x7f000001/a.png',
      'https://2130706433/a.png',
      'https://0177.0.0.1/a.png',
      'https://10.0.0.1/a.png',
      'https://0xa000001/a.png',
      'https://192.168.1.1./a.png',
      'https://[::1]/a.png',
      'https://[::ffff:127.0.0.1]/a.png',
      'https://[fe80::1]/a.png',
      'https://[fd00::1]/a.png',
      'https://[2001:db8::1]/a.png'
    ])
      expect(imageSrc(url), url).toBeNull();
    expect(imageSrc('https://img.example./a.png')).toBe('https://img.example./a.png');
    expect(imageSrc('https://8.8.8.8/a.png')).toBe('https://8.8.8.8/a.png');
    expect(localHost('Img.Example')).toBe(false);
    expect(localHost('example.local...')).toBe(true);
  });
});

describe('website labels', () => {
  it('always shows the whole host and shortens only the path', () => {
    const long = `https://accounts.google.com.${'a'.repeat(60)}.evil.example/`;
    expect(linkLabel(long)).toBe(`accounts.google.com.${'a'.repeat(60)}.evil.example`);
    expect(linkLabel(`https://a.example/${'p'.repeat(60)}`)).toBe(`a.example/${'p'.repeat(38)}…`);
    expect(linkLabel('https://bücher.example/x')).toBe('xn--bcher-kva.example/x');
  });
});

describe('image previews', () => {
  it('takes image links in order, by extension or imeta type, without duplicates', () => {
    const text =
      'a https://img.example/1.jpg b https://img.example/doc.pdf https://img.example/noext http://img.example/1.jpg https://v.example/v.mp4';
    const tags = [
      ['imeta', 'url https://img.example/noext', 'm image/webp', 'dim 800x400', 'alt 説明'],
      ['imeta', 'url https://img.example/extra.png', 'm image/png'],
      ['imeta', 'url https://img.example/clip.jpg', 'm video/mp4']
    ];
    const list = previewsOf(parts(text), tags);
    expect(list.map((p) => p.src)).toEqual([
      'https://img.example/1.jpg',
      'https://img.example/noext',
      'https://img.example/extra.png'
    ]);
    expect(list[1]).toMatchObject({ alt: '説明', w: 800, h: 400 });
    expect(list.map(ratioOf)).toEqual(['16 / 9', '2000 / 1000', '16 / 9']);
    expect(previewsOf(parts(text), tags, 1)).toHaveLength(1);
  });
  it('reads imeta fields defensively', () => {
    const m = imetaOf([
      ['imeta', 'url javascript:alert(1)', 'm image/png'],
      ['imeta', 'url https://img.example/x.png', 'm IMAGE/PNG', 'dim 0x10', `alt a${'b'.repeat(400)}`],
      ['t', 'url https://img.example/y.png']
    ]);
    expect([...m.keys()]).toEqual(['https://img.example/x.png']);
    expect(m.get('https://img.example/x.png')).toMatchObject({ mime: 'image/png' });
    expect(m.get('https://img.example/x.png')?.w).toBeUndefined();
    expect(m.get('https://img.example/x.png')?.alt?.length).toBe(300);
  });
  it('knows NIP-36 content warnings', () => {
    expect(contentWarning([['content-warning', 'ネタバレ']])).toBe('ネタバレ');
    expect(contentWarning([['content-warning']])).toBe('');
    expect(contentWarning([['t', 'x']])).toBeNull();
  });
});

describe('titles by kind', () => {
  it('names the detail sheet after the kind', () => {
    expect(detailTitle(0)).toBe('プロフィール');
    expect(detailTitle(1)).toBe('投稿の詳細');
    expect(detailTitle(30023)).toBe('長文記事');
    expect(detailTitle(20)).toBe('画像投稿の詳細');
    expect(detailTitle(1111)).toBe('コメントの詳細');
    expect(detailTitle(42)).toBe('チャンネルの投稿');
    expect(detailTitle(9999)).toBe('イベントの詳細');
    expect(articleTitle([['title', ' 見出し ']])).toBe('見出し');
    expect(articleTitle([['title', '']])).toBeUndefined();
  });
});
