// Reproducibility: build twice, from two different working directories, and compare every byte
// (identity, .br and .gz) through the sha256 of all files under dist.
import { cpSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { join, relative } from 'node:path';

const web = new URL('../', import.meta.url).pathname;
const walk = (d) =>
  readdirSync(d).flatMap((n) => {
    const p = join(d, n);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
function build(label) {
  const dir = mkdtempSync(`/var/tmp/argus-web-repro-${label}-`);
  const copy = join(dir, 'w');
  cpSync(web, copy, {
    recursive: true,
    filter: (s) => !/\/(dist|node_modules|test-results|playwright-report)(\/|$)/.test(s)
  });
  symlinkSync(join(web, 'node_modules'), join(copy, 'node_modules'));
  execFileSync('npm', ['run', 'build'], { cwd: copy, stdio: 'pipe' });
  const out = join(copy, 'dist');
  const hashes = walk(out)
    .sort()
    .map((f) => `${relative(out, f)} ${createHash('sha256').update(readFileSync(f)).digest('hex')}`);
  rmSync(dir, { recursive: true, force: true });
  return hashes.join('\n');
}
const a = build('a');
const b = build('b');
if (a !== b) {
  process.stderr.write(`NOT reproducible\n--- a\n${a}\n--- b\n${b}\n`);
  process.exit(1);
}
process.stdout.write(
  `reproducible: ${a.split('\n').length} files identical across two builds in different directories\n`
);
