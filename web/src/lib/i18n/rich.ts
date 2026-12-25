// Texts with a little markup, for sentences that hold operators and keys: `code` and [[Key]].
// `{name}` takes a value: it is put in after the text is split, so a value is never read as markup.

export interface Piece {
  kind: 'text' | 'code' | 'kbd';
  text: string;
}

export function rich(text: string, values: Record<string, string> = {}): Piece[] {
  const fill = (s: string) => s.replace(/\{(\w+)\}/g, (all, name: string) => values[name] ?? all);
  return text
    .split(/(`[^`]+`|\[\[[^\]]+\]\])/)
    .filter((s) => s !== '')
    .map((s) => {
      if (s.length > 2 && s.startsWith('`') && s.endsWith('`')) return { kind: 'code', text: fill(s.slice(1, -1)) };
      if (s.startsWith('[[') && s.endsWith(']]')) return { kind: 'kbd', text: fill(s.slice(2, -2)) };
      return { kind: 'text', text: fill(s) };
    });
}
