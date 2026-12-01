import { fail, redirect } from '@sveltejs/kit';
import type { AnalyticsAsset } from 'wyrd-ai';
import { RangeSchema, inputProblem, overviewBucket, resolveRange } from 'wyrd-ai-ui/loaders';
import { reject } from '$lib/server/auth/session';
import { act, call } from '$lib/server/admin';
import { overviewDashboard, readOverview } from '$lib/observe-host';
import type { Actions, PageServerLoad } from './$types';

/**
 * The Observe Overview's selection as this tenant's browser session, with
 * its range resolved once, so every section reads the same bounds. The load
 * reads no telemetry: the page reads each section from `overview/support` in
 * its own request, so a refused, failed or slow signal stops or holds only
 * its own sections, and a superseded or left section's read is cancelled. A
 * malformed range issues no read.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  if (!locals.browserSession) reject('unauthenticated');
  const state = readOverview(url.searchParams);
  const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
  if (!applied.success) return { selection: state, problem: inputProblem('Overview', applied.error.issues[0]) };
  const range = resolveRange(applied.data);
  return { selection: state, overview: { range, bucket: overviewBucket(range) } };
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
