import { json } from '@sveltejs/kit';
import { reject } from '$lib/server/auth/session';
import { explore } from '$lib/server/rum-explorer';
import { RUM_TABS } from '$lib/rum-host';
import type { RequestHandler } from './$types';

/**
 * One explorer read as this tenant's browser session, for navigation after
 * the first paint: the named application with the asked tab's view, or with
 * only the open session or error, over the page's own `from`/`to`. It never
 * lists applications; the selector stays as the first paint read it.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const params = url.searchParams;
  const tab = RUM_TABS.find((each) => each === params.get('tab'));
  return json(
    await explore(session, {
      app: params.get('app') || undefined,
      tab,
      session: params.get('session') || undefined,
      error: params.get('error') || undefined,
      applications: false,
      window: { from: params.get('from') ?? '', to: params.get('to') ?? '' }
    })
  );
};
