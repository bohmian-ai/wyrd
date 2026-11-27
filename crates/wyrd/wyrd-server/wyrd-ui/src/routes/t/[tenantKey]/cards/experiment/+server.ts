import { json } from '@sveltejs/kit';
import { planExperimentRead, validateExperimentReads, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { untilDeparted } from '$lib/server/support';
import type { RequestHandler } from './$types';

/**
 * The Experiment workspace's reads as this tenant's browser session. The
 * body is `{reads}`: a closed set the workspace names, each planned into one
 * existing tracking, preview or bounded Bifrost read, with every SQL built
 * here. Results are positional; each carries its own refusal, so one denied
 * read never hides the others. The browser cancels by closing the request.
 */
export const POST: RequestHandler = async (event) => {
  const session = event.locals.browserSession ?? reject('unauthenticated');
  const body = (await event.request.json().catch(() => null)) as { reads?: unknown } | null;
  const reads = validateExperimentReads(body?.reads);
  if ('code' in reads) return refuse(reads);
  const executor = nodeExecutor(session.client(), (method, path, payload) => session.api(method, path, payload));
  return json({ results: await untilDeparted(event, (signal) => executor.run(reads.map(planExperimentRead), signal)) });
};

/** Answer refused reads with their stable problem. */
function refuse(problem: Problem): Response {
  return json(problem, { status: problem.status ?? 400, headers: { 'content-type': 'application/problem+json' } });
}
