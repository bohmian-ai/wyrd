import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, inputProblem, loadFacetRail, resolveRange, validatePanel, type FacetRailInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { observeSupport, untilDeparted } from '$lib/server/support';
import { FACETS, appliedRange, listInputs, listSignal, population, readState } from '$lib/observe-host';
import { problem } from '$lib/server/problem';
import { refuse, requireApiSession } from '~/server/session';

/**
 * Observe's supporting reads for the population the search params name, as
 * this tenant's browser session. Only the population's params are read, so
 * list choices never change the answer; the browser cancels the reads by
 * abandoning the request. `facet` reads that one facet's counts instead, as
 * opening it does. A malformed range or refused input reads nothing.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const state = population(readState(new URL(request.url).searchParams));
  const applied = RangeSchema.safeParse(appliedRange(state));
  if (!applied.success) return refuse(inputProblem('Observe', applied.error.issues[0]));
  const rail = validatePanel('FacetRail', listInputs(state).facets);
  if ('code' in rail) return refuse(rail);
  const range = resolveRange(applied.data);
  const facet = new URL(request.url).searchParams.get('facet');
  if (facet !== null && !(FACETS[listSignal(state)] as readonly string[]).includes(facet)) return refuse(problem('validation'));
  const input = rail.input as FacetRailInput;
  return Response.json(
    await untilDeparted<unknown>({ request }, (signal) => {
      const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range, signal };
      return facet === null ? observeSupport(state, input, context) : loadFacetRail({ ...input, facets: [facet] }, context);
    }),
  );
}
