import { fail } from '@sveltejs/kit';
import type { AnalyticsAsset, AnalyticsAssetQuery, AnalyticsExecution } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { wyrdProblem, type Problem, type QueryResult } from 'wyrd-ai-ui/loaders';
import { id } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { chartDefinition, loadWorkbench, queryDefinition, rangeBinds, readQuery, readRun, reopened, runRequest, tablePage, variable, type ChartSettings, type Reopened } from '$lib/query-host';
import type { Actions, PageServerLoad } from './$types';

/** One `/v1` JSON answer as this session, or its safe problem. */
async function answer<T>(session: BrowserSession, method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T | { problem: Problem }> {
  const response = await session.api(method, path, body, signal);
  return response.ok ? ((await response.json()) as T) : { problem: await upstreamProblem(response) };
}

/** The saved query or chart `asset` names with the query it runs, a chart's pinned query revision resolved by the server in the same read. */
async function reopen(session: BrowserSession, asset: string, signal: AbortSignal): Promise<Reopened | { problem: Problem }> {
  const saved = await answer<AnalyticsAssetQuery>(session, 'GET', `/analytics/assets/${id(asset)}/query`, undefined, signal);
  return 'problem' in saved ? saved : reopened(saved.asset, saved.query);
}

/**
 * Open the workbench as this tenant's browser session: the authorized
 * tables, the queried table's columns and, when the URL names one, the
 * retained profile, in one concurrent batch. The SQL itself never runs here.
 * A URL naming a saved query or chart reads it alongside that batch and opens
 * its SQL, binds and chart, unless the URL already carries edited SQL; only
 * the describe of the restored SQL's table waits for it.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = readQuery(url);
  const saving = state.asset ? reopen(session, state.asset, request.signal) : undefined;
  const opening =
    saving && !url.searchParams.has('sql')
      ? saving.then((saved) =>
          'problem' in saved ? state : { ...state, sql: saved.sql, example: undefined, params: saved.ranged ? rangeBinds(saved.sql, saved.params, state.range) : saved.params, ranged: saved.ranged }
        )
      : undefined;
  const [saved, opened, workbench] = await Promise.all([saving, opening ?? state, loadWorkbench(nodeExecutor(session.client(), (path) => session.api('GET', path)), state, request.signal, opening)]);
  return { state: opened, saved, ...workbench };
};

export const actions: Actions = {
  /**
   * Run the SQL once with its typed binds as this session, bounded by the
   * chosen row limit under the server's deadline, and profiled so the
   * Profile view shows this same execution. The server authorizes every
   * table it names; cancelling the submission aborts the stream. A query
   * opened from a Service's Charts tab keeps that Service's population: it
   * runs as a draft saved query in the family of `service_name`, so the
   * server restricts every scan to rows recorded under that name, across
   * every version, on top of this session's own authority, under the
   * analytics execution's own bounds.
   */
  run: async ({ locals, request, platform }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const run = readRun(form);
    if ('code' in run) return fail(400, { problem: run });
    // SvelteKit aborts `request.signal` only while the body is still arriving.
    // A reader who cancels after sending it closes the connection instead.
    const closed = new AbortController();
    const abort = () => closed.abort();
    const socket = platform?.req.socket;
    socket?.once('close', abort);
    const signal = AbortSignal.any([request.signal, closed.signal]);
    try {
      const service = String(form.get('service_name') ?? '').trim();
      if (service) {
        const body = { target: { definition: { kind: 'query', spec: { sql: run.sql, parameters: run.params.map(variable) } } }, selections: { service }, family: true };
        const response = await session.api('POST', '/analytics/execute', body, signal);
        if (!response.ok) {
          const problem = await upstreamProblem(response);
          return fail(problem.status, { run, problem });
        }
        const ran = (await response.json()) as AnalyticsExecution;
        const population = ran.executed?.population ?? null;
        if (ran.outcome.state !== 'populated') {
          const problem = 'problem' in ran.outcome ? safeProblem(ran.outcome.problem) : wyrdProblem('validation', ran.outcome.problems.join('; '));
          return fail(problem.status ?? 400, { run, problem, population });
        }
        return { run, result: ran.outcome.result as unknown as QueryResult, population };
      }
      const [result] = await nodeExecutor(session.client(), (path) => session.api('GET', path)).run([runRequest(run)], signal);
      return result.ok ? { run, result: result.value } : fail(result.problem.status ?? 400, { run, problem: result.problem });
    } finally {
      socket?.off('close', abort);
    }
  },
  /**
   * Save the work as a shared saved query, or a saved chart carrying its
   * query, as this session. Saving the kind that was reopened adds a revision
   * on top of the one the page started from, so a stale save is refused as a
   * conflict and the draft stays on the page; any other save creates an asset.
   */
  save: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const run = readRun(form);
    if ('code' in run) return fail(400, { problem: run });
    const title = String(form.get('title') ?? '').trim();
    const kind = form.get('kind') === 'chart' ? 'chart' : 'query';
    const query = queryDefinition(run.sql, run.params, form.get('ranged') === 'true');
    let definition;
    try {
      definition = kind === 'chart' ? { kind, spec: chartDefinition(JSON.parse(String(form.get('chart'))) as ChartSettings, query) } : { kind, spec: query };
    } catch {
      return fail(400, { problem: wyrdProblem('validation', 'chart must be the chart settings as JSON') });
    }
    const asset = String(form.get('asset') ?? '');
    const update = asset && form.get('asset_kind') === kind;
    const saved = update
      ? await answer<AnalyticsAsset>(session, 'PUT', `/analytics/assets/${id(asset)}`, { base_revision: Number(form.get('base_revision')), title, definition }, request.signal)
      : await answer<AnalyticsAsset>(session, 'POST', '/analytics/assets', { title, definition }, request.signal);
    if ('problem' in saved) return fail(saved.problem.status ?? 400, { problem: saved.problem });
    return { saved: { id: saved.summary.id, kind, revision: saved.revision, title: saved.title } };
  },
  /**
   * Read one page of the schema browser's tables as this session: the
   * tables whose `namespace.name` starts with the submitted search, after
   * the last name the reader already sees. One bounded listing per submit.
   */
  tables: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const [result] = await nodeExecutor(session.client(), (path) => session.api('GET', path)).run([tablePage(String(form.get('prefix') ?? ''), String(form.get('after') ?? ''))], request.signal);
    return result.ok ? { tables: result.value } : fail(result.problem.status ?? 400, { problem: result.problem });
  },
  /** Describe one table the reader opened in the schema browser. */
  describe: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const [namespace, name] = [String(form.get('namespace') ?? ''), String(form.get('name') ?? '')];
    if (!namespace || !name) return fail(400, { problem: wyrdProblem('validation', 'namespace and name are required') });
    const [result] = await nodeExecutor(session.client(), (path) => session.api('GET', path)).run([{ op: 'bifrost.describe_table', namespace, name }], request.signal);
    return result.ok ? { described: result.value } : fail(result.problem.status ?? 400, { problem: result.problem });
  }
};
