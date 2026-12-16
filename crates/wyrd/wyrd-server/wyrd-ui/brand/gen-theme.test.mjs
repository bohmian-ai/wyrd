// Regression tests for the Evidence Thread projection generator.
// Run: node --test brand/gen-theme.test.mjs (from crates/wyrd/wyrd-server/wyrd-ui).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { contrastFailures, loadPalette, paletteErrors, renderTargets } from './gen-theme.mjs';

// The semantic roles keep the neutral light surfaces and the dark surfaces, with
// the art bible accents: Blue, Lime, Violet, Red, Orange, Yellow, Ink, Robe.
const ROLES = {
  '--bg': ['#f5f6f8', '#0b0c12'],
  '--surface': ['#ffffff', '#12141c'],
  '--surface-2': ['#eef0f4', '#1a1d28'],
  '--surface-hover': ['#e9ecf2', '#1f2230'],
  '--text': ['#1d1830', '#edf0f7'],
  '--muted': ['#5e5769', '#8f92a5'],
  '--border': ['#d9dde5', '#2b3044'],
  '--border-soft': ['#e8ebf0', '#212536'],
  '--declare': ['#2f5fc8', '#7c9cf0'],
  '--declare-fill': ['#2f5fc8', '#2f5fc8'],
  '--declare-soft': ['#e4e7f3', '#1a2040'],
  '--declare-ink': ['#ffffff', '#ffffff'],
  '--observe': ['#b4d335', '#b4d335'],
  '--observe-soft': ['#eef0cf', '#394523'],
  '--observe-text': ['#4a6b00', '#b4d335'],
  '--evidence': ['#b4d335', '#b4d335'],
  '--evidence-ink': ['#1d1830', '#1d1830'],
  '--ok': ['#3dbe5a', '#3dbe5a'],
  '--warn': ['#f08a24', '#f08a24'],
  '--danger': ['#e0402f', '#e0402f'],
  '--danger-soft': ['#fbe9ea', '#2b1a22'],
  '--ok-soft': ['#e9f9ed', '#152b1d'],
  '--warn-soft': ['#fef5e7', '#2e2313'],
  '--ok-text': ['#1f6b35', '#3dbe5a'],
  '--warn-text': ['#9a4d06', '#f08a24'],
  '--danger-text': ['#b3291b', '#f0675a'],
  '--code-bg': ['#ffffff', '#12141c'],
  '--code-text': ['#1d1830', '#edf0f7'],
  '--code-muted': ['#5e5769', '#8f92a5'],
  '--code-keyword': ['#2f5fc8', '#7c9cf0'],
  '--code-string': ['#5c6f21', '#b4d335'],
  '--code-number': ['#a84b06', '#f08a24'],
  '--code-hit': ['#e4e7f3', '#21253c'],
  '--sev-critical': ['#b91c1c', '#f87171'],
  '--sev-high': ['#c2410c', '#fb923c'],
  '--sev-medium': ['#a16207', '#f2c230'],
  '--sev-low': ['#475569', '#94a3b8'],
  '--nav-surface': ['#eef0f4', '#0e1017'],
  '--selected-border': ['#2f5fc8', '#3a4170'],
  '--level-info': ['#2f5fc8', '#3a4170'],
  '--series-3': ['#7a55c7', '#7a55c7'],
  '--series-4': ['#56399a', '#a58be6'],
  '--series-5': ['#8fae2a', '#8fae2a'],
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

test('both application projections carry every approved role value in both modes', () => {
  const workbench = byName('brand/theme.css');
  const docs = byName('docs/src/styles/wyrd-tokens.css');
  const blocks = {
    light: [block(workbench, '[data-mode="light"]'), block(docs, ':root[data-theme="light"]')],
    dark: [block(workbench, '[data-mode="dark"]'), block(docs, ':root[data-theme="dark"]')]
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
  assert.doesNotMatch(byName('brand/theme.css'), /Inter/);
  assert.match(byName('brand/theme.css'), /--font-sans: "DM Sans"/);
  assert.match(byName('brand/theme.css'), /--font-mono: "JetBrains Mono"/);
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
