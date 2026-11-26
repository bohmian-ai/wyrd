import { json } from '@sveltejs/kit';
import { signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/**
 * Preview one unsaved chart as this session: the posted `{chart, range}` runs
 * once through the shared analytics execution, read with this viewer's own
 * data access, and nothing is stored. An optional `scope` keeps one exact
 * Service's population, as its Charts tab reads.
 */
export const POST: RequestHandler = async ({ locals, request }) => {
  const session = signedIn(locals);
  const body = (await request.json().catch(() => null)) as { chart?: unknown; range?: unknown; scope?: unknown } | null;
  if (typeof body?.chart !== 'object' || body.chart === null) return json({ code: 'WYRD_SPEC_400_VALIDATION', title: 'chart must be an object', status: 400 }, { status: 400 });
  const response = await session.api(
    'POST',
    '/analytics/execute',
    { target: { definition: { kind: 'chart', spec: body.chart } }, selections: { ...(body.range ? { range: body.range } : {}), ...(body.scope ? { scope: body.scope } : {}) } },
    request.signal
  );
  return relayAnswer(response, 'The chart could not be previewed');
};
