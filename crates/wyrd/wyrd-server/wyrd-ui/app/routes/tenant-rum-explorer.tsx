import type { LoaderFunctionArgs } from 'react-router';
import { explore } from '$lib/server/rum-explorer';
import { RUM_READ_KEYS, RUM_TABS } from '$lib/rum-host';
import { requireApiSession } from '~/server/session';

/**
 * One explorer read as this tenant's browser session, for navigation after
 * the first paint: the named application with exactly the sections the
 * query names (a tab's view, an error group's occurrences, or the open
 * session or error) over the page's own `from`/`to`. The server validates
 * every combination; this never lists applications, so the selector stays
 * as the first paint read it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const search = new URL(request.url).searchParams;
  const ask = Object.fromEntries(RUM_READ_KEYS.flatMap((key) => (search.has(key) ? [[key, search.get(key) ?? '']] : [])));
  const tab = RUM_TABS.find((each) => each === ask.tab);
  return Response.json(await explore(session, { ...ask, tab, applications: false }));
}
