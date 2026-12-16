// Remote images: avatars and banners from kind 0, and previews of image links in notes.
// Only http(s) URLs are used; http is upgraded to https (the page is https, and the CSP allows
// `img-src https:` only). The browser loads them directly from the author's image host with no
// referrer, so that host learns the reader's IP: the "images" preference turns them all off.

import type { Part } from './content';
import { imageSrc, sanitize } from './text';

export { imageSrc };

export interface Imeta {
  mime?: string;
  alt?: string;
  w?: number;
  h?: number;
}

/** NIP-92 `imeta` tags by image URL (as `imageSrc` gives it). */
export function imetaOf(tags: string[][]): Map<string, Imeta & { src: string }> {
  const out = new Map<string, Imeta & { src: string }>();
  for (const tag of tags) {
    if (tag[0] !== 'imeta') continue;
    const fields = new Map<string, string>();
    for (const item of tag.slice(1)) {
      if (typeof item !== 'string') continue;
      const at = item.indexOf(' ');
      if (at > 0 && !fields.has(item.slice(0, at))) fields.set(item.slice(0, at), item.slice(at + 1));
    }
    const src = imageSrc(fields.get('url'));
    if (!src || out.has(src)) continue;
    const meta: Imeta & { src: string } = { src };
    const mime = fields.get('m')?.trim().toLowerCase();
    if (mime && /^[a-z]+\/[a-z0-9.+-]+$/.test(mime)) meta.mime = mime;
    const alt = sanitize((fields.get('alt') ?? '').slice(0, 300)).trim();
    if (alt) meta.alt = alt;
    const dim = /^(\d{1,5})x(\d{1,5})$/.exec(fields.get('dim')?.trim() ?? '');
    if (dim && Number(dim[1]) > 0 && Number(dim[2]) > 0) {
      meta.w = Number(dim[1]);
      meta.h = Number(dim[2]);
    }
    out.set(src, meta);
  }
  return out;
}

export interface Preview {
  /** What the image element loads (https). */
  src: string;
  /** Where a click goes: the URL as written in the note. */
  href: string;
  alt: string;
  w?: number;
  h?: number;
}

/**
 * Image previews of a note: its image links in order (by file extension or an `imeta` with an
 * image type), then `imeta` images the text does not mention (kind 20 picture posts). No duplicates.
 */
export function previewsOf(body: Part[], tags: string[][], max = 12): Preview[] {
  const meta = imetaOf(tags);
  const out: Preview[] = [];
  const seen = new Set<string>();
  const add = (src: string, href: string, m: Imeta | undefined) => {
    if (seen.has(src) || out.length >= max) return;
    seen.add(src);
    out.push({ src, href, alt: m?.alt ?? '', ...(m?.w && m.h ? { w: m.w, h: m.h } : {}) });
  };
  for (const p of body) {
    if (p.kind !== 'link') continue;
    const src = imageSrc(p.href);
    if (!src) continue;
    const m = meta.get(src);
    if (m?.mime ? m.mime.startsWith('image/') : p.media === 'image') add(src, p.href, m);
  }
  for (const m of meta.values()) if (m.mime?.startsWith('image/')) add(m.src, m.src, m);
  return out;
}

/** NIP-36: the reason of a `content-warning` tag ('' when none is given), or null without the tag. */
export function contentWarning(tags: string[][]): string | null {
  const tag = tags.find((t) => t[0] === 'content-warning');
  if (!tag) return null;
  return sanitize((tag[1] ?? '').slice(0, 100)).trim();
}

/** The box shape of a single preview: its own ratio from `dim`, kept between 1:2 and 2:1, else 16:9. */
export function ratioOf(p: Preview): string {
  if (!p.w || !p.h) return '16 / 9';
  const r = Math.min(2, Math.max(0.5, p.w / p.h));
  return `${Math.round(r * 1000)} / 1000`;
}
