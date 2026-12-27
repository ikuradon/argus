// The page `/stats` (stats.html, src/stats/), built after the search page and apart from it: in one
// build, code that both use would move into a common file, and the search page would load it from there.
import { defineConfig } from 'vite';

export default defineConfig({
  // the public files are in dist already
  publicDir: false,
  build: {
    target: 'es2022',
    sourcemap: false,
    emptyOutDir: false,
    modulePreload: { polyfill: false },
    assetsInlineLimit: 0,
    rollupOptions: {
      input: 'stats.html',
      output: {
        entryFileNames: 'assets/stats.[hash].js',
        assetFileNames: 'assets/stats.[hash][extname]'
      }
    }
  }
});
