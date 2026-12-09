import type { LoaderFunctionArgs } from 'react-router';
import {
  AbsoluteRangeSchema,
  inputProblem,
  loadMetric,
  loadMetricCadence,
  loadMetricKeys,
  loadMetricNames,
  loadPanel,
  validatePanel,
  type FacetRailInput,
  type FacetRailProps,
  type Problem,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { untilDeparted } from '$lib/server/support';
import { FACETS, listInputs, readState } from '$lib/observe-host';
import { refuse, requireApiSession } from '~/server/session';

/**
 * The metric rail's names as this tenant's browser session, searched on the
 * server as the reader types. The query string is the Observe view's own,
 * with the page's resolved `from`/`to` and the search `q`, so the rail reads
 * the same range, WHERE and predicate as the view without reloading it. The
 * WHERE passes the facet rail's catalog schema first, so only the signal's
 * columns reach the SQL. With `facet=<column>`, it answers that one Service
 * or Card choice's values over the same population, read only when the
 * reader opens the choice. With `keys`, it answers the selected metric's
 * group-by keys instead. A cumulative timeline refines through two more
 * modes: `cadence` measures its export cadence with at most two probes, and
 * `chart=<seconds>` reads the selected chart alone at that cadence. Neither
 * reads the rail again. Every read stops upstream when the browser abandons
 * the request.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const search = new URL(request.url).searchParams;
  const range = AbsoluteRangeSchema.safeParse({ from: search.get('from'), to: search.get('to') });
  if (!range.success) {
    const [issue] = range.error.issues;
    return refuse(inputProblem('Metrics', { path: ['range', ...issue.path], message: issue.message }));
  }
  const q = search.get('q') ?? undefined;
  if (q && q.length > 256) return refuse(inputProblem('Metrics', { path: ['q'], message: 'must be at most 256 characters, the longest metric name' }));
  const rail = validatePanel('FacetRail', listInputs(readState(search)).facets);
  if ('code' in rail) return refuse(rail);
  const { where, where_sql } = rail.input as FacetRailInput;
  return untilDeparted({ request }, async (signal) => {
    const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range: range.data, signal };
    const facet = search.get('facet');
    if (facet !== null) {
      if (!(FACETS.metrics as readonly string[]).includes(facet)) return refuse(inputProblem('Metrics', { path: ['facet'], message: `must be one of ${FACETS.metrics.join(', ')}` }));
      const counted = (await loadPanel('FacetRail', { ...(rail.input as FacetRailInput), facets: [facet] }, context)) as FacetRailProps | Problem;
      return 'code' in counted ? refuse(counted) : Response.json(counted);
    }
    const mode = ['keys', 'cadence', 'chart'].find((each) => search.has(each));
    if (!mode) {
      const loaded = await loadMetricNames({ where, where_sql, search: q }, context);
      return loaded.state === 'error' ? refuse(loaded.problem) : Response.json(loaded);
    }
    const series = listInputs(readState(search)).series;
    if (!series) return refuse(inputProblem('Metrics', { path: ['metric'], message: `select a metric by name, type and unit to read its ${mode}` }));
    if (mode === 'keys') {
      const keys = await loadMetricKeys(series, context);
      return keys.state === 'populated' ? Response.json(keys.data) : refuse('problem' in keys ? keys.problem : inputProblem('Metrics', { path: ['keys'], message: keys.state }));
    }
    if (mode === 'cadence') {
      const cadence = await loadMetricCadence(series, context);
      return cadence.state === 'populated' ? Response.json(cadence.data) : refuse('problem' in cadence ? cadence.problem : inputProblem('Metrics', { path: ['cadence'], message: cadence.state }));
    }
    const cadence = Number(search.get('chart'));
    if (!Number.isInteger(cadence) || cadence < 1 || cadence > 600) return refuse(inputProblem('Metrics', { path: ['chart'], message: 'must be a measured cadence of 1 to 600 seconds' }));
    return Response.json(await loadMetric({ ...series, cadence }, context));
  });
}
