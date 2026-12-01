import { fail, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset } from 'wyrd-ai';
import { RangeSchema, inputProblem, loadObserveOverview, resolveRange } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { act, call } from '$lib/server/admin';
import { overviewDashboard, readOverview } from '$lib/observe-host';
import type { Actions, PageServerLoad } from './$types';

/**
 * The Observe Overview as this tenant's browser session. The range resolves
 * once, so every section reads the same bounds; each section is its own read,
 * streamed to the page as it settles, so a refused, failed or slow signal
 * stops or holds only its own sections. A malformed range issues no read.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = readOverview(url.searchParams);
  const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
  if (!applied.success) return { selection: state, problem: inputProblem('Overview', applied.error.issues[0]) };
  const range = resolveRange(applied.data);
  const overview = loadObserveOverview({ service: state.service, environment: state.environment }, { executor: nodeExecutor(session.client()), range, signal: request.signal });
  return { selection: state, overview };
};

export const actions: Actions = {
  /**
   * Save as dashboard: create a private dashboard copy of this Overview's
   * selection through the shared analytics API, then open it for editing.
   * Reads no telemetry; the copy's panels run as their viewer.
   */
  save: (event) =>
    act(event, async (_form, session) => {
      const state = readOverview(event.url.searchParams);
      const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
      if (!applied.success) return fail(400, { problem: inputProblem('Overview', applied.error.issues[0]) });
      const created = (await (await call(session, 'POST', '/analytics/assets', overviewDashboard(state, resolveRange(applied.data)))).json()) as AnalyticsAsset;
      redirect(303, `${event.url.pathname.replace(/\/overview$/, '')}/dashboards/${encodeURIComponent(created.summary.id)}?edit=1`);
    })
};
