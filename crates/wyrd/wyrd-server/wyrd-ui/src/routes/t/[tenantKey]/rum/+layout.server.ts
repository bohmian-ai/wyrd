import { reject } from '$lib/server/auth/session';
import { explore } from '$lib/server/rum-explorer';
import { readRum, rumWindow } from '$lib/rum-host';
import type { LayoutServerLoad } from './$types';

/**
 * The Browser explorer's first paint as this session: one server read
 * returns the application selector's first page, the URL's application
 * (or the tenant's first), its view and the open session or error. The URL
 * is read untracked, so later view and drawer changes never rerun this load
 * or reread the selector; the explorer's own loads reuse `boot` for the URL
 * it was read for and fetch only what a later navigation changes.
 */
export const load: LayoutServerLoad = async ({ locals, url, untrack }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = untrack(() => readRum(url.searchParams));
  const window = rumWindow(state.range, Date.now());
  const explored = await explore(session, { ...state, window, applications: true });
  return { applications: explored.applications!, boot: { state, window, explored } };
};
