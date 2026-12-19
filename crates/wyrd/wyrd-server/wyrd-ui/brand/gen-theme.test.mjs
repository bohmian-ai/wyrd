// Regression tests for the Evidence Thread projection generator.
// Run: node --test brand/gen-theme.test.mjs (from crates/wyrd/wyrd-server/wyrd-ui).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { contrastFailures, loadPalette, paletteErrors, renderTargets } from './gen-theme.mjs';

// Expected console colors from the approved light and dark studies.
const ROLES = {
  '--bg': ['#fffcf8', '#1c1820'],
  '--surface': ['#ffffff', '#251f29'],
  '--surface-2': ['#f7f1ed', '#251f29'],
  '--surface-hover': ['#f1e6ef', '#342838'],
  '--text': ['#131014', '#faf5f6'],
  '--muted': ['#6b6169', '#bab0be'],
  '--border': ['#e4dcd8', '#423947'],
  '--border-soft': ['#efe7e2', '#39323e'],
  '--declare': ['#642d66', '#e1affb'],
  '--declare-fill': ['#c5e557', '#c5e557'],
  '--declare-soft': ['#f1e6ef', '#3b2941'],
  '--declare-ink': ['#131014', '#131014'],
  '--observe': ['#c5e557', '#c5e557'],
  '--observe-soft': ['#e5f3ae', '#485329'],
  '--observe-text': ['#486000', '#c5e557'],
  '--evidence': ['#c5e557', '#c5e557'],
  '--evidence-ink': ['#131014', '#131014'],
  '--ok': ['#14603c', '#a9dfb6'],
  '--warn': ['#94500d', '#ffc07d'],
  '--danger': ['#a32630', '#ff968d'],
  '--danger-soft': ['#ffefeb', '#392528'],
  '--ok-soft': ['#e7f6e9', '#20372b'],
  '--warn-soft': ['#fff1de', '#392d22'],
  '--ok-text': ['#14603c', '#a9dfb6'],
  '--warn-text': ['#94500d', '#ffc07d'],
  '--danger-text': ['#a32630', '#ff968d'],
  '--code-bg': ['#f7f1ed', '#151219'],
  '--code-text': ['#131014', '#faf5f6'],
  '--code-muted': ['#6b6169', '#bab0be'],
  '--code-keyword': ['#642d66', '#e1affb'],
  '--code-string': ['#14603c', '#a9dfb6'],
  '--code-number': ['#94500d', '#ffc07d'],
  '--code-hit': ['#f1e6ef', '#3b2941'],
  '--sev-critical': ['#a32630', '#ff968d'],
  '--sev-high': ['#9c440b', '#ffa66a'],
  '--sev-medium': ['#805600', '#ffd078'],
  '--sev-low': ['#6b6169', '#bab0be'],
  '--nav-surface': ['#faf4ea', '#151219'],
  '--selected-border': ['#642d66', '#e1affb'],
  '--level-info': ['#926596', '#b98cca'],
  '--series-3': ['#926596', '#b98cca'],
  '--series-4': ['#642d66', '#e1affb'],
  '--series-5': ['#61751c', '#c5e557'],
  '--r': ['2px', '2px']
};

// The README Wyrd mark geometry (REQ-002). Renderings may recolor, never redraw.
const MARK_PATHS = ['M42 92 L30 92 L6 8 L22 8 Z', 'M58 92 L70 92 L94 8 L78 8 Z', 'M44 8 h12 v84 h-12 z'];

const palette = loadPalette();
const targets = renderTargets(palette);
const byName = (suffix) => targets.find((t) => t.path.endsWith(suffix)).content;

/** The `--token: value;` declarations inside the first block opened by `selector`. */
function block(css, selector) {
  const start = css.indexOf(`${selector} {`);
  assert.notEqual(start, -1, `missing ${selector} block`);
  const body = css.slice(start, css.indexOf('}', start));
  return Object.fromEntries([...body.matchAll(/(--[a-z0-9-]+): ([^;]+);/g)].map((m) => [m[1], m[2]]));
}

test('all application projections carry every approved role value in both modes', () => {
  const workbench = byName('brand/theme.css');
  const components = byName('packages/ui/src/lib/theme.css');
  const docs = byName('docs/src/styles/wyrd-tokens.css');
  const blocks = {
    light: [block(components, '[data-mode="light"]'), block(workbench, '[data-mode="light"]'), block(docs, ':root[data-theme="light"]')],
    dark: [block(components, '[data-mode="dark"]'), block(workbench, '[data-mode="dark"]'), block(docs, ':root[data-theme="dark"]')]
  };
  for (const [token, [light, dark]] of Object.entries(ROLES)) {
    for (const b of blocks.light) assert.equal(b[token], light, `${token} light`);
    for (const b of blocks.dark) assert.equal(b[token], dark, `${token} dark`);
  }
});

