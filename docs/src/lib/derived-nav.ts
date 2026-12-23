// Frontmatter-driven nav derivation. Reads validated entries from content.ts,
// keeps the published pages, and arranges them by the approved section and
// topic order. Sections appear only once they hold a published page, so the
// sidebar, pager, and shell links never point at an empty destination.

import type { Folder, Item, Root } from 'fumadocs-core/page-tree';
import type { DocMetadata, Section } from './content.js';
import { SECTIONS, TOPICS, allSlugs, getEntry } from './content.js';

export type NavItem = { label: string; path: string };
// A topic subhead inside a section; `label` is undefined for sections without
// topics, whose pages form one unlabeled list.
export type NavTopic = { label?: string; items: NavItem[] };
export type NavGroup = { label: Section; topics: NavTopic[]; items: NavItem[] };
export type NavEntry = { slug: string; meta: DocMetadata };

// Planned products are reachable by URL and search, but never sit in primary
// navigation beside shipped tasks.
// Drafts join navigation only when `drafts` is set, which the dev server does.
export function inPrimaryNav(meta: DocMetadata, drafts = false): boolean {
  return (drafts || !meta.draft) && meta.pillar !== 'fathom';
}

// Convert a content slug to a base-free site path. Empty slug → root '/';
// all others get a leading and trailing slash for canonical form. The router
// adds the deploy base, so paths here never carry it.
export function slugToPath(slug: string): string {
  return slug === '' ? '/' : `/${slug}/`;
}

// Arrange entries into sections (approved order), topics (approved order), and
// pages (frontmatter `order`, then slug by code point, as generate_llms_txt.py
// sorts). Pure, so the shape is testable
// against a fixture corpus independent of the pages published today.
export function buildNav(entries: NavEntry[], drafts = false): NavGroup[] {
  const rank = (a: NavEntry, b: NavEntry) =>
    (a.meta.order ?? Infinity) - (b.meta.order ?? Infinity) || (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0);
  const published = entries.filter(({ meta }) => inPrimaryNav(meta, drafts)).sort(rank);

  const groups: NavGroup[] = [];
  for (const section of SECTIONS) {
    const inSection = published.filter(({ meta }) => meta.section === section);
    if (inSection.length === 0) continue;
    const topics = (TOPICS[section] ?? [undefined])
      .map((label) => ({
        label,
        items: inSection
          .filter(({ meta }) => meta.topic === label)
          .map(({ slug, meta }) => ({ label: meta.title, path: slugToPath(slug) }))
      }))
      .filter((topic) => topic.items.length > 0);
    groups.push({ label: section, topics, items: topics.flatMap((topic) => topic.items) });
  }
  return groups;
}

// Lazily computed and memoized: the first build waits for first access, after
// content.ts has finished evaluating its content glob.
let cache: NavGroup[] | undefined;

// Navigation for the published content: ordered sections with their pages.
// The dev server also shows drafts so they can be reviewed in place.
export function navGroups(): NavGroup[] {
  return (cache ??= buildNav(
    allSlugs().map((slug) => ({ slug, meta: getEntry(slug)!.metadata })),
    import.meta.env?.DEV ?? false
  ));
}

// The sidebar as a Fumadocs page tree: each section is a collapsible folder,
// and Build and verify's topics are folders inside it. The layout opens the
// folder holding the current page and derives the previous/next pager from
// this order, so the sidebar, the pager, and llms.txt always agree.
export function pageTree(nav = navGroups()): Root {
  const page = (item: NavItem): Item => ({ type: 'page', name: item.label, url: item.path });
  return {
    name: 'Wyrd docs',
    children: nav.map(
      (group): Folder => ({
        type: 'folder',
        name: group.label,
        children: group.topics.flatMap<Folder | Item>((topic) =>
          topic.label ? [{ type: 'folder', name: topic.label, children: topic.items.map(page) }] : topic.items.map(page)
        )
      })
    )
  };
}

// First published page of a section, or undefined while the section is empty.
// Shell and landing links resolve through this so they never outrun content.
export function firstPage(section: Section, nav = navGroups()): NavItem | undefined {
  return nav.find((group) => group.label === section)?.items[0];
}
