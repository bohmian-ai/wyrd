import { exploreRum, readRumGroup, rumExplorerHref, spentBoots as spent } from '$lib/rum-host';
import type { LayoutLoad } from './$types';

/**
 * The open error group's occurrence page. It reads only the group's keys,
 * so opening or closing an occurrence's error never reruns it; a group,
 * occurrence page or view change reads that one page over the view's
 * window, and no group reads nothing.
 */
export const load: LayoutLoad = async ({ fetch, params, parent, url }) => {
  const group = readRumGroup(url.searchParams);
  const { boot, application, view } = await parent();
  const first = boot.state;
  if (!spent.has(boot) && group?.error_type === first.error_type && group?.message === first.message && group?.occurrence_cursor === first.occurrence_cursor) {
    return { group, occurrences: boot.explored.occurrences };
  }
  spent.add(boot);
  if (!application || !group) return { group, occurrences: null };
  const base = `/t/${encodeURIComponent(params.tenantKey)}`;
  const explored = await exploreRum(fetch, rumExplorerHref(base, { app: application.name, from: view.from, to: view.to, ...group }));
  return { group, occurrences: explored.occurrences };
};
