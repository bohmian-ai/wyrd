import type { ActionFunctionArgs } from 'react-router';
import { wyrdProblem } from 'wyrd-ai-ui/loaders';
import { relayAnswer } from '$lib/server/problem';
import { refuse, requireApiSession } from '~/server/session';

/**
 * Run every panel of one dashboard as this session for the posted
 * `{selections}`: one server execution, whatever the panel count. The
 * browser's abort closes this request and with it the server's reads.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const body = (await request.json().catch(() => null)) as { selections?: unknown } | null;
  if (typeof body?.selections !== 'object' || body.selections === null) return refuse(wyrdProblem('validation', 'selections must be an object'));
  const response = await session.api('POST', `/analytics/dashboards/${encodeURIComponent(params.id ?? '')}/execute`, { selections: body.selections }, request.signal);
  return relayAnswer(response, 'The dashboard could not be run');
}
