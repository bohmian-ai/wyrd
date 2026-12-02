import type { CardTypes } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { loadPanels, modelCursor, pageWindow, rangeOf, settled, tabOf } from '$lib/gateway';
import { readCursor } from '$lib/repositories-host';
import { read, settle } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import type { LayoutServerLoad } from './$types';

/**
 * The Overview's range inputs and everything they alone decide: the
 * deployment choices and recording health from its administration view, and
 * the four tile and chart reads, each streamed as its own promise. It depends
 * on the tab, range and deployment only, so paging the model table, which the
 * page loads, reruns none of it. A cursor's frozen window is read untracked,
 * so a reload of a paged URL shows every panel over the same window. A form
 * post's page renders them settled, keeping the action's status.
 */
export const load: LayoutServerLoad = async ({ locals, url, request, untrack }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  if (tabOf(url.searchParams.get('tab')) !== 'overview') return { overview: null };
  const range = rangeOf(url.searchParams.get('range'));
  // The deployment filter is a bound parameter; a name no deployment has matches no call.
  const deployment = url.searchParams.get('deployment') || null;
  const cursor = untrack(() => modelCursor(readCursor(url.searchParams, 'after') ?? readCursor(url.searchParams, 'before')));
  const window = pageWindow(range, cursor, Date.now());
  const panels = loadPanels(
    nodeExecutor(session.client(), (path) => session.api('GET', path)),
    range,
    window,
    deployment,
    request.signal
  );
  const view = await settle(read<CardTypes.GatewayOverviewView>(session, '/admin/gateway/views/overview'));
  const overview = { range, deployment, window, view, ...panels };
  return { overview: request.method === 'GET' ? overview : await settled(overview) };
};
