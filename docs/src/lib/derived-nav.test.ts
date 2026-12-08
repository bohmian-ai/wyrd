import { describe, it, expect } from 'vitest';
import { SECTIONS, type DocMetadata } from './content.js';
import { buildNav, firstPage, inPrimaryNav, navGroups, pageTree, type NavEntry } from './derived-nav.js';

// Fixture corpus: the published content tree starts empty and grows one page at
// a time, so navigation behavior is pinned against explicit entries rather than
// whatever pages happen to exist today.
function page(slug: string, meta: Partial<DocMetadata> & Pick<DocMetadata, 'section'>): NavEntry {
  return { slug, meta: { title: slug, pillar: 'wyrd', ...meta } };
}

const corpus: NavEntry[] = [
  page('reference/errors', { title: 'Error codes', section: 'Reference' }),
  page('verify/run', { title: 'Run a verification', section: 'Build and verify', topic: 'Verify' }),
  page('get-started/quickstart', { title: 'Quickstart', section: 'Get started', order: 2 }),
  page('get-started/introduction', { title: 'Introduction', section: 'Get started', order: 1 }),
  page('declare/service', { title: 'Define a service', section: 'Build and verify', topic: 'Declare' }),
  page('get-started/draft', { title: 'Draft', section: 'Get started', draft: true })
];
const nav = buildNav(corpus);
const flat = nav.flatMap((group) => group.items);

describe('published pages define navigation', () => {
  it('builds no sections from an empty corpus', () => {
    expect(buildNav([])).toEqual([]);
  });

  it('never exposes an empty section from the real content tree', () => {
    for (const group of navGroups()) {
      expect(SECTIONS).toContain(group.label);
      expect(group.items.length).toBeGreaterThan(0);
    }
  });

  it('shows only sections with a published page, in the approved order', () => {
    expect(nav.map((group) => group.label)).toEqual(['Get started', 'Build and verify', 'Reference']);
  });

  it('orders pages by frontmatter order, then slug', () => {
    expect(nav[0].items.map((item) => item.label)).toEqual(['Introduction', 'Quickstart']);
  });

  it('nests Build and verify pages under Declare, Observe, Verify topics', () => {
    const build = nav.find((group) => group.label === 'Build and verify')!;
    expect(build.topics.map((topic) => topic.label)).toEqual(['Declare', 'Verify']);
    expect(build.topics[0].items).toEqual([{ label: 'Define a service', path: '/declare/service/' }]);
  });

  it('gives sections without topics one unlabeled page list', () => {
    expect(nav[0].topics.map((topic) => topic.label)).toEqual([undefined]);
  });

  it('keeps draft and Fathom pages out of navigation', () => {
    expect(flat.map((item) => item.label)).not.toContain('Draft');
    expect(inPrimaryNav({ title: 'X', pillar: 'wyrd', section: 'Operate' })).toBe(true);
    expect(inPrimaryNav({ title: 'X', pillar: 'fathom', section: 'Operate' })).toBe(false);
  });

  it('shows draft pages when drafts are enabled for dev', () => {
    const labels = buildNav(corpus, true).flatMap((group) => group.items.map((item) => item.label));
    expect(labels).toContain('Draft');
  });
});

// The sidebar and the previous/next pager both read this tree, so its shape
// and order are the navigation a reader gets.
describe('pageTree', () => {
  it('nests pages under section folders, and topics under Build and verify, in sidebar order', () => {
    const page = (name: string, url: string) => ({ type: 'page', name, url });
    expect(pageTree(nav).children).toEqual([
      {
        type: 'folder',
        name: 'Get started',
        children: [page('Introduction', '/get-started/introduction/'), page('Quickstart', '/get-started/quickstart/')]
      },
      {
        type: 'folder',
        name: 'Build and verify',
        children: [
          { type: 'folder', name: 'Declare', children: [page('Define a service', '/declare/service/')] },
          { type: 'folder', name: 'Verify', children: [page('Run a verification', '/verify/run/')] }
        ]
      },
      { type: 'folder', name: 'Reference', children: [page('Error codes', '/reference/errors/')] }
    ]);
  });
});

describe('firstPage', () => {
  it('returns the first published page of a section', () => {
    expect(firstPage('Get started', nav)).toEqual({ label: 'Introduction', path: '/get-started/introduction/' });
  });

  it('returns undefined for a section with no published page', () => {
    expect(firstPage('Operate', nav)).toBeUndefined();
  });
});
