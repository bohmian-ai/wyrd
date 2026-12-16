// Turn React Router's prerender output into the static site the host serves.
// Run by `pnpm build` after `react-router build`. Afterwards `docs/build` is
// the site root exactly as it is published under the deploy base: every page
// at `<slug>/index.html`, its plain-Markdown twin at `<slug>.md`, and
// `404.html` for the host's not-found response.
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { BASE } from '../site.js';
import { pageText } from '../src/lib/mdx/page-text.js';
import { publishedPages } from '../src/lib/mdx/pages.js';

const BUILD = fileURLToPath(new URL('../build/', import.meta.url));

// Lift the client output to the build root. Prerendered files may sit under a
// folder named for the deploy base while assets sit beside it; both belong at
// the root, because the host mounts this directory at that base.
for (const nested of [path.join(BUILD, 'client'), path.join(BUILD, BASE)]) {
  if (!existsSync(nested)) continue;
  cpSync(nested, BUILD, { recursive: true });
  rmSync(nested, { recursive: true });
}
rmSync(path.join(BUILD, 'server'), { recursive: true, force: true });

// Fail closed on a truncated prerender: a missing page must not publish.
const pages = publishedPages();
const missing = ['index.html', '404/index.html', ...pages.map((page) => `${page.slug}/index.html`)].filter(
  (file) => !existsSync(path.join(BUILD, file))
);
if (missing.length > 0) {
  console.error(`Prerender did not emit:\n${missing.map((file) => `  build/${file}`).join('\n')}`);
  process.exit(1);
}

cpSync(path.join(BUILD, '404/index.html'), path.join(BUILD, '404.html'));

// Each page's Markdown twin: its title and description, then the same body
// llms-full.txt carries, with every embedded source expanded.
for (const { slug, source } of pages) {
  const frontmatter = source.match(/^---\n([\s\S]*?)\n---\n/)?.[1] ?? '';
  const field = (/** @type {string} */ name) =>
    frontmatter.match(new RegExp(`^${name}:\\s*(.*)$`, 'm'))?.[1].trim().replace(/^(['"])(.*)\1$/, '$2');
  const head = [`# ${field('title')}`, field('description')].filter(Boolean).join('\n\n');
  const file = path.join(BUILD, `${slug}.md`);
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, `${head}\n\n${pageText(source)}\n`);
}

console.log(`docs/build ready: ${pages.length} pages, each with a Markdown twin.`);
