// Real-browser self-check for the verification design preview. Serves the repository root on an ephemeral localhost
// port, drives dist/ with the Playwright already installed for wyrd-ui, checks behaviour and graph geometry, and writes
// screenshots to a temp directory outside the source tree.
// Run after building: mise exec -C changes/active/verification-workflow-ui/design/mock -- node selfcheck.mjs
// `--shots` only captures screenshots and prints errors and escaped requests.
import { createRequire } from 'node:module';
import { createServer } from 'node:http';
import { readFile, mkdtemp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve, extname, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../../../../..');
const require = createRequire(join(root, 'crates/wyrd/wyrd-server/wyrd-ui/package.json'));
const { chromium } = require('playwright');

const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.woff': 'font/woff' };
const server = createServer(async (req, res) => {
  const path = resolve(root, `.${decodeURIComponent(new URL(req.url, 'http://x').pathname)}`);
  if (!path.startsWith(root)) { res.writeHead(403).end(); return; }
  try { res.writeHead(200, { 'content-type': types[extname(path)] || 'application/octet-stream' }).end(await readFile(path.endsWith('/') ? join(path, 'index.html') : path)); }
  catch { res.writeHead(404).end(); }
}).listen(0, '127.0.0.1');
await new Promise((r) => server.once('listening', r));
const origin = `http://127.0.0.1:${server.address().port}`;
const scope = `${origin}/changes/active/verification-workflow-ui/design/mock/`;
const base = `${scope}dist/index.html`;
const shots = await mkdtemp(join(tmpdir(), 'wyrd-verification-mock-'));
const only = process.argv.includes('--shots');

const browser = await chromium.launch();
const errors = [];
const escaped = [];
const passed = [];
const check = async (name, fn) => { await fn(); passed.push(name); };

function watch(page) {
  page.on('pageerror', (e) => errors.push(`${page.url().split('index.html')[1]}: ${e.message}`));
  page.on('console', (m) => m.type() === 'error' && errors.push(`${page.url().split('index.html')[1]}: ${m.text()}`));
  page.on('dialog', () => errors.push('a script dialog opened'));
  // Every asset and every navigation must stay inside design/mock/.
  page.on('request', (r) => { const u = r.url(); if (!u.startsWith(scope) && !u.startsWith('data:')) escaped.push(u); });
}
async function open(page, hash, mode) {
  await page.goto(`${base}${mode === 'light' ? '?mode=light' : ''}${hash}`);
  await page.waitForSelector('main.view');
  await page.waitForTimeout(150);
}
async function shot(page, name) { await page.screenshot({ path: join(shots, `${name}.png`), fullPage: true }); }

const PAGES = [
  ['verify', '#/verify'],
  ['exec-ordinary', '#/x/exe-7c1e02a4'],
  ['exec-session', '#/x/exe-6c19e5f0'],
  ['exec-approval', '#/x/exe-4d1e9a07'],
  ['exec-pr', '#/x/exe-7f3a91c2'],
  ['exec-drift', '#/x/exe-d1f7a00e'],
  ['pull-482', '#/repositories/payments-api/pulls/482'],
  ['repos', '#/repositories'],
  ['repo-payments', '#/repositories/payments-api'],
  ['repo-ledger-old', '#/repositories/ledger?v=1.0.0'],
  ['repo-undeclared', '#/repositories/github/741660215'],
  ['verifier-policy', '#/cards/verifiers/policy-review@1.0.0'],
  ['settings', '#/settings/github'],
  ['pull-57', '#/repositories/refund-worker/pulls/57'],
  ['report-findings', '#/x/exe-c0de5703?sel=report%3A&finding=F1'],
  ['report-incomplete', '#/x/exe-c0de5702?sel=report%3A'],
  ['report-invalid', '#/x/exe-c0de5801?sel=report%3A'],
  ['sweep-value', '#/x/exe-c0de5703?sel=step%3Asweep&inst=2%2F-%2F1&tab=value&ret=F1'],
];
const GRAPHS = ['exe-7c1e02a4', 'exe-6c19e5f0', 'exe-4d1e9a07', 'exe-7f3a91c2', 'exe-d1f7a00e', 'exe-c0de5703'];

/** Graph geometry in screen space: every arrow tip on its target's boundary, no edge through another node. */
const geometry = (page) => page.evaluate(() => {
  const rects = {};
  for (const n of document.querySelectorAll('.svelte-flow__node')) if (!n.classList.contains('svelte-flow__node-stage')) rects[n.dataset.id] = n.getBoundingClientRect();
  const inside = (r, [x, y], m) => x > r.left + m && x < r.right - m && y > r.top + m && y < r.bottom - m;
  const res = { edges: 0, stages: document.querySelectorAll('.svelte-flow__node-stage').length, misses: [], crossings: [], bus: 0, badBus: [] };
  for (const g of document.querySelectorAll('g.dep-edge')) {
    res.edges += 1;
    const [s, t] = g.dataset.edge.split('->');
    const path = g.querySelector('path.dep');
    const m = path.getScreenCTM();
    const pt = (x, y) => { const p = new DOMPoint(x, y).matrixTransform(m); return [p.x, p.y]; };
    const tip = pt(...g.querySelector('path.arrow').getAttribute('d').slice(1).split(' L')[0].split(',').map(Number));
    const r = rects[t];
    const edgeDist = Math.min(Math.abs(tip[0] - r.left), Math.abs(tip[0] - r.right), Math.abs(tip[1] - r.top), Math.abs(tip[1] - r.bottom));
    if (!inside(r, tip, -1.5) || edgeDist > 1.5) res.misses.push(g.dataset.edge);
    const len = path.getTotalLength();
    for (let l = 0; l <= len; l += 3) {
      const q = path.getPointAtLength(l);
      const hit = Object.entries(rects).find(([id, rr]) => id !== s && id !== t && inside(rr, pt(q.x, q.y), 2));
      if (hit) { res.crossings.push(`${g.dataset.edge} through ${hit[0]}`); break; }
    }
    if (g.dataset.bus) { res.bus += 1; if (g.classList.contains('bad')) res.badBus.push(g.dataset.edge); }
  }
  return res;
});
const transforms = (page) => page.$$eval('.svelte-flow__node', (ns) => ns.map((n) => `${n.dataset.id}:${n.style.transform}`).join('|'));
// Hash changes and clicks render on the next frame; let them settle before reading.
const text = async (page, sel) => { await page.waitForTimeout(60); return page.locator(sel).first().innerText(); };
const num = (s) => Number(String(s).replace(/[^\d]/g, ''));

try {
  const desk = await browser.newContext({ viewport: { width: 1440, height: 1000 } });
  await desk.grantPermissions(['clipboard-read', 'clipboard-write'], { origin });
  const page = await desk.newPage();
  watch(page);
  for (const mode of ['dark', 'light']) for (const [name, hash] of PAGES) { await open(page, hash, mode); await shot(page, `${name}-${mode}`); }
  const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  const mobile = await phone.newPage();
  watch(mobile);
  for (const [name, hash] of PAGES.filter(([n]) => ['verify', 'exec-session', 'exec-approval', 'pull-482', 'repo-payments', 'settings', 'pull-57', 'report-findings', 'sweep-value'].includes(n))) {
    await open(mobile, hash, 'dark');
    await shot(mobile, `${name}-mobile`);
    if (['pull-57', 'report-findings', 'sweep-value'].includes(name)) { await open(mobile, hash, 'light'); await shot(mobile, `${name}-mobile-light`); await open(mobile, hash, 'dark'); }
    if (!only && name === 'verify') {
      await check('Repositories stays a visible primary destination on mobile', async () => {
        assert.ok(await mobile.locator('aside.nav a[data-nav=repositories]').isVisible());
      });
    }
    if (!only) {
      await check(`no sideways page scroll on mobile ${name}`, async () => {
        const over = await mobile.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
        assert.ok(over <= 1, `${name} overflows by ${over}px`);
      });
    }
  }
  // Element shots scroll the page; the sticky preview strip would otherwise sit on top of them.
  const unstick = '.preview-strip { position: static !important; }';
  // Severity summary and an expanded finding, wide and narrow, light and dark.
  for (const [ctx, size] of [[desk, 'wide'], [phone, 'narrow']]) for (const mode of ['dark', 'light']) {
    const p = await ctx.newPage(); watch(p);
    await open(p, '#/x/exe-c0de5703?sel=report%3A&finding=F4', mode);
    await p.locator('[data-testid=report-summary]').screenshot({ path: join(shots, `severity-summary-${size}-${mode}.png`), style: unstick });
    await p.locator('[data-finding=F4]').screenshot({ path: join(shots, `severity-finding-${size}-${mode}.png`), style: unstick });
    await p.close();
  }
  if (only) { console.log(`errors: ${JSON.stringify(errors)}\nescaped: ${JSON.stringify(escaped)}\nscreenshots: ${shots}`); process.exit(0); }

  // A fresh page per scenario: sample state lives in the page, so each starts from the same fixtures.
  const fresh = async (hash, mode) => { const p = await desk.newPage(); watch(p); await open(p, hash, mode); return p; };

  await check('dark and light themes differ and the toggle switches them', async () => {
    const p = await fresh('#/verify');
    const bg = () => p.evaluate(() => getComputedStyle(document.body).backgroundColor);
    const dark = await bg();
    await p.click('[data-testid=theme]');
    assert.notEqual(await bg(), dark);
    await p.close();
  });

  await check('every route renders inside the one shell; unknown routes say so', async () => {
    const p = await fresh('#/verify');
    for (const [name, hash] of PAGES) {
      await p.evaluate((h) => { location.hash = h; }, hash);
      await p.waitForTimeout(60);
      assert.equal(await p.locator('[data-testid=missing]').count(), 0, `${name} rendered as missing`);
      assert.equal(await p.locator('aside.nav').count(), 1);
    }
    // Repositories are not under Cards, and there is no Verifier index: the old paths are not aliases.
    for (const h of ['#/nope', '#/cards/repositories', '#/cards/repositories/payments-api', '#/cards/verifiers']) {
      await p.evaluate((x) => { location.hash = x; }, h);
      await p.locator('[data-testid=missing]').waitFor();
    }
    const options = await p.$$eval('[data-testid=examples] option', (os) => os.map((o) => o.value).filter(Boolean));
    assert.ok(options.length >= 13, `only ${options.length} examples`);
    for (const v of options) {
      await p.selectOption('[data-testid=examples]', v);
      await p.waitForTimeout(60);
      assert.ok((await p.evaluate(() => location.hash)).startsWith(v.split('?')[0]), `example ${v}`);
      assert.equal(await p.locator('[data-testid=missing]').count(), 0, `example ${v} is missing`);
    }
    await p.close();
  });

  await check('Repositories is its own visible navigation destination, reached from Verify without Cards', async () => {
    const p = await fresh('#/verify');
    const nav = p.locator('aside.nav');
    const repos = nav.getByRole('link', { name: 'Repositories', exact: true });
    assert.ok(await repos.isVisible());
    // Cards is the shell placeholder: not a link, and nothing nested under it.
    assert.equal(await nav.getByRole('link', { name: 'Cards' }).count(), 0);
    assert.equal(await nav.locator('span.nav-item[aria-disabled=true]', { hasText: 'Cards' }).count(), 1);
    assert.equal(await nav.locator('.nav-links > a.nav-item[data-nav=repositories]').count(), 1);
    await repos.click();
    await p.locator('[data-testid=repo-table]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/repositories');
    assert.equal(await repos.getAttribute('aria-current'), 'page');
    const crumbs = await text(p, '[data-testid=crumbs]');
    assert.match(crumbs, /ui-live\s*\/\s*Repositories$/);
    assert.doesNotMatch(crumbs, /Cards/);

    await p.click('[data-repo="acme/payments-api"] a.mono');
    await p.locator('[data-testid=card-name]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/repositories/payments-api');
    assert.match(await text(p, '[data-testid=crumbs]'), /^ui-live\s*\/\s*Repositories\s*\/\s*payments-api$/);
    assert.match(await text(p, '[data-testid=sel-marker]'), /selected/);
    assert.match(await text(p, '[data-testid=facts]'), /GitHub access[\s\S]*Granted[\s\S]*Automatic verification[\s\S]*Ready/i);
    assert.equal(await p.locator('#b-h').textContent(), 'verified_by · Repository/payments-api@1.4.0');
    assert.ok((await p.locator('[aria-labelledby=b-h] [href^="#/cards/verifiers/"]').count()) > 0, 'bindings link their exact Verifier');
    assert.ok(await p.locator('[data-testid=decl]').isVisible());
    assert.ok((await p.locator('[data-testid=activity] tbody tr').count()) > 0);
    assert.ok(await p.locator('[data-testid=view-all]').isVisible());

    await p.click('[data-testid=facts] >> text=Manage connection');
    await p.locator('[data-testid=conn-state]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/settings/github');
    assert.equal(await nav.locator('a[data-nav=settings]').getAttribute('aria-current'), 'page');

    await repos.click();
    await p.locator('[data-testid=repo-table]').waitFor();
    await p.click('[data-repo="acme/web-checkout"] a.mono');
    await p.locator('[data-testid=decl]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/repositories/github/741660215');
    assert.match(await text(p, 'main.view'), /wyrd declare wyrd\.toml/);
    assert.equal(await repos.getAttribute('aria-current'), 'page');
    assert.doesNotMatch(await text(p, '[data-testid=crumbs]'), /Cards/);
    await p.close();
  });

  await check('Verify charts, count and list agree, before and after filtering and range changes', async () => {
    const p = await fresh('#/verify');
    const agree = async () => {
      const count = num(await text(p, '[data-testid=count]'));
      const foot = await text(p, '[data-testid=foot]');
      assert.equal(num(await p.getAttribute('[data-testid=chart-verdict]', 'data-total')), count);
      assert.equal(num(await p.getAttribute('[data-testid=chart-verifier]', 'data-total')), count);
      assert.equal(num(foot.match(/of ([\d,]+)/)[1]), count);
      const rows = await p.locator('a.vt').count();
      assert.equal(rows, Math.min(50, count));
      return count;
    };
    const all = await agree();
    await p.click('[data-filter="verdict=failed"]');
    const failed = await agree();
    assert.ok(failed > 0 && failed < all);
    assert.match(await text(p, '[data-testid=where]'), /verdict = 'failed'/);
    for (const v of await p.$$eval('a.vt .vd', (els) => els.map((e) => e.textContent))) assert.match(v, /failed/);
    await p.selectOption('[data-testid=range]', '7d');
    assert.ok((await agree()) >= failed);
    await p.click('[data-testid=clear]');
    await p.click('[data-testid=show-more]');
    assert.equal(await p.locator('a.vt').count(), 100);
    await p.close();
  });

  await check('Verify list keeps Service and clips no heading or name at 1440px; extra width scrolls inside the table', async () => {
    const p = await fresh('#/verify');
    assert.equal(await text(p, 'a.vt[data-row=exe-7c1e02a4] [data-service]'), 'policy-desk');
    assert.equal(await text(p, 'a.vt[data-row=exe-4d1e9a07] [data-service]'), '—');
    const cells = '.vt-head > span:not(.out), .vt-head .out > span, a.vt > span:not(.out), a.vt .out > span';
    const clipped = await p.$$eval(cells, (els) => els.filter((e) => e.scrollWidth > e.clientWidth + 1).map((e) => e.textContent.trim()));
    assert.deepEqual(clipped, [], 'clipped cells');
    // The pinned outcome group must not cover its own Status cell.
    const covered = await p.$$eval('a.vt .out > .st', (els) => els.filter((e) => { const r = e.getBoundingClientRect(); if (r.top < 0 || r.bottom > innerHeight) return false; const top = document.elementFromPoint(r.left + 2, r.top + r.height / 2); return !e.contains(top) && top !== e; }).length);
    assert.equal(covered, 0, 'status cells hidden under another cell');
    const [over, scroller] = await p.evaluate(() => [document.documentElement.scrollWidth - document.documentElement.clientWidth, (() => { const s = document.querySelector('.vt-scroll'); return s.scrollWidth - s.clientWidth; })()]);
    assert.ok(over <= 1, `page overflows by ${over}px`);
    if (scroller > 0) assert.match(await text(p, '[data-testid=foot]'), /scroll the table sideways/);
    await p.close();
  });

  await check('a Verify row opens the execution page and Back restores the exact Verify state', async () => {
    const p = await fresh('#/verify?verdict=failed');
    await p.click('a.vt[data-row=exe-7c1e02a4]');
    await p.locator('[data-testid=exec]').waitFor();
    assert.match(await p.evaluate(() => location.hash), /^#\/x\/exe-7c1e02a4\?.*back=%23%2Fverify%3Fverdict%3Dfailed$/);
    assert.equal(await p.locator('.drawer, [role=dialog][open]').count(), 0, 'a row must open a page, not a drawer');
    assert.equal(await p.getAttribute('[data-testid=verifier-link]', 'href'), '#/cards/verifiers/policy-review@1.0.0');
    await p.click('[data-testid=back]');
    await p.locator('[data-testid=dashboard]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/verify?verdict=failed');
    assert.equal(await p.getAttribute('[data-filter="verdict=failed"]', 'aria-pressed'), 'true');
    assert.equal(await p.getAttribute('a.vt[data-row=exe-7c1e02a4]', 'aria-current'), 'true');
    await p.close();
  });

  for (const id of GRAPHS) {
    await check(`graph invariants for ${id}: real Svelte Flow, stage headings, arrows on boundaries, no edge through a node`, async () => {
      const p = await fresh(`#/x/${id}`);
      await p.locator('.svelte-flow .svelte-flow__node').first().waitFor();
      const g = await geometry(p);
      assert.ok(g.edges > 0, 'no edges');
      assert.ok(g.stages >= 2, `only ${g.stages} stage headings`);
      assert.deepEqual(g.misses, [], 'arrow tips off their target boundary');
      assert.deepEqual(g.crossings, [], 'edges through nodes');
      if (id === 'exe-6c19e5f0') {
        assert.equal(g.bus, 8, 'every member edge rides the session bus');
        assert.deepEqual(g.badBus, [], 'a member edge is red');
      }
      if (id === 'exe-7c1e02a4') assert.ok(await p.locator('g.dep-edge.bad[data-edge="answer-facts->refund-within-limit"]').count());
      await p.close();
    });
  }

  await check('selection, live updates, zoom and pan never relayout the graph; fit and keyboard work', async () => {
    const p = await fresh('#/x/exe-7f3a91c2');
    await p.locator('.svelte-flow__node').first().waitFor();
    const before = await transforms(p);
    await p.click('[data-node=extract]');
    await p.click('[data-testid=simulate]');
    await p.click('[data-testid=simulate]');
    await p.waitForTimeout(100);
    assert.equal(await transforms(p), before);
    assert.match(await text(p, '[data-node=summarize]'), /running/);
    const zoom = () => text(p, '[data-testid=zoom]');
    const fit = await zoom();
    await p.click('[data-testid=graph] button[aria-label="Zoom in"]');
    assert.notEqual(await zoom(), fit);
    const vp = () => p.$eval('.svelte-flow__viewport', (v) => v.style.transform);
    const moved = await vp();
    const box = await p.locator('.svelte-flow__pane').boundingBox();
    await p.mouse.move(box.x + 30, box.y + box.height - 10);
    await p.mouse.down();
    await p.mouse.move(box.x + 130, box.y + box.height - 30, { steps: 5 });
    await p.mouse.up();
    assert.notEqual(await vp(), moved, 'pan did not move the viewport');
    await p.click('[data-testid=fit]');
    assert.equal(await zoom(), fit);
    assert.equal(await transforms(p), before);
    await p.focus('[data-node=extract]');
    await p.keyboard.press('ArrowRight');
    assert.notEqual(await p.evaluate(() => document.activeElement.dataset.node), 'extract');
    assert.match(await p.evaluate(() => location.hash), /sel=step(%3A|:)(security|correctness)-review/);
    await p.close();
  });

  await check('drift windows step with Previous and Next, keeping the selection', async () => {
    const p = await fresh('#/x/exe-d1f7a00e?sel=req:latency-stable');
    await p.locator('[data-testid=drift]').waitFor();
    await p.click('[data-testid=prev-window]');
    await p.locator('[data-testid=drift]').waitFor();
    const h = await p.evaluate(() => location.hash);
    assert.ok(!h.startsWith('#/x/exe-d1f7a00e') && /sel=req/.test(h), h);
    await p.close();
  });

  await check('outputs never render stored markup; Source shows the exact text', async () => {
    const p = await fresh('#/x/exe-7f3a91c2?sel=step:validate&tab=outputs&out=notes.md');
    await p.locator('[data-testid=preview] .md').waitFor();
    assert.equal(await p.locator('[data-testid=preview] .md img, [data-testid=preview] .md script').count(), 0);
    assert.match(await text(p, '[data-testid=preview] .md'), /<img src=x onerror="alert\(1\)">/);
    await p.click('[data-testid=source]');
    assert.match(await text(p, '[data-testid=source-text]'), /<script>alert\(2\)<\/script>/);
    await p.close();
  });

  await check('approval: admin approves the exact occurrence; a viewer cannot', async () => {
    const p = await fresh('#/x/exe-4d1e9a07?sel=step:release-approval');
    await p.click('[data-testid=approve]');
    await p.locator('[data-testid=approval-state]', { hasText: 'approved' }).waitFor();
    await p.close();
    const v = await fresh('#/x/exe-4d1e9a07?sel=step:release-approval');
    await v.click('[data-testid=role-viewer]');
    await v.locator('[data-testid=approval] [data-testid=viewer-note]').waitFor();
    assert.equal(await v.locator('[data-testid=approve], [data-testid=cancel]').count(), 0);
    await v.close();
  });

  await check('cancel: cancels unfinished work, and reports when the execution finished first', async () => {
    const p = await fresh('#/x/exe-7f3a91c2');
    await p.click('[data-testid=cancel]');
    await p.locator('[data-testid=status]', { hasText: 'cancelled' }).waitFor();
    await p.close();
    const r = await fresh('#/x/exe-7f3a91c2');
    await r.selectOption('[data-testid=race]', 'finished');
    await r.click('[data-testid=cancel]');
    await r.locator('[data-testid=notice]', { hasText: 'completed before' }).waitFor();
    assert.match(await text(r, '[data-testid=status]'), /completed/);
    await r.close();
  });

  await check('review history: the plain PR link follows the latest set, a pinned link stays, a new set takes over', async () => {
    const p = await fresh('#/repositories/payments-api/pulls/482');
    const current = async () => { await p.waitForTimeout(60); return p.getAttribute('[data-set][aria-current]', 'data-set'); };
    assert.equal(await current(), 'rs-482-3');
    assert.ok(await p.locator('[data-member=exe-7f3a91c2]').count());
    assert.equal(await p.locator('[data-testid=pinned]').count(), 0);
    await p.click('[data-set=rs-482-1]');
    assert.equal(await current(), 'rs-482-1');
    assert.match(await p.evaluate(() => location.hash), /\?set=rs-482-1$/);
    assert.match(await text(p, '[data-testid=pinned]'), /earlier review set rs-482-1/);
    await p.click('[data-testid=to-latest]');
    for (let k = 0; k < 4; k++) await p.click('[data-testid=simulate]');
    assert.equal(await current(), 'rs-482-4');
    await p.evaluate(() => { location.hash = '#/repositories/payments-api/pulls/482?set=rs-482-3'; });
    await p.waitForTimeout(60);
    assert.equal(await current(), 'rs-482-3');
    await p.evaluate(() => { location.hash = '#/x/exe-7f3a91c2'; });
    await p.locator('[data-testid=superseded]').waitFor();
    assert.equal(await text(p, '[data-testid=set-link]'), 'rs-482-3');
    await p.close();
  });

  await check('Repository detail: versions, declaration tabs and latest-or-all review sets', async () => {
    const p = await fresh('#/repositories/payments-api');
    assert.match(await text(p, '[data-testid=identity]'), /Repository\/payments-api@1\.4\.0/);
    assert.equal(await p.locator('[data-testid=activity] [data-set=rs-482-1]').count(), 0);
    await p.click('[data-reviews=all]');
    await p.locator('[data-testid=activity] [data-set=rs-482-1]').first().waitFor();
    await p.click('[data-tab=toml]');
    assert.match(await text(p, '[data-testid=decl]'), /verifier = \[/);
    await p.evaluate(() => { location.hash = '#/repositories/ledger?v=1.0.0'; });
    await p.locator('[data-testid=old-version]').waitFor();
    assert.match(await text(p, '[data-testid=sel-marker]'), /not selected/);
    await p.evaluate(() => { location.hash = '#/repositories/github/741660215'; });
    assert.match(await text(p, '[data-testid=decl]'), /\[repository\.verified_by\]/);
    await p.close();
  });

  await check('Repositories list filters and reflects the connection', async () => {
    const p = await fresh('#/repositories');
    assert.match(await text(p, '[data-testid=repo-count]'), /5 of 5/);
    await p.fill('input.search', 'ledger');
    assert.match(await text(p, '[data-testid=repo-count]'), /1 of 5/);
    await p.click('[data-repo="acme/ledger"] a.mono');
    await p.locator('[data-testid=card-name]').waitFor();
    await p.click('[data-testid=crumbs] >> text=Repositories');
    await p.locator('[data-testid=repo-table]').waitFor();
    assert.equal(await p.evaluate(() => location.hash), '#/repositories?q=ledger');
    assert.equal(await p.inputValue('input.search'), 'ledger');
    await p.click('[data-conn=disconnected]');
    await p.locator('[data-testid=conn-banner]').waitFor();
    await p.close();
  });

  await check('Settings: disconnect confirms its consequences, connect hands off, viewers and lost access', async () => {
    const p = await fresh('#/settings/github');
    await p.click('[data-testid=disconnect]');
    assert.match(await text(p, '[data-testid=disconnect-list]'), /unfinished execution/);
    await p.click('[data-testid=disconnect-confirm]');
    assert.match(await text(p, '[data-testid=conn-state]'), /Not connected/);
    await p.evaluate(() => { location.hash = '#/x/exe-7f3a91c2'; });
    await p.locator('[data-testid=status]', { hasText: 'cancelled' }).waitFor();
    await p.evaluate(() => { location.hash = '#/settings/github'; });
    await p.click('[data-testid=connect]');
    await p.locator('[data-testid=handoff]').waitFor();
    await p.locator('[data-testid=conn-state]', { hasText: 'Connected' }).waitFor();
    await p.click('[data-conn=lost]');
    assert.match(await text(p, '[data-testid=conn-state]'), /Access lost/);
    await p.click('[data-testid=role-viewer]');
    await p.locator('[data-testid=viewer-note]').waitFor();
    assert.equal(await p.locator('[data-testid=disconnect]').count(), 0);
    await p.close();
  });

  await check('Verifier pages: exact version, YAML tab and Results in Verify', async () => {
    const p = await fresh('#/cards/verifiers/policy-review@1.0.0');
    await p.locator('[data-testid=graph] .svelte-flow__node').first().waitFor();
    assert.match(await p.getAttribute('[data-testid=results-in-verify]', 'href'), /verifier=policy-review%401\.0\.0/);
    await p.click('a[href$="?tab=yaml"]');
    assert.match(await text(p, '[data-testid=yaml]'), /apiVersion: wyrd\/v1/);
    await p.close();
  });
  const hash = (p) => p.evaluate(() => location.hash);

  await check('code review journey: PR → report → finding → source and suggestion → sweep and critic → Back', async () => {
    const p = await fresh('#/repositories/refund-worker/pulls/57');
    await p.click('[data-report=exe-c0de5703]');
    await p.locator('[data-testid=report-summary]').waitFor();
    assert.match(await hash(p), /^#\/x\/exe-c0de5703\?sel=report%3A&.*back=%23%2Frepositories%2Frefund-worker%2Fpulls%2F57$/);
    assert.match(await text(p, '[data-testid=verdict]'), /failed/);
    assert.match(await text(p, '[data-testid=coverage]'), /complete coverage/);
    assert.match(await text(p, '[data-testid=delivery]'), /delivered[\s\S]*F3 · anchor_path_unknown/);
    assert.equal(await p.locator('.fcard[data-finding][open]').count(), 0, 'no finding opens by itself');
    // Mitari-style scannable header: severity, id, title, first location.
    assert.match(await text(p, '[data-finding=F1] > summary'), /high[\s\S]*F1[\s\S]*permanent 4xx[\s\S]*webhooks\/retry\.py:14–17/);
    await p.click('[data-finding=F1] > summary');
    await p.waitForTimeout(80);
    assert.match(await hash(p), /finding=F1/);
    assert.match(await text(p, '[data-finding=F1] [data-anchor="loc:webhooks/retry.py:14"]'), /changed line[\s\S]*steps\.pr\.output\/review\/full_pr\/files\/0\/after\/text[\s\S]*14\s+if attempt < MAX_ATTEMPTS/);
    assert.match(await text(p, '[data-finding=F1] [data-anchor="ev:webhooks/client.py:8"]'), /context[\s\S]*steps\.pr\.output\/context\/spans\/0\/text/);
    await p.click('[data-finding=F1] [data-testid=suggestion] > summary');
    assert.match(await text(p, '[data-finding=F1] [data-testid=suggestion]'), /Unapplied suggestion[\s\S]*Current lines[\s\S]*Suggested replacement[\s\S]*raise DeliveryFailed/i);
    assert.equal(await p.getByRole('button', { name: /apply|resolve|reply|post|re-run/i }).count(), 0, 'no provider or edit actions');
    // F3's evidence path is not in the retained extraction: no excerpt is invented.
    await p.click('[data-finding=F3] > summary');
    assert.match(await text(p, '[data-finding=F3] [data-anchor="ev:refunds/settings.py:40"]'), /anchor_path_unknown/);
    assert.match(await text(p, '[data-finding=F3]'), /<img src=x onerror="alert\(3\)">/);
    assert.equal(await p.locator('.fcards img').count(), 0);
    assert.match(await hash(p), /finding=F3/, 'the URL holds the finding last opened');
    await p.evaluate(() => { location.hash = location.hash.replace('finding=F3', 'finding=F1'); });
    await p.reload();
    await p.locator('[data-finding=F1][open]').waitFor();
    await p.click('[data-testid=rejected] > summary');
    assert.match(await text(p, '[data-testid=rejected]'), /needs 3[\s\S]*critic refuted/);
    await p.click('[data-finding=F1] [data-sweep="2"]');
    await p.locator('[data-testid=value-label]').waitFor();
    assert.match(await hash(p), /sel=step%3Asweep&tab=value&inst=2%2F-%2F1&ret=F1/);
    assert.match(await text(p, '[data-testid=step-value] [data-testid=preview]'), /steps\.sweep\.output\[2\][\s\S]*"key": "K1"/);
    await p.goBack();
    await p.locator('[data-finding=F1][open]').waitFor();
    await p.click('[data-finding=F1] [data-trail=critic]');
    assert.match(await text(p, '[data-testid=step-value]'), /"decision": "refuted"/);
    await p.click('[data-testid=to-finding]');
    await p.locator('[data-finding=F1][open]').waitFor();
    await p.click('[data-testid=all-outputs-btn]');
    assert.equal(await text(p, '[data-testid=insp-title]'), 'All retained outputs');
    assert.equal(await p.locator('[data-testid=all-step-values] tbody tr').count(), 5, 'ordinary completed values remain discoverable without publications');
    assert.match(await text(p, '[data-testid=all-step-values]'), /report[\s\S]*Available/);
    await p.click('[data-testid=back]');
    await p.locator('[data-testid=members]').waitFor();
    assert.equal(await hash(p), '#/repositories/refund-worker/pulls/57');
    await p.close();
  });

  await check('code review: a retried sweep item labels its value with the attempt that settled it, not the failed attempt', async () => {
    const p = await fresh('#/x/exe-c0de5703?sel=step%3Asweep&inst=5%2F-%2F1&tab=value');
    assert.match(await text(p, '[data-testid=value-label]'), /Item 5[\s\S]*attempt 2[\s\S]*This attempt failed and holds no value/);
    await p.click('.tab >> text=Outputs');
    assert.match(await text(p, '.tabpanel'), /published nothing[\s\S]*Step value/);
    await p.close();
  });

  await check('code review: an earlier pinned clean set reads as no findings, never as a verdict, and Back keeps the pin', async () => {
    const p = await fresh('#/repositories/refund-worker/pulls/57?set=rs-57-1');
    await p.click('[data-report=exe-c0de5701]');
    assert.match(await text(p, '[data-testid=no-findings]'), /Coverage is complete\. An empty report is review content, not a verdict/);
    await p.click('[data-testid=back]');
    await p.locator('[data-testid=pinned]').waitFor();
    assert.equal(await hash(p), '#/repositories/refund-worker/pulls/57?set=rs-57-1');
    await p.close();
  });

  await check('code review edge states: incomplete with failed delivery, malformed, ambiguous, uncaptured, missing finding, no report', async () => {
    const p = await fresh('#/x/exe-c0de5702?sel=report%3A');
    assert.match(await text(p, '[data-testid=coverage]'), /incomplete coverage/);
    assert.equal(await p.locator('[data-testid=limitations] li').count(), 2);
    assert.ok(await p.locator('[data-finding=F1]').count(), 'content stays readable after a failed delivery');
    assert.match(await text(p, '[data-testid=delivery]'), /failed[\s\S]*github_unavailable/);
    assert.match(await text(p, '[data-testid=verdict]'), /inconclusive/);
    const go = async (h) => { await p.evaluate((x) => { location.hash = x; }, h); await p.waitForTimeout(80); };
    await go('#/x/exe-c0de5801?sel=report%3A');
    assert.match(await text(p, '[data-testid=report-invalid]'), /anchor_commit_invalid in finding F1/);
    assert.match(await text(p, '[data-testid=delivery-reason]'), /report_invalid/);
    await go('#/x/exe-c0de5802?sel=report%3A');
    assert.equal(await p.locator('[data-testid=report-ambiguous] [data-source]').count(), 2);
    assert.match(await text(p, '[data-testid=verdict]'), /passed/);
    await p.click('[data-testid=report-ambiguous] [data-source=critic]');
    await p.locator('[data-testid=is-ambiguous]').waitFor();
    await go('#/x/exe-c0de5803?sel=report%3A');
    assert.match(await text(p, '[data-testid=report-uncaptured]'), /no captured value is available for step report[\s\S]*does not mean the step returned nothing/);
    await go('#/x/exe-c0de5803?sel=step%3Areport&tab=value');
    await p.locator('[data-testid=no-value]').waitFor();
    await go('#/x/exe-c0de5703?sel=report%3A&finding=F9');
    assert.match(await text(p, '[data-testid=finding-missing]'), /F9 is not in this report/);
    assert.equal(await p.locator('.fcard[data-finding][open]').count(), 0);
    await go('#/x/exe-1e44c0aa?sel=report%3A');
    await p.locator('[data-testid=report-none]').waitFor();
    await p.close();
  });

  await check('code review: loading, refused and unavailable details never hide status, verdict or the graph', async () => {
    const p = await fresh('#/x/exe-c0de5703?sel=report%3A');
    for (const d of ['loading', 'refused', 'unavailable']) {
      await p.selectOption('[data-testid=details]', d);
      await p.locator(`[data-testid=details-${d}]`).waitFor();
      assert.match(await text(p, '[data-testid=verdict]'), /failed/);
      assert.ok(await p.locator('[data-testid=graph] .svelte-flow__node').first().isVisible());
      assert.ok(await p.locator('[data-testid=delivery]').isVisible(), 'delivery is execution state, not details');
    }
    await p.close();
  });

  // Relative luminance and contrast of computed colours, read in the page.
  const paint = (p, sel) => p.$$eval(sel, (els) => {
    const rgb = (c) => c.match(/[\d.]+/g).map(Number);
    const lum = (c) => { const [r, g, b] = rgb(c).slice(0, 3).map((v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
    const field = (e) => { for (; e; e = e.parentElement) { const c = getComputedStyle(e).backgroundColor; if (rgb(c)[3] !== 0) return c; } return 'rgb(255,255,255)'; };
    return els.map((e) => { const s = getComputedStyle(e); const bg = field(e); const [a, b] = [lum(s.color), lum(bg)].sort((x, y) => y - x);
      return { text: e.textContent.trim(), bg: lum(bg), contrast: (a + 0.05) / (b + 0.05), hue: s.color, edge: s.borderTopColor, treatment: `${s.backgroundColor}|${s.borderTopWidth} ${s.borderTopStyle}|${s.fontWeight}|${s.fontSize}` }; });
  });

  await check('code surfaces are light in light mode and dark in dark mode: excerpts, suggestions, raw JSON, output previews', async () => {
    for (const mode of ['light', 'dark']) {
      const p = await fresh('#/x/exe-c0de5703?sel=report%3A&finding=F1', mode);
      await p.click('[data-finding=F1] [data-testid=suggestion] > summary');
      await p.click('[data-testid=raw] > summary');
      const blocks = [...await paint(p, '[data-finding=F1] [data-anchor] pre.code'), ...await paint(p, '[data-finding=F1] [data-testid=suggestion] pre.code'), ...await paint(p, '[data-testid=raw] pre.code')];
      await p.evaluate(() => { location.hash = '#/x/exe-c0de5703?sel=step%3Aconsensus&tab=value'; });
      await p.locator('[data-testid=step-value] pre.code').waitFor();
      blocks.push(...await paint(p, '[data-testid=step-value] pre.code'));
      await p.evaluate(() => { location.hash = '#/x/exe-7f3a91c2?sel=step:validate&tab=outputs&out=notes.md'; });
      await p.click('[data-testid=source]');
      blocks.push(...await paint(p, '[data-testid=source-text]'));
      assert.ok(blocks.length >= 6, `only ${blocks.length} code blocks`);
      for (const b of blocks) {
        assert.ok(mode === 'light' ? b.bg > 0.8 : b.bg < 0.05, `${mode} code block field luminance ${b.bg.toFixed(3)}: ${b.text.slice(0, 40)}`);
        assert.ok(b.contrast >= 7, `${mode} code text contrast ${b.contrast.toFixed(1)}`);
      }
      await p.close();
    }
  });

  // Per code block: its language, exact text, syntax-role colours, and the lowest token contrast against the block's
  // composited field (line tints included).
  const syntax = (p, sel) => p.$$eval(sel, (els) => {
    const rgba = (c) => { const v = c.match(/[\d.]+/g).map(Number); return [v[0], v[1], v[2], v[3] ?? 1]; };
    const lum = ([r, g, b]) => [r, g, b].map((v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }).reduce((s, v, k) => s + v * [0.2126, 0.7152, 0.0722][k], 0);
    const field = (e) => { const layers = []; for (; e; e = e.parentElement) { const c = rgba(getComputedStyle(e).backgroundColor); if (c[3]) layers.push(c); if (c[3] === 1) break; }
      return layers.reverse().reduce((under, [r, g, b, a]) => [r * a + under[0] * (1 - a), g * a + under[1] * (1 - a), b * a + under[2] * (1 - a)], [255, 255, 255]); };
    return els.map((pre) => {
      const toks = [...pre.querySelectorAll('[class^="t-"]')];
      const roles = {}; let min = Infinity;
      for (const t of toks) { const c = getComputedStyle(t).color; roles[t.className] = c; const [a, b] = [lum(rgba(c)), lum(field(t))].sort((x, y) => y - x); min = Math.min(min, (a + 0.05) / (b + 0.05)); }
      return { lang: pre.dataset.lang, text: pre.textContent, ligatures: getComputedStyle(pre).fontVariantLigatures, tokens: toks.length, roles, min, markup: pre.querySelectorAll(':not(span):not(code)').length,
        lines: [...pre.querySelectorAll('.ln')].map((l) => [l.querySelector('.no').textContent, l.textContent.slice(l.querySelector('.no').textContent.length)]) };
    });
  });

  await check('syntax highlighting: language from path or metadata, exact text, inert markup, distinct readable tokens in both modes', async () => {
    const RETRY_14 = '        if attempt < MAX_ATTEMPTS:';
    const F4_FIX = 'from time import sleep\nfrom refunds import settings\nfrom refunds.errors import DeliveryFailed';
    for (const mode of ['light', 'dark']) {
      const blocks = [];
      const p = await fresh('#/x/exe-c0de5703?sel=report%3A&finding=F4', mode);
      await p.click('[data-finding=F4] [data-testid=suggestion] > summary');
      await p.click('[data-testid=raw] > summary');
      // Python, chosen per anchor from its path: the changed file and the context span.
      for (const sel of ['[data-finding=F4] [data-anchor] pre.code', '[data-finding=F4] [data-testid=suggestion] pre.code']) {
        for (const b of await syntax(p, sel)) { assert.equal(b.lang, 'python', `${sel}: ${b.lang}`); assert.ok(b.tokens > 0, `${sel} has no tokens`); blocks.push(b); }
      }
      assert.ok((await p.locator('[data-finding=F4] [data-lang-label]').allTextContents()).every((t) => t === 'Python'));
      const [fix] = await syntax(p, '[data-finding=F4] [data-testid=replacement]');
      assert.equal(fix.lines.map(([, t]) => t.replace(/\n$/, '')).join('\n'), F4_FIX, 'replacement text changed by highlighting');
      assert.ok(fix.lines.every(([no]) => no === '+'));
      const [cur] = await syntax(p, '[data-finding=F4] [data-testid=current]');
      assert.deepEqual(cur.lines.map(([no]) => no), ['2'], 'current lines keep their numbers');
      // JSON for the raw report; its finding text with markup stays text.
      const [raw] = await syntax(p, '[data-testid=raw] pre.code');
      assert.equal(raw.lang, 'json');
      assert.equal(JSON.stringify(JSON.parse(raw.text), null, 2), raw.text, 'raw JSON text or indentation changed');
      assert.match(raw.text, /<img src=x onerror=\\"alert\(3\)\\">/);
      assert.equal(raw.markup, 0, 'raw JSON rendered markup');
      blocks.push(raw);
      // F1: an excerpt keeps line numbers, indentation and the anchored lines.
      await p.evaluate(() => { location.hash = location.hash.replace('finding=F4', 'finding=F1'); });
      await p.locator('[data-finding=F1][open]').waitFor();
      const [ex] = await syntax(p, '[data-finding=F1] [data-anchor="loc:webhooks/retry.py:14"] pre.code');
      assert.deepEqual(ex.lines.map(([no]) => no), ['12', '13', '14', '15', '16', '17', '18', '19']);
      assert.equal(ex.lines[2][1], `${RETRY_14}\n`);
      assert.equal(await p.locator('[data-finding=F1] [data-anchor="loc:webhooks/retry.py:14"] .ln.hit').count(), 4);
      const [comment] = await syntax(p, '[data-finding=F1] [data-anchor="ev:webhooks/client.py:8"] pre.code');
      assert.equal(comment.lang, 'python'); assert.ok(comment.roles['t-comment'], 'Python comment not tokenized');
      blocks.push(ex, comment);
      // JSON for a completed step value.
      await p.evaluate(() => { location.hash = '#/x/exe-c0de5703?sel=step%3Aconsensus&tab=value'; });
      await p.locator('[data-testid=step-value] pre.code').waitFor();
      const [value] = await syntax(p, '[data-testid=step-value] pre.code');
      assert.equal(value.lang, 'json'); blocks.push(value);
      // A JSON output, and a .txt output that stays plain text and is not guessed from its content.
      await p.evaluate(() => { location.hash = '#/x/exe-7c1e02a4?sel=step:refund-rules&tab=outputs&out=rules.json'; });
      await p.locator('[data-testid=preview] pre.code[data-lang=json]').waitFor();
      blocks.push(...await syntax(p, '[data-testid=preview] pre.code'));
      await p.evaluate(() => { location.hash = '#/x/exe-7c1e02a4?sel=step:policy-text&tab=outputs&out=policy.txt'; });
      await p.locator('[data-testid=preview] pre.code[data-lang=text]').waitFor();
      const [txt] = await syntax(p, '[data-testid=preview] pre.code');
      assert.equal(txt.tokens, 0, 'plain text was tokenized');
      assert.match(await text(p, '[data-testid=preview] [data-lang-label]'), /Plain text/);
      // Markdown: Source is Markdown; a ```python fence in Readable is Python; stored markup stays inert.
      await p.evaluate(() => { location.hash = '#/x/exe-5d20c8e1?sel=step:summarize&tab=outputs&out=report.md'; });
      await p.locator('[data-testid=preview] .md pre[data-lang=python]').waitFor();
      const [fence] = await syntax(p, '[data-testid=preview] .md pre');
      assert.match(fence.text, /^amount = round_half_up\(request\.amount\) {10}# line 88\nminor = /);
      assert.ok(fence.roles['t-comment'] && fence.tokens > 2, 'fence not highlighted');
      blocks.push(fence);
      await p.evaluate(() => { location.hash = '#/x/exe-7f3a91c2?sel=step:validate&tab=outputs&out=notes.md'; });
      await p.click('[data-testid=source]');
      const [md] = await syntax(p, '[data-testid=source-text]');
      assert.equal(md.lang, 'markdown'); assert.match(md.text, /<script>alert\(2\)<\/script>/); assert.equal(md.markup, 0);
      // Authored definitions: YAML Verifier, Card YAML and wyrd.toml.
      await p.evaluate(() => { location.hash = '#/cards/verifiers/code-review@1.0.0?tab=yaml'; });
      blocks.push(...await syntax(p, '[data-testid=yaml]'));
      await p.evaluate(() => { location.hash = '#/repositories/refund-worker?tab=yaml'; });
      await p.locator('[data-testid=decl][data-lang=yaml]').waitFor();
      blocks.push(...await syntax(p, '[data-testid=decl]'));
      await p.evaluate(() => { location.hash = '#/repositories/refund-worker?tab=toml'; });
      await p.locator('[data-testid=decl][data-lang=toml]').waitFor();
      blocks.push(...await syntax(p, '[data-testid=decl]'));
      assert.deepEqual([...new Set(blocks.map((b) => b.lang))].sort(), ['json', 'python', 'toml', 'yaml']);
      // Keywords, strings, numbers/functions and comments are four different colours, and every token reads.
      const roles = Object.assign({}, ...blocks.map((b) => b.roles));
      const four = ['t-keyword', 't-string', 't-constant', 't-comment'].map((r) => roles[r]);
      assert.equal(new Set(four).size, 4, `${mode}: syntax roles share a colour: ${four.join(' / ')}`);
      for (const b of blocks) assert.equal(b.ligatures, 'none', `${b.lang}: a font ligature would redraw source such as <= as one glyph`);
      for (const b of blocks) assert.ok(b.min >= 4.5, `${mode} ${b.lang} token contrast ${b.min.toFixed(2)}: ${b.text.slice(0, 40)}`);
      await p.close();
    }
  });

  await check('severity: critical, high, medium and low are reachable, worded, distinct and readable, and are not the verdict', async () => {
    for (const mode of ['light', 'dark']) {
      const p = await fresh('#/x/exe-c0de5703?sel=report%3A', mode);
      const badges = await paint(p, '.fcard[data-finding] > summary > .badge');
      assert.deepEqual(badges.map((b) => b.text.replace(/\W+/g, ' ').trim()), ['critical', 'high', 'medium', 'low']);
      const summary = await paint(p, '[data-testid=metrics] .badge');
      assert.deepEqual(summary.map((b) => b.hue), badges.map((b) => b.hue), `${mode}: summary and finding severity hues differ`);
      assert.equal(new Set(badges.map((b) => b.hue)).size, 4, `${mode}: two severities share one hue: ${badges.map((b) => b.hue).join(' / ')}`);
      const all = [...badges, ...summary];
      assert.equal(new Set(all.map((b) => b.treatment)).size, 1, `${mode}: severity treatments differ: ${all.map((b) => b.treatment).join(' / ')}`);
      for (const b of all) assert.equal(b.edge, b.hue, `${mode} ${b.text} outline is not its hue`);
      for (const b of all) assert.ok(b.contrast >= 4.5, `${mode} ${b.text} label contrast ${b.contrast.toFixed(2)}`);
      assert.match(await text(p, '[data-count=critical]'), /1\s*■\s*critical/);
      assert.match(await text(p, '[data-testid=verdict]'), /failed/);
      assert.equal(await p.locator('[data-testid=verdict] .sev-critical, [data-testid=verdict] .sev-high').count(), 0, 'severity styling on the verdict');
      await p.close();
    }
  });

  await check('findings feed the GitHub COMMENT review: inline with suggestion, or Check summary with the anchor problem', async () => {
    const p = await fresh('#/x/exe-c0de5703?sel=report%3A');
    assert.match(await text(p, '[data-testid=feeds-github]'), /COMMENT review[\s\S]*inline PR comment[\s\S]*Check summary/);
    assert.match(await p.locator('[data-finding=F4] [data-github]').textContent(), /Inline comment on webhooks\/retry\.py:2, with the suggested replacement as a GitHub suggestion/);
    assert.equal(await p.getAttribute('[data-finding=F3] [data-github]', 'data-github'), 'summary');
    assert.match(await p.locator('[data-finding=F3] [data-github]').textContent(), /Check summary only, with anchor_path_unknown/);
    assert.match(await text(p, '[data-testid=delivery]'), /One record for this execution[\s\S]*No receipt per comment/);
    await p.close();
  });

  await check('finding feedback: required choice, keyboard, escaped note, saved per exact finding, session only, report unchanged', async () => {
    const p = await fresh('#/x/exe-c0de5703?sel=report%3A&finding=F1');
    const record = async () => [await text(p, '[data-testid=verdict]'), await text(p, '[data-testid=delivery]'), await p.locator('[data-testid=raw] pre').textContent(), await text(p, '[data-testid=metrics]')];
    const before = await record();
    const f1 = p.locator('[data-finding=F1] [data-testid=feedback]');
    await f1.locator('[data-testid=feedback-submit]').click();
    assert.match(await text(p, '[data-finding=F1] [data-testid=feedback-error]'), /Choose an assessment/);
    assert.equal(await p.evaluate(() => document.activeElement.dataset.choice), 'correct', 'focus moves to the choices');
    assert.equal(await f1.locator('[data-testid=feedback-saved]').count(), 0, 'nothing is saved without a choice');
    await p.keyboard.press('ArrowRight');
    assert.equal(await p.evaluate(() => document.activeElement.dataset.choice), 'incorrect');
    assert.ok(await f1.locator('[data-choice=incorrect]').isChecked());
    await p.keyboard.press('Tab');
    await p.keyboard.type('<img src=x onerror="alert(4)"> 409 is retried on purpose');
    await p.keyboard.press('Tab');
    await p.keyboard.press('Enter');
    await f1.locator('[data-testid=feedback-saved]').waitFor();
    assert.equal(await p.evaluate(() => document.activeElement.dataset.testid), 'feedback-saved', 'focus lands on the saved state');
    assert.match(await text(p, '[data-finding=F1] [data-testid=feedback-saved]'), /saved \(simulated\)[\s\S]*Incorrect[\s\S]*not sent to a server or to GitHub/);
    assert.equal(await f1.locator('[data-testid=feedback-note-text]').textContent(), '<img src=x onerror="alert(4)"> 409 is retried on purpose');
    assert.equal(await p.locator('.fcards img').count(), 0);
    assert.equal(await text(p, '[data-finding=F1] [data-testid=feedback-target]'), 'exe-c0de5703 · steps.report.output · F1');
    assert.deepEqual(await record(), before, 'feedback changed the report, verdict, delivery or counts');
    // Another finding of the same report, and the same finding id in another execution, hold nothing.
    assert.equal(await p.locator('[data-finding=F2] [data-testid=feedback-saved]').count(), 0);
    assert.ok(await p.locator('[data-finding=F2] [data-testid=feedback-form]').count());
    await p.evaluate(() => { location.hash = '#/x/exe-c0de5702?sel=report%3A&finding=F1'; });
    await p.locator('[data-finding=F1] [data-testid=feedback-form]').waitFor();
    assert.equal(await p.locator('[data-testid=feedback-saved]').count(), 0, 'feedback leaked to another execution');
    // Reopening the exact finding, by navigation or Back, shows it again; changing it keeps one assessment.
    await p.evaluate(() => { location.hash = '#/x/exe-c0de5703?sel=step%3Areport&tab=value'; });
    await p.locator('[data-testid=step-value]').waitFor();
    await p.evaluate(() => { location.hash = '#/x/exe-c0de5703?sel=report%3A&finding=F1'; });
    await p.locator('[data-finding=F1][open] [data-testid=feedback-saved]').waitFor();
    await p.click('[data-finding=F1] [data-testid=feedback-change]');
    assert.equal(await p.evaluate(() => document.activeElement.dataset.choice), 'incorrect');
    await p.click('[data-finding=F1] [data-choice=not_actionable]');
    await p.click('[data-finding=F1] [data-testid=feedback-submit]');
    await p.locator('[data-finding=F1] [data-testid=feedback-assessment]', { hasText: 'Not actionable' }).waitFor();
    assert.equal(await p.locator('[data-finding=F1] [data-testid=feedback-saved]').count(), 1);
    // Viewer: reads the saved feedback, cannot give or change any.
    await p.click('[data-testid=role-viewer]');
    assert.equal(await p.locator('[data-testid=feedback-form], [data-testid=feedback-change], [data-testid=feedback-submit]').count(), 0);
    assert.match(await text(p, '[data-finding=F1] [data-testid=feedback]'), /Not actionable[\s\S]*Read only/);
    assert.match(await p.locator('[data-finding=F2] [data-testid=feedback-readonly]').textContent(), /Viewer role is read-only/);
    await p.click('[data-testid=role-admin]');
    // Session only, as disclosed: a reload clears it.
    await p.reload();
    await p.locator('[data-finding=F1][open] [data-testid=feedback-form]').waitFor();
    assert.equal(await p.locator('[data-testid=feedback-saved]').count(), 0);
    await p.close();
  });

  await check('screenshots: critical/high with the feedback form and saved feedback, wide and narrow, light and dark', async () => {
    for (const [ctx, size] of [[desk, 'wide'], [phone, 'narrow']]) for (const mode of ['dark', 'light']) {
      const p = await ctx.newPage(); watch(p);
      await open(p, '#/x/exe-c0de5703?sel=report%3A&finding=F4', mode);
      const list = p.locator('[data-testid=findings]');
      await list.screenshot({ path: join(shots, `feedback-form-${size}-${mode}.png`), style: unstick });
      await p.click('[data-finding=F4] [data-choice=correct]');
      await p.fill('[data-finding=F4] [data-testid=feedback-note]', 'Reproduced: the first 503 crashes the worker with NameError.');
      await p.click('[data-finding=F4] [data-testid=feedback-submit]');
      await p.locator('[data-finding=F4] [data-testid=feedback-saved]').waitFor();
      await p.locator('[data-finding=F4] [data-testid=feedback]').scrollIntoViewIfNeeded();
      await p.screenshot({ path: join(shots, `feedback-saved-${size}-${mode}.png`) });
      const over = await p.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      assert.ok(over <= 1, `${size} ${mode} feedback overflows by ${over}px`);
      await p.close();
    }
  });

  await check('screenshots: highlighted source and suggestion, Markdown fence and TOML, wide and narrow, light and dark', async () => {
    for (const [ctx, size] of [[desk, 'wide'], [phone, 'narrow']]) for (const mode of ['dark', 'light']) {
      const p = await ctx.newPage(); watch(p);
      await open(p, '#/x/exe-c0de5703?sel=report%3A&finding=F1', mode);
      await p.click('[data-finding=F1] [data-testid=suggestion] > summary');
      await p.locator('[data-finding=F1] .ffield:has([data-anchor])').first().screenshot({ path: join(shots, `syntax-source-${size}-${mode}.png`), style: unstick });
      await p.locator('[data-finding=F1] [data-testid=suggestion]').screenshot({ path: join(shots, `syntax-suggestion-${size}-${mode}.png`), style: unstick });
      await p.evaluate(() => { location.hash = '#/x/exe-5d20c8e1?sel=step:summarize&tab=outputs&out=report.md'; });
      await p.locator('[data-testid=preview] .md pre[data-lang=python]').screenshot({ path: join(shots, `syntax-fence-${size}-${mode}.png`), style: unstick });
      await p.evaluate(() => { location.hash = '#/repositories/refund-worker?tab=toml'; });
      await p.locator('[data-testid=decl][data-lang=toml]').screenshot({ path: join(shots, `syntax-toml-${size}-${mode}.png`), style: unstick });
      await p.close();
    }
  });
} finally {
  await browser.close();
  server.close();
}

assert.deepEqual(errors, [], `page errors: ${errors.join(' | ')}`);
assert.deepEqual(escaped, [], `requests outside design/mock/: ${escaped.join(' | ')}`);
console.log(`ok · ${passed.length} checks\n${passed.map((p) => `  ✓ ${p}`).join('\n')}\nscreenshots: ${shots}`);
