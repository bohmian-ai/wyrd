import { fail, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset, AssetAccessList, DashboardExecution } from 'wyrd-ai';
import { act, call, id, read, settle, signedIn } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { dashboardOf, executeBody, ranWith, readSelections, urlRange } from '$lib/dashboards-host';
import type { Actions, PageServerLoad } from './$types';

/**
 * One dashboard as this session in one request: the execution of every panel
 * answers the revision it ran with its definition. The server resolves pinned
 * revisions and the range once, types the URL's `var.*` text by the
 * dashboard's declarations, runs at most four panel reads at a time and merges
 * identical ones, each as this viewer. Only a refused execution reads the
 * definition on its own, so the page can still show what it could not run.
 * The chart picker is read only when editing, through `charts`.
 *
 * The URL is read untracked: the page replaces its range and selections
 * without reloading and runs them through `run`, and Edit, Duplicate, Share
 * and New chart only open on the page, so none of them reads again here.
 * `ran` names the range and selections this execution answers.
 */
export const load: PageServerLoad = async ({ locals, params, url, request, untrack }) => {
  const session = signedIn(locals);
  const search = untrack(() => new URLSearchParams(url.search));
  const variableText = Object.fromEntries([...search].filter(([name]) => name.startsWith('var.')).map(([name, value]) => [name.slice(4), value]));
  const body = executeBody(urlRange(search), readSelections(search, { default_range: { last: '1h' }, panels: [] }));
  const execution = await settle(
    session.api('POST', `/analytics/dashboards/${id(params.id)}/execute`, { ...body, variable_text: variableText }, request.signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as DashboardExecution;
    })
  );
  const loaded = 'problem' in execution ? await settle(read<AnalyticsAsset>(session, `/analytics/assets/${id(params.id)}`)) : execution.asset;
  if (!loaded) return { problem: safeProblem({ code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND' }) };
  if ('problem' in loaded) return { problem: loaded.problem };
  const dashboard = dashboardOf(loaded);
  if (!dashboard) return { problem: safeProblem({ code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND' }) };
  return { asset: loaded, dashboard, execution, ran: ranWith(search) };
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
  /** Show this dashboard on the viewer's own Home; reading it is enough, and it stays the author's to edit. */
  home: (event) =>
    act(event, async (_form, session) => {
      await call(session, 'PUT', '/analytics/home', { dashboard_id: event.params.id });
      return { done: 'Home now shows this dashboard.' };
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
      const response = await call(session, 'POST', `/analytics/assets/${id(event.params.id)}/access`, {
        subject,
        level: text(form, 'level'),
        include_dependencies: form.get('include_dependencies') === 'on'
      });
      return { done: 'Shared. It applies to their next request.', access: (await response.json()) as AssetAccessList };
    }),
  /** Revoke one explicit grant. */
  revoke: (event) =>
    act(event, async (form, session) => {
      const response = await call(session, 'DELETE', `/analytics/assets/${id(event.params.id)}/access/${id(text(form, 'binding_id'))}`);
      return { done: 'Access revoked. It applies to their next request.', access: (await response.json()) as AssetAccessList };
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
