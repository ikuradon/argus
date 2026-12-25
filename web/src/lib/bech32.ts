// Minimal NIP-19 bech32 (npub / note / nevent). No dependencies.
const CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
const GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];

function polymod(values: number[]): number {
  let chk = 1;
  for (const v of values) {
    const top = chk >>> 25;
    chk = ((chk & 0x1ffffff) << 5) ^ v;
    for (let i = 0; i < 5; i++) if ((top >>> i) & 1) chk ^= GEN[i] as number;
  }
  return chk >>> 0;
}
const expand = (hrp: string): number[] => [
  ...Array.from(hrp, (c) => c.charCodeAt(0) >>> 5),
  0,
  ...Array.from(hrp, (c) => c.charCodeAt(0) & 31)
];

function convert(data: number[], from: number, to: number, pad: boolean): number[] | null {
  let acc = 0,
    bits = 0;
  const out: number[] = [];
  const max = (1 << to) - 1;
  for (const v of data) {
    if (v < 0 || v >> from) return null;
    acc = (acc << from) | v;
    bits += from;
    while (bits >= to) {
      bits -= to;
      out.push((acc >> bits) & max);
    }
    acc &= (1 << bits) - 1;
  }
  if (pad) {
    if (bits) out.push((acc << (to - bits)) & max);
  } else if (bits >= from || (acc << (to - bits)) & max) return null;
  return out;
}

export function bech32Encode(hrp: string, bytes: number[]): string {
  const words = convert(bytes, 8, 5, true) as number[];
  const mod = polymod([...expand(hrp), ...words, 0, 0, 0, 0, 0, 0]) ^ 1;
  const check = Array.from({ length: 6 }, (_, i) => (mod >>> (5 * (5 - i))) & 31);
  return hrp + '1' + [...words, ...check].map((w) => CHARSET[w]).join('');
}

export function bech32Decode(text: string): { hrp: string; bytes: number[] } | null {
  if (text.length < 8 || text.length > 5000 || text !== text.toLowerCase()) return null;
  const at = text.lastIndexOf('1');
  if (at < 1 || at + 7 > text.length) return null;
  const hrp = text.slice(0, at);
  const data: number[] = [];
  for (const c of text.slice(at + 1)) {
    const v = CHARSET.indexOf(c);
    if (v < 0) return null;
    data.push(v);
  }
  if (polymod([...expand(hrp), ...data]) !== 1) return null;
  const bytes = convert(data.slice(0, -6), 5, 8, false);
  return bytes ? { hrp, bytes } : null;
}

const HEX64 = /^[0-9a-f]{64}$/;
export const isHex64 = (s: string): boolean => HEX64.test(s);
const toBytes = (hex: string): number[] =>
  Array.from({ length: 32 }, (_, i) => parseInt(hex.slice(i * 2, i * 2 + 2), 16));
const toHex = (bytes: number[]): string => bytes.map((b) => b.toString(16).padStart(2, '0')).join('');

export function hexToNpub(hex: string): string | null {
  return isHex64(hex) ? bech32Encode('npub', toBytes(hex)) : null;
}
export function hexToNote(hex: string): string | null {
  return isHex64(hex) ? bech32Encode('note', toBytes(hex)) : null;
}
export function npubToHex(npub: string): string | null {
  const d = bech32Decode(npub);
  return d && d.hrp === 'npub' && d.bytes.length === 32 ? toHex(d.bytes) : null;
}
/** nevent TLV: type 0 = id, type 2 = author. */
export function hexToNevent(id: string, author?: string): string | null {
  if (!isHex64(id) || (author !== undefined && !isHex64(author))) return null;
  const tlv = [0, 32, ...toBytes(id), ...(author ? [2, 32, ...toBytes(author)] : [])];
  return bech32Encode('nevent', tlv);
}
export function neventToId(nevent: string): string | null {
  const d = bech32Decode(nevent);
  if (!d || d.hrp !== 'nevent') return null;
  let i = 0;
  while (i + 2 <= d.bytes.length) {
    const t = d.bytes[i] as number,
      l = d.bytes[i + 1] as number;
    if (i + 2 + l > d.bytes.length) return null;
    if (t === 0 && l === 32) return toHex(d.bytes.slice(i + 2, i + 34));
    i += 2 + l;
  }
  return null;
}

