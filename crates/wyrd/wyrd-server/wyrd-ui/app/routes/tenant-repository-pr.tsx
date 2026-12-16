/**
 * One pull request of a Repository: one page of its reviews and the selected
 * review's members. The URL holds the provider identity, the pinned review
 * and both page cursors, so reload, a copied link and Back restore the same
 * view; the plain link follows the latest review. A member opens its exact
 * execution page, where its review report is read.
 */
import { useEffect, useRef, useState } from 'react';
import { Outlet, redirect, useFetcher, useLoaderData, useNavigate, useRevalidator, useRouteLoaderData, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState, CardRef, QueryParam } from 'wyrd-ai-ui/contract';
import { loadReview, loadReviewHistory, resolveRepository, reviewSets, validateIntent, validatePanel, type ReviewSetsInput } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { requestable } from '$lib/access';
import { writeDetail } from '$lib/cards-host';
import { heldReview, latestReviewHref, pullHref, readCursor, sameCursor } from '$lib/repositories-host';
import { writeExecution } from '$lib/verify-host';
import type { loader as reviewLoader } from './tenant-repository-pr-review';
import { AccessRequest } from '~/components/AccessRequest';
import { Crumbs } from '~/components/Crumbs';
import { BODY, ProblemNotice } from '~/components/repositories/parts';
import { ReviewSets } from '~/components/repositories/ReviewSets';
import { requireTenantSession } from '~/server/session';

/**
 * One pull request's review history page (P1) as this tenant's browser
 * session, by the provider identity in the URL. The pinned review is the
 * child route's read, beside this one. With none pinned, the latest review is
 * this history's first row, so its members, executions and failed
 * requirements (P2 to P4) are read here after it; a continued history page
 * without a pin selects nothing rather than guess. At most four statements
 * across both routes, whatever the number of members. Later latest-member
 * pages and a return to the latest are the pinned review route's read of that
 * same generation, so the history is read again only for another identity or
 * history page, a write or Refresh. A link without the
 * identity names only the Repository Card: it is resolved once through that
 * Card and redirected to the identity link.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const pull = { tenantKey, viewer: session.principalId, name: params.name ?? '', number: Number(params.number) };
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal };
  const host = url.searchParams.get('host');
  const repository_id = url.searchParams.get('repository_id');
  if (!host || !repository_id) {
    const identity = await resolveRepository(pull.name, context);
    if ('code' in identity) return { ...pull, problem: identity, reviews: undefined };
    const search = new URLSearchParams(url.search);
    search.set('host', identity.host);
    search.set('repository_id', identity.repository_id);
    throw redirect(`${url.pathname}?${search}`, 307);
  }
  const cursor = readCursor(url.searchParams, 'history');
  const pinned = Boolean(url.searchParams.get('set'));
  // The member page belongs to the latest review only while none is pinned.
  const members = pinned ? undefined : readCursor(url.searchParams, 'members');
  const valid = validatePanel('ReviewSets', { host, repository_id, number: pull.number, ...(cursor ? { history: cursor } : {}), ...(members ? { members } : {}) });
  if ('code' in valid) return { ...pull, problem: valid, reviews: undefined };
  const input = valid.input as ReviewSetsInput;
  const history = await loadReviewHistory(input, context);
  const first = !pinned && !cursor && history.state === 'populated' ? history.data.reviews[0].generation : undefined;
  const latest = first ? { generation: first, membersCursor: members, selected: await loadReview(input, first, context) } : undefined;
  return { ...pull, problem: undefined, reviews: { identity: { host: input.host, repository_id: input.repository_id }, historyCursor: cursor, history, latest } };
}

/**
 * Rereads for another pull request, identity or history page, a write and
 * Refresh. Pinning, unpinning and member pages reread nothing here: the
 * pinned review route reads that generation.
 */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  const changed = (name: string) => currentUrl.searchParams.get(name) !== nextUrl.searchParams.get(name);
  return changed('host') || changed('repository_id') || changed('history');
}

export const meta = ({ params }: { params: { name?: string; number?: string } }) => [{ title: `${params.name ?? ''}#${params.number ?? ''} · Repositories · Wyrd` }];

