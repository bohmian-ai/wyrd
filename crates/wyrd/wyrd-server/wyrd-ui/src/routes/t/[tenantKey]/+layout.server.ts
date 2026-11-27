import { reject, sessions } from '$lib/server/auth/session';
import { browserSessions, type BrowserSession } from '$lib/server/auth/browser-sessions';
import { currentProfile } from '$lib/server/profile';
import type { LayoutServerLoad } from './$types';

/**
 * The name block's person: display name, else username, else email, with the
 * email as the second line. Read from the caller's own `/me`, which refuses a
 * principal that is not a User: one signed in with its API key shows as that,
 * never as its id. The read is shared with a page reading the same profile.
 */
async function identity(locals: App.Locals, browser: BrowserSession) {
  const read = await currentProfile(locals, browser);
  if (!read.ok) return read.problem.status === 403 ? { name: 'API key', email: null } : null;
  const me = read.profile;
  const name = me.display_name ?? me.username ?? me.email;
  return name ? { name, email: me.email } : null;
}

export const load: LayoutServerLoad = async ({ locals, cookies, url, untrack }) => {
  if (!locals.tenant) reject('unauthenticated');
  const { key, name } = locals.tenant.tenant;
  const browser = locals.browserSession;
  const [session, me] = locals.session
    ? [sessions.metadata(locals.session), null]
    : browser
      ? await Promise.all([
          // Only the origin is read, so navigating within the tenant reuses this enumeration.
          browserSessions.metadata(browser, untrack(() => new URL(url.origin)), cookies),
          identity(locals, browser)
        ])
      : reject('unauthenticated');
  return { session, me, tenant: { key, name } };
};
