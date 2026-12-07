// Copies what `tsc` does not emit (stylesheets, catalog.json, problems.json) from src/lib to dist.
// Usage: node scripts/assets.ts
import { cpSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

cpSync(fileURLToPath(new URL('../src/lib', import.meta.url)), fileURLToPath(new URL('../dist', import.meta.url)), {
  recursive: true,
  filter: (source) => !/\.tsx?$/.test(source)
});
