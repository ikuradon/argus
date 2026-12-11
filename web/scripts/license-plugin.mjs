// Rollup/Vite plugin: emits THIRD_PARTY.txt listing every node_modules package whose code
// ended up in the bundle, with its license text. Output is deterministic (sorted).
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

function packageOf(id) {
  const marker = '/node_modules/';
  const at = id.lastIndexOf(marker);
  if (at < 0) return null;
  const rest = id.slice(at + marker.length).split('/');
  const name = rest[0].startsWith('@') ? `${rest[0]}/${rest[1]}` : rest[0];
  return { name, dir: id.slice(0, at + marker.length) + name };
}

export function licensePlugin() {
  return {
    name: 'argus-licenses',
    generateBundle(_options, bundle) {
      const found = new Map();
      for (const chunk of Object.values(bundle)) {
        if (chunk.type !== 'chunk') continue;
        for (const id of Object.keys(chunk.modules)) {
          const pkg = packageOf(id.replaceAll('\\', '/').split('?')[0]);
          if (pkg) found.set(pkg.name, pkg.dir);
        }
      }
      const sections = [];
      for (const [name, dir] of [...found].sort(([a], [b]) => a.localeCompare(b))) {
        const meta = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
        const file = readdirSync(dir).find((f) => /^(licen[sc]e|copying)(\.|$)/i.test(f));
        const text =
          file && existsSync(join(dir, file))
            ? readFileSync(join(dir, file), 'utf8').trim()
            : '(no license file shipped; see package.json)';
        sections.push(`${name}@${meta.version} (${meta.license ?? 'UNKNOWN'})\n\n${text}`);
      }
      this.emitFile({
        type: 'asset',
        fileName: 'THIRD_PARTY.txt',
        source: `Argus WebUI — third-party code included in this build\n\n${sections.join('\n\n----------------------------------------\n\n')}\n`
      });
    }
  };
}
