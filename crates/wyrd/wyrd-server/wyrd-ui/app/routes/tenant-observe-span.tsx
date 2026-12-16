import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, inputProblem, loadPanel, type Problem, type RecordDetailProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { appliedRange, logParam, readState, stateRange } from '$lib/observe-host';
import { requireTenantSession } from '~/server/session';

/**
 * One record read alone: a log record by its `log` key, or a span by its
 * `trace` and `span`, never both, over the range the search names. Names the
 * principal it was read as, so the page never shows one viewer's record to
 * another, and echoes the read's `seq`, so the page and the shell tell its
 * answer from one asked before it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? 'dev', request);
  const viewer = session.principalId;
  const seq = Number(url.searchParams.get('seq'));
  const [log, traceId, spanId] = ['log', 'trace', 'span'].map((name) => url.searchParams.get(name));
  const shape = log !== null && traceId === null && spanId === null ? { log: logParam(log) } : log === null && traceId && spanId ? { traceId, spanId } : undefined;
  if (!shape) throw new Response('exactly one of log, or trace and span, is required', { status: 400 });
  const asked = readState(url.searchParams);
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) return { viewer, traceId, spanId, seq, record: inputProblem('Observe', applied.error.issues[0]) as RecordDetailProps | Problem };
  const record = (await loadPanel('RecordDetail', shape, {
    executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)),
    range: stateRange(asked, applied.data),
    signal: request.signal,
  })) as RecordDetailProps | Problem;
  return { viewer, traceId, spanId, seq, record };
}
