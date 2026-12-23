// Reuse the installed React host dependencies without changing the running app.
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const here = dirname(fileURLToPath(import.meta.url));
const ui = join(here, '../../../../../crates/wyrd/wyrd-server/wyrd-ui');
const { build } = await import(join(ui, 'node_modules/vite/dist/node/index.js'));

await build({
  root: here,
  base: './',
  configFile: false,
  resolve: { alias: { 'wyrd-theme.css': join(ui, 'brand/theme.css') } },
  plugins: [{
    name: 'resolve-from-wyrd-ui',
    enforce: 'pre',
    resolveId(id, importer) {
      if (!importer?.startsWith(here) || !/^(@fontsource\/|react|lucide-react|echarts)/.test(id)) return null;
      return this.resolve(id, join(ui, 'package.json'), { skipSelf: true });
    },
  }],
  build: { outDir: join(here, 'dist'), emptyOutDir: true },
});
