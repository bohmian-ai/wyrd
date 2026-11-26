import { fail } from '@sveltejs/kit';
import type { AnalyticsExecution } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { wyrdProblem, type QueryParam, type QueryResult } from 'wyrd-ai-ui/loaders';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import type { Actions } from './$types';

/** The rerun's bounds: the list ceiling and a deadline, so an inspection never reads unbounded. */
const MAX_ROWS = 500;
const DEADLINE_MS = 30_000;

/** One bind as a typed variable of a draft query, so a scoped rerun binds the exact values it was handed. */
const variable = (value: QueryParam, index: number) => ({
  binding: 'variable' as const,
  name: `p${index + 1}`,
  value_type: typeof value === 'boolean' ? 'boolean' : typeof value === 'number' ? (Number.isInteger(value) ? 'integer' : 'float') : 'string',
  default: value
});

export const actions: Actions = {
  /**
   * Re-run the exact SQL with its typed binds as this session, bounded. The
   * server authorizes every table it names; cancelling the submission aborts
   * the stream. A query opened from one Service version keeps that version's
   * population: it runs as a draft saved query scoped to `service_uid`, so the
   * server restricts every scan to that population on top of this session's
   * own authority.
   */
  run: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const form = await request.formData();
    const sql = String(form.get('sql') ?? '');
    const serviceUid = String(form.get('service_uid') ?? '').trim();
    let params: QueryParam[];
    try {
      params = JSON.parse(String(form.get('params') ?? '[]')) as QueryParam[];
    } catch {
      return fail(400, { problem: wyrdProblem('validation', 'params must be a JSON array') });
    }
    if (!sql.trim() || !Array.isArray(params))
      return fail(400, { problem: wyrdProblem('validation', 'sql and a params array are required') });
    if (serviceUid) {
      const body = { target: { definition: { kind: 'query', spec: { sql, parameters: params.map(variable) } } }, selections: { scope: { service_uid: serviceUid } } };
      const response = await session.api('POST', '/analytics/execute', body, request.signal);
      if (!response.ok) {
        const problem = await upstreamProblem(response);
        return fail(problem.status, { problem });
      }
      const ran = (await response.json()) as AnalyticsExecution;
      if (ran.outcome.state !== 'populated') {
        const problem = 'problem' in ran.outcome ? safeProblem(ran.outcome.problem) : wyrdProblem('validation', ran.outcome.problems.join('; '));
        return fail(problem.status ?? 400, { problem, population: ran.executed?.population ?? null });
      }
      return { result: ran.outcome.result as unknown as QueryResult, population: ran.executed?.population ?? null };
    }
    const [result] = await nodeExecutor(session.client()).run(
      [{ op: 'bifrost.query', sql, params, max_rows: MAX_ROWS, deadline_ms: DEADLINE_MS }],
      request.signal
    );
    return result.ok ? { result: result.value } : fail(result.problem.status ?? 400, { problem: result.problem });
  }
};
