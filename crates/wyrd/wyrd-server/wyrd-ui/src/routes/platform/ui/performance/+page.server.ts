import { upstreamProblem } from '$lib/server/problem';
import { RANGES, panelKey, panelReads, type MetricsBatch, type MetricsResponse, type Read } from '$lib/performance';
import type { PageServerLoad } from './$types';

/** Panel `index` of a metrics read as the page draws it: its series on the read's window, or the problem in its place. */
function panelRead(metrics: Read<MetricsBatch>, panel: MetricsResponse['panel'], index: number): Read<MetricsResponse> {
  if (!metrics.ok) return metrics;
  const { from, to, step_seconds, panels } = metrics.data;
  const outcome = panels[index].outcome;
  return 'problem' in outcome ? { ok: false, problem: outcome.problem } : { ok: true, data: { ...outcome.series, panel, from, to, step_seconds } };
}

/**
 * One section of Performance at one range and replica: one metrics read
 * carrying every panel the section shows, each once, over one window, beside
 * the status and traces `+layout.server.ts` read. A failed panel takes its own
 * place, a failed metrics read every panel's. Visible pages rerun only this
 * every 15 seconds through `platform:performance`.
 */
export const load: PageServerLoad = async ({ locals, url, depends, request, parent }) => {
  depends('platform:performance');
  const { section, range, status } = await parent();
  const replica = url.searchParams.get('replica') || null;
  const to = new Date();
  if (!status) return { replica, panels: {}, now: to.toISOString() };
  const reads = status.metrics === 'unconfigured' ? [] : panelReads(section, replica);
  if (reads.length === 0) return { replica, panels: {}, now: to.toISOString() };
  const from = new Date(to.getTime() - RANGES[range].seconds * 1000);
  const response = await locals.platformSession!.api(
    'POST',
    '/telemetry/metrics/query',
    {
      panels: reads.map(({ panel, scoped }) => ({ panel, ...(scoped && replica ? { replica } : {}) })),
      from: from.toISOString(),
      to: to.toISOString(),
      step_seconds: RANGES[range].step
    },
    request.signal
  );
  const metrics: Read<MetricsBatch> = response.ok ? { ok: true, data: await response.json() } : { ok: false, problem: await upstreamProblem(response) };
  return {
    replica,
    panels: Object.fromEntries(reads.map(({ panel, scoped }, index) => [panelKey(panel, scoped), panelRead(metrics, panel, index)])),
    now: to.toISOString()
  };
};
