import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import { CodeSample, copyText } from './CodeSample';
import { LangTab, LangTabs } from './LangTabs';
import { PageUpdated } from './PageActions';
import { Tab, Tabs } from './Tabs';

describe('CodeSample', () => {
  const html = '<pre class="shiki"><code><span>mise run dev:backend</span></code></pre>';
  const body = renderToStaticMarkup(<CodeSample html={html} lang="bash" title="terminal" />);

  it('labels the sample with its file and language', () => {
    expect(body).toContain('terminal');
    expect(body).toContain('bash');
    expect(body).toContain(html);
  });

  it('offers a native copy button that announces its result politely', () => {
    expect(body).toMatch(/<button[^>]*type="button"[^>]*>/);
    expect(body).toMatch(/aria-live="polite"[^>]*>Copy</);
  });

  it('makes the code a focusable, labeled horizontal scroll region', () => {
    expect(body).toMatch(/<div[^>]*class="code-scroll"[^>]*tabindex="0"/);
    expect(body).toMatch(/class="code-scroll"[^>]*aria-label="terminal code"/);
  });
});

describe('copyText', () => {
  it('reports success when the clipboard accepts the text', async () => {
    let written = '';
    const clipboard = { writeText: async (t: string) => void (written = t) };
    expect(await copyText('mise run dev:backend', clipboard)).toBe('Copied');
    expect(written).toBe('mise run dev:backend');
  });

  it('reports failure instead of staying silent when the clipboard refuses', async () => {
    const clipboard = {
      writeText: async () => {
        throw new Error('denied');
      }
    };
    expect(await copyText('x', clipboard)).toBe('Copy failed');
  });
});

// Prerendered HTML is what search and agents read, so every variant must be
// in it, with only the first one visible.
describe('tabbed blocks in prerendered HTML', () => {
  it('LangTabs offers exactly its languages and shows Python first', () => {
    const body = renderToStaticMarkup(
      <LangTabs langs={['python', 'typescript']}>
        <LangTab lang="python">py-body</LangTab>
        <LangTab lang="typescript">ts-body</LangTab>
      </LangTabs>
    );
    expect(body).toMatch(/aria-selected="true"[^>]*>Python</);
    expect(body).toContain('>TypeScript<');
    expect(body).not.toContain('>Rust<');
    expect(body).toMatch(/<div class="langtab" data-lang="python">py-body/);
    expect(body).toMatch(/<div class="langtab" data-lang="typescript" hidden="">ts-body/);
  });

  it('Tabs labels each panel and shows the first', () => {
    const body = renderToStaticMarkup(
      <Tabs>
        <Tab label="YAML">yaml-body</Tab>
        <Tab label="JSON">json-body</Tab>
      </Tabs>
    );
    expect(body).toMatch(/role="tab"[^>]*aria-selected="true"[^>]*>YAML</);
    expect(body).toMatch(/role="tabpanel"[^>]*tabindex="0">yaml-body/);
    expect(body).toMatch(/role="tabpanel"[^>]*hidden="">json-body/);
    const [, controls] = body.match(/role="tab" id="[^"]*" aria-controls="([^"]*)"/)!;
    expect(body).toContain(`role="tabpanel" id="${controls}"`);
  });
});

describe('PageUpdated', () => {
  it('shows the commit date as a machine-readable time', () => {
    expect(renderToStaticMarkup(<PageUpdated date="2026-09-30" />)).toMatch(
      /Last updated <time datetime="2026-09-30">September 30, 2026<\/time>/i
    );
  });
});
