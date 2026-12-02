import { json } from '@sveltejs/kit';
import { reject } from '$lib/server/auth/session';
import { explore } from '$lib/server/rum-explorer';
import { RUM_READ_KEYS, RUM_TABS } from '$lib/rum-host';
import type { RequestHandler } from './$types';

/**
 * One explorer read as this tenant's browser session, for navigation after
 * the first paint: the named application with exactly the sections the
 * query names (a tab's view, an error group's occurrences, or the open
 * session or error) over the page's own `from`/`to`. The server validates
 * every combination; this never lists applications, so the selector stays
 * as the first paint read it.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const ask = Object.fromEntries(RUM_READ_KEYS.flatMap((key) => (url.searchParams.has(key) ? [[key, url.searchParams.get(key) ?? '']] : [])));
  const tab = RUM_TABS.find((each) => each === ask.tab);
  return json(await explore(session, { ...ask, tab, applications: false }));
};
