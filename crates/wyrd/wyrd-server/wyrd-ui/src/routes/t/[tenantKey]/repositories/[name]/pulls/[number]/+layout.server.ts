import { redirect } from '@sveltejs/kit';
import { loadReviewHistory, resolveRepository, validatePanel, type ReviewSetsInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { readCursor } from '$lib/repositories-host';
import type { LayoutServerLoad } from './$types';

/**
 * One pull request's review history page (P1) as this tenant's browser
 * session, by the provider identity in the URL. It reads only the identity
 * and the `history` cursor, so following the history reruns this read alone
 * and changing the selected review or its member page never reruns it. A
 * link without the identity names only the Repository Card: it is resolved
 * once through that Card and redirected to the identity link.
 */
export const load: LayoutServerLoad = async ({ locals, params, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const executor = nodeExecutor(session.client(), (path) => session.api('GET', path));
  const pull = { name: params.name, number: Number(params.number) };
  const host = url.searchParams.get('host');
  const repository_id = url.searchParams.get('repository_id');
  if (!host || !repository_id) {
    const identity = await resolveRepository(params.name, { executor, signal: request.signal });
    if ('code' in identity) return { ...pull, problem: identity };
    const search = new URLSearchParams(url.search);
    search.set('host', identity.host);
    search.set('repository_id', identity.repository_id);
    redirect(307, `${url.pathname}?${search}`);
  }
  const history = readCursor(url.searchParams, 'history');
  const valid = validatePanel('ReviewSets', { host, repository_id, number: pull.number, ...(history ? { history } : {}) });
  if ('code' in valid) return { ...pull, problem: valid };
  const input = valid.input as ReviewSetsInput;
  return { ...pull, identity: { host: input.host, repository_id: input.repository_id }, ...(history ? { historyCursor: history } : {}), history: await loadReviewHistory(input, { executor, signal: request.signal }) };
};
