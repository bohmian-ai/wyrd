import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, inputProblem, resolveRange } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { untilDeparted, verifySupport } from '$lib/server/support';
import { appliedRange, population, readState } from '$lib/observe-host';
import { VERIFY_OPEN, verifyInputs, verifyRails, verifySearchProblem } from '$lib/verify-host';
import { refuse, requireApiSession } from '~/server/session';

/**
 * Verify's charts, facet counts and Verifier names for the population the
 * search params name, as this tenant's browser session: the board reads them
 * here beside its list. `facets` (comma separated) names the facets to count,
 * Status and Verdict when absent; `charts=0` reads those facets alone, as
 * opening one does. Only the population's params are read, so list choices
 * never change the answer; the browser cancels the reads by abandoning the
 * request. A malformed or incomplete range, WHERE expression or refused input
 * reads nothing.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const search = new URL(request.url).searchParams;
  const unparsed = verifySearchProblem(search);
  if (unparsed) return refuse(unparsed);
  const state = population(readState(search));
  const applied = RangeSchema.safeParse(appliedRange(state));
  if (!applied.success) return refuse(inputProblem('Verify', applied.error.issues[0]));
  const rails = verifyRails(state, search.get('facets')?.split(',') ?? VERIFY_OPEN);
  if ('code' in rails) return refuse(rails);
  const { filter } = verifyInputs(state);
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range: resolveRange(applied.data) };
  return Response.json(
    await untilDeparted({ request }, (signal) =>
      search.get('charts') === '0' ? verifySupport(filter, rails, { ...context, signal }, false) : verifySupport(filter, rails, { ...context, signal }),
    ),
  );
}
