// Builds the design preview into dist/. Svelte, Vite and the fonts resolve from wyrd-ui's installed node_modules, and the
// colours come from the wyrd-ai-ui package's generated theme.css, so the preview installs nothing of its own.
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const here = dirname(fileURLToPath(import.meta.url));
const ui = join(here, '../../../../../crates/wyrd/wyrd-server/wyrd-ui');
const { build } = await import(join(ui, 'node_modules/vite/dist/node/index.js'));
const { svelte } = await import(join(ui, 'node_modules/@sveltejs/vite-plugin-svelte/src/index.js'));

const BORROWED = /^(svelte|@fontsource\/)/;
const fromWyrdUi = {
  name: 'resolve-from-wyrd-ui',
  enforce: 'pre',
  async resolveId(id, importer) {
    if (!BORROWED.test(id) || !importer) return null;
    // One copy of Svelte for the mock and the package; package dependencies resolve from the package.
    return (
      (await this.resolve(id, join(ui, 'package.json'), { skipSelf: true })) ??
      this.resolve(id, join(ui, 'packages/ui/package.json'), { skipSelf: true })
    );
  },
};

await build({
  root: here,
  base: './',
  configFile: false,
  logLevel: 'warn',
  plugins: [fromWyrdUi, svelte({ configFile: false, emitCss: false })],
  build: { outDir: join(here, 'dist'), emptyOutDir: true, assetsInlineLimit: 0, chunkSizeWarningLimit: 4000 },
});
console.log('built', join(here, 'dist'));
