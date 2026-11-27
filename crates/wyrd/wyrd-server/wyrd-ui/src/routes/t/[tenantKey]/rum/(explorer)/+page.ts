import { exploreRum, readRum, readRumDrawer, rumExplorerHref, spentBoots as spent } from '$lib/rum-host';
import type { PageLoad } from './$types';

/**
 * The open session timeline or error. It reruns only when `session` or
 * `error` change (or the view below it does): closing a drawer reads
 * nothing, and opening one reads only that detail over the view's window.
 */
export const load: PageLoad = async ({ fetch, params, parent, url }) => {
  const drawer = readRumDrawer(url.searchParams);
  const { boot, application, window } = await parent();
  const state = readRum(url.searchParams);
  const first = boot.state;
  if (!spent.has(boot) && drawer.session === first.session && drawer.error === first.error) {
    return { state, timeline: boot.explored.timeline, error: boot.explored.error };
  }
  spent.add(boot);
  if (!application || (!drawer.session && !drawer.error)) return { state, timeline: null, error: null };
  const base = `/t/${encodeURIComponent(params.tenantKey)}`;
  const explored = await exploreRum(fetch, rumExplorerHref(base, { app: application.name, ...drawer, window }));
  return { state, timeline: explored.timeline, error: explored.error };
};
