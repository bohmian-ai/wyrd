import type { LoaderFunctionArgs } from 'react-router';
import { frozenWindow, rangeOf } from '$lib/gateway';
import { modelsPage } from '~/server/gateway';
import { requireTenantSession } from '~/server/session';

/**
 * A resource route: Previous and Next models read here, and only this loader
 * answers. It takes the Gateway page's search params and reads the model page
 * alone over the window `at` froze, so paging never reads the range panels or
 * the administration view again.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const window = frozenWindow(rangeOf(url.searchParams.get('range')), url.searchParams.get('at'));
  if (!window) throw new Response('at is required', { status: 400 });
  return modelsPage(session, window, url, request.signal);
}
