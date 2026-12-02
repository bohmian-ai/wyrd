import { json } from '@sveltejs/kit';
import { OVERVIEW_SECTIONS, RangeSchema, inputProblem, loadOverviewSection, resolveRange, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { untilDeparted } from '$lib/server/support';
import { readOverview } from '$lib/observe-host';
import type { RequestHandler } from './$types';

/**
 * One Observe Overview section, named by `section`, over the range and
 * selection the search params name, as this tenant's browser session. The
 * page reads each section in its own request, so a held section holds only
 * itself, and the browser cancels a superseded or abandoned section by
 * closing its request, which stops its upstream read. A malformed range or
 * an unknown section reads nothing.
 */
export const GET: RequestHandler = async (event) => {
  const session = event.locals.browserSession ?? reject('unauthenticated');
  const params = event.url.searchParams;
  const section = OVERVIEW_SECTIONS.find((each) => each === params.get('section'));
  if (!section) return refuse(inputProblem('Overview', { path: ['section'], message: `must be one of ${OVERVIEW_SECTIONS.join(', ')}` }));
  const state = readOverview(params);
  const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
  if (!applied.success) return refuse(inputProblem('Overview', applied.error.issues[0]));
  const range = resolveRange(applied.data);
  return json(await untilDeparted(event, (signal) => loadOverviewSection(section, { service: state.service, environment: state.environment }, { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), range, signal })));
};

/** Answer a refused section with its stable problem. */
function refuse(problem: Problem): Response {
  return json(problem, { status: problem.status ?? 400, headers: { 'content-type': 'application/problem+json' } });
}
