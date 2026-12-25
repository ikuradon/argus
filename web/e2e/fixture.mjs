// Deterministic synthetic Nostr events for the browser tests. Keys, names and text are made up.
import { schnorr } from '@noble/curves/secp256k1.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';
import zlib from 'node:zlib';

const enc = new TextEncoder();
export const KEYS = ['01', '02', '03'].map((n) => n.repeat(32));
const toBytes = (hex) => Uint8Array.from(hex.match(/../g).map((b) => parseInt(b, 16)));
export const pubkeyOf = (secretHex) => bytesToHex(schnorr.getPublicKey(toBytes(secretHex)));

export function signEvent(secretHex, { kind = 1, created_at, content, tags = [] }) {
  const pubkey = pubkeyOf(secretHex);
  const id = bytesToHex(sha256(enc.encode(JSON.stringify([0, pubkey, created_at, kind, tags, content]))));
  const sig = bytesToHex(schnorr.sign(toBytes(id), toBytes(secretHex)));
  return { id, pubkey, created_at, kind, tags, content, sig };
}

const WORDS = ['猫', '犬', '鳥', '魚', '花', '空', '海', '山', '星', '月'];

/** `now` is the fixture clock in unix seconds. Newest first by construction. */
export function baseEvents(now) {
  const out = [];
  for (let i = 0; i < 70; i++) {
    const w = WORDS[i % WORDS.length];
    out.push(
      signEvent(KEYS[i % 3], {
        created_at: now - 600 - i * 120,
        content: `${w}の写真を撮りました No.${i} テスト投稿です`,
        tags: i % 4 === 0 ? [['t', 'nostr']] : i % 7 === 0 ? [['t', 'photo']] : []
      })
    );
  }
  out.push(
    signEvent(KEYS[0], {
      created_at: now - 300,
      content: '猫 OR 犬の話題 https://example.org/path?q=1 を見てください。'
    })
  );
  out.push(
    signEvent(KEYS[1], {
      created_at: now - 301,
      content:
        'xss猫 <img src=x onerror="window.__pwned=1"><script>window.__pwned=2</script> javascript:alert(1) [x](javascript:alert(2))'
    })
  );
  out.push(signEvent(KEYS[2], { created_at: now - 302, content: '=cmd|猫の式 +SUM(A1) @猫 -猫の横棒' }));
  out.push(
    signEvent(KEYS[0], {
      kind: 0,
      created_at: now - 5000,
      content: JSON.stringify({ name: 'テスト太郎', about: '合成プロフィール猫', picture: 'https://example.org/p.png' })
    })
  );
  out.push(...previewEvents(now));
  out.push(...addonEvents(now));
  out.push(...countEvents(now));
  out.push(...grammar7Events(now));
  out.push(
    signEvent(KEYS[1], {
      created_at: now - 303,
      content: `bidi${String.fromCodePoint(0x202e)}猫${String.fromCodePoint(0x202c)} と ゼロ幅${String.fromCodePoint(0x200b)}猫 の本文`
    })
  );
  return out;
}

/** A fourth author (not in KEYS) for profiles and image previews; every text has the word プレビュー only. */
export const MEDIA_KEY = '04'.repeat(32);
export const IMAGE_HOST = 'https://img.example';

