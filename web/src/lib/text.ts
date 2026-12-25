// Display safety for untrusted text (docs/history/s5-design.md §5.4). Everything here returns plain
// strings / segments; templates render them as text nodes only.

import { t } from './i18n/index.svelte';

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

/** A short text of a stranger, such as a title: at most `max` characters, made visible. */
export const cut = (text: string, max: number): string => {
  const chars = Array.from(sanitize(text.slice(0, max * 4)).trim());
  return chars.length > max ? `${chars.slice(0, max).join('')}…` : chars.join('');
};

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
/** `YYYY-MM-DD HH:MM JST`, the same in every language. */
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

export interface ProfileText {
  name?: string;
  about?: string;
  nip05?: string;
  /** Avatar and banner: https URLs (`imageSrc`). */
  picture?: string;
  banner?: string;
  /** An http(s) URL, for a link. */
  website?: string;
  /** Lightning address (`name@domain`), shown as text. */
  lud16?: string;
  /** NIP-30 custom emoji of the kind 0 event (its `emoji` tags), for the name and the about text. */
  emoji?: Map<string, string>;
}

/** NIP-30 shortcodes: letters, digits, underscore and hyphen. */
const SHORTCODE = /^[A-Za-z0-9_-]{1,64}$/;

/** The `emoji` tags of an event: shortcode -> https image (first tag wins; at most 64). */
export function emojiMap(tags: string[][]): Map<string, string> {
  const out = new Map<string, string>();
  for (const t of tags) {
    if (out.size >= 64) break;
    if (t[0] !== 'emoji' || typeof t[1] !== 'string' || !SHORTCODE.test(t[1]) || out.has(t[1])) continue;
    const src = imageSrc(t[2]);
    if (src) out.set(t[1], src);
  }
  return out;
}

/** The https URL to load for an image URL from an event, or null when it is not a plain http(s) URL. */
export function imageSrc(value: unknown): string | null {
  if (typeof value !== 'string' || value.length > 2048) return null;
  let url: URL;
  try {
    url = new URL(value.trim());
  } catch {
    return null;
  }
  // the page is https and the CSP allows `img-src https:` only
  if (url.protocol === 'http:') url.protocol = 'https:';
  if (url.protocol !== 'https:' || url.username || url.password || !url.hostname) return null;
  // a note must not make the reader's browser request their own machine or local network
  if (localHost(url.hostname)) return null;
  return url.href;
}

// Names that only resolve on the reader's machine or local network.
const LOCAL_SUFFIXES = [
  'localhost',
  'local',
  'internal',
  'lan',
  'home',
  'home.arpa',
  'localdomain',
  'intranet',
  'corp'
];

/**
 * True for hosts on the reader's own machine or local network. The host is normalised first
 * (lowercase, trailing dots removed: `localhost.` is `localhost`). The URL parser has already
 * turned decimal, hex and octal IPv4 forms into dotted quads.
 */
export function localHost(raw: string): boolean {
  const host = raw.toLowerCase().replace(/\.+$/, '');
  if (!host || host.startsWith('[') || host.includes(':')) return true; // IPv6 literals: loopback, link-local, ULA
  if (!host.includes('.')) return true; // single-label names (router, nas) only resolve locally
  if (LOCAL_SUFFIXES.some((s) => host === s || host.endsWith(`.${s}`))) return true;
  const v4 = /^(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(host);
  if (!v4) return false;
  const [a, b] = [Number(v4[1]), Number(v4[2])];
  return (
    a === 0 ||
    a === 10 ||
    a === 127 ||
    (a === 100 && b >= 64 && b <= 127) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    a >= 224
  );
}

/**
 * Visible text for a link: the whole host (punycode for IDNs), so a long name can never hide the
 * real domain, and the path shortened to 40 characters.
 */
export function linkLabel(href: string): string {
  try {
    const u = new URL(href);
    const path = u.pathname === '/' ? '' : u.pathname;
    return u.host + (path.length > 40 ? `${path.slice(0, 39)}…` : path);
  } catch {
    return href;
  }
}

function webLink(value: unknown): string | undefined {
  if (typeof value !== 'string' || value.length > 2048) return undefined;
  try {
    const url = new URL(value.trim());
    return (url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password
      ? url.href
      : undefined;
  } catch {
    return undefined;
  }
}

/**
 * A kind 0 content as profile fields (all text sanitized, URLs checked), or null when it is not a
 * JSON object. The event's tags give the custom emoji.
 */
export function profileOf(content: string, tags: string[][] = []): ProfileText | null {
  let v: unknown;
  try {
    v = JSON.parse(content);
  } catch {
    return null;
  }
  if (!v || typeof v !== 'object' || Array.isArray(v)) return null;
  const o = v as Record<string, unknown>;
  const str = (x: unknown, n: number): string | undefined =>
    typeof x === 'string' ? sanitize(x.slice(0, n)).trim() || undefined : undefined;
  const name = str(o.display_name, 80) ?? str(o.displayName, 80) ?? str(o.name, 80);
  // addresses longer than the limit are dropped, never cut: a cut could show another domain
  const whole = (x: unknown, n: number): string | undefined =>
    typeof x === 'string' && x.trim().length <= n ? str(x.trim(), n) : undefined;
  const lud16 = whole(o.lud16, 120);
  const out: ProfileText = {
    name,
    about: str(o.about, 2000),
    nip05: whole(o.nip05, 120),
    picture: imageSrc(o.picture) ?? undefined,
    banner: imageSrc(o.banner) ?? undefined,
    website: webLink(o.website),
    lud16: lud16 && /^[^\s@]{1,64}@[a-z0-9.-]{1,253}$/i.test(lud16) ? lud16 : undefined
  };
  const emoji = emojiMap(tags);
  if (emoji.size > 0) out.emoji = emoji;
  for (const k of Object.keys(out) as (keyof ProfileText)[]) if (out[k] === undefined) delete out[k];
  return out;
}

/** Profile fields of a kind 0 event's content; empty when the content is not a JSON object. */
export function profileText(content: string, tags: string[][] = []): ProfileText {
  return profileOf(content, tags) ?? {};
}

/** Short relative time for a card ("3分前", "2 hr ago"), then the JST date. */
export function relative(seconds: number, nowMs: number = Date.now()): string {
  const diff = Math.floor(nowMs / 1000) - seconds;
  const text = t().date;
  if (diff < 60) return diff < -60 ? jst(seconds) : text.now;
  if (diff < 3600) return text.minutesAgo(Math.floor(diff / 60));
  if (diff < 86_400) return text.hoursAgo(Math.floor(diff / 3600));
  if (diff < 7 * 86_400) return text.daysAgo(Math.floor(diff / 86_400));
  const jstDate = (ms: number) => new Date(ms + 9 * 3600 * 1000);
  const d = jstDate(seconds * 1000);
  const [year, month, day] = [d.getUTCFullYear(), d.getUTCMonth() + 1, d.getUTCDate()];
  return year === jstDate(nowMs).getUTCFullYear() ? text.monthDay(month, day) : text.full(year, month, day);
}

/** A stable hue (0-359) and the letter shown in the generated avatar of a public key. */
export function avatarOf(pubkey: string, name?: string): { hue: number; letter: string } {
  const hue = parseInt(pubkey.slice(0, 6), 16) % 360 || 0;
  const first = name ? Array.from(name.trim())[0] : undefined;
  return { hue, letter: (first ?? '').toUpperCase() };
}
