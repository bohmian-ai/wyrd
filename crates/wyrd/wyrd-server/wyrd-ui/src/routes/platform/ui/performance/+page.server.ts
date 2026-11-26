import { refuse } from '$lib/server/auth/browser-sessions';
import { upstreamProblem } from '$lib/server/problem';
import {
  DEFAULT_RANGE,
  RANGES,
  SECTIONS,
  TRACE_SUBSYSTEM,
  panelKey,
  panelReads,
  type MetricsBatch,
  type MetricsResponse,
  type Range,
  type Read,
  type Section,
  type TelemetryStatus,
  type TraceSummary
} from '$lib/performance';
import type { PageServerLoad } from './$types';

/** Slowest traces per section. */
const TRACE_LIMIT = 5;

/**
 * One section of Performance at one range and replica: the telemetry status,
 * one metrics read carrying every panel the section shows (each once, over one
 * window), and the section's slowest recent traces beside it. A failed panel
 * takes its own place, a failed metrics read every panel's; neither source
 * blocks the other.
 * Visible pages rerun this every 15 seconds through `platform:performance`.
 */
/** Panel `index` of a metrics read as the page draws it: its series on the read's window, or the problem in its place. */
function panelRead(metrics: Read<MetricsBatch>, panel: MetricsResponse['panel'], index: number): Read<MetricsResponse> {
  if (!metrics.ok) return metrics;
  const { from, to, step_seconds, panels } = metrics.data;
  const outcome = panels[index].outcome;
  return 'problem' in outcome ? { ok: false, problem: outcome.problem } : { ok: true, data: { ...outcome.series, panel, from, to, step_seconds } };
}

export const load: PageServerLoad = async ({ locals, url, depends, request }) => {
  depends('platform:performance');
  const session = locals.platformSession!;
  const signal = request.signal;
  const param = url.searchParams;
  const section: Section = SECTIONS.find(([key]) => key === param.get('section'))?.[0] ?? 'overview';
  const range: Range = (Object.keys(RANGES) as Range[]).find((key) => key === param.get('range')) ?? DEFAULT_RANGE;
  const replica = param.get('replica') || null;

  const answer = await session.api('GET', '/telemetry/status', undefined, signal);
  if (answer.status === 403) return { section, range, replica, denied: await upstreamProblem(answer) };
  if (!answer.ok) await refuse(answer);
  const status = (await answer.json()) as TelemetryStatus;

  const to = new Date();
  const from = new Date(to.getTime() - RANGES[range].seconds * 1000);
  const read = async <T>(method: 'POST', path: string, body: unknown): Promise<Read<T>> => {
    const response = await session.api(method, path, body, signal);
    return response.ok ? { ok: true, data: (await response.json()) as T } : { ok: false, problem: await upstreamProblem(response) };
  };
  const reads = status.metrics === 'unconfigured' ? [] : panelReads(section, replica);
  const subsystem = TRACE_SUBSYSTEM[section];
  const [metrics, traces] = await Promise.all([
    reads.length === 0
      ? null
      : read<MetricsBatch>('POST', '/telemetry/metrics/query', {
          panels: reads.map(({ panel, scoped }) => ({ panel, ...(scoped && replica ? { replica } : {}) })),
          from: from.toISOString(),
          to: to.toISOString(),
          step_seconds: RANGES[range].step
        }),
    subsystem === undefined || status.traces.state !== 'available'
      ? null
      : read<{ traces: TraceSummary[] }>('POST', '/telemetry/traces/search', {
          from: from.toISOString(),
          to: to.toISOString(),
          order: 'slowest',
          limit: TRACE_LIMIT,
          ...(subsystem ? { subsystem } : {})
        })
  ]);
  return {
    section,
    range,
    replica,
    status,
    panels: metrics ? Object.fromEntries(reads.map(({ panel, scoped }, index) => [panelKey(panel, scoped), panelRead(metrics, panel, index)])) : {},
    traces,
    now: to.toISOString()
  };
};
