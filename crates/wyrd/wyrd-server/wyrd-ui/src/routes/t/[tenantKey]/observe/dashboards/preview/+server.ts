import { json } from '@sveltejs/kit';
import { signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/**
 * Preview one unsaved chart as this session: the posted `{chart, range}` runs
 * once through the shared analytics execution, read with this viewer's own
 * data access, and nothing is stored. An optional `service` keeps that
 * recorded Service name's population across every version, as its Charts tab
 * reads, and binds the name as the chart's `service`.
 */
export const POST: RequestHandler = async ({ locals, request }) => {
  const session = signedIn(locals);
  const body = (await request.json().catch(() => null)) as { chart?: unknown; range?: unknown; service?: unknown } | null;
  if (typeof body?.chart !== 'object' || body.chart === null) return json({ code: 'WYRD_SPEC_400_VALIDATION', title: 'chart must be an object', status: 400 }, { status: 400 });
  const response = await session.api(
    'POST',
    '/analytics/execute',
    {
      target: { definition: { kind: 'chart', spec: body.chart } },
      selections: { ...(body.range ? { range: body.range } : {}), ...(typeof body.service === 'string' ? { service: body.service } : {}) },
      ...(typeof body.service === 'string' ? { family: true } : {})
    },
    request.signal
  );
  return relayAnswer(response, 'The chart could not be previewed');
};
