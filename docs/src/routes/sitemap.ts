import { allSlugs, getEntry } from '@/lib/content';
import { sitemapXml } from '@/lib/seo';

// The sitemap advertises exactly the pages a production build serves: the
// landing, then every published content page (allSlugs drops drafts), with its
// last commit date when it has one.
export function loader(): Response {
  const pages = [{ path: '/' }, ...allSlugs().filter(Boolean).map((slug) => ({ path: `/${slug}/`, updated: getEntry(slug)?.metadata.updated }))];
  return new Response(sitemapXml(pages), { headers: { 'content-type': 'application/xml; charset=utf-8' } });
}
