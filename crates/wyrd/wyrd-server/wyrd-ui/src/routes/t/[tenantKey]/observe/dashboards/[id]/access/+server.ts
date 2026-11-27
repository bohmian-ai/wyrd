import { id, signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/** One dashboard's maintainer and one page of grants as this session, read when its Share drawer opens and for each further page it asks for with `after`; only a manager is answered. */
export const GET: RequestHandler = async ({ locals, params, request, url }) => {
  const session = signedIn(locals);
  const after = url.searchParams.get('after');
  const query = after ? `?${new URLSearchParams({ after })}` : '';
  const response = await session.api('GET', `/analytics/assets/${id(params.id)}/access${query}`, undefined, request.signal);
  return relayAnswer(response, 'Access could not be read');
};
