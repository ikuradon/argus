import { hexToNpub } from './bech32';
import { isoJst } from './text';
import type { Hit } from './types';

export const MAX_EXPORT_BYTES = 8 * 1024 * 1024;

// Leading whitespace / controls / zero-width characters are skipped before looking at the first
// character, so " =1+1", "\n=cmd", zero-width-prefixed "=x" and full-width "＝" are neutralised too.
const SKIP_RANGES: [number, number][] = [
  [0x00, 0x20],
  [0x7f, 0xa0],
  [0x1680, 0x1680],
  [0x2000, 0x200f],
  [0x2028, 0x202f],
  [0x205f, 0x2064],
  [0x2066, 0x2069],
  [0x3000, 0x3000],
  [0xfeff, 0xfeff]
];

function skipLength(text: string): number {
  let n = 0;
  for (const ch of text) {
    const c = ch.codePointAt(0) as number;
    if (!SKIP_RANGES.some(([lo, hi]) => c >= lo && c <= hi)) break;
    n += ch.length;
  }
  return n;
}
const DANGEROUS = /^[=+\-@|%＝＋－＠｜％]/u;

/** Every string cell goes through this: spreadsheet formula neutralisation, then CSV quoting. */
export function cell(value: string | number): string {
  const text = String(value);
  const rest = text.slice(skipLength(text));
  const safe = DANGEROUS.test(rest) ? `'${text}` : text;
  return `"${safe.replace(/"/g, '""')}"`;
}

const encoder = new TextEncoder();
const utf8 = (text: string): number => encoder.encode(text).length;
const BOM = String.fromCodePoint(0xfeff);

/** Sizes are UTF-8 bytes of what is really written: rows, CRLF separators, the BOM. */
export function toCsv(hits: Hit[], bom: boolean): { text: string; included: number; truncated: boolean } {
  const head = ['id', 'pubkey', 'npub', 'created_at_iso_jst', 'created_at', 'kind', 'score', 't_tags', 'content'];
  const rows: string[] = [head.map(cell).join(',')];
  let size = (bom ? utf8(BOM) : 0) + utf8(rows[0] ?? '') + 2;
  let included = 0;
  let truncated = false;
  for (const h of hits) {
    const e = h.event;
    const row = [
      e.id,
      e.pubkey,
      hexToNpub(e.pubkey) ?? '',
      isoJst(e.created_at),
      e.created_at,
      e.kind,
      h.score ?? '',
      e.tags
        .filter((t) => t[0] === 't')
        .map((t) => t[1] ?? '')
        .join(' '),
      e.content
    ]
      .map(cell)
      .join(',');
    const rowBytes = utf8(row) + 2;
    if (size + rowBytes > MAX_EXPORT_BYTES) {
      truncated = true;
      break;
    }
    rows.push(row);
    size += rowBytes;
    included += 1;
  }
  return { text: (bom ? BOM : '') + rows.join('\r\n') + '\r\n', included, truncated };
}

/** Pretty JSON array (indent 1), assembled item by item so the size is exact and bounded. */
export function toJson(hits: Hit[]): { text: string; included: number; truncated: boolean } {
  const items: string[] = [];
  let size = 4; // "[\n" + "\n]"
  let truncated = false;
  for (const h of hits) {
    const item = JSON.stringify(h, null, 1)
      .split('\n')
      .map((line) => ` ${line}`)
      .join('\n');
    const bytes = utf8(item) + (items.length > 0 ? 2 : 0); // ",\n"
    if (size + bytes > MAX_EXPORT_BYTES) {
      truncated = true;
      break;
    }
    items.push(item);
    size += bytes;
  }
  const text = items.length === 0 ? '[]' : `[\n${items.join(',\n')}\n]`;
  return { text, included: items.length, truncated };
}
