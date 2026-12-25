import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import type { ReactElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import { FinanceFlow } from './components/FinanceFlow';
import { Landing } from './components/Landing';
import { layoutOptions, NotFound, SiteFooter } from './components/Shell';
import { allSlugs } from './content';
import { pageTree } from './derived-nav';
import { landingData } from './landing.server';

// Server-render the landing and the shell pieces Wyrd draws itself, then
// require every internal link to reach a page the build actually emits or a
// file it serves from public/. The built-site test below covers the links
// Fumadocs renders from the same data.
const routes = new Set(['/', ...allSlugs().map((slug) => `/${slug}/`)]);
const publicFile = (file: string) =>
  statSync(new URL(`../../public${file}`, import.meta.url), { throwIfNoEntry: false })?.isFile() ?? false;
const dead = (links: string[]) => links.filter((link) => !routes.has(link) && !publicFile(link));
// React escapes apostrophes in server HTML; tests read the text a reader sees.
const html = (element: ReactElement) => renderToStaticMarkup(element).replaceAll('&#x27;', "'");
const internalLinks = (element: ReactElement) => [...html(element).matchAll(/href="\/wyrd(\/[^"#?]*)/g)].map((m) => m[1]);

const data = await landingData();

describe('landing and shell actions reach real destinations', () => {
  it('landing links only to published pages', () => {
    const links = internalLinks(<Landing data={data} />);
    expect(links.length).toBeGreaterThan(0);
    expect(dead(links)).toEqual([]);
  });

  it('header and sidebar link only to published pages', () => {
    const header = (layoutOptions().links ?? []).map((link) => (link as { url: string }).url);
    const sidebar = JSON.stringify(pageTree()).match(/"url":"[^"]*"/g)!.map((url) => url.slice(7, -1));
    expect(sidebar.length).toBeGreaterThan(0);
    expect(dead([...header, ...sidebar])).toEqual([]);
  });

  it('footer links only to published pages and served files', () => {
    const links = internalLinks(<SiteFooter />);
    expect(links).toContain('/llms.txt');
    expect(dead(links)).toEqual([]);
  });

  it('not-found page always offers a way home, and its recovery links reach published pages', () => {
    const links = internalLinks(<NotFound />);
    expect(links).toContain('/');
    expect(dead(links)).toEqual([]);
  });

  it('names a miss and a failure differently', () => {
    expect(html(<NotFound />)).toContain('This page does not exist');
    expect(html(<NotFound status={500} message="Internal Error" />)).toContain('Something went wrong');
  });
});

// The landing's server HTML carries the finance figure's whole meaning: the
// finance API's tested source, the three requirements, the API's decision, and
// the asynchronous capture, resting on the finished state until motion starts.
describe('landing finance figure', () => {
  const api = readFileSync(new URL('../../../examples/finance-release/api.py', import.meta.url), 'utf8');
  const text = (markup: string) => markup.replace(/<[^>]+>/g, '').replace(/&quot;/g, '"').replace(/&gt;/g, '>');

  it('homepage shows embedded finance verification', () => {
    const body = html(<Landing data={data} />);
    expect(body).toContain('The only real-time verification system built for your applications.');
    expect(body.indexOf('id="flow-h"')).toBeLessThan(body.indexOf('id="layers-h"'));
    expect(body.indexOf('id="workflows-h"')).toBeGreaterThan(body.indexOf('id="platform-h"'));
    // Every displayed code line is a line of the journey-tested API, numbered 1 to 12.
    const lines = [...body.matchAll(/<text x="44" y="\d+"[^>]*>([\s\S]*?)<\/text>/g)].map(([, line]) => text(line));
    expect(lines).toHaveLength(12);
    expect(lines[0]).toBe('from wyrd import WyrdState');
    expect(lines.slice(5, 7)).toEqual(['@api.post("/reports/send")', 'def send_report(release: Release, state: Wyrd):']);
    // The call band sits on the verify line.
    expect(lines[8]).toContain('run.observe.verify(');
    for (const line of lines.filter(Boolean)) expect(api).toContain(line);
    for (const name of ['Recipient authorized', 'Sharing policy · PDF', 'Destination private', 'GATEWAY', 'BIFROST'])
      expect(body).toContain(name);
    expect(body).toMatch(/flow asynchronously to Bifrost\. The handler's response does not wait/);
    expect(body).toContain('→ Release');
    expect(body).toMatch(/<button[^>]*>Play<\/button>/);
    expect(body).toMatch(/<button[^>]*>Replay<\/button>/);
    expect(body).toContain('Policy violation');
    for (const story of ['Real-time verification', 'Agent evaluation', 'Code review', 'Session evaluation'])
      expect(body).toMatch(new RegExp(`<h3[^>]*>${story}</h3>`));
  });

  it('holds the report when the policy check fails', () => {
    const body = html(<FinanceFlow code={data.flow} failing />);
    expect(body).toContain('‖ Hold');
    expect(body).not.toContain('→ Release');
    expect(body).toContain('✕ FAILED');
    expect(body).toContain('the handler holds the report');
  });
});

const DOCS = new URL('../../', import.meta.url).pathname;

// A copy of the docs project with `pages` as its whole content tree and no
// application sources beside it, built exactly as production is.
function buildFixtureSite(pages: Record<string, string>): string {
  const root = mkdtempSync(path.join(tmpdir(), 'wyrd-site-'));
  const docs = path.join(root, 'docs');
  const skip = new Set(['node_modules', 'build', '.react-router', '.source', 'src/content/docs'].map((dir) => path.join(DOCS, dir)));
  cpSync(DOCS, docs, { recursive: true, filter: (src) => !skip.has(src) });
  cpSync(path.join(DOCS, '../Cargo.toml'), path.join(root, 'Cargo.toml'));
  symlinkSync(path.join(DOCS, '../examples'), path.join(root, 'examples'));
  // vite.config.ts imports its case reporter from here.
  symlinkSync(path.join(DOCS, '../.github'), path.join(root, '.github'));
  symlinkSync(path.join(DOCS, 'node_modules'), path.join(docs, 'node_modules'));
  for (const [name, body] of Object.entries(pages)) {
    const file = path.join(docs, 'src/content/docs', name);
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, body);
  }
  const env = { ...process.env };
  delete env.NODE_ENV;
  delete env.VITEST;
  execFileSync('uv', ['run', 'python', 'scripts/generate_llms_txt.py'], { cwd: docs, env });
  execFileSync('pnpm', ['run', 'build'], { cwd: docs, env, stdio: 'pipe' });
  return path.join(docs, 'build');
}

function builtFiles(dir: string): string[] {
  return readdirSync(dir, { recursive: true, encoding: 'utf8' })
    .map((name) => path.join(dir, name))
    .filter((file) => statSync(file).isFile());
}

const page = (section: string, title: string, body: string, draft = false) =>
  `---\ntitle: ${title}\npillar: wyrd\nsection: ${section}\n${draft ? 'draft: true\n' : ''}---\n\n${body}\n`;

describe('publication closure', () => {
  it('withdrawn pages leave every production discovery surface', () => {
    const build = buildFixtureSite({
      'get-started/introduction.md': page('Get started', 'Fixture start', 'Published quokkafern text. [Kept](/understand/kept/)'),
      'understand/kept.md': page('Understand', 'Kept concept', 'Retained concept.'),
      // A withdrawn page whose embed names an application file absent from the fixture.
      'get-started/withdrawn.mdx': page(
        'Get started',
        'Withdrawn page',
        'Deferred zebracorn prose.\n\n<CodeFromFile file="examples/support-desk-app/service/ticket-complete.yaml" lang="yaml" />',
        true
      ),
      'operate/held.md': page('Operate', 'Held operation', 'Deferred zebracorn procedure.', true)
    });
    const read = (file: string) => readFileSync(path.join(build, file), 'utf8');

    expect(existsSync(path.join(build, 'get-started/introduction/index.html'))).toBe(true);
    expect(existsSync(path.join(build, 'get-started/withdrawn'))).toBe(false);
    expect(existsSync(path.join(build, 'operate'))).toBe(false);
    // The host serves 404.html for an unknown URL, and it stays out of indexes.
    expect(read('404.html')).toContain('<meta name="robots" content="noindex"');

    // Withdrawn prose is absent from every emitted page, script, and index;
    // only a draft's frontmatter compiles, so the content map can exclude it.
    const text = builtFiles(build).filter((file) => /\.(html|js|json|txt|css|md|data)$/.test(file));
    expect(text.filter((file) => readFileSync(file, 'utf8').includes('zebracorn'))).toEqual([]);

    // Every built page links only to built destinations; the empty Operate
    // section and the withdrawn page appear nowhere.
    const served = (href: string) => {
      const target = path.join(build, href.replace(/^\/wyrd\/?/, ''));
      return existsSync(path.join(target, 'index.html')) || (existsSync(target) && statSync(target).isFile());
    };
    const hrefs = text
      .filter((file) => file.endsWith('.html'))
      .flatMap((file) => [...readFileSync(file, 'utf8').matchAll(/href="(\/wyrd\/[^"#?]*)/g)].map((m) => m[1]));
    expect(hrefs).toContain('/wyrd/understand/kept/');
    expect(hrefs.filter((href) => !served(href))).toEqual([]);
    expect(hrefs.filter((href) => /\/(operate|get-started\/withdrawn)\//.test(href))).toEqual([]);

    for (const index of ['llms.txt', 'llms-full.txt']) {
      const body = read(index);
      expect(body).toContain('/wyrd/understand/kept/');
      expect(body).not.toMatch(/Withdrawn page|Held operation|\/operate\/|get-started\/withdrawn/);
    }

    // The sitemap lists the same published set on the production site, and
    // each built page names its own production URL as canonical, renders its
    // frontmatter title as the one heading, and has a Markdown twin.
    const site = 'https://docs.bohmian.ai/wyrd';
    expect([...read('sitemap.xml').matchAll(/<loc>([^<]+)<\/loc>/g)].map((m) => m[1])).toEqual([
      `${site}/`,
      `${site}/get-started/introduction/`,
      `${site}/understand/kept/`
    ]);
    expect(read('robots.txt')).toContain(`Sitemap: ${site}/sitemap.xml`);
    const kept = read('understand/kept/index.html');
    expect(kept).toContain(`<link rel="canonical" href="${site}/understand/kept/"`);
    expect(kept).toContain(`<link rel="alternate" type="text/markdown" href="${site}/understand/kept.md"`);
    expect(kept.match(/<h1[^>]*>([^<]*)<\/h1>/g)).toEqual([expect.stringContaining('>Kept concept<')]);
    expect(kept).toContain('"@type":"TechArticle"');
    expect(read('understand/kept.md')).toBe('# Kept concept\n\nRetained concept.\n');
    expect(read('get-started/introduction.md')).toContain('[Kept](/wyrd/understand/kept/)');

    // Search finds published text and nothing withdrawn (checked above).
    expect(read('search.json')).toContain('quokkafern');
  }, 180_000);

  it('built pages render their components, and twins carry the embedded source', () => {
    const authored = ['get-started/setup.mdx', 'get-started/quickstart.mdx', 'get-started/introduction.mdx'];
    const build = buildFixtureSite(
      Object.fromEntries(authored.map((name) => [name, readFileSync(path.join(DOCS, 'src/content/docs', name), 'utf8')]))
    );
    const read = (file: string) => readFileSync(path.join(build, file), 'utf8');
    // The text a reader sees: markup removed, entities decoded.
    const text = (markup: string) =>
      markup
        .replace(/<[^>]+>/g, '')
        .replace(/&(lt|gt|quot|#x27|#39|amp);/g, (_, e: string) => ({ lt: '<', gt: '>', quot: '"', '#x27': "'", '#39': "'", amp: '&' })[e]!);
    const rust = readFileSync(path.join(DOCS, '../examples/setup-check/check.rs'), 'utf8').trimEnd();

    for (const slug of ['get-started/setup', 'get-started/quickstart']) {
      const page = read(`${slug}/index.html`);
      const tabs = [...page.matchAll(/role="tab"[^>]*>([^<]*)</g)].map((m) => m[1]);
      expect(tabs, slug).toEqual(expect.arrayContaining(['Python', 'Rust', 'TypeScript']));
      expect(page, slug).not.toMatch(/&lt;\/?(LangTabs?|CodeFromFile)\b/);
    }
    expect(text(read('get-started/setup/index.html'))).toContain(rust);
    expect(read('get-started/introduction/index.html')).toMatch(/role="img" aria-label="[^"]+"/);

    const twin = read('get-started/setup.md');
    expect(twin).toContain(rust);
    expect(twin).not.toMatch(/<\/?(CodeFromFile|LangTabs?)\b/);
  }, 180_000);
});
