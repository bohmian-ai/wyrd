import { describe, it, expect } from 'vitest';
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import type { MetaDescriptor } from 'react-router';
import { allSlugs, getEntry, loadedPage, loadPage, toSlug, validateFrontmatter } from './content.js';
import { docMeta, errorMeta, landingMeta } from './seo.js';
import { lastCommitDate } from './updated.js';

describe('toSlug', () => {
  it('maps index.md to the directory root (empty string for top-level)', () => {
    expect(toSlug('/src/content/docs/index.md')).toBe('');
  });

  it('maps an index page to its parent directory slug', () => {
    expect(toSlug('/src/content/docs/start-here/index.mdx')).toBe('start-here');
    expect(toSlug('/src/content/docs/cards/index.md')).toBe('cards');
  });

  it('strips .md and .mdx extensions, preserving hierarchy', () => {
    expect(toSlug('/src/content/docs/cards/data.md')).toBe('cards/data');
    expect(toSlug('/src/content/docs/guides/build-a-workflow.mdx')).toBe('guides/build-a-workflow');
  });

  it('maps local mock pages to the same slugs as published pages', () => {
    expect(toSlug('/mocks/pages/get-started/quickstart.md')).toBe('get-started/quickstart');
    expect(toSlug('/mocks/pages/index.md')).toBe('');
  });
});

describe('validateFrontmatter', () => {
  it('returns typed DocMetadata for a valid frontmatter object', () => {
    const result = validateFrontmatter('/src/content/docs/test.md', {
      title: '  Hello World  ',
      description: 'A test page',
      pillar: 'wyrd',
      section: 'Build and verify',
      topic: 'Declare',
      order: 1,
      draft: false
    });
    expect(result).toEqual({
      title: 'Hello World',
      description: 'A test page',
      pillar: 'wyrd',
      section: 'Build and verify',
      topic: 'Declare',
      order: 1,
      draft: false
    });
  });

  it('throws for a file with no title field, naming the path', () => {
    expect(() => validateFrontmatter('/src/content/docs/missing-title.md', { pillar: 'wyrd' })).toThrow(
      /missing-title\.md/
    );
  });

  it('throws for a file with an empty title, naming the path', () => {
    expect(() =>
      validateFrontmatter('/src/content/docs/empty-title.md', { title: '   ', pillar: 'wyrd' })
    ).toThrow(/empty-title\.md/);
  });

  it('throws for null frontmatter, naming the path', () => {
    expect(() => validateFrontmatter('/src/content/docs/null-fm.md', null)).toThrow(/null-fm\.md/);
  });

  // pillar is fail-closed: it identifies the owning product surface used by
  // navigation and machine-readable indexes.
  it('throws naming the path when pillar is missing', () => {
    expect(() => validateFrontmatter('/src/content/docs/no-pillar.md', { title: 'X' })).toThrow(
      /no-pillar\.md/
    );
  });

  it('throws when pillar is not one of wyrd, fathom, shared', () => {
    expect(() =>
      validateFrontmatter('/src/content/docs/bad-pillar.md', { title: 'X', pillar: 'platform' })
    ).toThrow(/wyrd, fathom, shared/);
  });

  it('accepts the fathom and shared pillars', () => {
    expect(
      validateFrontmatter('/src/content/docs/f.md', { title: 'X', pillar: 'fathom', section: 'Understand' }).pillar
    ).toBe('fathom');
    expect(
      validateFrontmatter('/src/content/docs/s.md', { title: 'X', pillar: 'shared', section: 'Understand' }).pillar
    ).toBe('shared');
  });

  it('omits optional fields not present in raw frontmatter', () => {
    const result = validateFrontmatter('/src/content/docs/minimal.md', {
      title: 'Minimal',
      pillar: 'wyrd',
      section: 'Reference'
    });
    expect(result).toEqual({ title: 'Minimal', pillar: 'wyrd', section: 'Reference' });
  });

  it('drops optional fields of the wrong type instead of forwarding them', () => {
    const result = validateFrontmatter('/src/content/docs/typed.md', {
      title: 'X',
      pillar: 'wyrd',
      section: 'Reference',
      order: '3',
      draft: 'true'
    });
    expect(result).toEqual({ title: 'X', pillar: 'wyrd', section: 'Reference' });
  });

  // Section and topic place a page in the approved map; a typo must fail the
  // build instead of silently moving the page or leaving it unreachable.
  it('throws naming the path when section is missing or unknown', () => {
    expect(() => validateFrontmatter('/src/content/docs/no-section.md', { title: 'X', pillar: 'wyrd' })).toThrow(
      /no-section\.md.*Get started, Build and verify, Connect, Operate, Understand, Reference/
    );
    expect(() =>
      validateFrontmatter('/src/content/docs/old.md', { title: 'X', pillar: 'wyrd', section: 'Run Wyrd' })
    ).toThrow(/old\.md/);
  });

  it('requires a Declare, Observe, or Verify topic under Build and verify', () => {
    expect(() =>
      validateFrontmatter('/src/content/docs/no-topic.md', { title: 'X', pillar: 'wyrd', section: 'Build and verify' })
    ).toThrow(/no-topic\.md.*Declare, Observe, Verify/);
  });

  it('rejects a topic in a section without topics', () => {
    expect(() =>
      validateFrontmatter('/src/content/docs/deep.md', { title: 'X', pillar: 'wyrd', section: 'Operate', topic: 'Deploy' })
    ).toThrow(/deep\.md.*no topics/);
  });

  it('keeps a YYYY-MM-DD update date and drops any other value', () => {
    const base = { title: 'X', pillar: 'wyrd', section: 'Reference' };
    expect(validateFrontmatter('/src/content/docs/u.md', { ...base, updated: '2026-09-30' }).updated).toBe('2026-09-30');
    expect(validateFrontmatter('/src/content/docs/u.md', { ...base, updated: 'yesterday' }).updated).toBeUndefined();
  });
});

