import { use } from 'react';
import { DocsLayout } from 'fumadocs-ui/layouts/docs';
import { DocsBody, DocsDescription, DocsPage, DocsTitle } from 'fumadocs-ui/layouts/docs/page';
import type { Route } from './+types/docs';
import { PageActions, PageUpdated } from '@/lib/components/PageActions';
import { FooterNav, layoutOptions, NotFound } from '@/lib/components/Shell';
import { getEntry, loadedPage, loadPage, type DocMetadata } from '@/lib/content';
import { pageTree } from '@/lib/derived-nav';
import { mdxComponents } from '@/lib/mdx/components';
import { docMeta, notFoundMeta } from '@/lib/seo';

// One content page: the sidebar, the article with its on-page contents and
// pager, and the page's head metadata. A slug with no published page (a typo,
// or a draft in a production build) renders the not-found page instead.
//
// Each page body is its own chunk. Both loaders wait for the requested page's
// chunk before the route renders, so the prerendered HTML holds the full
// article and a navigation swaps pages only once the next one is ready.

const slugOf = (splat: string | undefined) => (splat ?? '').replace(/\/+$/, '');

async function preload(slug: string): Promise<null> {
  if (getEntry(slug)) await loadPage(slug);
  return null;
}

export const loader = ({ params }: Route.LoaderArgs) => preload(slugOf(params['*']));
export const clientLoader = ({ params }: Route.ClientLoaderArgs) => preload(slugOf(params['*']));

export function meta({ params }: Route.MetaArgs) {
  const slug = slugOf(params['*']);
  const entry = getEntry(slug);
  return entry ? docMeta(slug, entry.metadata) : notFoundMeta();
}

function Article({ slug, metadata }: { slug: string; metadata: DocMetadata }) {
  // Already loaded on the server and after a navigation. On first load the
  // browser has the server's HTML but not the chunk yet: `use` suspends, and
  // React keeps that HTML in place until the chunk arrives. No Suspense
  // boundary wraps this: one would make the prerender stream the article as a
  // hidden fragment swapped in by script instead of plain HTML.
  const { default: Content, toc } = loadedPage(slug) ?? use(loadPage(slug));
  return (
    <DocsPage toc={toc}>
      <DocsTitle id="content">{metadata.title}</DocsTitle>
      {metadata.description && <DocsDescription>{metadata.description}</DocsDescription>}
      <PageActions slug={slug} />
      <DocsBody>
        <Content components={mdxComponents} />
      </DocsBody>
      {metadata.updated && <PageUpdated date={metadata.updated} />}
    </DocsPage>
  );
}

export default function Docs({ params }: Route.ComponentProps) {
  const slug = slugOf(params['*']);
  const entry = getEntry(slug);
  if (!entry) return <NotFound message="No page is published at this address." />;

  return (
    <DocsLayout {...layoutOptions()} tree={pageTree()} sidebar={{ footer: <FooterNav /> }}>
      <Article slug={slug} metadata={entry.metadata} />
    </DocsLayout>
  );
}
