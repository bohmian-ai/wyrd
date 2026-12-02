import { loadReview, validatePanel, type ReviewSetsInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { readCursor } from '$lib/repositories-host';
import type { PageServerLoad } from './$types';

/**
 * The selected review of one pull request: its member page (P2), their
 * executions (P3) and failed requirements (P4). A pinned `set` is read
 * beside the history; with none, the latest review is the history's first
 * row, so only then does this wait for the history. A continued history page
 * without a pin selects nothing rather than guess. Following the member
 * pages reruns this read alone.
 */
export const load: PageServerLoad = async ({ locals, params, url, request, parent }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const host = url.searchParams.get('host');
  const repository_id = url.searchParams.get('repository_id');
  if (!host || !repository_id) return {};
  const set = url.searchParams.get('set');
  const members = readCursor(url.searchParams, 'members');
  const valid = validatePanel('ReviewSets', { host, repository_id, number: Number(params.number), ...(set === null ? {} : { generation: set }), ...(members ? { members } : {}) });
  if ('code' in valid) return {};
  const input = valid.input as ReviewSetsInput;
  let generation = input.generation;
  if (!generation) {
    const layout = await parent();
    if (layout.historyCursor || !layout.history || layout.history.state !== 'populated') return { generation: input.generation, membersCursor: members };
    generation = layout.history.data.reviews[0].generation;
  }
  const selected = await loadReview(input, generation, { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal });
  return { ...(input.generation ? { generation: input.generation } : {}), ...(members ? { membersCursor: members } : {}), selected };
};
