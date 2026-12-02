import { json } from '@sveltejs/kit';
import { RangeSchema, inputProblem, resolveRange, validatePanel, type FacetRailInput, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { untilDeparted, verifySupport } from '$lib/server/support';
import { appliedRange, population, readState } from '$lib/observe-host';
import { VERIFY_OPEN, verifyInputs } from '$lib/verify-host';
import type { RequestHandler } from './$types';

/**
 * Verify's charts, facet counts and Verifier names for the population the
 * search params name, as this tenant's browser session: the dashboard reads
 * them here after its list on a client navigation or refresh. `facets`
 * (comma separated) names the open facets to count, Status and Verdict when
 * absent; `charts=0` reads those facets alone, as opening one does. Only the
 * population's params are read, so list choices never change the answer; the
 * browser cancels the reads by abandoning the request. A malformed range or
 * refused input reads nothing.
 */
export const GET: RequestHandler = async (event) => {
  const session = event.locals.browserSession ?? reject('unauthenticated');
  const params = event.url.searchParams;
  const state = population(readState(params));
  const applied = RangeSchema.safeParse(appliedRange(state));
  if (!applied.success) return refuse(inputProblem('Verify', applied.error.issues[0]));
  const rails: FacetRailInput[] = [];
  for (const facet of verifyInputs(state, params.get('facets')?.split(',') ?? VERIFY_OPEN).facets) {
    const rail = validatePanel('FacetRail', facet);
    if ('code' in rail) return refuse(rail);
    rails.push(rail.input as FacetRailInput);
  }
  const range = resolveRange(applied.data);
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), range };
  if (params.get('charts') === '0') return json(await untilDeparted(event, (signal) => verifySupport(state.where, rails, { ...context, signal }, false)));
  return json(await untilDeparted(event, (signal) => verifySupport(state.where, rails, { ...context, signal })));
};

/** Answer a refused population with its stable problem. */
function refuse(problem: Problem): Response {
  return json(problem, { status: problem.status ?? 400, headers: { 'content-type': 'application/problem+json' } });
}
