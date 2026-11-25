import { upstreamProblem } from '$lib/server/problem';
import type { Read, ServerTraceDetail } from '$lib/performance';
import type { PageServerLoad } from './$types';

/**
 * One platform trace page: its retained server spans, bounded by the server,
 * and the cursor of the next page. A refusal, an unknown trace or a failed
 * read takes the waterfall's place.
 */
export const load: PageServerLoad = async ({ locals, params, url, request }) => {
  const cursor = url.searchParams.get('cursor');
  const path = `/telemetry/traces/${encodeURIComponent(params.traceId)}${cursor ? `?cursor=${encodeURIComponent(cursor)}` : ''}`;
  const response = await locals.platformSession!.api('GET', path, undefined, request.signal);
  const trace: Read<ServerTraceDetail> = response.ok ? { ok: true, data: (await response.json()) as ServerTraceDetail } : { ok: false, problem: await upstreamProblem(response) };
  return { traceId: params.traceId, paged: cursor !== null, trace };
};
