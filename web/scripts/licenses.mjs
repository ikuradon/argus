// License gate over package-lock.json (same spirit as deny.toml) and a list for the report.
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

export const ALLOW = new Set([
  'MIT',
  'Apache-2.0',
  'ISC',
  'BSD-2-Clause',
  'BSD-3-Clause',
  '0BSD',
  'BlueOak-1.0.0',
  'MPL-2.0',
  'CC0-1.0',
  'Unlicense',
  'Zlib',
  'CC-BY-4.0',
  'Python-2.0'
]);

/**
 * Evaluates an SPDX expression against the allow list: `A OR B` needs one allowed side,
 * `A AND B` needs both, `A WITH exception` follows A, parentheses group (AND binds tighter).
 */
export function licenseOk(expression, allow = ALLOW) {
  if (typeof expression !== 'string') return false;
  const tokens = expression.match(/\(|\)|[A-Za-z0-9.+-]+/g) ?? [];
  let at = 0;
  const peek = () => tokens[at];
  const atom = () => {
    const t = tokens[at++];
    if (t === undefined) throw new Error('unexpected end');
    if (t === '(') {
      const v = or();
      if (tokens[at++] !== ')') throw new Error('missing )');
      return v;
    }
    if (t === ')' || t === 'AND' || t === 'OR' || t === 'WITH') throw new Error(`unexpected ${t}`);
    if (peek() === 'WITH') {
      at += 2;
    }
    return allow.has(t.replace(/\+$/, ''));
  };
  const and = () => {
    let v = atom();
    while (peek() === 'AND') {
      at += 1;
      const r = atom();
      v = v && r;
    }
    return v;
  };
  const or = () => {
    let v = and();
    while (peek() === 'OR') {
      at += 1;
      const r = and();
      v = v || r;
    }
    return v;
  };
  try {
    const v = or();
    return at === tokens.length && v;
  } catch {
    return false;
  }
}

function main() {
  const lock = JSON.parse(readFileSync(new URL('../package-lock.json', import.meta.url), 'utf8'));
  const rows = [];
  const bad = [];
  for (const [path, meta] of Object.entries(lock.packages)) {
    if (!path) continue;
    const name = path.replace(/^.*node_modules\//, '');
    const license = typeof meta.license === 'string' ? meta.license : 'UNKNOWN';
    rows.push({ name, version: meta.version, license, dev: !!meta.dev, optional: !!meta.optional });
    if (!licenseOk(license)) bad.push(`${name}@${meta.version}: ${license}`);
  }
  if (process.argv.includes('--list')) {
    const count = rows.reduce((m, r) => ((m[r.license] = (m[r.license] ?? 0) + 1), m), {});
    process.stdout.write(
      `${rows.length} packages (${rows.filter((r) => !r.dev).length} non-dev)\n${JSON.stringify(count, null, 1)}\n`
    );
  }
  if (bad.length) {
    process.stderr.write(`license check failed:\n${bad.map((b) => ' - ' + b).join('\n')}\n`);
    process.exit(1);
  }
  process.stdout.write(`license check passed (${rows.length} packages)\n`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) main();
