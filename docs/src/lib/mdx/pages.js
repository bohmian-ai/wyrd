// The content tree as Node sees it, for the build configuration and scripts
// that run outside Vite: which pages a production build publishes, and where
// their sources are. Node-only; application code reads pages through
// `lib/content.ts` instead.
import { readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { toSlug } from '../slug.js';

export const CONTENT_DIR = fileURLToPath(new URL('../../content/docs/', import.meta.url));

/**
 * Whether a page source is marked `draft: true` in its frontmatter. Drafts
 * never reach a production build.
 * @param {string} source
 * @returns {boolean}
 */
export function isDraft(source) {
  const frontmatter = source.match(/^---\r?\n[\s\S]*?\r?\n---/)?.[0];
  return frontmatter !== undefined && /^draft:\s*true\s*$/m.test(frontmatter);
}

/**
 * Every published page under `dir`, sorted by slug.
 * @param {string} [dir]
 * @returns {{ slug: string, file: string, source: string }[]}
 */
export function publishedPages(dir = CONTENT_DIR) {
  return readdirSync(dir, { recursive: true, encoding: 'utf8' })
    .filter((name) => /\.(mdx|md)$/.test(name))
    .map((name) => {
      const file = path.join(dir, name);
      return { slug: toSlug(name.split(path.sep).join('/')), file, source: readFileSync(file, 'utf8') };
    })
    .filter((page) => !isDraft(page.source))
    .sort((a, b) => (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0));
}
