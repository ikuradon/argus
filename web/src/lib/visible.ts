// Untrusted text made visible, without the page's texts: the statistics page (src/stats/) uses it too.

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

export const inRanges = (cp: number, ranges: [number, number][]): boolean =>
  ranges.some(([lo, hi]) => cp >= lo && cp <= hi);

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