export default function TenantRepositoryPr() {
  const data = useLoaderData<typeof loader>();
  const pinned = useRouteLoaderData<typeof reviewLoader>('routes/tenant-repository-pr-review') ?? undefined;
  /**
   * Either route is held while the other rereads, so after another tab signs
   * in as someone else the history and the pinned review can name different
   * viewers. Neither is shown beside the other then: the page draws no
   * reviews until both are read again as the session's viewer.
   */
  const mixed = Boolean(pinned) && pinned?.viewer !== data.viewer;
  const revalidator = useRevalidator();
  useEffect(() => {
    if (mixed) void revalidator.revalidate();
  }, [mixed]);
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const [params] = useSearchParams();
  const [actions, setActions] = useState<Record<string, ActionState>>({});
  const identity = data.reviews?.identity;
  /** The review the visible link pins; a fetched latest page never pins one. */
  const set = params.get('set') ?? undefined;
  const members = readCursor(params, 'members');
  const history = data.reviews?.history;
  const first = !set && !data.reviews?.historyCursor && history?.state === 'populated' ? history.data.reviews[0].generation : undefined;
  // The latest review's page the history load read, else one read of exactly that generation and member page.
  const latestHref = identity && latestReviewHref(base, { repository: data.name, number: data.number, ...identity, first, members }, data.reviews?.latest);
  const latest = useFetcher<typeof reviewLoader>();
  useEffect(() => {
    if (latestHref) void latest.load(latestHref);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [latestHref]);
  // A reply for another viewer, generation or member page than the link now names is dropped.
  const reply = latestHref && latest.data && latest.data.viewer === data.viewer && latest.data.generation === first && sameCursor(latest.data.membersCursor, members) ? latest.data : undefined;
  const current = set ? pinned : first ? (latestHref ? reply : data.reviews?.latest) : undefined;
  // While the latest review's next page is read, the page shown last stays, only when it is that same review.
  const scope = identity && JSON.stringify([data.viewer, data.name, data.number, identity.host, identity.repository_id, data.reviews?.historyCursor ?? null, set ?? first ?? null]);
  const last = useRef<{ scope: string; value: NonNullable<typeof current> }>(undefined);
  if (current && scope) last.current = { scope, value: current };
  const shown = current ?? (latestHref ? heldReview(last.current, scope) : undefined);
  const view =
    !mixed &&
    data.reviews &&
    reviewSets(
      {
        ...data.reviews.identity,
        number: data.number,
        ...(set ? { generation: set } : {}),
        ...(data.reviews.historyCursor ? { history: data.reviews.historyCursor } : {}),
        ...(shown?.membersCursor ? { members: shown.membersCursor } : {}),
      },
      data.reviews.history,
      shown?.selected,
    );

  /** The URL of each navigation the reviews offer, so it is a real link. */
  function link(intent: ActionIntent): string | undefined {
    const input = intent.input as { generation?: string; history?: QueryParam[]; members?: QueryParam[]; execution_id?: string; card_ref?: CardRef };
    if (intent.name === 'review_set.open') return pullHref(base, { repository: data.name, number: data.number, ...identity, ...input });
    if (intent.name === 'record.open' && input.execution_id) return `${base}/verify/executions/${encodeURIComponent(input.execution_id)}`;
    if (intent.name === 'report.open' && input.execution_id) return `${base}/verify/executions/${encodeURIComponent(input.execution_id)}${writeExecution({ node: 'report' })}`;
    if (intent.name === 'card.open' && input.card_ref) return `${base}/cards/detail${writeDetail(input.card_ref)}`;
    return undefined;
  }

  function onaction(intent: ActionIntent) {
    const valid = validateIntent('ReviewSets', intent);
    if ('code' in valid) return setActions({ [intent.name]: { state: 'error', problem: valid } });
    const to = link(valid);
    if (!to) return;
    setActions({});
    void navigate(to, { preventScrollReset: valid.name === 'review_set.open' });
  }

  return (
    <>
      <Crumbs
        items={[
          { label: data.tenantKey },
          { label: 'Repositories', href: `${base}/repositories` },
          { label: data.name, href: `${base}/repositories?${new URLSearchParams({ q: data.name })}` },
          { label: `#${data.number}` },
        ]}
      />
      {data.problem ? (
        <div className={BODY}>
          <ProblemNotice problem={data.problem} />
        </div>
      ) : view ? (
        <>
          <ReviewSets {...view} link={link} actions={actions} onaction={onaction} />
          {requestable(view) && (
            <div className="px-6 pb-8">
              <AccessRequest action="Read this Repository's pull requests" />
            </div>
          )}
        </>
      ) : null}
      {/* The pinned review's route: it reads beside the history and draws nothing. */}
      <Outlet />
    </>
  );
}
