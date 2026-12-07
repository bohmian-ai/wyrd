import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

// The unit tests cover loaders, actions and pure host modules, so they run in
// Node without the React Router plugin; the aliases mirror tsconfig.json.
export default defineConfig({
  resolve: {
    alias: {
      '~': fileURLToPath(new URL('./app', import.meta.url)),
      '$lib': fileURLToPath(new URL('./app/lib', import.meta.url)),
    },
  },
  test: {
    environment: 'node',
    include: ['app/**/*.test.ts'],
    // The package's built components import their stylesheets, which only Vite can load.
    server: { deps: { inline: ['wyrd-ai-ui'] } },
  },
});
