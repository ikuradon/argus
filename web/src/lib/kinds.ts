// Kinds the WebUI knows by name, and the kinds it never shows.

import { sanitize } from './text';

/** The kinds Argus indexes (argus-rules INDEXED_KINDS), with Japanese labels for the form and the cards. */
export const KIND_LABELS: { kind: number; label: string }[] = [
  { kind: 1, label: '投稿' },
  { kind: 0, label: 'プロフィール' },
  { kind: 30023, label: '長文記事' },
  { kind: 20, label: '画像投稿' },
  { kind: 1111, label: 'コメント' },
  { kind: 42, label: 'チャンネル' }
];

export function kindLabel(kind: number): string {
  return KIND_LABELS.find((k) => k.kind === kind)?.label ?? `kind ${kind}`;
}

/** Title of the detail sheet for a kind. */
export function detailTitle(kind: number): string {
  switch (kind) {
    case 0:
      return 'プロフィール';
    case 1:
      return '投稿の詳細';
    case 20:
      return '画像投稿の詳細';
    case 42:
      return 'チャンネルの投稿';
    case 1111:
      return 'コメントの詳細';
    case 30023:
      return '長文記事';
    default:
      return 'イベントの詳細';
  }
}

/** The `title` tag of a long-form article (kind 30023), when it has one. */
export function articleTitle(tags: string[][]): string | undefined {
  const t = tags.find((x) => x[0] === 'title')?.[1];
  return typeof t === 'string' && t.trim() ? sanitize(t.slice(0, 200)).trim() : undefined;
}

/**
 * Direct messages and other private kinds (argus-rules FORBIDDEN_KINDS). The server never
 * returns them; the page drops them as well, so a misbehaving server cannot make it show one.
 */
const FORBIDDEN = new Set([4, 13, 14, 15, 1059, 1060, 10050, 22242, 23194, 23195, 24133]);

export const showable = (kind: number): boolean => !FORBIDDEN.has(kind);
