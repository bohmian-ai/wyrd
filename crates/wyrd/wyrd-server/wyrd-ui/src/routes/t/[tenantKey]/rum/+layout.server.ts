import { redirect } from '@sveltejs/kit';
import { reject } from '$lib/server/auth/session';
import { explore } from '$lib/server/rum-explorer';
import { readRum, rumResolved } from '$lib/rum-host';
import type { LayoutServerLoad } from './$types';

/**
 * The Browser explorer's first paint as this session. A URL without an
 * absolute window first resolves its range at this instant and redirects,
 * so reload, Back and every later page, tab and drill-down share that
 * window. Then one server read returns the application selector's first
 * page, the URL's application (or the tenant's first), its view, its error
 * group's occurrences and the open session or error. The URL is read
 * untracked, so later navigation never reruns this load or rereads the
 * selector; the explorer's own loads reuse `boot` for the URL it was read
 * for and fetch only what a later navigation changes.
 */
export const load: LayoutServerLoad = async ({ locals, url, untrack }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const resolved = untrack(() => rumResolved(url, Date.now()));
  if (resolved) redirect(307, resolved);
  const state = untrack(() => readRum(url.searchParams));
  const { range: _range, ...ask } = state;
  const explored = await explore(session, { ...ask, applications: true });
  return { applications: explored.applications!, boot: { state, explored } };
};
