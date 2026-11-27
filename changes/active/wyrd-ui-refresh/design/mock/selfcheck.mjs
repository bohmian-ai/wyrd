// Real-browser self-check for the UI refresh design preview. Serves dist/ on an ephemeral localhost port with the
// Playwright wyrd-ui already installs, opens every page in both modes, and fails on any page error, console error, or
// request outside dist/. `--shots` also writes full-page screenshots to a fresh temp directory.
// Run after building: mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs [--shots]
import { createRequire } from 'node:module';
import { createServer } from 'node:http';
import { readFile, mkdtemp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve, extname, dirname, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const dist = join(here, 'dist');
const require = createRequire(join(here, '../../../../../crates/wyrd/wyrd-server/wyrd-ui/package.json'));
const { chromium } = require('playwright');

const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.woff': 'font/woff' };
const server = createServer(async (req, res) => {
  try {
    const path = resolve(dist, `.${decodeURIComponent(new URL(req.url, 'http://x').pathname)}`);
    if (!path.startsWith(dist + sep)) { res.writeHead(403).end(); return; }
    const body = await readFile(path);
    res.writeHead(200, { 'content-type': types[extname(path)] || 'application/octet-stream' }).end(body);
  } catch { res.writeHead(404).end(); }
}).listen(0, '127.0.0.1');
await new Promise((r) => server.once('listening', r));
const origin = `http://127.0.0.1:${server.address().port}/`;
const shots = process.argv.includes('--shots') ? await mkdtemp(join(tmpdir(), 'wyrd-ui-refresh-mock-')) : null;

const PAGES = ['home', 'service', 'service/charts', 'data', 'model', 'query', 'query?view=chart', 'query?view=chart&q=over-time', 'query?view=chart&q=tokens', 'query?view=details', 'elsewhere/Verify'];
const problems = [];
const browser = await chromium.launch();
for (const mode of ['dark', 'light']) {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  page.on('pageerror', (e) => problems.push(`${mode} ${page.url()}: ${e.message}`));
  page.on('console', (m) => m.type() === 'error' && problems.push(`${mode} ${page.url()}: ${m.text()}`));
  page.on('request', (r) => { if (!r.url().startsWith(origin) && !r.url().startsWith('data:')) problems.push(`escaped request ${r.url()}`); });
  for (const route of PAGES) {
    await page.goto(`${origin}index.html${mode === 'light' ? '?mode=light' : ''}#/${route}`);
    await page.waitForSelector('main.view');
    await page.evaluate(() => document.fonts.ready);
    if (shots) await page.screenshot({ path: join(shots, `${route.replace('/', '-')}-${mode}.png`), fullPage: true });
  }
  await page.close();
}
await browser.close();
server.close();
if (shots) console.log('screenshots', shots);
if (problems.length) { console.error(problems.join('\n')); process.exit(1); }
console.log(`ok: ${PAGES.length} pages × 2 modes`);
