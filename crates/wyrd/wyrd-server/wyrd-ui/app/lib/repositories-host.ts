/**
 * The Repositories pages' URL state: the index search, Show choice and page, one
 * exact Repository version with its declaration tab, one pull request with
 * its pinned review set, and the index state a detail page returns to. Every field round-trips through the URL.
 */
import type { CardRef } from 'wyrd-ai-ui';
import type { PullRequestRef, QueryParam, RepositoryIndexInput } from 'wyrd-ai-ui/loaders';
import { readState, writeState, type HostFilter } from './observe-host';

/** The index input a URL names; the catalog schema validates it before any read. */
export function readIndex(params: URLSearchParams): Record<string, unknown> {
  return Object.fromEntries(Object.entries({ query: params.get('q') ?? undefined, show: params.get('show') ?? undefined, cursor: params.get('cursor') ?? undefined }).filter(([, value]) => value !== undefined));
}

/** The index URL search for `input`. */
export function writeIndex(input: RepositoryIndexInput): string {
  const params = new URLSearchParams();
  if (input.query) params.set('q', input.query);
  if (input.show && input.show !== 'all') params.set('show', input.show);
  if (input.cursor) params.set('cursor', input.cursor);
  return params.size ? `?${params}` : '';
}

/** The index search a page was opened from: only a search string returns, never another path. */
export function readBack(params: URLSearchParams): string {
  const back = params.get('back');
  return back?.startsWith('?') ? back : '';
}

const withBack = (params: URLSearchParams, back?: string) => {
  if (back) params.set('back', back);
  return params.size ? `?${params}` : '';
};

/** The page of one exact Repository Card version. */
export function repositoryHref(base: string, ref: CardRef, extra: { declaration?: string; chooser?: string; back?: string } = {}): string {
  const params = new URLSearchParams({ version: ref.version });
  if (extra.declaration && extra.declaration !== 'yaml') params.set('declaration', extra.declaration);
  if (extra.chooser !== undefined) params.set('chooser', extra.chooser);
  return `${base}/repositories/${encodeURIComponent(ref.name)}${withBack(params, extra.back)}`;
}

/** What a pull request link names: the Repository Card a route shows, the number, its provider identity when known and one exact review generation. */
export type PullLink = Pick<PullRequestRef, 'repository' | 'number' | 'host' | 'repository_id' | 'generation'> & {
  /** Continue the review history after this row. */
  readonly history?: readonly QueryParam[];
  /** Continue the selected review's members after this row. */
  readonly members?: readonly QueryParam[];
};

/**
 * One pull request's reviews: the plain link follows the latest review and
 * `generation` pins one exact review. The provider identity rides in the
 * link so the page reads by it; a link without it is resolved once.
 */
export function pullHref(base: string, link: PullLink): string {
  const params = new URLSearchParams();
  if (link.host && link.repository_id) {
    params.set('host', link.host);
    params.set('repository_id', link.repository_id);
  }
  if (link.generation) params.set('set', link.generation);
  if (link.history) params.set('history', JSON.stringify(link.history));
  if (link.members) params.set('members', JSON.stringify(link.members));
  return `${base}/repositories/${encodeURIComponent(link.repository)}/pulls/${link.number}${params.size ? `?${params}` : ''}`;
}

/** Whether two page cursors name the same page; absent is the first page. */
export const sameCursor = (a?: readonly QueryParam[], b?: readonly QueryParam[]) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);

/**
 * The one read the latest review's member page needs while no review is
 * pinned: exactly `first`, the history's newest generation, with the
 * link's member cursor, through the pinned review's route. The browser link
 * stays unpinned; only this read names the generation. None when a review is
 * pinned, no latest is known, or `loaded` already is that page.
 */
export function latestReviewHref(base: string, { first, history: _history, ...link }: PullLink & { readonly first?: string }, loaded?: { readonly generation: string; readonly membersCursor?: readonly QueryParam[] }): string | undefined {
  if (link.generation || !first) return undefined;
  if (loaded?.generation === first && sameCursor(loaded.membersCursor, link.members)) return undefined;
  return pullHref(base, { ...link, generation: first }).replace('?', '?index&');
}

/**
 * What a pull request page shows while the review its link names is read:
 * the review shown last only when it is that same review, `scope` naming the
 * pull request, history page and generation, as while its next member page
 * is read. Another review's members and cursor never stand in.
 */
export function heldReview<T>(last: { readonly scope: string; readonly value: T } | undefined, scope: string | undefined): T | undefined {
  return scope !== undefined && last?.scope === scope ? last.value : undefined;
}

/** A page cursor a URL holds under `name`: the JSON array of one row's cursor values, else undefined. */
export function readCursor(params: URLSearchParams, name: string): QueryParam[] | undefined {
  try {
    const value: unknown = JSON.parse(params.get(name) ?? 'null');
    return Array.isArray(value) ? (value as QueryParam[]) : undefined;
  } catch {
    return undefined;
  }
}

/** The page of one reachable GitHub repository that has no Card. */
export function undeclaredHref(base: string, repositoryId: string, back?: string): string {
  return `${base}/repositories/github/${encodeURIComponent(repositoryId)}${withBack(new URLSearchParams(), back)}`;
}

/** The range a Repository's activity reads, and Verify opens with. */
export const ACTIVITY_LAST = '30d';
/** The executions of one Repository Card, every version: the shared source's Repository-family identity. */
export const activityWhere = (name: string): HostFilter[] => [{ column: 'repository', value: name }];

/** Verify, filtered to one Repository's executions over the same range. */
export function verifyHref(base: string, name: string): string {
  return `${base}/verify?${writeState({ ...readState(new URLSearchParams()), signal: 'traces', last: ACTIVITY_LAST, where: activityWhere(name) })}`;
}
