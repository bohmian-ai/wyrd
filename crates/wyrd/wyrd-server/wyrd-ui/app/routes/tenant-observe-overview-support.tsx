import type { LoaderFunctionArgs } from 'react-router';
import { OVERVIEW_SECTIONS, RangeSchema, inputProblem, loadOverviewSection, resolveRange } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { untilDeparted } from '$lib/server/support';
import { readOverview } from '$lib/observe-host';
import { refuse, requireApiSession } from '~/server/session';

/**
 * One Observe Overview section, named by `section`, over the range and
 * selection the search params name, as this tenant's browser session. The
 * page reads each section in its own request, so a held section holds only
 * itself, and the browser cancels a superseded or abandoned section by
 * closing its request, which stops its upstream read. A malformed range or
 * an unknown section reads nothing.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const session = await requireApiSession(params.tenantKey, request);
  const search = new URL(request.url).searchParams;
  const section = OVERVIEW_SECTIONS.find((each) => each === search.get('section'));
  if (!section) return refuse(inputProblem('Overview', { path: ['section'], message: `must be one of ${OVERVIEW_SECTIONS.join(', ')}` }));
  const state = readOverview(search);
  const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
  if (!applied.success) return refuse(inputProblem('Overview', applied.error.issues[0]));
  const range = resolveRange(applied.data);
  return Response.json(
    await untilDeparted({ request }, (signal) =>
      loadOverviewSection(section, { service: state.service, environment: state.environment }, { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range, signal }),
    ),
  );
}
