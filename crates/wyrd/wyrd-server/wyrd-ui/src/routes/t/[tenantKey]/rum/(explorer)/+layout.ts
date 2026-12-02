import { redirect } from '@sveltejs/kit';
import { exploreRum, readRumView, rumExplorerHref, rumResolved, spentBoots as spent, type RumExplored } from '$lib/rum-host';
import type { LayoutLoad } from './$types';

/**
 * The explorer's application and active view over the URL's window. It
 * reads only the view's keys, so opening or closing an error group or a
 * drawer never reruns it. The first paint reuses the server's boot read,
 * also once its URL names the application the boot resolved; a later view,
 * list page or filter change fetches that view alone. A URL without a
 * window resolves one now and redirects.
 */
export const load: LayoutLoad = async ({ fetch, params, parent, url, untrack }) => {
  const resolved = untrack(() => rumResolved(url, Date.now()));
  if (resolved) redirect(307, resolved);
  const { boot } = await parent();
  const view = readRumView(url.searchParams);
  const first = boot.state;
  const app = boot.explored.application?.name;
  let explored: RumExplored;
  if (!spent.has(boot) && (view.app ?? app) === (first.app ?? app) && view.from === first.from && view.to === first.to && view.tab === first.tab && view.page === first.page && view.cursor === first.cursor) {
    explored = boot.explored;
  } else {
    spent.add(boot);
    const base = `/t/${encodeURIComponent(params.tenantKey)}`;
    const { range: _range, ...ask } = view;
    explored = await exploreRum(fetch, rumExplorerHref(base, ask));
  }
  const { application, sessions, errors, performance } = explored;
  return { view, application, sessions, errors, performance };
};
