/**
 * The pinned review of one pull request, read apart from the review history
 * its parent route reads, so following the member pages rereads only this.
 * The parent draws the page; this route draws nothing.
 */
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import { loadReview, validatePanel, type ReviewSetsInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { readCursor } from '$lib/repositories-host';
import { requireTenantSession } from '~/server/session';

/**
 * The review the URL pins as `set`: its member page (P2), their executions
 * (P3) and failed requirements (P4), read beside the history. With none
 * pinned this reads nothing: the latest review is the history's first row, so
 * the parent route reads it after the history. Names the principal it was
 * read as, since the parent's history is held while a pin changes.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? 'dev', request);
  const host = url.searchParams.get('host');
  const repository_id = url.searchParams.get('repository_id');
  const set = url.searchParams.get('set');
  const viewer = session.principalId;
  if (!host || !repository_id || !set) return null;
  const members = readCursor(url.searchParams, 'members');
  const valid = validatePanel('ReviewSets', { host, repository_id, number: Number(params.number), generation: set, ...(members ? { members } : {}) });
  if ('code' in valid) return { viewer, generation: set, membersCursor: members, selected: { state: 'error' as const, problem: valid } };
  const input = valid.input as ReviewSetsInput;
  const selected = await loadReview(input, set, { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal });
  return { viewer, generation: set, membersCursor: members, selected };
}

/**
 * Rereads for another pull request, review or pinned member page; following
 * the history, or the latest review's member pages (which the parent reads),
 * rereads nothing here.
 */
export function shouldRevalidate({ currentUrl, nextUrl, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  const changed = (name: string) => currentUrl.searchParams.get(name) !== nextUrl.searchParams.get(name);
  return changed('host') || changed('repository_id') || changed('set') || (Boolean(nextUrl.searchParams.get('set')) && changed('members'));
}

export default function TenantRepositoryPrReview() {
  return null;
}
