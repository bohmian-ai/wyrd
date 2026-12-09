import type { LoaderFunctionArgs } from 'react-router';
import { relayAnswer } from '$lib/server/problem';
import { requireApiSession } from '~/server/session';

/** One dashboard's maintainer and one page of grants as this session, read when its Share drawer opens and for each further page it asks for with `after`; only a manager is answered. */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const after = new URL(request.url).searchParams.get('after');
  const query = after ? `?${new URLSearchParams({ after })}` : '';
  const response = await session.api('GET', `/analytics/assets/${encodeURIComponent(params.id ?? '')}/access${query}`, undefined, request.signal);
  return relayAnswer(response, 'Access could not be read');
}
