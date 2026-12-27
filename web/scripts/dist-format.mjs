// manifest.tsv, one line per public file, 8 tab-separated fields:
//   path  mime  sha256  bytes   br_sha256 br_bytes   gz_sha256 gz_bytes
// Each of the three representations (identity, .br, .gz) has its own digest and length, and the
// two compressed ones must decode back to the identity bytes. crates/argus-serve/build.rs checks
// the digests and lengths again at compile time (it cannot decode, so decoding is proved here).
import { brotliDecompressSync, gunzipSync } from 'node:zlib';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

export const REQUIRED = ['index.html', 'stats.html', 'favicon.svg', 'THIRD_PARTY.txt'];
export const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');

/** Returns a list of problems (empty = the dist is consistent). */
export function verifyDist(dist) {
  const problems = [];
  let manifest;
  try {
    manifest = readFileSync(join(dist, 'manifest.tsv'), 'utf8');
  } catch (error) {
    return [`manifest.tsv: ${error.message}`];
  }
  const seen = new Set();
  for (const line of manifest.split('\n').filter(Boolean)) {
    const f = line.split('\t');
    if (f.length !== 8) {
      problems.push(`bad manifest line: ${line.slice(0, 60)}`);
      continue;
    }
    const [path, , digest, size, brDigest, brSize, gzDigest, gzSize] = f;
    seen.add(path);
    const read = (suffix) => {
      try {
        return readFileSync(join(dist, path + suffix));
      } catch {
        problems.push(`${path}${suffix}: missing`);
        return null;
      }
    };
    const id = read('');
    const br = read('.br');
    const gz = read('.gz');
    if (id && (sha256(id) !== digest || String(id.length) !== size))
      problems.push(`${path}: identity digest/length mismatch`);
    if (br && (sha256(br) !== brDigest || String(br.length) !== brSize))
      problems.push(`${path}.br: digest/length mismatch`);
    if (gz && (sha256(gz) !== gzDigest || String(gz.length) !== gzSize))
      problems.push(`${path}.gz: digest/length mismatch`);
    try {
      if (id && br && !brotliDecompressSync(br).equals(id))
        problems.push(`${path}.br: does not decode to the original`);
    } catch {
      problems.push(`${path}.br: not valid brotli`);
    }
    try {
      if (id && gz && !gunzipSync(gz).equals(id)) problems.push(`${path}.gz: does not decode to the original`);
    } catch {
      problems.push(`${path}.gz: not valid gzip`);
    }
  }
  for (const required of REQUIRED)
    if (!seen.has(required)) problems.push(`${required}: required file missing from the manifest`);
  return problems;
}
