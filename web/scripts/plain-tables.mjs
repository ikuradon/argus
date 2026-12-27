// The API guide (docs/public-api*.md) is laid out for reading as text; the page needs none of the spaces
// and dashes that align its tables. They are left out of the bundle, the document itself keeps them.

/** The same document with tables that are not aligned. Code blocks stay as they are. */
export function squeezeTables(md) {
  let code = false;
  return md
    .split('\n')
    .map((line) => {
      if (line.startsWith('```')) code = !code;
      return code || !line.startsWith('|')
        ? line
        : line.replace(/^\|[ |:-]+$/, (rule) => rule.replace(/ /g, '').replace(/-{3,}/g, '---')).replace(/ +\|/g, '|');
    })
    .join('\n');
}

export function plainTables() {
  return {
    name: 'argus-plain-tables',
    enforce: 'post',
    transform(code, id) {
      if (!/\/public-api[^/]*\.md\?raw$/.test(id)) return null;
      const text = JSON.parse(code.slice(code.indexOf('"'), code.lastIndexOf('"') + 1));
      return { code: `export default ${JSON.stringify(squeezeTables(text))}`, map: null };
    }
  };
}
