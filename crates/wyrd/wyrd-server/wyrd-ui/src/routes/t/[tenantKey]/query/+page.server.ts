import { fail } from '@sveltejs/kit';
import type { AnalyticsExecution } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { wyrdProblem, type QueryParam, type QueryResult } from 'wyrd-ai-ui/loaders';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { loadWorkbench, readQuery, readRun, runRequest } from '$lib/query-host';
import type { Actions, PageServerLoad } from './$types';

/**
 * Open the workbench as this tenant's browser session: the authorized
 * tables, the queried table's columns and, when the URL names one, the
 * retained profile, in one concurrent batch. The SQL itself never runs here.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = readQuery(url);
  return { state, ...(await loadWorkbench(nodeExecutor(session.client()), state, request.signal)) };
};

/** One bind as a typed variable of a draft query, so a scoped Run binds the exact values it was handed. */
const variable = (value: QueryParam, index: number) => ({
  binding: 'variable' as const,
  name: `p${index + 1}`,
  value_type: typeof value === 'boolean' ? 'boolean' : typeof value === 'number' ? (Number.isInteger(value) ? 'integer' : 'float') : 'string',
  default: value
});

export const actions: Actions = {
  /**
   * Run the SQL once with its typed binds as this session, bounded by the
   * chosen row limit under the server's deadline, and profiled so the
   * Profile view shows this same execution. The server authorizes every
   * table it names; cancelling the submission aborts the stream. A query
   * opened from one Service version keeps that version's population: it
   * runs as a draft saved query scoped to `service_uid`, so the server
   * restricts every scan to that population on top of this session's own
   * authority, under the analytics execution's own bounds.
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
      const serviceUid = String(form.get('service_uid') ?? '').trim();
      if (serviceUid) {
        const body = { target: { definition: { kind: 'query', spec: { sql: run.sql, parameters: run.params.map(variable) } } }, selections: { scope: { service_uid: serviceUid } } };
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
      const [result] = await nodeExecutor(session.client()).run([runRequest(run)], signal);
      return result.ok ? { run, result: result.value } : fail(result.problem.status ?? 400, { run, problem: result.problem });
    } finally {
      socket?.off('close', abort);
    }
  },
  /** Describe one table the reader opened in the schema browser. */
  describe: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const [namespace, name] = [String(form.get('namespace') ?? ''), String(form.get('name') ?? '')];
    if (!namespace || !name) return fail(400, { problem: wyrdProblem('validation', 'namespace and name are required') });
    const [result] = await nodeExecutor(session.client()).run([{ op: 'bifrost.describe_table', namespace, name }], request.signal);
    return result.ok ? { described: result.value } : fail(result.problem.status ?? 400, { problem: result.problem });
  }
};
