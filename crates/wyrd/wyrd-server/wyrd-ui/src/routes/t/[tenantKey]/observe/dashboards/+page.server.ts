import { isHttpError, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset, AnalyticsAssetList } from 'wyrd-ai';
import { act, call, read, signedIn } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

/**
 * Observe → Dashboards: the dashboards this session may read, most recently
 * saved first, in one Postgres-backed list read. Nothing here reads Bifrost.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  const session = signedIn(locals);
  const archived = url.searchParams.get('archived') === '1';
  try {
    const list = await read<AnalyticsAssetList>(session, `/analytics/assets?kind=dashboard${archived ? '&include_archived=true' : ''}`);
    return { archived, dashboards: list.assets, problem: undefined };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { archived, dashboards: [], problem: safeProblem(cause) };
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
