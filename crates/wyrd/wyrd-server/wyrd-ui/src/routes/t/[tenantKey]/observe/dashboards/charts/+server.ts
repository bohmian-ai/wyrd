import { signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/** The newest page of library charts this session may read, for a dashboard editor's picker; read only when editing starts. */
export const GET: RequestHandler = async ({ locals, request }) => {
  const session = signedIn(locals);
  const response = await session.api('GET', '/analytics/assets?kind=chart', undefined, request.signal);
  return relayAnswer(response, 'Charts could not be listed');
};
