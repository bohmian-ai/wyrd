import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, inputProblem, loadPanel, resolveRange, type Problem, type RecordDetailProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { appliedRange, readState } from '$lib/observe-host';
import { requireTenantSession } from '~/server/session';

/**
 * One span's record, read alone when the reader selects it in an open trace. Takes the Observe page's search params.
 * Names the principal it was read as, so the page never shows one viewer's record to another, and echoes
 * the read's `seq`, so the page and the shell tell its answer from one asked before it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? 'dev', request);
  const viewer = session.principalId;
  const seq = Number(url.searchParams.get('seq'));
  const traceId = url.searchParams.get('trace');
  const spanId = url.searchParams.get('span');
  if (!traceId || !spanId) throw new Response('trace and span are required', { status: 400 });
  const applied = RangeSchema.safeParse(appliedRange(readState(url.searchParams)));
  if (!applied.success) return { viewer, traceId, spanId, seq, record: inputProblem('Observe', applied.error.issues[0]) as RecordDetailProps | Problem };
  const record = (await loadPanel(
    'RecordDetail',
    { traceId, spanId },
    {
      executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)),
      range: resolveRange(applied.data),
      signal: request.signal,
    }
  )) as RecordDetailProps | Problem;
  return { viewer, traceId, spanId, seq, record };
}