function previewEvents(now) {
  const k = MEDIA_KEY;
  return [
    signEvent(k, {
      kind: 0,
      created_at: now - 4000,
      content: JSON.stringify({
        display_name: 'プレビュー<script>window.__pwned=3</script>',
        name: 'preview',
        about: 'プレビュー確認用のプロフィール https://example.org/about #nostr <img src=x onerror="window.__pwned=4">',
        picture: `${IMAGE_HOST}/avatar.png`,
        banner: `${IMAGE_HOST}/banner.jpg`,
        website: 'https://example.org/me',
        lud16: 'preview@example.org',
        nip05: 'preview@example.org'
      })
    }),
    signEvent('05'.repeat(32), {
      kind: 0,
      created_at: now - 4001,
      content: '{"name": "プレビュー壊れたJSON"'
    }),
    signEvent(k, {
      created_at: now - 304,
      content: `プレビュー 1 枚 ${IMAGE_HOST}/sunset.jpg`,
      tags: [['imeta', `url ${IMAGE_HOST}/sunset.jpg`, 'm image/jpeg', 'dim 1200x800', 'alt 夕焼けの海']]
    }),
    signEvent(k, {
      created_at: now - 305,
      content: `プレビュー 3 枚 ${IMAGE_HOST}/a.png ${IMAGE_HOST}/b.webp http://img.example/c.gif`
    }),
    signEvent(k, { created_at: now - 306, content: `プレビュー 壊れた画像 ${IMAGE_HOST}/broken.png` }),
    signEvent(k, {
      created_at: now - 307,
      content: `プレビュー 注意つき ${IMAGE_HOST}/spoiler.jpg`,
      tags: [['content-warning', 'ネタバレ']]
    }),
    signEvent(k, {
      kind: 30023,
      created_at: now - 308,
      content: 'プレビュー 長文の本文です。',
      tags: [
        ['d', 'preview'],
        ['title', 'プレビューの長文記事']
      ]
    })
  ];
}

/**
 * Add-ons B: custom emoji, a reply and a quote of one parent, a reply whose parent is not in the
 * index, a content warning and a Markdown article. Every text has the word アドオン only (no word
 * any other test searches for).
 */
export const ADDON_KEY = '06'.repeat(32);
export const ADDON_MISSING = 'f'.repeat(64);
export function addonEvents(now) {
  const k = ADDON_KEY;
  const wave = ['emoji', 'wave', `${IMAGE_HOST}/emoji-wave.png`];
  const parent = signEvent(k, {
    created_at: now - 400,
    content: 'アドオン 親の投稿です :wave: よろしく',
    tags: [wave]
  });
  return [
    signEvent(k, {
      kind: 0,
      created_at: now - 4100,
      content: JSON.stringify({ name: 'アドオン係:wave:', about: 'アドオンの紹介 :wave:' }),
      tags: [wave]
    }),
    parent,
    signEvent(KEYS[1], {
      created_at: now - 401,
      content: 'アドオン 返信です',
      tags: [
        ['e', parent.id, '', 'root'],
        ['p', parent.pubkey]
      ]
    }),
    signEvent(KEYS[2], {
      created_at: now - 402,
      content: `アドオン 引用します nostr:${noteOf(parent.id)}`,
      tags: [['q', parent.id]]
    }),
    signEvent(KEYS[2], {
      created_at: now - 403,
      content: 'アドオン 迷子の返信',
      tags: [['e', ADDON_MISSING, '', 'root']]
    }),
    signEvent(KEYS[0], {
      created_at: now - 404,
      content: 'アドオン 注意の本文',
      tags: [['content-warning', '展開の注意']]
    }),
    signEvent(k, {
      kind: 30023,
      created_at: now - 405,
      content:
        '# 見出し\n\n**アドオン** の記事の本文です。[リンク](https://example.org/a)\n\n```\nsecret_code()\n```\n\n- 項目',
      tags: [
        ['d', 'addon'],
        ['title', 'アドオンの記事']
      ]
    })
  ];
}

const BECH = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
/** NIP-19 `note1…` of an event id (bech32, no external code). */
function noteOf(hex) {
  const bytes = hex.match(/../g).map((b) => parseInt(b, 16));
  const data = [];
  let acc = 0;
  let bits = 0;
  for (const b of bytes) {
    acc = (acc << 8) | b;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      data.push((acc >> bits) & 31);
    }
  }
  if (bits > 0) data.push((acc << (5 - bits)) & 31);
  const polymod = (values) => {
    const G = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let chk = 1;
    for (const v of values) {
      const top = chk >> 25;
      chk = ((chk & 0x1ffffff) << 5) ^ v;
      for (let i = 0; i < 5; i++) if ((top >> i) & 1) chk ^= G[i];
    }
    return chk;
  };
  const hrp = 'note';
  const expand = [...hrp]
    .map((c) => c.charCodeAt(0) >> 5)
    .concat(
      [0],
      [...hrp].map((c) => c.charCodeAt(0) & 31)
    );
  const mod = polymod(expand.concat(data, [0, 0, 0, 0, 0, 0])) ^ 1;
  const check = Array.from({ length: 6 }, (_, i) => (mod >> (5 * (5 - i))) & 31);
  return `${hrp}1${data
    .concat(check)
    .map((d) => BECH[d])
    .join('')}`;
}