// Update dates come from the repository history of the page source, never the
// build clock, so a page that has not been committed shows no date at all.
describe('page update date', () => {
  const docsRoot = fileURLToPath(new URL('../..', import.meta.url));
  const tracked = `${docsRoot}package.json`;
  const gitDate = (file: string) =>
    execFileSync('git', ['log', '-1', '--format=%cs', '--', file], { cwd: docsRoot, encoding: 'utf8' }).trim();
  // A gitignored directory, so the probe never has history.
  const untracked = `${docsRoot}.react-router/updated-probe.md`;
  mkdirSync(`${docsRoot}.react-router`, { recursive: true });
  writeFileSync(untracked, 'probe\n');

  it('is the date of the last commit that changed the file', () => {
    expect(lastCommitDate(tracked)).toBe(gitDate(tracked));
    expect(lastCommitDate(tracked)).toMatch(/^\d{4}-\d{2}-\d{2}$/);
  });

  it('is absent for a file with no commit history', () => {
    expect(lastCommitDate(untracked)).toBeUndefined();
    expect(lastCommitDate(`${docsRoot}does-not-exist.md`)).toBeUndefined();
  });

  it('dates a committed page from its source file, whatever its frontmatter says', () => {
    const slug = 'get-started/introduction';
    const source = `${docsRoot}src/content/docs/${slug}.mdx`;
    expect(getEntry(slug)!.metadata.updated).toBe(gitDate(source) || undefined);
  });
});

// Metadata is read without a page body; the body loads on request.
describe('page bodies', () => {
  it('loads one page body on request and then serves it without waiting', async () => {
    const slug = 'get-started/introduction';
    expect(loadedPage(slug)).toBeUndefined();
    const doc = await loadPage(slug);
    expect(doc.default).toBeTypeOf('function');
    expect(doc.toc.length).toBeGreaterThan(0);
    expect(loadedPage(slug)).toBe(doc);
  });

  it('refuses a slug with no published page', async () => {
    await expect(loadPage('no/such-page')).rejects.toThrow(/no\/such-page/);
  });
});

