// ESLint owns what oxlint cannot see: Svelte templates, and the repo's own bans (design doc §5.4, §8.5).
// oxlint covers .ts/.mjs and the <script> of .svelte; ESLint covers .svelte templates and the
// restricted-syntax rules below. Formatting is not ESLint's job (oxfmt / prettier).
import svelte from 'eslint-plugin-svelte';
import svelteParser from 'svelte-eslint-parser';
import tseslint from 'typescript-eslint';

const unsafeHtml = [
  {
    selector: 'AssignmentExpression[left.property.name=/^(innerHTML|outerHTML)$/]',
    message: 'HTML injection sink: render untrusted text as a text node (design §5.4).'
  },
  {
    selector: "CallExpression[callee.property.name='insertAdjacentHTML']",
    message: 'HTML injection sink (design §5.4).'
  },
  {
    selector: "CallExpression[callee.object.name='document'][callee.property.name='write']",
    message: 'document.write is forbidden.'
  }
];

const noSleep = [
  {
    selector: "CallExpression[callee.property.name='waitForTimeout']",
    message: 'No fixed sleeps in tests: wait for a state, or advance page.clock (design §8.5).'
  },
  {
    selector: "CallExpression[callee.name='setTimeout']",
    message: 'No timers in tests: use page.clock / expect.poll (design §8.5).'
  }
];

export default [
  { ignores: ['dist/**', 'node_modules/**', 'test-results/**'] },
  { files: ['**/*.ts'], languageOptions: { parser: tseslint.parser } },
  ...svelte.configs['flat/recommended'],
  {
    files: ['**/*.svelte'],
    languageOptions: {
      parser: svelteParser,
      parserOptions: { parser: tseslint.parser, extraFileExtensions: ['.svelte'] }
    },
    rules: {
      'svelte/no-at-html-tags': 'error',
      'svelte/no-target-blank': 'error',
      'svelte/no-inline-styles': 'off',
      'svelte/require-each-key': 'error',
      'svelte/no-unused-svelte-ignore': 'error',
      'svelte/button-has-type': 'error',
      'no-restricted-syntax': ['error', ...unsafeHtml]
    }
  },
  { files: ['**/*.svelte.ts'], languageOptions: { parser: tseslint.parser } },
  {
    files: ['src/**/*.ts', 'src/**/*.svelte'],
    rules: { 'no-restricted-syntax': ['error', ...unsafeHtml] }
  },
  {
    files: ['e2e/**/*.spec.ts', 'e2e/fixtures.ts', 'test/**/*.ts'],
    rules: { 'no-restricted-syntax': ['error', ...unsafeHtml, ...noSleep] }
  }
];
