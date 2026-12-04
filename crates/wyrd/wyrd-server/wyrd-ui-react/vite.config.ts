import path from 'node:path';
import { reactRouter } from '@react-router/dev/vite';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';

const root = path.resolve(__dirname);
const svelteUi = path.resolve(__dirname, '../wyrd-ui');

export default defineConfig({
  plugins: [tailwindcss(), reactRouter()],
  resolve: {
    alias: {
      '~': path.resolve(root, 'app'),
      'wyrd-ai-ui/loaders': path.resolve(svelteUi, 'packages/ui/dist/loaders.js'),
      'wyrd-ai-ui/node': path.resolve(svelteUi, 'packages/ui/dist/node.js'),
      'wyrd-ai-ui/plot': path.resolve(svelteUi, 'packages/ui/dist/plot.js'),
      'wyrd-ai-ui/format': path.resolve(svelteUi, 'packages/ui/dist/format.js'),
      'wyrd-ai-ui/contract': path.resolve(svelteUi, 'packages/ui/dist/contract.js'),
      'wyrd-ai-ui/schemas': path.resolve(svelteUi, 'packages/ui/dist/schemas.js'),
      '$lib': path.resolve(svelteUi, 'src/lib'),
      '$env/dynamic/private': path.resolve(root, 'app/server/shims/env-private.ts'),
      '$app/environment': path.resolve(root, 'app/server/shims/app-environment.ts'),
      '$app/server': path.resolve(root, 'app/server/shims/app-server.ts'),
      '@sveltejs/kit': path.resolve(root, 'app/server/shims/sveltekit.ts'),
    },
  },
  server: {
    fs: {
      allow: [root, svelteUi, path.resolve(__dirname, '../../../../sdks/wyrd-sdk-ts')],
    },
  },
});
