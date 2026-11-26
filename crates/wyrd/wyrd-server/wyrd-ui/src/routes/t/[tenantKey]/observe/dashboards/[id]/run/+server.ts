import { json } from '@sveltejs/kit';
import { id, signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/**
 * Run every panel of one dashboard as this session for the posted
 * `{selections}`: one server execution, whatever the panel count. The
 * browser's abort closes this request and with it the server's reads.
 */
export const POST: RequestHandler = async ({ locals, params, request }) => {
  const session = signedIn(locals);
  const body = (await request.json().catch(() => null)) as { selections?: unknown } | null;
  if (typeof body?.selections !== 'object' || body.selections === null) return json({ code: 'WYRD_SPEC_400_VALIDATION', title: 'selections must be an object', status: 400 }, { status: 400 });
  const response = await session.api('POST', `/analytics/dashboards/${id(params.id)}/execute`, { selections: body.selections }, request.signal);
  return relayAnswer(response, 'The dashboard could not be run');
};