describe('page metadata', () => {
  const SITE = 'https://docs.bohmian.ai/wyrd';
  type Tag = Record<string, unknown>;
  const title = (head: MetaDescriptor[]) => (head as Tag[]).find((tag) => 'title' in tag)?.title;
  const meta = (head: MetaDescriptor[], key: string) =>
    (head as Tag[]).find((tag) => tag.name === key || tag.property === key)?.content;
  const link = (head: MetaDescriptor[], rel: string) => (head as Tag[]).find((tag) => tag.tagName === 'link' && tag.rel === rel)?.href;
  const structured = (head: MetaDescriptor[]) =>
    ((head as Tag[]).find((tag) => 'script:ld+json' in tag)!['script:ld+json'] as { '@graph': Tag[] })['@graph'];
  const docHead = (slug: string) => docMeta(slug, getEntry(slug)!.metadata);

  it('positioning pages expose canonical metadata', () => {
    const home = landingMeta();
    expect(title(home)).toBe('Wyrd | Real-Time Verification for AI Applications');
    expect(link(home, 'canonical')).toBe(`${SITE}/`);
    expect(meta(home, 'og:url')).toBe(`${SITE}/`);
    expect(meta(home, 'og:type')).toBe('website');
    expect(meta(home, 'og:title')).toBe(title(home));
    expect(meta(home, 'description')).toBeTruthy();
    expect(meta(home, 'og:description')).toBe(meta(home, 'description'));
    expect(meta(home, 'description')).not.toBe(getEntry('get-started/introduction')!.metadata.description);
    expect(structured(home).map((node) => node['@type'])).toEqual(['WebSite', 'SoftwareApplication']);

    const pages = {
      'understand/real-time-verification': 'Real-Time Verification for AI Applications | Wyrd',
      'understand/technical-questions': 'Real-Time Verification: Technical Questions',
      'understand/foundations-of-verification': 'Foundations of AI Verification | Wyrd',
      'build-and-verify/verify/verify-an-agent-workflow': 'Verify an AI agent completed every step | Wyrd'
    };
    for (const [slug, browser] of Object.entries(pages)) {
      const head = docHead(slug);
      const { metadata } = getEntry(slug)!;
      expect(title(head), slug).toBe(browser);
      expect(link(head, 'canonical'), slug).toBe(`${SITE}/${slug}/`);
      expect(link(head, 'alternate')).toBe(`${SITE}/${slug}.md`);
      expect(meta(head, 'og:url')).toBe(`${SITE}/${slug}/`);
      expect(meta(head, 'og:type')).toBe('article');
      expect(meta(head, 'og:site_name')).toBe('Wyrd');
      expect(meta(head, 'og:title')).toBe(title(head));
      expect(meta(head, 'description')).toBe(metadata.description);
      expect(meta(head, 'og:description')).toBe(metadata.description);
      expect(meta(head, 'twitter:card')).toBe('summary_large_image');
      expect(meta(head, 'og:image')).toBe(`${SITE}/og-image.png`);
      expect(meta(head, 'og:image:width')).toBe('1200');
      expect(meta(head, 'og:image:height')).toBe('630');
      expect(meta(head, 'twitter:image')).toBe(`${SITE}/og-image.png`);
      expect(JSON.stringify(head)).not.toMatch(/localhost|127\.0\.0\.1|docs\.test/);
    }
  });

  it('describes a page to search engines as an article at its place in the navigation', () => {
    const slug = 'build-and-verify/verify/verify-an-agent-workflow';
    const [article, crumbs] = structured(docHead(slug));
    // The reader-facing heading stays the frontmatter title; the browser title is its own contract.
    expect(article).toMatchObject({ '@type': 'TechArticle', headline: "Verify an agent's workflow", url: `${SITE}/${slug}/` });
    // Every crumb links to a real page: home, then the page itself.
    expect((crumbs.itemListElement as Tag[]).map(({ name, item }) => ({ name, item }))).toEqual([
      { name: 'Wyrd docs', item: `${SITE}/` },
      { name: "Verify an agent's workflow", item: `${SITE}/${slug}/` }
    ]);
  });

  it('gives every page its own browser title and description', () => {
    const heads = [landingMeta(), ...allSlugs().map(docHead)];
    for (const values of [heads.map(title), heads.map((head) => meta(head, 'description'))]) {
      expect(values.filter((value) => !value)).toEqual([]);
      expect(values.filter((value, i) => values.indexOf(value) !== i)).toEqual([]);
    }
  });

  it('dates an article only from its commit history', () => {
    const at = (updated?: string) => docMeta('x', { title: 'X', pillar: 'wyrd', section: 'Reference', updated });
    expect(meta(at('2026-09-30'), 'article:modified_time')).toBe('2026-09-30');
    expect(JSON.stringify(at())).not.toMatch(/modified_time|dateModified/);
  });

  it('excludes a missing page from search indexes but leaves a transient failure indexable', () => {
    expect(meta(errorMeta(404), 'robots')).toBe('noindex');
    expect(meta(errorMeta(500), 'robots')).toBeUndefined();
  });
});
