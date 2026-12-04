import { redirect } from 'react-router';
import { browserSessions, type BrowserSession } from '$lib/server/auth/browser-sessions';
import { createCookieJar } from './cookies';

/**
 * Resolve the tenant's live `BrowserSession` from the incoming Request cookies.
 * Redirects to `/t/:tenantKey/login` when unauthenticated.
 */
export async function requireTenantSession(
  tenantKey: string,
  request: Request
): Promise<{ session: BrowserSession; url: URL; jar: ReturnType<typeof createCookieJar> }> {
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  const session = await browserSessions.read(tenantKey, url, jar.cookies);
  if (!session) {
    throw redirect(`/t/${encodeURIComponent(tenantKey)}/login`);
  }
  return { session, url, jar };
}
