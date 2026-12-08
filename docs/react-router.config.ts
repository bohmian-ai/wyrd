import type { Config } from '@react-router/dev/config';
import { BASE } from './site.js';
import { publishedPages } from './src/lib/mdx/pages.js';

// A fully static site: no server at runtime, every route rendered to HTML at
// build time. The prerender list is the landing, the not-found page, the
// crawl and search files, and one path per published content page, so a draft
// is never built and a published page is never missed for want of a link.
export default {
  appDirectory: 'src',
  // GitHub Pages serves the site under BASE (docs/site.js); vite.config.ts
  // sets the matching asset base.
  basename: `${BASE}/`,
  // Prerender every published route to static HTML at build time; finalize_build.mjs
  // removes build/server so only static files ship to GitHub Pages.
  ssr: true,
  // Static hosts have no /__manifest endpoint; embed the full route manifest.
  routeDiscovery: { mode: 'initial' },
  prerender: () => [
    '/',
    '/404',
    '/sitemap.xml',
    '/robots.txt',
    '/search.json',
    ...publishedPages().map((page) => `/${page.slug}/`)
  ]
} satisfies Config;
