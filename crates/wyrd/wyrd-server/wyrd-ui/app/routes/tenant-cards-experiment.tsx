/**
 * Resource route behind the Experiment workspace: the page posts the closed
 * set of reads its open tab needs and gets each read's outcome back, as the
 * tenant's browser session. A refused read is a value beside the others, so
 * one denied file or table never hides the rest of the page.
 */
import type { ActionFunctionArgs } from 'react-router';
import { planExperimentRead, validateExperimentReads } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { problem, safeProblem } from '$lib/server/problem';
import { untilDeparted } from '$lib/server/support';
import { refuse, requireApiSession } from '~/server/session';

/**
 * `POST {reads}`: validate every read before any is issued, then run them in
 * one executor batch and answer `{results}` positionally, each
 * `{ok: true, data}` or `{ok: false, problem}` with the server's own code and
 * status. A malformed body or read is refused whole with nothing read; a
 * missing session is the unauthenticated problem, never a redirect. The
 * answer names the principal it was read as (`viewer`). The
 * browser cancels the reads by abandoning the request.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  // A JSON content type cannot be sent cross-origin without a preflight, so another site cannot drive these with the session cookie.
  if (request.method !== 'POST' || !request.headers.get('content-type')?.startsWith('application/json')) return refuse(problem('validation'));
  try {
    // Refuses a missing or foreign session before the body is read.
    const session = await requireApiSession(params.tenantKey, request);
    const body: unknown = await request.json().catch(() => null);
    const reads = validateExperimentReads(typeof body === 'object' && body !== null ? (body as { reads?: unknown }).reads : undefined);
    if (!Array.isArray(reads)) return refuse(reads);
    const settled = await untilDeparted({ request }, (signal) =>
      nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body, signal)).run(reads.map(planExperimentRead), signal),
    );
    return Response.json({ viewer: session.principalId, results: settled.map((result) => (result.ok ? { ok: true, data: result.value } : { ok: false, problem: result.problem })) });
  } catch (cause) {
    // The session guard refuses with its problem as a response; anything else thrown is a failed upstream call, answered without its diagnostics.
    return cause instanceof Response ? cause : refuse(safeProblem(cause));
  }
}
