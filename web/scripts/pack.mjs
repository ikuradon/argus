// After `vite build`: pre-compress every public file (brotli + gzip, Node zlib only), then write
// manifest.tsv (see dist-format.mjs: three representations, each with its own sha256 and length). crates/argus-serve/build.rs validates this layout.
import { brotliCompressSync, brotliDecompressSync, constants, gunzipSync, gzipSync } from 'node:zlib';
import { sha256, verifyDist } from './dist-format.mjs';
import { readFileSync, readdirSync, statSync, writeFileSync, rmSync } from 'node:fs';
import { join, relative } from 'node:path';

const dist = new URL('../dist/', import.meta.url).pathname;
const MIME = {
  html: 'text/html; charset=utf-8',
  js: 'text/javascript; charset=utf-8',
  css: 'text/css; charset=utf-8',
  svg: 'image/svg+xml',
  txt: 'text/plain; charset=utf-8',
  png: 'image/png',
  jpg: 'image/jpeg'
};

function walk(dir) {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
}

const files = walk(dist)
  .map((p) => relative(dist, p).replaceAll('\\', '/'))
  .filter((p) => !/\.(br|gz)$/.test(p) && p !== 'manifest.tsv' && p !== '.gitkeep');
const rows = [];
for (const path of files.sort()) {
  const ext = path.split('.').pop();
  if (ext === 'map') throw new Error(`source map in output: ${path}`);
  if (!MIME[ext]) throw new Error(`unexpected file type in dist: ${path}`);
  if (
    !/^(index\.html|stats\.html|favicon\.svg|apple-touch-icon\.png|og\.jpg|THIRD_PARTY\.txt|assets\/[A-Za-z0-9._-]+\.(js|css))$/.test(
      path
    )
  )
    throw new Error(`unexpected path in dist: ${path}`);
  const bytes = readFileSync(join(dist, path));
  const br = brotliCompressSync(bytes, {
    params: { [constants.BROTLI_PARAM_QUALITY]: 11, [constants.BROTLI_PARAM_SIZE_HINT]: bytes.length }
  });
  const gz = gzipSync(bytes, { level: 9, mtime: 0 });
  // the compressed forms must decode back to exactly the original
  if (!brotliDecompressSync(br).equals(bytes)) throw new Error(`${path}: brotli round-trip mismatch`);
  if (!gunzipSync(gz).equals(bytes)) throw new Error(`${path}: gzip round-trip mismatch`);
  writeFileSync(`${join(dist, path)}.br`, br);
  writeFileSync(`${join(dist, path)}.gz`, gz);
  rows.push(
    [path, MIME[ext], sha256(bytes), bytes.length, sha256(br), br.length, sha256(gz), gz.length].map(String).join('\t')
  );
}
writeFileSync(join(dist, 'manifest.tsv'), rows.join('\n') + '\n');
rmSync(join(dist, '.vite'), { recursive: true, force: true });
writeFileSync(join(dist, '.gitkeep'), '');
const problems = verifyDist(dist);
if (problems.length) throw new Error(`dist verification failed:\n${problems.join('\n')}`);
console.log(`packed ${rows.length} files`);
