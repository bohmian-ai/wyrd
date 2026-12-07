import type { MetaDescriptor } from 'react-router';
import type { DocMetadata } from './content.js';
import { GITHUB_URL, SITE } from './site.js';

// The one owner of page-level head metadata and crawl files: browser title,
// description, canonical URL on the production site, Open Graph and Twitter
// tags, structured data, and the sitemap. Paths are base-free ('/' or
// '/section/page/'); dates are commit dates.

export const LANDING_TITLE = 'Wyrd | Real-Time Verification for AI Applications';
export const LANDING_DESCRIPTION =
  'Open-source real-time verification for AI applications: check a proposed action against declared requirements, get an evidence-backed verdict in time to act, and keep the evidence.';

// public/og-image.png, 1200x630.
const OG_IMAGE = `${SITE}/og-image.png`;

type Head = { title: string; description?: string; path: string; type: 'website' | 'article'; updated?: string };

function head({ title, description, path, type, updated }: Head): MetaDescriptor[] {
  const url = `${SITE}${path}`;
  return [
    { title },
    ...(description ? [{ name: 'description', content: description }, { property: 'og:description', content: description }, { name: 'twitter:description', content: description }] : []),
    { tagName: 'link', rel: 'canonical', href: url },
    { property: 'og:type', content: type },
    { property: 'og:site_name', content: 'Wyrd' },
    { property: 'og:title', content: title },
    { property: 'og:url', content: url },
    ...(updated ? [{ property: 'article:modified_time', content: updated }] : []),
    { property: 'og:image', content: OG_IMAGE },
    { property: 'og:image:width', content: '1200' },
    { property: 'og:image:height', content: '630' },
    { name: 'twitter:card', content: 'summary_large_image' },
    { name: 'twitter:image', content: OG_IMAGE },
    { name: 'twitter:title', content: title }
  ];
}

/** Head tags for the landing page, with WebSite and SoftwareApplication data. */
export function landingMeta(): MetaDescriptor[] {
  return [
    ...head({ title: LANDING_TITLE, description: LANDING_DESCRIPTION, path: '/', type: 'website' }),
    {
      'script:ld+json': {
        '@context': 'https://schema.org',
        '@graph': [
          { '@type': 'WebSite', name: 'Wyrd', url: `${SITE}/`, description: LANDING_DESCRIPTION },
          {
            '@type': 'SoftwareApplication',
            name: 'Wyrd',
            applicationCategory: 'DeveloperApplication',
            operatingSystem: 'macOS, Linux',
            softwareVersion: __WYRD_VERSION__,
            description: LANDING_DESCRIPTION,
            url: `${SITE}/`,
            codeRepository: GITHUB_URL,
            offers: { '@type': 'Offer', price: '0', priceCurrency: 'USD' }
          }
        ]
      }
    }
  ];
}

/**
 * Head tags for a content page: its canonical URL, social tags, the link to
 * its plain-Markdown twin, and TechArticle and BreadcrumbList data. The
 * breadcrumb is home then the page: a section has no page of its own, and
 * every crumb before the last must link to one.
 */
export function docMeta(slug: string, meta: DocMetadata): MetaDescriptor[] {
  const path = `/${slug}/`;
  const url = `${SITE}${path}`;
  const title = meta.browserTitle ?? `${meta.title} | Wyrd`;
  return [
    ...head({ title, description: meta.description, path, type: 'article', updated: meta.updated }),
    { tagName: 'link', rel: 'alternate', type: 'text/markdown', href: `${SITE}/${slug}.md` },
    {
      'script:ld+json': {
        '@context': 'https://schema.org',
        '@graph': [
          {
            '@type': 'TechArticle',
            headline: meta.title,
            ...(meta.description ? { description: meta.description } : {}),
            ...(meta.updated ? { dateModified: meta.updated } : {}),
            url,
            mainEntityOfPage: url,
            isPartOf: { '@type': 'WebSite', name: 'Wyrd', url: `${SITE}/` },
            publisher: { '@type': 'Organization', name: 'Bohmian' }
          },
          {
            '@type': 'BreadcrumbList',
            itemListElement: [
              { name: 'Wyrd docs', item: `${SITE}/` },
              { name: meta.title, item: url }
            ].map((crumb, i) => ({ '@type': 'ListItem', position: i + 1, ...crumb }))
          }
        ]
      }
    }
  ];
}

/** Head tags for a miss: titled, and kept out of search indexes. */
export function notFoundMeta(): MetaDescriptor[] {
  return [{ title: '404 | Wyrd' }, { name: 'robots', content: 'noindex' }];
}

/**
 * Head tags for a failed render. Only a real miss is excluded from search
 * indexes: a transient failure, such as a module that fails to load during
 * hydration, must not deindex a valid URL.
 */
export function errorMeta(status: number): MetaDescriptor[] {
  return status === 404 ? notFoundMeta() : [{ title: `${status} | Wyrd` }];
}

/**
 * The sitemap for exactly the given pages, as absolute URLs on the production
 * site, each with its last commit date when it has one.
 */
export function sitemapXml(pages: { path: string; updated?: string }[]): string {
  const urls = pages.map(({ path, updated }) => `<url><loc>${SITE}${path}</loc>${updated ? `<lastmod>${updated}</lastmod>` : ''}</url>`);
  return `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls.join('\n')}\n</urlset>\n`;
}
