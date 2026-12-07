import type { LoaderFunctionArgs } from 'react-router';
import { relayAnswer } from '$lib/server/problem';
import { requireApiSession } from '~/server/session';

/** One page of library charts this session may read, newest first, for a dashboard editor's picker: the first when editing starts, then the page after `after` each time the editor asks for more. */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const after = new URL(request.url).searchParams.get('after');
  const query = new URLSearchParams({ kind: 'chart', ...(after ? { after } : {}) });
  const response = await session.api('GET', `/analytics/assets?${query}`, undefined, request.signal);
  return relayAnswer(response, 'Charts could not be listed');
}
