// Static safety gate: no HTML injection sinks, no external origins, no console output, no source maps.
// URL literals are found with a small lexer that tells code, comments, strings, template literals
// and regex literals apart, so `'x // https://evil.test'` (a URL inside a string) is seen, while
// a URL only inside a comment is not.
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

/** Hosts that may appear in a URL literal: the page itself and the SVG namespace. */
export const ALLOWED_HOSTS = new Set(['localhost', '127.0.0.1', 'www.w3.org']);
/**
 * Link targets the page navigates to but never fetches (CSP connect-src / img-src keep them out
 * of every request), allowed only in the JS literals of the one file that builds such links.
 */
export const LINK_ONLY = { file: 'src/lib/content.ts', hosts: new Set(['njump.me']) };
/**
 * The public API document (one per language) shown on the API page names the service's own public host in its
 * examples (curl, wss). It is rendered as text (lib/markdown.ts makes no images and fetches
 * nothing), so the host is allowed in those files only.
 */
export const DOC_TEXT = { files: ['src/public-api.md', 'src/public-api.en.md'], hosts: new Set(['search.yabu.me']) };

const REGEX_PRECEDERS = new Set([
  '(',
  ',',
  '=',
  ':',
  '[',
  '!',
  '&',
  '|',
  '?',
  '{',
  '}',
  ';',
  '+',
  '-',
  '*',
  '%',
  '<',
  '>',
  '~',
  '^'
]);
const REGEX_KEYWORDS = new Set([
  'return',
  'typeof',
  'case',
  'in',
  'of',
  'void',
  'delete',
  'throw',
  'new',
  'else',
  'do'
]);

/** Splits JS/TS source into the text of its string and template literals (comments and regexes skipped). */
export function stringLiterals(src) {
  const out = [];
  let i = 0;
  let last = ''; // last significant character (outside whitespace and comments)
  let word = '';
  const n = src.length;

  function template() {
    // after the opening backtick; collects the literal parts, recurses into ${ ... }
    let text = '';
    while (i < n) {
      const c = src[i];
      if (c === '\\') {
        text += src.slice(i, i + 2);
        i += 2;
      } else if (c === '`') {
        i += 1;
        if (text) out.push(text);
        return;
      } else if (c === '$' && src[i + 1] === '{') {
        i += 2;
        if (text) out.push(text);
        text = '';
        code(true);
      } else {
        text += c;
        i += 1;
      }
    }
    if (text) out.push(text);
  }

  function code(inTemplate) {
    let depth = 0;
    while (i < n) {
      const c = src[i];
      const next = src[i + 1];
      if (c === '/' && next === '/') {
        while (i < n && src[i] !== '\n') i += 1;
      } else if (c === '/' && next === '*') {
        const end = src.indexOf('*/', i + 2);
        i = end < 0 ? n : end + 2;
      } else if (c === "'" || c === '"') {
        let text = '';
        i += 1;
        while (i < n && src[i] !== c && src[i] !== '\n') {
          if (src[i] === '\\') {
            text += src.slice(i, i + 2);
            i += 2;
          } else {
            text += src[i];
            i += 1;
          }
        }
        i += 1;
        out.push(text);
        last = c;
        word = '';
      } else if (c === '`') {
        i += 1;
        template();
        last = '`';
        word = '';
      } else if (c === '/' && (last === '' || REGEX_PRECEDERS.has(last) || REGEX_KEYWORDS.has(word))) {
        // a regex literal: skip to the closing slash, honouring classes and escapes
        i += 1;
        let inClass = false;
        while (i < n && src[i] !== '\n') {
          if (src[i] === '\\') i += 2;
          else if (src[i] === '/' && !inClass) break;
          else {
            if (src[i] === '[') inClass = true;
            if (src[i] === ']') inClass = false;
            i += 1;
          }
        }
        i += 1;
        while (i < n && /[a-z]/i.test(src[i])) i += 1;
        last = '/';
        word = '';
      } else {
        if (inTemplate && c === '{') depth += 1;
        if (inTemplate && c === '}') {
          if (depth === 0) {
            i += 1;
            return;
          }
          depth -= 1;
        }
        if (/\s/.test(c)) {
          i += 1;
          continue;
        }
        word = /[A-Za-z_$]/.test(c) ? (/[A-Za-z0-9_$]/.test(last) ? word + c : c) : '';
        last = c;
        i += 1;
      }
    }
  }
  code(false);
  return out;
}

