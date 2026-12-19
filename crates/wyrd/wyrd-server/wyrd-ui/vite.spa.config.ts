import path from 'node:path';
import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';
import { THEME_INIT_SCRIPT } from './app/lib/theme';

const root = path.resolve(__dirname);

export default defineConfig({
  root: path.resolve(root, 'spa'),
  base: '/',
  publicDir: false,
  plugins: [
    tailwindcss(),
    react(),
    {
      name: 'wyrd-theme-init',
      transformIndexHtml(html) {
        return html.replace('<!-- WYRD_THEME_INIT -->', `<script>${THEME_INIT_SCRIPT}</script>`);
      },
    },
  ],
  resolve: {
    dedupe: ['react', 'react-dom'],
    alias: {
      '@spa': path.resolve(root, 'spa'),
      'wyrd-ai-ui/tenant': path.resolve(root, 'packages/ui/src/lib/tenant.ts'),
      '~': path.resolve(root, 'app'),
      '$lib': path.resolve(root, 'app/lib'),
    },
  },
  build: {
    outDir: path.resolve(root, 'dist-spa'),
    emptyOutDir: true,
    manifest: true,
    sourcemap: false,
    rollupOptions: {
      input: path.resolve(root, 'spa/index.html'),
      output: {
        hashCharacters: 'hex',
        entryFileNames: 'assets/[name]-[hash].js',
        chunkFileNames: 'assets/[name]-[hash].js',
        assetFileNames: 'assets/[name]-[hash][extname]',
      },
    },
  },
});