/** The event id of a `note1…` or `nevent1…`, or null. */
export function eventIdOf(bech32: string): string | null {
  if (bech32.startsWith('nevent1')) return neventToId(bech32);
  const d = bech32Decode(bech32);
  return d && d.hrp === 'note' && d.bytes.length === 32 ? toHex(d.bytes) : null;
}

export interface Address {
  kind: number;
  pubkey: string;
  d: string;
}
/** `naddr1…` without relay hints: type 0 = `d`, 2 = author, 3 = kind. */
function encodeAddress({ kind, pubkey, d }: Address): string | null {
  const name = [...new TextEncoder().encode(d)];
  if (!isHex64(pubkey) || name.length > 255) return null;
  const bytes = [24, 16, 8, 0].map((s) => (kind >>> s) & 255);
  return bech32Encode('naddr', [0, name.length, ...name, 2, 32, ...toBytes(pubkey), 3, 4, ...bytes]);
}
/** What an `naddr1…` names, of any kind, or null. */
function decodeAddress(naddr: string): Address | null {
  const found = bech32Decode(naddr);
  if (!found || found.hrp !== 'naddr') return null;
  const b = found.bytes;
  let d: string | undefined;
  let pubkey: string | undefined;
  let kind: number | undefined;
  for (let i = 0; i < b.length;) {
    const [type, size] = [b[i], b[i + 1]];
    if (size === undefined || i + 2 + size > b.length) return null;
    const value = b.slice(i + 2, i + 2 + size);
    if (type === 0) {
      try {
        d ??= new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(Uint8Array.from(value));
      } catch {
        return null;
      }
    } else if (type === 2 && size === 32) pubkey ??= toHex(value);
    else if (type === 3 && size === 4) kind ??= value.reduce((n, x) => n * 256 + x, 0);
    i += 2 + size;
  }
  return d !== undefined && pubkey && kind !== undefined ? { kind, pubkey, d } : null;
}

const FEED_KIND = 31890;
/** `naddr1…` of a named feed (kind 31890). */
export const feedToNaddr = (pubkey: string, d: string): string | null => encodeAddress({ kind: FEED_KIND, pubkey, d });
/** The feed an `naddr1…` names, or null (another kind, or not an address). */
export function naddrToFeed(naddr: string): { pubkey: string; d: string } | null {
  const a = decodeAddress(naddr);
  return a?.kind === FEED_KIND ? { pubkey: a.pubkey, d: a.d } : null;
}
/** The `naddr1…` of a feed written as `31890:<hex>:<d>` (the parsed form of `feed:`), or null. */
export function addressToNaddr(address: string): string | null {
  const m = /^31890:([0-9a-f]{64}):(.*)$/su.exec(address);
  return m ? feedToNaddr(m[1] as string, m[2] as string) : null;
}

/** Follow sets and starter packs (NIP-51), the lists `in:` takes; a follow set named `mute` is an old mute list. */
export const isList = ({ kind, d }: { kind: number; d: string }): boolean =>
  (kind === 30000 && d !== 'mute') || kind === 39089;
/** The `naddr1…` of a list written as `30000:<hex>:<d>` (the parsed form of `in:`), or null. */
export function listToNaddr(address: string): string | null {
  const m = /^(30000|39089):([0-9a-f]{64}):(.*)$/su.exec(address);
  return m ? encodeAddress({ kind: Number(m[1]), pubkey: m[2] as string, d: m[3] as string }) : null;
}
/** The list an `naddr1…` names, as `30000:<hex>:<d>`, or null. */
export function naddrToList(naddr: string): string | null {
  const a = decodeAddress(naddr);
  return a && isList(a) ? `${a.kind}:${a.pubkey}:${a.d}` : null;
}
/**
 * The search for a list when `text` is nothing but its address (`naddr1…`, `nostr:naddr1…`), as
 * other apps copy it; without their relay hints. Null for anything else.
 */
export function pastedList(text: string): string | null {
  const m = /^\s*(?:nostr:)?(naddr1[02-9ac-hj-np-z]+)\s*$/u.exec(text);
  const list = m && naddrToList(m[1] as string);
  const naddr = list && listToNaddr(list);
  return naddr && `in:${naddr}`;
}
