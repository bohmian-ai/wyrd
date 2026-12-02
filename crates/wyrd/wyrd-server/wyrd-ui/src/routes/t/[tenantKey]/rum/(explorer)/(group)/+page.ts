import { exploreRum, readRumDrawer, rumExplorerHref, spentBoots as spent } from '$lib/rum-host';
import type { PageLoad } from './$types';

/**
 * The open session timeline page or error. It reruns only when the drawer's
 * keys change (or a load above it does): closing a drawer reads nothing, and
 * opening one reads only that detail over the view's window.
 */
export const load: PageLoad = async ({ fetch, params, parent, url }) => {
  const drawer = readRumDrawer(url.searchParams);
  const { boot, application, view } = await parent();
  const first = boot.state;
  if (!spent.has(boot) && drawer.session === first.session && drawer.event_cursor === first.event_cursor && drawer.error === first.error) {
    return { drawer, timeline: boot.explored.timeline, error: boot.explored.error };
  }
  spent.add(boot);
  if (!application || (!drawer.session && !drawer.error)) return { drawer, timeline: null, error: null };
  const base = `/t/${encodeURIComponent(params.tenantKey)}`;
  const explored = await exploreRum(fetch, rumExplorerHref(base, { app: application.name, from: view.from, to: view.to, ...drawer }));
  return { drawer, timeline: explored.timeline, error: explored.error };
};
