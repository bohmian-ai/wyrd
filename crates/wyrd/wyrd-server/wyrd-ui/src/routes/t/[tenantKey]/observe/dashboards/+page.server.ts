import { isHttpError, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset, AnalyticsAssetList } from 'wyrd-ai';
import { act, call, read, signedIn } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

/**
 * Observe → Dashboards: one page of the dashboards this session may read,
 * most recently saved first, in one Postgres-backed list read; `after` names
 * where the page starts. Nothing here reads Bifrost.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  const session = signedIn(locals);
  const archived = url.searchParams.get('archived') === '1';
  const after = url.searchParams.get('after');
  const query = new URLSearchParams({ kind: 'dashboard', ...(archived ? { include_archived: 'true' } : {}), ...(after ? { after } : {}) });
  try {
    const list = await read<AnalyticsAssetList>(session, `/analytics/assets?${query}`);
    return { archived, dashboards: list.assets, next: list.next_cursor, problem: undefined };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { archived, dashboards: [], next: undefined, problem: safeProblem(cause) };
  }
};

export const actions: Actions = {
  /** Save an empty private dashboard at revision 1 and open it for editing. */
  create: (event) =>
    act(event, async (form, session) => {
      const title = String(form.get('title') ?? '').trim();
      const created = (await (
        await call(session, 'POST', '/analytics/assets', { title, definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, panels: [] } } })
      ).json()) as AnalyticsAsset;
      redirect(303, `${event.url.pathname}/${encodeURIComponent(created.summary.id)}?edit=1`);
    })
};
