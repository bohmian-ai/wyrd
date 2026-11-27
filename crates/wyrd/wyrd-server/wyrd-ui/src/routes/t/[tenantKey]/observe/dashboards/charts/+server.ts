import { signedIn } from '$lib/server/admin';
import { relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/** One page of library charts this session may read, newest first, for a dashboard editor's picker: the first when editing starts, then the page after `after` each time the editor asks for more. */
export const GET: RequestHandler = async ({ locals, request, url }) => {
  const session = signedIn(locals);
  const after = url.searchParams.get('after');
  const query = new URLSearchParams({ kind: 'chart', ...(after ? { after } : {}) });
  const response = await session.api('GET', `/analytics/assets?${query}`, undefined, request.signal);
  return relayAnswer(response, 'Charts could not be listed');
};
