import { json } from '@sveltejs/kit';
import { AbsoluteRangeSchema, inputProblem, loadMetric, loadMetricCadence, loadMetricKeys, loadMetricNames, validatePanel, type FacetRailInput, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { untilDeparted } from '$lib/server/support';
import { listInputs, readState } from '$lib/observe-host';
import type { RequestHandler } from './$types';

/**
 * The metric rail's names as this tenant's browser session, searched on the
 * server as the reader types. The query string is the Observe view's own,
 * with the page's resolved `from`/`to` and the search `q`, so the rail reads
 * the same range, WHERE and predicate as the view without reloading it. The
 * WHERE passes the facet rail's catalog schema first, as the view's own load
 * does, so only the signal's columns reach the SQL. With `keys`, it answers
 * the selected metric's group-by keys instead, read only when the reader
 * opens the picker. A cumulative timeline refines in the background through
 * two more modes: `cadence` measures its export cadence with at most two
 * probes, and `chart=<seconds>` reads the selected chart alone at that
 * cadence. Neither reads the rail again. Every read stops upstream when
 * the browser abandons the request.
 */
export const GET: RequestHandler = async (event) => {
  const { locals, url } = event;
  const session = locals.browserSession ?? reject('unauthenticated');
  const range = AbsoluteRangeSchema.safeParse({ from: url.searchParams.get('from'), to: url.searchParams.get('to') });
  if (!range.success) {
    const [issue] = range.error.issues;
    return refuse(inputProblem('Metrics', { path: ['range', ...issue.path], message: issue.message }));
  }
  const search = url.searchParams.get('q') ?? undefined;
  if (search && search.length > 256) return refuse(inputProblem('Metrics', { path: ['q'], message: 'must be at most 256 characters, the longest metric name' }));
  const rail = validatePanel('FacetRail', listInputs(readState(url.searchParams)).facets);
  if ('code' in rail) return refuse(rail);
  const { where, where_sql } = rail.input as FacetRailInput;
  return untilDeparted(event, async (signal) => {
    const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), range: range.data, signal };
    const mode = ['keys', 'cadence', 'chart'].find((each) => url.searchParams.has(each));
    if (mode) {
      const series = listInputs(readState(url.searchParams)).series;
      if (!series) return refuse(inputProblem('Metrics', { path: ['metric'], message: `select a metric by name, type and unit to read its ${mode}` }));
      if (mode === 'keys') {
        const keys = await loadMetricKeys(series, context);
        return keys.state === 'populated' ? json(keys.data) : refuse('problem' in keys ? keys.problem : inputProblem('Metrics', { path: ['keys'], message: keys.state }));
      }
      if (mode === 'cadence') {
        const cadence = await loadMetricCadence(series, context);
        return cadence.state === 'populated' ? json(cadence.data) : refuse('problem' in cadence ? cadence.problem : inputProblem('Metrics', { path: ['cadence'], message: cadence.state }));
      }
      const cadence = Number(url.searchParams.get('chart'));
      if (!Number.isInteger(cadence) || cadence < 1 || cadence > 600) return refuse(inputProblem('Metrics', { path: ['chart'], message: 'must be a measured cadence of 1 to 600 seconds' }));
      return json(await loadMetric({ ...series, cadence }, context));
    }
    const loaded = await loadMetricNames({ where, where_sql, search }, context);
    return loaded.state === 'error' ? refuse(loaded.problem) : json(loaded);
  });
};

/** Answer a refused read with its stable problem. */
function refuse(problem: Problem): Response {
  return json(problem, { status: problem.status ?? 400, headers: { 'content-type': 'application/problem+json' } });
}
