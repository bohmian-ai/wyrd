import { refuse } from '$lib/server/auth/browser-sessions';
import { upstreamProblem } from '$lib/server/problem';
import {
  DEFAULT_RANGE,
  RANGES,
  SECTIONS,
  TRACE_SUBSYSTEM,
  panelKey,
  panelReads,
  type MetricsResponse,
  type Range,
  type Read,
  type Section,
  type TelemetryStatus,
  type TraceSummary
} from '$lib/performance';
import type { PageServerLoad } from './$types';

/** Panel reads in flight at once for one page: the server allows four backend calls in all, so one viewer takes two. */
const PANEL_WIDTH = 2;
/** Slowest traces per section. */
const TRACE_LIMIT = 5;

/** Run `tasks` with at most `width` in flight, answering in order. */
async function pooled<T>(tasks: readonly (() => Promise<T>)[], width: number): Promise<T[]> {
  const out: T[] = new Array(tasks.length);
  let next = 0;
  const lane = async () => {
    while (next < tasks.length) {
      const at = next++;
      out[at] = await tasks[at]();
    }
  };
  await Promise.all(Array.from({ length: Math.min(width, tasks.length) }, lane));
  return out;
}

/**
 * One section of Performance at one range and replica: the telemetry status,
 * each registered panel the section shows (each panel once, every panel over
 * the same window), and the section's slowest recent traces. A refused or
 * failed read takes its own panel's place; neither source blocks the other.
 * Visible pages rerun this every 15 seconds through `platform:performance`.
 */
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
  const [panels, traces] = await Promise.all([
    pooled(
      reads.map(
        ({ panel, scoped }) =>
          () =>
            read<MetricsResponse>('POST', '/telemetry/metrics/query', {
              panel,
              from: from.toISOString(),
              to: to.toISOString(),
              step_seconds: RANGES[range].step,
              ...(scoped && replica ? { replica } : {})
            })
      ),
      PANEL_WIDTH
    ),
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
    panels: Object.fromEntries(reads.map(({ panel, scoped }, index) => [panelKey(panel, scoped), panels[index]])),
    traces,
    now: to.toISOString()
  };
};
