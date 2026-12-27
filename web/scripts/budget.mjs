// Size budgets (docs/history/s5-design.md §2.2, §10.7). Measured on gzip of the shipped files.
import { gzipSync } from 'node:zlib';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';

const dist = new URL('../dist/', import.meta.url).pathname;
const walk = (d) =>
  readdirSync(d).flatMap((n) => {
    const p = join(d, n);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
const all = walk(dist).filter((f) => !/\.(br|gz)$/.test(f) && !f.endsWith('manifest.tsv') && !f.endsWith('.gitkeep'));
// The touch icon and the link-preview image are never loaded by the page itself: own budget.
const IMAGE = /\.(png|jpg)$/;
// The statistics page is built apart (vite.stats.config.ts) and never loaded by the search page: own budget too.
const STATS = /\/(stats\.html|assets\/stats\.[^/]+)$/;
const stats = all.filter((f) => STATS.test(f));
const files = all.filter((f) => !IMAGE.test(f) && !STATS.test(f));
const gz = (f) => gzipSync(readFileSync(f), { level: 9 }).length;
const html = readFileSync(join(dist, 'index.html'), 'utf8');
const startup = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => join(dist, m[1]));
// a visit loads one display language on top of the startup files (src/lib/i18n/dict/): the largest counts
const languages = readdirSync(new URL('../src/lib/i18n/dict/', import.meta.url)).map((f) => f.replace(/\.ts$/, ''));
const dictionaries = languages.map((l) => {
  const file = files.find((f) => f.includes(`/assets/chunk-${l}.`));
  if (!file) throw new Error(`no chunk of its own for the dictionary ${l}`);
  return gz(file);
});
const sum = (list) => list.reduce((n, f) => n + gz(f), 0);
const embedded = walk(dist)
  .filter((f) => !f.endsWith('manifest.tsv') && !f.endsWith('.gitkeep'))
  .reduce((n, f) => n + statSync(f).size, 0);
const report = {
  entry_js_gzip: sum(files.filter((f) => /assets\/app\..*\.js$/.test(f))),
  dictionary_gzip: Math.max(...dictionaries),
  startup_gzip: sum(startup) + Math.max(...dictionaries),
  all_js_gzip: sum(files.filter((f) => f.endsWith('.js'))),
  css_gzip: sum(files.filter((f) => f.endsWith('.css'))),
  all_assets_gzip: sum(files),
  stats_js_gzip: sum(stats.filter((f) => f.endsWith('.js'))),
  stats_css_gzip: sum(stats.filter((f) => f.endsWith('.css'))),
  images_bytes: all.filter((f) => IMAGE.test(f)).reduce((n, f) => n + statSync(f).size, 0),
  embedded_bytes_identity_br_gz: embedded
};
const BUDGET = {
  entry_js_gzip: 90 * 1024,
  dictionary_gzip: 13 * 1024,
  startup_gzip: 105 * 1024,
  // every language together (texts and API document); a visit loads one
  all_js_gzip: 168 * 1024,
  css_gzip: 15 * 1024,
  all_assets_gzip: 180 * 1024,
  stats_js_gzip: 12 * 1024,
  stats_css_gzip: 4 * 1024,
  images_bytes: 96 * 1024,
  embedded_bytes_identity_br_gz: 1.5 * 1024 * 1024
};
// a page without its files would pass every limit
if (stats.length !== 3) throw new Error(`the statistics page is 3 files, found ${stats.length}`);
let failed = false;
for (const [k, v] of Object.entries(report)) {
  const over = v > BUDGET[k];
  failed ||= over;
  process.stdout.write(`${over ? 'OVER ' : 'ok   '}${k.padEnd(32)} ${String(v).padStart(8)} / ${BUDGET[k]}\n`);
}
if (failed) process.exit(1);
