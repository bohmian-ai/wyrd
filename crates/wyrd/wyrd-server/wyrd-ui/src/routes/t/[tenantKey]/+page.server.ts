import { bucketFor, bucketWidth, failed, loadPanel, resolveRange, verifierLabels, type Loaded, type RecordTableProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import type { AnalyticsAsset, AnalyticsHome, CardTypes, DashboardExecution } from 'wyrd-ai';
import { fail } from '@sveltejs/kit';
import { HOME_FAILURES, HOME_RANGE, HOME_STARTERS, readServices, readTrends } from '$lib/overview';
import { RANGES, dashboardOf } from '$lib/dashboards-host';
import { act, call, id, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

/** The columns Home's failed-execution list shows. */
const FAILURE_COLUMNS = ['recorded_at', 'execution_id', 'verifier_card_uid', 'subject_kind', 'subject_name', 'subject_version', 'service_name', 'status', 'verdict'];

/** One `/v1` call answered as JSON, or its refusal as the safe problem. */
const api = <T>(session: BrowserSession, method: string, path: string, body: unknown, signal: AbortSignal) =>
  settle(
    session.api(method, path, body, signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as T;
    })
  );

/**
 * Home for this tenant's viewer over one range, `last` from the URL or the
 * last six hours. Four reads start at once and each starts its own
 * dependent read as soon as it answers, never waiting for the others: the
 * viewer's Home selection, then its dashboard's execution (the two starter
 * charts when nothing is selected, none for a saved empty layout); the ten
 * newest failed executions, then one lookup naming their Verifiers; the
 * twelve observed Services, then one trend read of exactly those names; and
 * the Card inventory. An empty list skips its dependent read. A refused or
 * failed read is its own section's state. A session without a server client
 * (local development sign-in) reads nothing.
 */
export const load: PageServerLoad = async ({ locals, request, url }) => {
  const session = locals.browserSession;
  if (!session) return { home: undefined };
  const signal = request.signal;
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal };
  const now = Date.now();
  const picked = url.searchParams.get('last');
  const last = picked && (RANGES as readonly string[]).includes(picked) ? picked : HOME_RANGE;
  const range = resolveRange({ last }, now);
  const selections = { range };

  const charts = api<AnalyticsHome>(session, 'GET', '/analytics/home', undefined, signal).then(async (home) => {
    if ('problem' in home) return { selected: home };
    if (!home.dashboard) return { selected: home, execution: await api<DashboardExecution>(session, 'POST', '/analytics/dashboards/execute', { definition: HOME_STARTERS, selections }, signal) };
    // A saved empty layout stays empty: there is nothing to run, and the starters never stand in for it.
    if (!dashboardOf(home.dashboard)?.panels.length) return { selected: home };
    return { selected: home, execution: await api<DashboardExecution>(session, 'POST', `/analytics/dashboards/${id(home.dashboard.summary.id)}/execute`, { selections }, signal) };
  });
  const failures = (
    loadPanel('RecordTable', { signal: 'executions', where: [{ column: 'verdict', value: 'failed' }], columns: FAILURE_COLUMNS, limit: HOME_FAILURES }, { ...context, range }) as Promise<RecordTableProps>
  ).then(async (table) => {
    if (table.result.state !== 'populated') return { table, labels: {} };
    const { columns, rows } = table.result.data.rows;
    const at = columns.findIndex((column) => column.name === 'verifier_card_uid');
    return { table, labels: await verifierLabels(rows.slice(0, HOME_FAILURES).map((row) => row[at]), context) };
  });
  const summary = readServices(context, range);
  const trends = summary.then((read) =>
    read.state === 'populated'
      ? readTrends(
          context,
          range,
          { interval: bucketFor(range), width: bucketWidth(range) },
          read.data.map((each) => each.service_name)
        )
      : undefined
  );
  const inventory = context.executor.run([{ op: 'cards.inventory' }], signal).then(([read]): Loaded<CardTypes.CardInventoryResponse> => (read.ok ? { state: 'populated', data: read.value } : failed(read.problem)));

  const checked = new Date(now).toISOString();
  // Stream each section independently on GET so completed sections render while slower reads are still pending;
  // a form post renders settled so the action's status stays intact.
  if (request.method === 'GET') {
    return { home: { range, last, checked, charts, failures, services: { summary, trends }, inventory } };
  }
  const [shown, failed_, serviceSummary, serviceTrends, cards] = await Promise.all([charts, failures, summary, trends, inventory]);
  return { home: { range, last, checked, charts: shown, failures: failed_, services: { summary: serviceSummary, trends: serviceTrends }, inventory: cards } };
};

export const actions: Actions = {
  /**
   * Save Home's chart layout with one chart removed, as the page computed it.
   * With no Home selected, the first change creates a private dashboard from
   * the starters shown and then selects it; if that selection fails, the
   * created dashboard is kept and named so the page offers to select it
   * again, never creating a second or deleting the first. With a dashboard
   * selected, the change revises it on top of the revision the page showed;
   * a revision saved meanwhile refuses it and nothing changes.
   */
  layout: (event) =>
    act(event, async (form, session) => {
      let spec: unknown;
      try {
        spec = JSON.parse(String(form.get('definition') ?? ''));
      } catch {
        return fail(400, { problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) });
      }
      const definition = { kind: 'dashboard', spec };
      const dashboard = String(form.get('dashboard') ?? '');
      if (dashboard) {
        await call(session, 'PUT', `/analytics/assets/${id(dashboard)}`, { base_revision: Number(form.get('base_revision')), title: String(form.get('title') ?? ''), definition });
        return { done: 'Saved your Home charts as a new revision.' };
      }
      const created = (await (await call(session, 'POST', '/analytics/assets', { title: 'Home', definition })).json()) as AnalyticsAsset;
      return selectHome(session, created.summary.id);
    }),
  /** Select one saved dashboard as this viewer's Home, such as one created before its selection failed. */
  select: (event) => act(event, async (form, session) => selectHome(session, String(form.get('dashboard_id') ?? ''))),
  /** Clear this viewer's Home selection; the dashboard itself is kept, and Home shows its starters again. */
  reset: (event) =>
    act(event, async (_form, session) => {
      await call(session, 'DELETE', '/analytics/home');
      return { done: 'Home shows its starter charts again. Your dashboard is kept.' };
    })
};

/** Select `dashboard` as Home; a refusal keeps its ID so the page can retry the selection alone. */
async function selectHome(session: BrowserSession, dashboard: string) {
  const response = await session.api('PUT', '/analytics/home', { dashboard_id: dashboard });
  if (response.ok) return { done: 'Saved your Home charts.' };
  const problem = await upstreamProblem(response);
  return fail(problem.status, { problem, unselected: dashboard });
}
