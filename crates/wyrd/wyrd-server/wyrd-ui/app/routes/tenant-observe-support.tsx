import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, inputProblem, resolveRange, validatePanel, type FacetRailInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { observeSupport, untilDeparted } from '$lib/server/support';
import { appliedRange, listInputs, population, readState } from '$lib/observe-host';
import { refuse, requireApiSession } from '~/server/session';

/**
 * Observe's supporting reads for the population the search params name, as
 * this tenant's browser session. Only the population's params are read, so
 * list choices never change the answer; the browser cancels the reads by
 * abandoning the request. A malformed range or refused input reads nothing.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const state = population(readState(new URL(request.url).searchParams));
  const applied = RangeSchema.safeParse(appliedRange(state));
  if (!applied.success) return refuse(inputProblem('Observe', applied.error.issues[0]));
  const rail = validatePanel('FacetRail', listInputs(state).facets);
  if ('code' in rail) return refuse(rail);
  const range = resolveRange(applied.data);
  return Response.json(
    await untilDeparted({ request }, (signal) => observeSupport(state, rail.input as FacetRailInput, { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), range, signal })),
  );
}
