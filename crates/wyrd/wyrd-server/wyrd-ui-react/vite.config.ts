import path from 'node:path';
import { reactRouter } from '@react-router/dev/vite';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';

const root = path.resolve(__dirname);

export default defineConfig({
  plugins: [tailwindcss(), reactRouter()],
  resolve: {
    dedupe: ['react', 'react-dom'],
    alias: {
      '~': path.resolve(root, 'app'),
      '$lib': path.resolve(root, 'app/lib'),
    },
  },
  optimizeDeps: {
    include: ['react', 'react-dom', 'react/jsx-runtime', 'react/jsx-dev-runtime', '@xyflow/react'],
  },
  server: {
    fs: {
      allow: [root, path.resolve(__dirname, '../../../../sdks/wyrd-sdk-ts')],
    },
  },
});
