import { reactRouter } from '@react-router/dev/vite';
import tailwindcss from '@tailwindcss/vite';
import mdx from 'fumadocs-mdx/vite';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';
import { ciCases } from '../.github/scripts/case_reporters/ci-vitest-cases.mjs';
import { BASE } from './site.js';
import * as MdxConfig from './source.config';

// The released Wyrd version, read from `[workspace.package]` in the root
// Cargo.toml that every crate and SDK version follows, so the header never
// needs a manual edit. A missing version fails the build.
function wyrdVersion(): string {
  const cargo = readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8');
  const version = cargo.match(/^\[workspace\.package\][^[]*?^version\s*=\s*"([^"]+)"/m)?.[1];
  if (!version) throw new Error('docs: no version under [workspace.package] in Cargo.toml');
  return version;
}

export default defineConfig({
  // GitHub Pages serves the build under BASE; react-router.config.ts sets the
  // matching router basename.
  base: `${BASE}/`,
  // The React Router plugin owns routing and prerendering; unit tests render
  // modules directly and do not need it.
  plugins: [mdx(MdxConfig), tailwindcss(), !process.env.VITEST && reactRouter(), ciCases()],
  resolve: { alias: { '@': fileURLToPath(new URL('./src', import.meta.url)) } },
  define: { __WYRD_VERSION__: JSON.stringify(wyrdVersion()) },
  test: {
    include: ['src/**/*.test.{ts,tsx}']
  }
});
