// Regression tests for the Evidence Thread projection generator.
// Run: node --test brand/gen-theme.test.mjs (from crates/wyrd/wyrd-server/wyrd-ui).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { contrastFailures, loadPalette, paletteErrors, renderTargets } from './gen-theme.mjs';

// The semantic roles retain the current design, with the color values approved 2026-09-26.
const ROLES = {
  '--bg': ['#f5f6f8', '#0b0c12'],
  '--surface': ['#ffffff', '#12141c'],
  '--surface-2': ['#eef0f4', '#1a1d28'],
  '--surface-hover': ['#e9ecf2', '#1f2230'],
  '--text': ['#101014', '#edf0f7'],
  '--muted': ['#62626d', '#8f92a5'],
  '--border': ['#d9dde5', '#2b3044'],
  '--border-soft': ['#e8ebf0', '#212536'],
  '--declare': ['#4d5ef0', '#7a8cff'],
  '--declare-soft': ['#eceefe', '#1a2040'],
  '--declare-ink': ['#ffffff', '#0b0c12'],
  '--observe': ['#c5f23b', '#c5f23b'],
  '--observe-soft': ['#f3fce0', '#394523'],
  '--evidence': ['#c5f23b', '#c5f23b'],
  '--evidence-ink': ['#0b0c12', '#0b0c12'],
  '--ok': ['#3dbe5a', '#3dbe5a'],
  '--warn': ['#f0a13c', '#f0a13c'],
  '--danger': ['#e2484d', '#e2484d'],
  '--danger-soft': ['#fbe9ea', '#2b1a22'],
  // Light code surfaces and finding severity, approved with the verification workflow UI specification (revision 11).
  '--code-bg': ['#ffffff', '#12141c'],
  '--code-text': ['#101014', '#edf0f7'],
  '--code-muted': ['#62626d', '#8f92a5'],
  '--code-keyword': ['#4452cf', '#7a8cff'],
  '--code-string': ['#5c6f21', '#c5f23b'],
  '--code-number': ['#a84b06', '#f0a13c'],
  '--code-hit': ['#eceefe', '#21253c'],
  '--sev-critical': ['#b91c1c', '#f87171'],
  '--sev-high': ['#c2410c', '#fb923c'],
  '--sev-medium': ['#a16207', '#facc15'],
  '--sev-low': ['#475569', '#94a3b8'],
  // Observe canvas roles, approved with specification revision 19 (2026-11-02).
  '--nav-surface': ['#eef0f4', '#0e1017'],
  '--selected-border': ['#4d5ef0', '#3a4170'],
  '--level-info': ['#4d5ef0', '#3a4170'],
  '--series-3': ['#7a8cff', '#4d5ef0'],
  '--series-4': ['#4d5ef0', '#a9b4ff'],
  '--series-5': ['#8fae2a', '#8fae2a']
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
  assert.match(byName('brand/theme.css'), /--font-sans: "Inter"/);
  assert.match(byName('brand/theme.css'), /--font-mono: "JetBrains Mono"/);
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
