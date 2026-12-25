// Kinds the WebUI knows by name, and the kinds it never shows.

import { t } from './i18n/index.svelte';
import { sanitize } from './text';

/** The kinds Argus indexes (argus-rules INDEXED_KINDS), in the order the form offers them. */
export const KINDS = [1, 0, 30023, 20, 1111, 42] as const;

export function kindLabel(kind: number): string {
  return (t().kinds as Record<number, string>)[kind] ?? `kind ${kind}`;
}

/** Title of the detail sheet for a kind. */
export function detailTitle(kind: number): string {
  const titles = t().detail.titles;
  return (titles as Record<number, string>)[kind] ?? titles.other;
}

/** The title of a post: its `title` tag, else `subject` (NIP-14). */
export function postTitle(tags: string[][]): string | undefined {
  const named = (name: string) => tags.find((x) => x[0] === name && x[1]?.trim())?.[1];
  const t = named('title') ?? named('subject');
  return typeof t === 'string' && t.trim() ? sanitize(t.slice(0, 200)).trim() : undefined;
}

export interface Extra {
  label: string;
  text: string;
}

/** Texts of a post beside its content and title that are searched too: `summary`, `alt`, and the
 * `alt` of each `imeta` (NIP-92). */
export function extraTexts(tags: string[][]): Extra[] {
  const out: Extra[] = [];
  const add = (label: string, value: unknown) => {
    if (typeof value !== 'string' || out.length >= 16) return;
    const text = sanitize(value.slice(0, 4_000)).trim();
    if (text && !out.some((e) => e.text === text)) out.push({ label, text });
  };
  for (const x of tags) if (x[0] === 'summary') add(t().note.summary, x[1]);
  for (const x of tags) if (x[0] === 'alt') add(t().note.alt, x[1]);
  for (const x of tags)
    if (x[0] === 'imeta')
      add(t().note.imageDescription, x.find((v) => typeof v === 'string' && v.startsWith('alt '))?.slice(4));
  return out;
}

/**
 * Direct messages and other private kinds (argus-rules FORBIDDEN_KINDS). The server never
 * returns them; the page drops them as well, so a misbehaving server cannot make it show one.
 */
const FORBIDDEN = new Set([4, 13, 14, 15, 1059, 1060, 10050, 22242, 23194, 23195, 24133]);

export const showable = (kind: number): boolean => !FORBIDDEN.has(kind);

/**
 * How much of an article body the excerpt reads. Only ~280 characters are shown, and some of the
 * Markdown patterns below are quadratic on hostile input (`[a` repeated): 2,000 characters keep the
 * worst case at a few milliseconds per card.
 */
export const EXCERPT_SOURCE = 2_000;

/**
 * The card text of a long-form article (kind 30023): its `summary` tag, else the start of its
 * Markdown as plain text (code blocks, images, link targets, markup and HTML tags removed).
 */
export function articleExcerpt(tags: string[][], content: string, max = 280): string {
  const summary = tags.find((x) => x[0] === 'summary')?.[1];
  const raw = typeof summary === 'string' && summary.trim() ? summary : plainMarkdown(content.slice(0, EXCERPT_SOURCE));
  const text = sanitize(raw.replace(/\s+/g, ' ').trim());
  const chars = Array.from(text);
  return chars.length > max ? `${chars.slice(0, max).join('')}…` : text;
}

/** Markdown as plain text, for an excerpt (not a renderer). */
export function plainMarkdown(md: string): string {
  return (
    md
      .replace(/^(```|~~~)[^\n]*\n[\s\S]*?(^\1[^\n]*$|$(?![\s\S]))/gm, ' ')
      .replace(/<[^>\n]{1,200}>/g, ' ')
      .replace(/!\[([^\]\n]*)\]\([^)\n]*\)/g, '$1')
      .replace(/\[([^\]\n]+)\]\([^)\n]*\)/g, '$1')
      .replace(/^\s{0,3}\[[^\]\n]+\]:\s*\S+.*$/gm, ' ')
      .replace(/^\s{0,3}#{1,6}\s+/gm, '')
      .replace(/^\s{0,3}>\s?/gm, '')
      .replace(/^\s{0,3}(?:[-*+]|\d{1,9}[.)])\s+/gm, '')
      .replace(/^\s{0,3}(?:[-*_]\s*){3,}$/gm, ' ')
      // emphasis and inline code markers around text; a lone * or _ inside a word stays
      .replace(/(\*\*|__|~~)(?=\S)([^\n]*?\S)\1/g, '$2')
      .replace(/(^|[^\w*])[*_](?=\S)([^\n*_]*?\S)[*_](?![\w*])/g, '$1$2')
      .replace(/`+([^`\n]*)`+/g, '$1')
  );
}
