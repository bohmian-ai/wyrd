import path from 'node:path';
import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

const root = path.resolve(__dirname);

export default defineConfig({
  root: path.resolve(root, 'spa'),
  base: '/',
  publicDir: false,
  plugins: [tailwindcss(), react()],
  resolve: {
    dedupe: ['react', 'react-dom'],
    alias: {
      '@spa': path.resolve(root, 'spa'),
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
