import { fileURLToPath } from 'node:url';
import { configDefaults, defineConfig } from 'vitest/config';

// The host tests cover loaders, actions and pure host modules, so they run in
// Node without the React Router plugin; the aliases mirror tsconfig.json.
// The package's renderer and built MCP App tests choose jsdom per file.
export default defineConfig({
  resolve: {
    alias: {
      '@spa': fileURLToPath(new URL('./spa', import.meta.url)),
      '~': fileURLToPath(new URL('./app', import.meta.url)),
      '$lib': fileURLToPath(new URL('./app/lib', import.meta.url)),
    },
  },
  test: {
    environment: 'node',
    include: ['app/**/*.test.{ts,tsx}', 'spa/**/*.test.{ts,tsx}', 'packages/ui/src/**/*.test.{ts,tsx}'],
    // Real-server tests run only when asked (the identity journey lane sets WYRD_UI_INTEGRATION and names its files).
    exclude: process.env.WYRD_UI_INTEGRATION ? configDefaults.exclude : [...configDefaults.exclude, '**/*.integration.test.ts'],
    // The package's built components import their stylesheets, which only Vite can load.
    server: { deps: { inline: ['wyrd-ai-ui'] } },
  },
});
