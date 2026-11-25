import { RangeSchema, inputProblem, loadObserveOverview, resolveRange } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { readOverview } from '$lib/observe-host';
import type { PageServerLoad } from './$types';

/**
 * The Observe Overview as this tenant's browser session. The range resolves
 * once, so every section reads the same bounds; each section is its own read,
 * so a refused or failed signal stops only its own sections. A malformed
 * range issues no read.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = readOverview(url.searchParams);
  const applied = RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });
  if (!applied.success) return { selection: state, problem: inputProblem('Overview', applied.error.issues[0]) };
  const range = resolveRange(applied.data);
  const overview = await loadObserveOverview({ service: state.service, environment: state.environment }, { executor: nodeExecutor(session.client()), range, signal: request.signal });
  return { selection: state, overview };
};
