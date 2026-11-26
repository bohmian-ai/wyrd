import { fail, isHttpError, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset, AnalyticsAssetList, AssetAccessList, DashboardExecution } from 'wyrd-ai';
import { act, call, id, read, signedIn } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem, type WyrdProblem } from '$lib/server/problem';
import { dashboardOf, executeBody, ranWith, readSelections, urlRange, type Selections } from '$lib/dashboards-host';
import type { Actions, PageServerLoad } from './$types';

/** A refused read as its safe problem; anything else is rethrown. */
async function settle<T>(read: Promise<T>): Promise<T | { problem: WyrdProblem }> {
  try {
    return await read;
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { problem: safeProblem(cause) };
  }
}

/**
 * One dashboard as this session: its current revision, one execution of every
 * panel and the charts the picker offers, read concurrently. The execution is
 * one request; the server resolves pinned revisions and the range once, runs
 * at most four panel reads at a time and merges identical ones, each as this
 * viewer. Variables selected in the URL need the declarations to be typed, so
 * only then does the execution wait for the definition; otherwise all three
 * start together.
 *
 * The URL is read untracked: the page replaces its range and selections
 * without reloading and runs them through `run`, and Edit, Duplicate, Share
 * and New chart only open on the page, so none of them reads again here.
 * `ran` names the range and selections this execution answers.
 */
export const load: PageServerLoad = async ({ locals, params, url, request, untrack }) => {
  const session = signedIn(locals);
  const path = `/analytics/assets/${id(params.id)}`;
  const search = untrack(() => new URLSearchParams(url.search));
  const range = urlRange(search);
  const asset = settle(read<AnalyticsAsset>(session, path));
  const execute = (selections: Selections) =>
    settle(
      session.api('POST', `/analytics/dashboards/${id(params.id)}/execute`, executeBody(range, selections), request.signal).then(async (response) => {
        if (!response.ok) reject(await upstreamProblem(response));
        return (await response.json()) as DashboardExecution;
      })
    );
  const charts = settle(read<AnalyticsAssetList>(session, '/analytics/assets?kind=chart'));
  const typedLater = [...search.keys()].some((key) => key.startsWith('var.'));
  const early = typedLater ? undefined : execute(readSelections(search, { default_range: { last: '1h' }, panels: [] }));
  const [loaded, chartList] = await Promise.all([asset, charts]);
  if ('problem' in loaded) return { problem: loaded.problem };
  const dashboard = dashboardOf(loaded);
  if (!dashboard) return { problem: safeProblem({ code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND' }) };
  const execution = await (early ?? execute(readSelections(search, dashboard)));
  return {
    asset: loaded,
    dashboard,
    execution,
    ran: ranWith(search),
    charts: 'problem' in chartList ? [] : chartList.assets.filter((chart) => !chart.archived_at)
  };
};

/** One required form field, trimmed. */
const text = (form: FormData, name: string) => String(form.get(name) ?? '').trim();

export const actions: Actions = {
  /** Save the draft as a new revision on top of the revision it was edited from; a stale base returns the current revision and saves nothing. */
  save: (event) =>
    act(event, async (form, session) => {
      let definition: unknown;
      try {
        definition = JSON.parse(text(form, 'definition'));
      } catch {
        return fail(400, { problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) });
      }
      await call(session, 'PUT', `/analytics/assets/${id(event.params.id)}`, {
        base_revision: Number(text(form, 'base_revision')),
        title: text(form, 'title'),
        ...(text(form, 'description') ? { description: text(form, 'description') } : {}),
        definition: { kind: 'dashboard', spec: definition }
      });
      return { done: 'Saved as a new revision.' };
    }),
  /** Copy the current revision into a new private dashboard and open it. */
  duplicate: (event) =>
    act(event, async (form, session) => {
      const copy = (await (await call(session, 'POST', `/analytics/assets/${id(event.params.id)}/copy`, { title: text(form, 'title') })).json()) as AnalyticsAsset;
      redirect(303, `${event.url.pathname.replace(/[^/]+$/, '')}${encodeURIComponent(copy.summary.id)}`);
    }),
  /** Archive the dashboard; it stays readable and listed with archived ones. */
  archive: (event) =>
    act(event, async (_form, session) => {
      await call(session, 'POST', `/analytics/assets/${id(event.params.id)}/archive`);
      return { done: 'Archived. It can no longer be placed anywhere new.' };
    }),
  /** Share the dashboard with one account or group; a private chart it pins refuses the share unless included. */
  grant: (event) =>
    act(event, async (form, session) => {
      const kind = text(form, 'kind');
      const subject = kind === 'group' ? { group: { id: text(form, 'subject') } } : { principal: { id: text(form, 'subject'), kind } };
      await call(session, 'POST', `/analytics/assets/${id(event.params.id)}/access`, {
        subject,
        level: text(form, 'level'),
        include_dependencies: form.get('include_dependencies') === 'on'
      });
      return { done: 'Shared. It applies to their next request.', access: await read<AssetAccessList>(session, `/analytics/assets/${id(event.params.id)}/access`) };
    }),
  /** Revoke one explicit grant. */
  revoke: (event) =>
    act(event, async (form, session) => {
      await call(session, 'DELETE', `/analytics/assets/${id(event.params.id)}/access/${id(text(form, 'binding_id'))}`);
      return { done: 'Access revoked. It applies to their next request.', access: await read<AssetAccessList>(session, `/analytics/assets/${id(event.params.id)}/access`) };
    }),
  /** Save a new library chart; the editor then places it in the draft at revision 1. */
  chart: (event) =>
    act(event, async (form, session) => {
      let spec: unknown;
      try {
        spec = JSON.parse(text(form, 'chart'));
      } catch {
        return fail(400, { problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) });
      }
      const created = (await (await call(session, 'POST', '/analytics/assets', { title: text(form, 'title'), definition: { kind: 'chart', spec } })).json()) as AnalyticsAsset;
      return { chart: { id: created.summary.id, revision: created.revision, title: created.title } };
    })
};
