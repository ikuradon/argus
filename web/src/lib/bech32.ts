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
