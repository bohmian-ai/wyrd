/**
 * Resource route behind the Query workbench: the four operations the page
 * posts on demand as the tenant's browser session. Each answers JSON with the
 * operation's value or `{ problem }` under the problem's status, so a refusal
 * is a value the page shows and never a thrown response.
 */
import type { ActionFunctionArgs } from 'react-router';
import type { AnalyticsAsset, AnalyticsExecution } from 'wyrd-ai';
import { wyrdProblem, type Problem, type QueryResult } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { problem, safeProblem, upstreamProblem } from '$lib/server/problem';
import { chartDefinition, queryDefinition, readRun, runRequest, tablePage, variable, type ChartSettings } from '$lib/query-host';
import { requireApiSession } from '~/server/session';

const answer = (data: unknown, status = 200) => Response.json(data, { status });
const refuse = (refusal: Problem, more?: object) => answer({ ...more, problem: refusal }, refusal.status ?? 400);

/**
 * Run the SQL once with its typed binds, bounded by the chosen row limit under
 * the server's deadline, and profiled so the Profile view shows this same
 * execution. A query opened from a Service's Charts tab runs as a draft saved
 * query in the family of `service_name`, so the server restricts every scan to
 * rows recorded under that name on top of this session's own authority.
 * Cancelling the fetch aborts `signal`, which stops the stream.
 */
async function run(session: BrowserSession, form: FormData, signal: AbortSignal): Promise<Response> {
  const ran = readRun(form);
  if ('code' in ran) return refuse(ran);
  const service = String(form.get('service_name') ?? '').trim();
  if (service) {
    const body = { target: { definition: { kind: 'query', spec: { sql: ran.sql, parameters: ran.params.map(variable) } } }, selections: { service }, family: true };
    const response = await session.api('POST', '/analytics/execute', body, signal);
    if (!response.ok) return refuse(await upstreamProblem(response), { run: ran });
    const executed = (await response.json()) as AnalyticsExecution;
    const population = executed.executed?.population ?? null;
    if (executed.outcome.state !== 'populated') {
      const refusal = 'problem' in executed.outcome ? safeProblem(executed.outcome.problem) : wyrdProblem('validation', executed.outcome.problems.join('; '));
      return refuse(refusal, { run: ran, population });
    }
    return answer({ run: ran, result: executed.outcome.result as unknown as QueryResult, population });
  }
  const [result] = await nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)).run([runRequest(ran)], signal);
  return result.ok ? answer({ run: ran, result: result.value }) : refuse(result.problem, { run: ran });
}

/**
 * Save the work as a shared saved query, or a saved chart carrying its query.
 * Saving the kind that was reopened adds a revision on top of the one the page
 * started from, so a stale save is refused as a conflict and the draft stays
 * on the page; any other save creates an asset.
 */
async function save(session: BrowserSession, form: FormData, signal: AbortSignal): Promise<Response> {
  const ran = readRun(form);
  if ('code' in ran) return refuse(ran);
  const title = String(form.get('title') ?? '').trim();
  const kind = form.get('kind') === 'chart' ? 'chart' : 'query';
  const query = queryDefinition(ran.sql, ran.params, form.get('ranged') === 'true');
  let definition;
  try {
    definition = kind === 'chart' ? { kind, spec: chartDefinition(JSON.parse(String(form.get('chart'))) as ChartSettings, query) } : { kind, spec: query };
  } catch {
    return refuse(wyrdProblem('validation', 'chart must be the chart settings as JSON'));
  }
  const asset = String(form.get('asset') ?? '');
  const response =
    asset && form.get('asset_kind') === kind
      ? await session.api('PUT', `/analytics/assets/${encodeURIComponent(asset)}`, { base_revision: Number(form.get('base_revision')), title, definition }, signal)
      : await session.api('POST', '/analytics/assets', { title, definition }, signal);
  if (!response.ok) return refuse(await upstreamProblem(response));
  const saved = (await response.json()) as AnalyticsAsset;
  return answer({ saved: { id: saved.summary.id, kind, revision: saved.revision, title: saved.title } });
}

/** `POST run | save | tables | describe` with a JSON object of string fields, the fields the Svelte form actions took. */
export async function action({ params, request }: ActionFunctionArgs) {
  // A JSON content type cannot be sent cross-origin without a preflight, so another site cannot drive these with the session cookie.
  if (request.method !== 'POST' || !request.headers.get('content-type')?.startsWith('application/json')) return refuse(problem('validation'));
  try {
    // Refuses a missing or foreign Origin before the session is read.
    const session = await requireApiSession(params.tenantKey, request);
    const body: unknown = await request.json().catch(() => null);
    const form = new FormData();
    for (const [name, value] of Object.entries(body ?? {})) if (typeof value === 'string') form.set(name, value);

    if (params.operation === 'run') return await run(session, form, request.signal);
    if (params.operation === 'save') return await save(session, form, request.signal);
    const executor = nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));
    if (params.operation === 'tables') {
      // One bounded listing per submit: the tables whose `namespace.name` starts with the search, after the last name shown.
      const [result] = await executor.run([tablePage(String(form.get('prefix') ?? ''), String(form.get('after') ?? ''))], request.signal);
      return result.ok ? answer({ tables: result.value }) : refuse(result.problem);
    }
    if (params.operation === 'describe') {
      const [namespace, name] = [String(form.get('namespace') ?? ''), String(form.get('name') ?? '')];
      if (!namespace || !name) return refuse(wyrdProblem('validation', 'namespace and name are required'));
      const [result] = await executor.run([{ op: 'bifrost.describe_table', namespace, name }], request.signal);
      return result.ok ? answer({ described: result.value }) : refuse(result.problem);
    }
    return refuse(problem('notFound'));
  } catch (cause) {
    // The session guard refuses with its problem as a response; anything else thrown is a failed upstream call. Both answer `{ problem }`.
    return refuse(cause instanceof Response ? ((await cause.json()) as Problem) : safeProblem(cause));
  }
}
