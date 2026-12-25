// The small Markdown subset of the public API document (docs/public-api.md), parsed into blocks
// the page renders as text nodes (never as HTML): headings, paragraphs, lists, fenced code, tables;
// inline code, bold and links (in-page anchors and https links only).

export type Inline =
  | { kind: 'text'; text: string }
  | { kind: 'code'; text: string }
  | { kind: 'strong'; text: string }
  | { kind: 'link'; text: string; href: string };

export type Block =
  | { kind: 'heading'; level: 1 | 2 | 3 | 4; id: string; text: Inline[] }
  | { kind: 'para'; text: Inline[] }
  | { kind: 'list'; items: Inline[][] }
  | { kind: 'code'; text: string }
  | { kind: 'table'; head: Inline[][]; rows: Inline[][][] };

const INLINE = /`([^`]+)`|\*\*([^*]+)\*\*|\[([^\]]+)\]\(([^)\s]+)\)/g;

function safeHref(href: string): string | null {
  if (/^#[\p{L}\p{N}_-]+$/u.test(href)) return href;
  try {
    const u = new URL(href);
    return u.protocol === 'https:' && !u.username && !u.password ? u.href : null;
  } catch {
    return null;
  }
}

export function inline(text: string): Inline[] {
  const out: Inline[] = [];
  let last = 0;
  for (const m of text.matchAll(INLINE)) {
    const at = m.index as number;
    if (at > last) out.push({ kind: 'text', text: text.slice(last, at) });
    if (m[1] !== undefined) out.push({ kind: 'code', text: m[1] });
    else if (m[2] !== undefined) out.push({ kind: 'strong', text: m[2] });
    else {
      const href = safeHref(m[4] as string);
      out.push(href ? { kind: 'link', text: m[3] as string, href } : { kind: 'text', text: m[3] as string });
    }
    last = at + m[0].length;
  }
  if (last < text.length) out.push({ kind: 'text', text: text.slice(last) });
  return out;
}

/** The anchor of a heading: its number (`3.1`) or its text, as GitHub-like slugs. */
export function slug(text: string): string {
  return text
    .trim()
    .toLowerCase()
    .replace(/[`*]/g, '')
    .replace(/[^\p{L}\p{N}\s_-]/gu, '')
    .replace(/\s+/g, '-');
}

/** Wrapped lines joined back: no space between two lines when either side of the break is not ASCII (Japanese). */
export function joinLines(a: string, b: string): string {
  if (!a) return b;
  const last = a.charCodeAt(a.length - 1);
  const first = b.charCodeAt(0);
  return a + (last > 0x7f || first > 0x7f ? '' : ' ') + b;
}

const cells = (line: string): string[] =>
  line
    .trim()
    .replace(/^\||\|$/g, '')
    .split(/(?<!\\)\|/)
    .map((c) => c.trim().replace(/\\\|/g, '|'));

export function parseMarkdown(md: string): Block[] {
  const lines = md.replace(/\r\n?/g, '\n').split('\n');
  const out: Block[] = [];
  let para: string[] = [];
  const flush = () => {
    if (para.length) out.push({ kind: 'para', text: inline(para.reduce(joinLines, '')) });
    para = [];
  };
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i] as string;
    const fence = /^```/.exec(line);
    if (fence) {
      flush();
      const body: string[] = [];
      for (i += 1; i < lines.length && !/^```/.test(lines[i] as string); i += 1) body.push(lines[i] as string);
      out.push({ kind: 'code', text: body.join('\n') });
      continue;
    }
    const h = /^(#{1,4})\s+(.*)$/.exec(line);
    if (h) {
      flush();
      const text = h[2] as string;
      out.push({
        kind: 'heading',
        level: (h[1] as string).length as 1 | 2 | 3 | 4,
        id: slug(text),
        text: inline(text)
      });
      continue;
    }
    if (/^\|/.test(line) && /^\|?\s*:?-{3,}/.test(lines[i + 1] ?? '')) {
      flush();
      const head = cells(line).map(inline);
      const rows: Inline[][][] = [];
      for (i += 2; i < lines.length && /^\|/.test(lines[i] as string); i += 1)
        rows.push(cells(lines[i] as string).map(inline));
      i -= 1;
      out.push({ kind: 'table', head, rows });
      continue;
    }
    if (/^[-*]\s+/.test(line)) {
      flush();
      const items: string[] = [];
      for (; i < lines.length && /^([-*]\s+|\s{2,}\S)/.test(lines[i] as string); i += 1) {
        const l = lines[i] as string;
        if (/^[-*]\s+/.test(l)) items.push(l.replace(/^[-*]\s+/, ''));
        else items[items.length - 1] = joinLines(items[items.length - 1] ?? '', l.trim());
      }
      i -= 1;
      out.push({ kind: 'list', items: items.map(inline) });
      continue;
    }
    if (line.trim() === '') flush();
    else para.push(line.trim());
  }
  flush();
  return out;
}
