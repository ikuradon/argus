// Display safety for untrusted text (docs/s5-design.md §5.4). Everything here returns plain
// strings / segments; templates render them as text nodes only.

// Invisible or direction-changing characters are shown as visible ⟨U+XXXX⟩ markers.
// Ranges are written as numbers on purpose: the source stays free of invisible characters.
const INVISIBLE_RANGES: [number, number][] = [
  [0x00, 0x08],
  [0x0b, 0x1f],
  [0x7f, 0x9f],
  [0x200b, 0x200f],
  [0x202a, 0x202e],
  [0x2060, 0x2064],
  [0x2066, 0x2069],
  [0xfeff, 0xfeff]
];
// Not allowed anywhere inside a link: controls, bidi controls, whitespace.
const URL_FORBIDDEN_RANGES: [number, number][] = [
  [0x00, 0x20],
  [0x7f, 0xa0],
  [0x1680, 0x1680],
  [0x2000, 0x200f],
  [0x2028, 0x202f],
  [0x205f, 0x2069],
  [0x3000, 0x3000],
  [0xfeff, 0xfeff]
];

const inRanges = (cp: number, ranges: [number, number][]): boolean => ranges.some(([lo, hi]) => cp >= lo && cp <= hi);

export function sanitize(text: string, max = 200_000): string {
  const cut = text.length > max ? text.slice(0, max) : text;
  let out = '';
  for (const ch of cut) {
    const cp = ch.codePointAt(0) as number;
    out += inRanges(cp, INVISIBLE_RANGES) ? `⟨U+${cp.toString(16).toUpperCase().padStart(4, '0')}⟩` : ch;
  }
  return out;
}

export interface Segment {
  kind: 'text' | 'link';
  text: string;
  href?: string;
  host?: string;
}

const URL_RE = /https?:\/\/[^\s<>"']+/g;

export function safeUrl(raw: string): { href: string; host: string } | null {
  if (raw.length > 2048 || Array.from(raw).some((ch) => inRanges(ch.codePointAt(0) as number, URL_FORBIDDEN_RANGES)))
    return null;
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    return null;
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null;
  if (url.username || url.password || !url.hostname) return null;
  return { href: url.href, host: url.hostname };
}

/** Splits text into text and link segments. Only validated http(s) URLs become links. */
export function linkify(text: string): Segment[] {
  const out: Segment[] = [];
  let last = 0;
  for (const m of text.matchAll(URL_RE)) {
    let raw = m[0];
    const trimmed = raw.replace(/[.,;:!?)\]」』）、。]+$/u, '');
    const rest = raw.slice(trimmed.length);
    raw = trimmed;
    const at = m.index as number;
    const ok = safeUrl(raw);
    if (!ok) continue;
    if (at > last) out.push({ kind: 'text', text: text.slice(last, at) });
    out.push({ kind: 'link', text: raw, href: ok.href, host: ok.host });
    last = at + raw.length;
    void rest;
  }
  if (last < text.length) out.push({ kind: 'text', text: text.slice(last) });
  return out;
}

export function shortKey(key: string): string {
  return key.length > 20 ? `${key.slice(0, 12)}…${key.slice(-6)}` : key;
}

const JST = new Intl.DateTimeFormat('ja-JP', {
  timeZone: 'Asia/Tokyo',
  year: 'numeric',
  month: '2-digit',
  day: '2-digit',
  hour: '2-digit',
  minute: '2-digit',
  hour12: false
});
export function jst(seconds: number): string {
  return `${JST.format(new Date(seconds * 1000)).replace(/\//g, '-')} JST`;
}
export function isoJst(seconds: number): string {
  const d = new Date((seconds + 9 * 3600) * 1000);
  return d
    .toISOString()
    .replace('Z', '+09:00')
    .replace(/\.\d{3}/, '');
}

export function profileText(content: string): { name?: string; about?: string } {
  try {
    const v: unknown = JSON.parse(content);
    if (!v || typeof v !== 'object') return {};
    const o = v as Record<string, unknown>;
    const str = (x: unknown, n: number): string | undefined =>
      typeof x === 'string' ? sanitize(x.slice(0, n)) : undefined;
    const name = str(o.display_name, 80) || str(o.name, 80);
    const about = str(o.about, 400);
    return { ...(name ? { name } : {}), ...(about ? { about } : {}) };
  } catch {
    return {};
  }
}
