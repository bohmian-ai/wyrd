import { refuse } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { DEFAULT_RANGE, RANGES, SECTIONS, TRACE_SUBSYSTEM, type Range, type Read, type Section, type TelemetryStatus, type TraceSummary } from '$lib/performance';
import type { LayoutServerLoad } from './$types';

/** Slowest traces per section. */
const TRACE_LIMIT = 5;

/**
 * What Performance reads only on an explicit action (opening it, a section or
 * range change, a reload): the telemetry status, and the section's slowest
 * recent traces, streamed so the page's metrics read runs beside the search.
 * The page's 15-second refresh reruns only the metrics read
 * in `+page.server.ts`, so it never repeats this trace search.
 */
export const load: LayoutServerLoad = async ({ locals, url, request }) => {
  const session = locals.platformSession!;
  const signal = request.signal;
  const param = url.searchParams;
  const section: Section = SECTIONS.find(([key]) => key === param.get('section'))?.[0] ?? 'overview';
  const range: Range = (Object.keys(RANGES) as Range[]).find((key) => key === param.get('range')) ?? DEFAULT_RANGE;

  const answer = await session.api('GET', '/telemetry/status', undefined, signal);
  if (answer.status === 403) return { section, range, denied: await upstreamProblem(answer) };
  if (!answer.ok) await refuse(answer);
  const status = (await answer.json()) as TelemetryStatus;

  const subsystem = TRACE_SUBSYSTEM[section];
  if (subsystem === undefined || status.traces.state !== 'available') return { section, range, status, traces: null };
  const to = new Date();
  const from = new Date(to.getTime() - RANGES[range].seconds * 1000);
  // Not awaited: SvelteKit streams it, so the page's metrics read starts without waiting on the search.
  const traces: Promise<Read<{ traces: TraceSummary[] }>> = session
    .api(
      'POST',
      '/telemetry/traces/search',
      { from: from.toISOString(), to: to.toISOString(), order: 'slowest', limit: TRACE_LIMIT, ...(subsystem ? { subsystem } : {}) },
      signal
    )
    .then(async (response): Promise<Read<{ traces: TraceSummary[] }>> => (response.ok ? { ok: true, data: await response.json() } : { ok: false, problem: await upstreamProblem(response) }))
    // Handled here: SvelteKit attaches its own handler only after every load finishes.
    .catch((cause: unknown) => ({ ok: false, problem: safeProblem(cause) }));
  return { section, range, status, traces };
};
