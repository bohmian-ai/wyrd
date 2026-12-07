import type { LoaderFunctionArgs } from 'react-router';
import { relayAnswer } from '$lib/server/problem';
import { requireApiSession } from '~/server/session';

/**
 * The application selector's next page as this tenant's browser session:
 * the names after `after`, one bounded keyset page, with its own
 * continuation. The selector asks only when the reader requests more.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const after = new URL(request.url).searchParams.get('after');
  const query = after ? `?${new URLSearchParams({ after })}` : '';
  return relayAnswer(await session.api('GET', `/rum/applications${query}`, undefined, request.signal), 'Applications could not be listed');
}
