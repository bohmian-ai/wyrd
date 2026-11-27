import { exploreRum, readRumView, rumExplorerHref, rumWindow, spentBoots as spent, type RumExplored } from '$lib/rum-host';
import type { LayoutLoad } from './$types';

/**
 * The explorer's application and active view. It reads only `app`, `range`
 * and `tab`, so opening or closing a drawer never reruns it. The first paint
 * reuses the server's boot read, also once its URL names the application the
 * boot resolved; a later view change fetches that view alone.
 */
export const load: LayoutLoad = async ({ fetch, params, parent, url }) => {
  const { boot } = await parent();
  const view = readRumView(url.searchParams);
  const first = boot.state;
  let explored: RumExplored;
  let window = boot.window;
  const resolved = boot.explored.application?.name;
  if (!spent.has(boot) && (view.app ?? resolved) === (first.app ?? resolved) && view.range === first.range && view.tab === first.tab) {
    explored = boot.explored;
  } else {
    spent.add(boot);
    window = rumWindow(view.range, Date.now());
    const base = `/t/${encodeURIComponent(params.tenantKey)}`;
    explored = await exploreRum(fetch, rumExplorerHref(base, { app: view.app, tab: view.tab, window }));
  }
  const { application, sessions, errors, performance } = explored;
  return { window, application, sessions, errors, performance };
};
