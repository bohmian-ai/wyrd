import { createSearchAPI } from 'fumadocs-core/search/server';
import { allSlugs, getEntry, loadPage } from '@/lib/content';

// The search index, built once and shipped as a static file: every published
// page (drafts excluded, planned products included) with its headings and
// text. URLs are base-free; the router adds the deploy base on navigation.
export async function loader(): Promise<Response> {
  const indexes = await Promise.all(
    allSlugs().map(async (slug) => {
      const { metadata } = getEntry(slug)!;
      const { structuredData } = await loadPage(slug);
      return { id: slug, title: metadata.title, description: metadata.description, url: `/${slug}/`, structuredData };
    })
  );
  return createSearchAPI('advanced', { language: 'english', indexes }).staticGET();
}
