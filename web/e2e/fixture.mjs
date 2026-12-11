// Deterministic synthetic Nostr events for the browser tests. Keys, names and text are made up.
import { schnorr } from '@noble/curves/secp256k1.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';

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
  out.push(
    signEvent(KEYS[1], {
      created_at: now - 303,
      content: `bidi${String.fromCodePoint(0x202e)}猫${String.fromCodePoint(0x202c)} と ゼロ幅${String.fromCodePoint(0x200b)}猫 の本文`
    })
  );
  return out;
}

export function liveEvent(now, n, word = '猫') {
  return signEvent(KEYS[n % 3], { created_at: now + n, content: `${word}のライブ投稿 live-${n}`, tags: [] });
}

export const jsonl = (events) => events.map((e) => JSON.stringify(e)).join('\n') + '\n';
