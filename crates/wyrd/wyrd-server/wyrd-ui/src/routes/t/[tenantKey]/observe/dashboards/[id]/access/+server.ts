import { id, signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/** One dashboard's maintainer and grants as this session, read when its Share drawer opens; only a manager is answered. */
export const GET: RequestHandler = async ({ locals, params, request }) => {
  const session = signedIn(locals);
  const response = await session.api('GET', `/analytics/assets/${id(params.id)}/access`, undefined, request.signal);
  return relayAnswer(response, 'Access could not be read');
};
