import { SITE } from '@/lib/site';

// Every page is public, and crawlers and agents are pointed at the sitemap and
// the machine-readable indexes.
export function loader(): Response {
  const body = `User-agent: *\nAllow: /\n\nSitemap: ${SITE}/sitemap.xml\n# Agents: ${SITE}/llms.txt and ${SITE}/llms-full.txt\n`;
  return new Response(body, { headers: { 'content-type': 'text/plain; charset=utf-8' } });
}
