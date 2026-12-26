import path from 'node:path';
import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig, type ProxyOptions } from 'vite';
import { THEME_INIT_SCRIPT } from './spa/lib/theme';

const root = path.resolve(__dirname);
const devBackend = process.env.WYRD_DEV_BACKEND ?? 'http://127.0.0.1:8080';
const devPublicOrigin = (process.env.WYRD_PUBLIC_URL ?? 'http://localhost:8080').replace(/\/$/, '');

function backendProxy(): ProxyOptions {
  return {
    target: devBackend,
    changeOrigin: false,
    configure(proxy) {
      proxy.on('proxyReq', (proxyReq) => {
        if (proxyReq.getHeader('origin')) {
          proxyReq.setHeader('origin', devPublicOrigin);
        }
        const referer = proxyReq.getHeader('referer');
        if (typeof referer === 'string') {
          proxyReq.setHeader('referer', referer.replace(/^https?:\/\/[^/]+/, devPublicOrigin));
        }
      });
    },
  };
}

export default defineConfig({
  root: path.resolve(root, 'spa'),
  base: '/',
  publicDir: false,
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
    // Getting started bundles the runnable examples from the repository root.
    fs: { allow: [root, path.resolve(root, '../../../../examples')] },
    proxy: {
      '/auth': backendProxy(),
      '/v1': backendProxy(),
      '/platform/api': backendProxy(),
      '/readyz': backendProxy(),
      '/healthz': backendProxy(),
    },
  },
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
