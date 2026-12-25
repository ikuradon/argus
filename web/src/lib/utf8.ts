/** The UTF-16 position of a UTF-8 byte offset (the server's spans count bytes). */
export function utf8ToUtf16(text: string, byteOffset: number): number {
  const enc = new TextEncoder();
  let bytes = 0;
  let units = 0;
  for (const ch of text) {
    if (bytes >= byteOffset) break;
    bytes += enc.encode(ch).length;
    units += ch.length;
  }
  return units;
}
