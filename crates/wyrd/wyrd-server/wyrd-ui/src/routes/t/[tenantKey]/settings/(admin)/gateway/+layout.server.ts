import { redirect } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { frozenWindow, loadPanels, rangeOf, settled, tabOf, windowOf } from '$lib/gateway';
import { read, settle } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import type { LayoutServerLoad } from './$types';

/**
 * The Overview's range inputs and everything they alone decide: the
 * deployment choices and recording health from its administration view, and
 * the four tile and chart reads, each streamed as its own promise. The one
 * window every Overview read shares is resolved at the URL's `at`; without one, this
 * resolves it from the clock and redirects to it with the model cursor
 * dropped, so a range, deployment or refresh link resolves a new window for
 * every panel and the table alike. Paging keeps `at`, so it reruns none of
 * this. A form post's page renders the panels settled, keeping the action's
 * status.
 */
export const load: LayoutServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  if (tabOf(url.searchParams.get('tab')) !== 'overview') return { overview: null };
  const range = rangeOf(url.searchParams.get('range'));
  let window = frozenWindow(range, url.searchParams.get('at'));
  // A form post's answer keeps the action's status, so it renders the window here rather than redirect.
  if (!window && request.method !== 'GET') window = windowOf(range, Date.now());
  if (!window) {
    const resolved = new URL(url);
    resolved.searchParams.set('at', String(Date.now()));
    resolved.searchParams.delete('after');
    resolved.searchParams.delete('before');
    redirect(303, `${resolved.pathname}${resolved.search}`);
  }
  // The deployment filter is a bound parameter; a name no deployment has matches no call.
  const deployment = url.searchParams.get('deployment') || null;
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