export function liveEvent(now, n, word = '猫') {
  return signEvent(KEYS[n % 3], { created_at: now + n, content: `${word}のライブ投稿 live-${n}`, tags: [] });
}

/** A small PNG (a two-colour gradient picked from the seed) for the stubbed image hosts. */
export function png(w, h, seed) {
  let x = 0;
  for (const ch of seed) x = (x * 31 + ch.charCodeAt(0)) >>> 0;
  const a = [40 + (x % 160), 80 + ((x >> 8) % 140), 120 + ((x >> 16) % 120)];
  const b = [255 - a[2] / 2, 180 - a[0] / 3, 90 + a[1] / 3];
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++)
    for (let i = 0; i < w; i++) {
      const t = (i / w + y / h) / 2;
      for (let c = 0; c < 3; c++) raw[y * (w * 3 + 1) + 1 + i * 3 + c] = Math.round(a[c] * (1 - t) + b[c] * t);
    }
  const chunk = (type, data) => {
    const len = Buffer.alloc(4);
    len.writeUInt32BE(data.length);
    const body = Buffer.concat([Buffer.from(type), data]);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(zlib.crc32(body));
    return Buffer.concat([len, body, crc]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr.set([8, 2, 0, 0, 0], 8);
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0))
  ]);
}

/**
 * Add-ons A+B: posts for the count graph with the word グラフ only: kind 1 spread over the last
 * 6 days (more in the evenings, fewer at night), two in the last minutes, and a few kind 42 channel
 * messages.
 */
export const COUNT_KEY = '07'.repeat(32);
export function countEvents(now) {
  const out = [];
  let n = 0;
  for (let h = 1; h < 6 * 24; h += 1) {
    // a daily shape in JST, deterministic: up to 3 posts an hour
    const hour = Math.floor((now - h * 3600) / 3600 + 9) % 24;
    const per = hour >= 19 && hour <= 23 ? 3 : hour >= 8 && hour <= 18 ? (h % 3 === 0 ? 2 : 1) : h % 4 === 0 ? 1 : 0;
    for (let i = 0; i < per; i += 1) {
      n += 1;
      out.push(signEvent(COUNT_KEY, { created_at: now - h * 3600 - i * 600, content: `グラフ 合成の投稿 ${n}` }));
    }
  }
  // the current hour and day are never empty, whatever the time of day the tests run
  for (const ago of [60, 120])
    out.push(signEvent(COUNT_KEY, { created_at: now - ago, content: `グラフ 今の投稿 ${ago}` }));
  for (let i = 0; i < 4; i += 1)
    out.push(
      signEvent(COUNT_KEY, {
        kind: 42,
        created_at: now - 7200 - i * 3600,
        content: `グラフ チャンネルの投稿 ${i}`,
        tags: [['e', 'c'.repeat(64), '', 'root']]
      })
    );
  return out;
}

export const jsonl = (events) => events.map((e) => JSON.stringify(e)).join('\n') + '\n';

/** Grammar 7: a picture found by its description, a titled post, a quote and several by one author. */
export function grammar7Events(now) {
  const quoted = signEvent(KEYS[0], { created_at: now - 90_000, content: '引用される投稿 七版' });
  return [
    quoted,
    signEvent(KEYS[1], {
      kind: 20,
      created_at: now - 90_010,
      content: '',
      tags: [
        ['title', '七版の題'],
        ['imeta', 'url https://example.org/p7.png', 'm image/png', 'alt 夕焼けの灯台と七版の説明']
      ]
    }),
    signEvent(KEYS[2], { created_at: now - 90_020, content: '七版 引用した #七版タグ', tags: [['q', quoted.id]] }),
    signEvent(KEYS[2], { created_at: now - 90_030, content: '七版 位置', tags: [['g', 'xn76urx4dzxy']] })
  ];
}