const URL_RE = /\b(?:https?|wss?):\/\/([^\s/?#'"`<>)\]}\\,;]*)/gi;

/** URL hosts found in a piece of text that are not allowed. */
export function externalHosts(text, also = new Set()) {
  const bad = [];
  for (const m of text.matchAll(URL_RE)) {
    const host = (m[1] ?? '')
      .replace(/:\d+$/, '')
      .replace(/^\[|\]$/g, '')
      .toLowerCase();
    if (!ALLOWED_HOSTS.has(host) && !also.has(host)) bad.push(`${m[0]}`);
  }
  return bad;
}

/**
 * External URLs in CSS text: absolute ones anywhere (quoted or not), and protocol-relative `//host`
 * after `url(` or `@import`. Block comments are removed first; the JS lexer is not used for CSS
 * because an unquoted `url(https://x)` looks like a `//` comment to it.
 */
export function cssExternalUrls(css) {
  const text = css.replace(/\/\*[\s\S]*?\*\//g, '');
  const bad = externalHosts(text);
  for (const m of text.matchAll(/(?:url\(\s*|@import\s+(?:url\(\s*)?)(['"]?)\s*\/\/([^\s'")/]*)/gi)) {
    const host = (m[2] ?? '').replace(/:\d+$/, '').toLowerCase();
    if (!ALLOWED_HOSTS.has(host)) bad.push(`//${m[2]}`);
  }
  return bad;
}

const URL_ATTRS = new Set([
  'src',
  'href',
  'srcset',
  'poster',
  'action',
  'data',
  'formaction',
  'cite',
  'longdesc',
  'manifest',
  'ping'
]);

/**
 * External URLs in the resource attributes of HTML (comments removed): absolute ones and
 * protocol-relative `//host`. Relative paths, fragments and text content are not URLs here.
 */
export function htmlExternalUrls(html) {
  const bad = [];
  const text = html.replace(/<!--[\s\S]*?-->/g, '');
  for (const tag of text.matchAll(/<[A-Za-z][^>]*>/g)) {
    for (const a of tag[0].matchAll(/([A-Za-z_:][-A-Za-z0-9_:.]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))/g)) {
      if (!URL_ATTRS.has((a[1] ?? '').toLowerCase())) continue;
      const value = a[2] ?? a[3] ?? a[4] ?? '';
      const candidates =
        (a[1] ?? '').toLowerCase() === 'srcset'
          ? value.split(',').map((p) => p.trim().split(/\s+/)[0] ?? '')
          : [value.trim()];
      for (const url of candidates) {
        const rel = /^\/\/([^/?#\s]*)/.exec(url);
        if (rel) {
          const host = (rel[1] ?? '')
            .replace(/:\d+$/, '')
            .replace(/^\[|\]$/g, '')
            .toLowerCase();
          if (!ALLOWED_HOSTS.has(host)) bad.push(`//${rel[1]}`);
        } else bad.push(...externalHosts(url));
      }
    }
  }
  return bad;
}

const FORBIDDEN = [
  [/\{@html\b/, '{@html} renders unescaped HTML'],
  [/\binnerHTML\b|\bouterHTML\b|insertAdjacentHTML|document\.write\b/, 'HTML injection sink'],
  [/\beval\s*\(|new Function\s*\(/, 'dynamic code'],
  [/dangerouslySetInnerHTML/, 'HTML injection sink'],
  [/\bconsole\.(log|info|debug|warn|error|trace)\b/, 'console output (queries and posts must not be logged)'],
  [/\b(localStorage|sessionStorage|indexedDB)\b/, 'storage outside src/lib/storage.ts']
];

/** Problems of one source file. `rel` is its path (used for the storage exemption and the kind). */
export function scanSource(rel, text) {
  const problems = [];
  for (const [re, why] of FORBIDDEN) {
    if (re.test(text) && !(rel === 'src/lib/storage.ts' && /storage/.test(why))) problems.push(`${rel}: ${why}`);
  }
  let literals = [];
  if (rel.endsWith('.css')) {
    for (const url of cssExternalUrls(text)) problems.push(`${rel}: external origin in CSS ${url}`);
  } else if (rel.endsWith('.svelte')) {
    for (const m of text.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/g)) {
      for (const url of cssExternalUrls(m[1] ?? '')) problems.push(`${rel}: external origin in <style> ${url}`);
    }
    const scripts = [...text.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map((m) => m[1] ?? '');
    for (const script of scripts) literals.push(...stringLiterals(script));
    // markup: attribute values and text (HTML comments, scripts and styles removed)
    const markup = text
      .replace(/<script\b[\s\S]*?<\/script>/g, '')
      .replace(/<style\b[\s\S]*?<\/style>/g, '')
      .replace(/<!--[\s\S]*?-->/g, '');
    literals.push(markup);
    // absolute URLs are already found in the markup text above; this adds the protocol-relative ones
    for (const url of htmlExternalUrls(markup).filter((u) => u.startsWith('//')))
      problems.push(`${rel}: external origin in markup attribute ${url}`);
  } else if (rel.endsWith('.html')) {
    for (const url of htmlExternalUrls(text)) problems.push(`${rel}: external origin in HTML ${url}`);
  } else {
    literals = stringLiterals(text);
  }
  const also = rel === LINK_ONLY.file ? LINK_ONLY.hosts : DOC_TEXT.files.includes(rel) ? DOC_TEXT.hosts : undefined;
  for (const literal of literals) {
    for (const url of externalHosts(literal, also)) problems.push(`${rel}: external origin literal ${url}`);
  }
  return problems;
}

const walk = (d) =>
  readdirSync(d).flatMap((n) => {
    const p = join(d, n);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });

function main() {
  const root = fileURLToPath(new URL('../', import.meta.url));
  const problems = [];
  for (const file of walk(join(root, 'src'))) {
    problems.push(...scanSource(relative(root, file).replaceAll('\\', '/'), readFileSync(file, 'utf8')));
  }
  const dist = join(root, 'dist');
  if (existsSync(dist)) {
    for (const file of walk(dist)) {
      const rel = relative(root, file);
      if (file.endsWith('.map')) problems.push(`${rel}: source map`);
      if (/\.(js|css|html)$/.test(file)) {
        const text = readFileSync(file, 'utf8');
        if (file.endsWith('.css'))
          for (const url of cssExternalUrls(text)) problems.push(`${rel}: external origin in CSS ${url}`);
        if (file.endsWith('.html')) {
          for (const url of [...externalHosts(text.replace(/<!--[\s\S]*?-->/g, '')), ...htmlExternalUrls(text)])
            problems.push(`${rel}: external origin ${url}`);
        }
        if (file.endsWith('.html')) {
          if (/<script(?![^>]*\bsrc=)[^>]*>/i.test(text)) problems.push(`${rel}: inline script`);
          if (/<style[\s>]/i.test(text)) problems.push(`${rel}: inline style`);
          if (/\bstyle="/i.test(text)) problems.push(`${rel}: inline style attribute`);
        }
        if (/\bsourceMappingURL=/.test(text)) problems.push(`${rel}: sourceMappingURL`);
        if (file.endsWith('.js') && /\beval\s*\(|new Function\s*\(/.test(text))
          problems.push(`${rel}: dynamic code in bundle`);
      }
    }
  }
  if (problems.length) {
    process.stderr.write(`safety check failed:\n${problems.map((p) => ` - ${p}`).join('\n')}\n`);
    process.exit(1);
  }
  process.stdout.write('safety check passed\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) main();
