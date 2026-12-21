import { fileURLToPath } from 'node:url';
import { configDefaults, defineConfig } from 'vitest/config';

export default defineConfig({
  resolve: {
    alias: {
      '@spa': fileURLToPath(new URL('./spa', import.meta.url)),
    },
  },
  test: {
    environment: 'node',
    include: ['spa/**/*.test.{ts,tsx}', 'tests/**/*.test.{ts,tsx}'],
    // Real-server Chromium journeys run only when selected with WYRD_UI_INTEGRATION=1.
    exclude: process.env.WYRD_UI_INTEGRATION
      ? configDefaults.exclude
      : [...configDefaults.exclude, '**/*.integration.test.ts'],
  },
});
