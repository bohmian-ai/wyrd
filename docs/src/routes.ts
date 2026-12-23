import { index, route, type RouteConfig } from '@react-router/dev/routes';

// The whole site: the landing, the crawl and search files, the not-found page
// the host serves for a miss, and one catch-all that renders a content page by
// its slug.
export default [
  index('routes/home.tsx'),
  route('404', 'routes/not-found.tsx'),
  route('sitemap.xml', 'routes/sitemap.ts'),
  route('robots.txt', 'routes/robots.ts'),
  route('search.json', 'routes/search.ts'),
  route('*', 'routes/docs.tsx')
] satisfies RouteConfig;
