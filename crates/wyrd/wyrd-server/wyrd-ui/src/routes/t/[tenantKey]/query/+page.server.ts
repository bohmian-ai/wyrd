import { fail } from '@sveltejs/kit';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { wyrdProblem } from 'wyrd-ai-ui/loaders';
import { reject } from '$lib/server/auth/session';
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

export const actions: Actions = {
  /**
   * Run the SQL once with its typed binds as this session, bounded by the
   * chosen row limit under the server's deadline, and profiled so the
   * Profile view shows this same execution. The server authorizes every
   * table it names; cancelling the submission aborts the stream.
   */
  run: async ({ locals, request }) => {
    const session = locals.browserSession ?? reject('unauthenticated');
    const run = readRun(await request.formData());
    if ('code' in run) return fail(400, { problem: run });
    const [result] = await nodeExecutor(session.client()).run([runRequest(run)], request.signal);
    return result.ok ? { run, result: result.value } : fail(result.problem.status ?? 400, { run, problem: result.problem });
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
