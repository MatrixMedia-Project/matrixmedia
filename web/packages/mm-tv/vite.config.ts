import { defineConfig } from 'vite';

export default defineConfig({
  base: '/_mm/tv/',
  // Cast devices keep the browser they were sold with for years.
  build: { outDir: 'dist', target: 'chrome90', sourcemap: true },
});