test('each mode block draws native scrollbars and controls in its own scheme', () => {
  for (const path of ['brand/theme.css', 'packages/ui/src/lib/theme.css']) {
    for (const mode of ['light', 'dark']) {
      const css = byName(path);
      const start = css.indexOf(`[data-mode="${mode}"] {`);
      const body = css.slice(start, css.indexOf('}', start));
      assert.match(body, new RegExp(`color-scheme: ${mode};`), `${path} ${mode}`);
      assert.match(body, /scrollbar-color: var\(--muted\) transparent;/, `${path} ${mode}`);
    }
  }
});

test('projections emit no retired hard-shadow, arcade, or superseded font contract', () => {
  for (const { path, content } of targets) {
    assert.doesNotMatch(content, /box-shadow|--shadow/, `${path} emits a shadow`);
    assert.doesNotMatch(
      content,
      /Archivo|Space Grotesk|Familjen Grotesk|Fragment Mono|Fraunces|VT323|Press Start|--font-(display|serif|pixel)/,
      `${path} emits a superseded font`
    );
  }
  assert.doesNotMatch(byName('brand/theme.css'), /DM Sans|JetBrains Mono/);
  assert.match(byName('brand/theme.css'), /--font-sans: "Inter"/);
  assert.match(byName('brand/theme.css'), /--font-mono: "IBM Plex Mono"/);
  assert.doesNotMatch(byName('docs/src/styles/wyrd-tokens.css'), /--font-(sans|mono|wordmark):/);
  assert.match(byName('brand/theme.css'), /--font-wordmark: "Caprasimo"/);
});

test('the workbench projection themes bare :root as light and the host .dark class as dark', () => {
  const workbench = byName('brand/theme.css');
  assert.equal(block(workbench, ':root,\n[data-mode="light"]')['--bg'], ROLES['--bg'][0]);
  assert.equal(block(workbench, '.dark,\n[data-mode="dark"]')['--bg'], ROLES['--bg'][1]);
});

test('every Wyrd mark rendering keeps the exact README geometry', () => {
  const marks = targets.filter((t) => t.path.endsWith('.svg'));
  assert.ok(marks.length >= 4, 'mark renderings are projected');
  for (const { path, content } of marks) {
    const drawn = [...content.matchAll(/ d="([^"]+)"/g)].map((m) => m[1]);
    assert.deepEqual(drawn, MARK_PATHS, `${path} geometry`);
    assert.match(content, /viewBox="0 0 100 100"/, `${path} viewBox`);
    assert.match(content, new RegExp(ROLES['--declare'][path.endsWith('/logo.svg') ? 1 : 0]), 'plum wings');
    assert.match(content, new RegExp(ROLES["--evidence"][0]), `${path} spine is retained-evidence lime`);
  }
});

test('an undocumented or aliased token is rejected', () => {
  const aliased = structuredClone(palette);
  aliased.tokens['--brand'] = { group: 'declare', light: 'var(--declare)', dark: 'var(--declare)' };
  const errors = paletteErrors(aliased);
  assert.ok(errors.some((e) => e.includes('--brand') && e.includes('role')), errors.join('\n'));
  assert.ok(errors.some((e) => e.includes('--brand') && e.includes('literal')), errors.join('\n'));
  assert.deepEqual(paletteErrors(palette), []);
});

test('a used pair below its contrast floor fails in the mode that breaks it', () => {
  assert.deepEqual(contrastFailures(palette), []);
  const faded = structuredClone(palette);
  faded.tokens['--muted'].dark = '#3A4A46';
  const failures = contrastFailures(faded);
  assert.ok(failures.length > 0);
  assert.ok(failures.every((f) => f.includes('--muted') && f.includes('[dark]')), failures.join('\n'));
});

test('component contracts list exactly the built components and the placeable catalog', async () => {
  const { readFileSync } = await import('node:fs');
  const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');
  const { components } = JSON.parse(read('./components.json'));
  const exported = [...read('../packages/ui/src/lib/index.ts').matchAll(/export \{ default as (\w+)/g)].map((m) => m[1]);
  const chrome = Object.keys(components).filter((name) => !exported.includes(name));
  assert.deepEqual(exported.filter((name) => !components[name]), [], 'every wyrd-ai-ui component has a contract');
  for (const name of chrome) assert.equal(components[name].catalog, false, `${name} is chrome, never placeable`);
  const placeable = Object.keys(components).filter((name) => components[name].catalog).sort();
  const catalog = Object.keys(JSON.parse(read('../packages/ui/src/lib/catalog.json')).components).sort();
  assert.deepEqual(placeable, catalog, 'catalog: true matches catalog.json');
});
