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

export const jsonl = (events) => events.map((e) => JSON.stringify(e)).join('\n') + '\n';
