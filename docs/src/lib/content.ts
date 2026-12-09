import type { StructuredData } from 'fumadocs-core/mdx-plugins';
import type { TableOfContents } from 'fumadocs-core/toc';
import type { MDXContent } from 'mdx/types';
import { toSlug } from './slug.js';

export { toSlug };

export type Pillar = 'wyrd' | 'fathom' | 'shared';

// The approved reader-facing sections, in sidebar order. Only Build and verify
// has topics; every other section lists its pages directly, so navigation is
// never deeper than section → topic → page.
export const SECTIONS = [
  'Get started',
  'Build and verify',
  'Connect',
  'Operate',
  'Understand',
  'Reference'
] as const;
export type Section = (typeof SECTIONS)[number];
export const TOPICS: Partial<Record<Section, readonly string[]>> = {
  'Build and verify': ['Declare', 'Observe', 'Verify']
};

export type DocMetadata = {
  title: string;
  // Browser and social title when it must differ from the page heading.
  browserTitle?: string;
  description?: string;
  pillar?: Pillar;
  section: Section;
  topic?: string;
  order?: number;
  draft?: boolean;
  // Date (YYYY-MM-DD) of the last commit that changed the page source. Exported
  // at build time by the `remarkUpdated` plugin; absent for uncommitted pages.
  updated?: string;
};

/** A compiled content page as the Fumadocs MDX pipeline emits it. */
export type CompiledDoc = {
  default: MDXContent;
  toc: TableOfContents;
  structuredData: StructuredData;
};

// Two globs over the same files. The eager one asks the MDX loader for the
// frontmatter alone (`only: 'frontmatter'`), so navigation, head metadata, and
// the sitemap read every page's metadata synchronously from a few kilobytes.
// The lazy one compiles each page into its own chunk, fetched only when that
// page is opened. `collection: 'docs'` names the collection in
// source.config.ts whose options compile each page. An empty tree is a valid,
// landing-only site. Local mock pages in docs/mocks/pages (gitignored) join
// only under `--mode mocks`, for reviewing the shell without publishing
// anything.
const mocks = import.meta.env?.MODE === 'mocks';
const frontmatters = {
  ...import.meta.glob<Record<string, unknown>>('/src/content/docs/**/*.{md,mdx}', {
    query: { collection: 'docs', only: 'frontmatter' },
    import: 'frontmatter',
    eager: true
  }),
  ...(mocks
    ? import.meta.glob<Record<string, unknown>>('/mocks/pages/**/*.{md,mdx}', {
        query: { collection: 'docs', only: 'frontmatter' },
        import: 'frontmatter',
        eager: true
      })
    : {})
};
const pages = {
  ...import.meta.glob<CompiledDoc>('/src/content/docs/**/*.{md,mdx}', { query: { collection: 'docs' } }),
  ...(mocks ? import.meta.glob<CompiledDoc>('/mocks/pages/**/*.{md,mdx}', { query: { collection: 'docs' } }) : {})
};

// Validate frontmatter for a single content file. Throws at build/module-evaluation
// time so a missing or empty title is a hard build failure that names the file.
// Generated reference pages must emit frontmatter that passes this check.
export function validateFrontmatter(contentPath: string, raw: unknown): DocMetadata {
  const meta = raw as Record<string, unknown> | null | undefined;
  const title = meta?.title;
  if (typeof title !== 'string' || title.trim() === '') {
    throw new Error(
      `Content file "${contentPath}" is missing a non-empty "title" in its frontmatter.`
    );
  }
  // `pillar` is required because it identifies the product or shared surface
  // that owns the page. A missing/invalid pillar makes product navigation and
  // machine-readable indexes ambiguous, so fail closed at build time.
  if (meta?.pillar !== 'wyrd' && meta?.pillar !== 'fathom' && meta?.pillar !== 'shared') {
    throw new Error(
      `Content file "${contentPath}" has a missing or invalid "pillar" in its ` +
        `frontmatter. Expected one of: wyrd, fathom, shared.`
    );
  }
  // `section` places the page in the approved map; a typo must not silently
  // move a page, so an unknown section or topic fails the build.
  const section = meta.section as Section;
  if (!SECTIONS.includes(section)) {
    throw new Error(
      `Content file "${contentPath}" has a missing or invalid "section" in its frontmatter. ` +
        `Expected one of: ${SECTIONS.join(', ')}.`
    );
  }
  const topics = TOPICS[section] ?? [];
  if (topics.length > 0 ? !topics.includes(meta.topic as string) : meta.topic !== undefined) {
    throw new Error(
      `Content file "${contentPath}" has an invalid "topic" for section "${section}". ` +
        (topics.length > 0 ? `Expected one of: ${topics.join(', ')}.` : 'This section has no topics.')
    );
  }
  const result: DocMetadata = { title: title.trim(), pillar: meta.pillar, section };
  if (topics.length > 0) result.topic = meta.topic as string;
  if (typeof meta?.browserTitle === 'string' && meta.browserTitle.trim() !== '') result.browserTitle = meta.browserTitle.trim();
  if (typeof meta?.description === 'string') result.description = meta.description;
  if (typeof meta?.order === 'number') result.order = meta.order;
  if (typeof meta?.draft === 'boolean') result.draft = meta.draft;
  if (typeof meta?.updated === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(meta.updated)) {
    result.updated = meta.updated;
  }
  return result;
}

// `updated` is the commit date source.config.ts writes into the frontmatter,
// never a hand-authored value.
const bySlug = new Map<string, { metadata: DocMetadata; load: () => Promise<CompiledDoc> }>(
  Object.entries(frontmatters).map(([path, frontmatter]) => [
    toSlug(path),
    { metadata: validateFrontmatter(path, frontmatter), load: pages[path] }
  ])
);

// Drafts exist only in dev. A production build cannot look one up, so a
// published page that links to a draft fails the link check instead of
// shipping the draft. Single branch — no env sprawl.
const isDev = import.meta.env?.DEV ?? false;

function published(slug: string) {
  const entry = bySlug.get(slug);
  return isDev || !entry?.metadata.draft ? entry : undefined;
}

/** The metadata of the published page at `slug`. */
export function getEntry(slug: string): { metadata: DocMetadata } | undefined {
  return published(slug);
}

export function allSlugs(): string[] {
  return [...bySlug.keys()].filter((slug) => published(slug) !== undefined);
}

const loading = new Map<string, Promise<CompiledDoc>>();
const loaded = new Map<string, CompiledDoc>();

/**
 * Load the body of the published page at `slug`: its own chunk in the
 * browser. Returns the same promise on every call, so React's `use` can read
 * it; rejects for a slug `getEntry` does not know.
 */
export function loadPage(slug: string): Promise<CompiledDoc> {
  let promise = loading.get(slug);
  if (!promise) {
    const entry = published(slug);
    promise = entry
      ? entry.load().then((doc) => {
          loaded.set(slug, doc);
          return doc;
        })
      : Promise.reject(new Error(`No page is published at "${slug}".`));
    // A failed fetch (offline, or a deploy replaced the chunk) stays retryable.
    promise.catch(() => loading.delete(slug));
    loading.set(slug, promise);
  }
  return promise;
}

/** The body of a page `loadPage` has already resolved, without waiting. */
export function loadedPage(slug: string): CompiledDoc | undefined {
  return loaded.get(slug);
}
