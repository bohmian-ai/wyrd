/**
 * One pull request's reviews (`/t/$tenantKey/pulls/$host/$repositoryId/$number`).
 *
 * The URL either pins one review by its generation or follows the latest. A
 * pinned review reads its history and Verifiers together; the latest is only
 * known from the history, so its Verifiers follow, and what was chosen in an
 * earlier latest review is dropped once a newer one arrives. Choosing a Verifier reads
 * nothing: its report is a separate read the reader asks for.
 */
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { ArrowLeft, ArrowUpRight, RefreshCw, X } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { CodeReviewReport, SeverityTally, selectReport } from '@spa/components/CodeReviewReport';
import { ReadState } from '@spa/components/FacetRail';
import { CELL, HEADING, ROW, ROW_ACTIVE, SearchInput, WIDE } from '@spa/components/library';
import { OUTCOMES, NO_OUTCOME, Outcome } from '@spa/components/Outcome';
import {
  Badge,
  Button,
  EmptyState,
  LINK,
  Notice,
  ProblemNotice,
  SelectMenu,
  TableHead,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import type { PullRequestReview, PullRequestReviewMember, ReviewedPullRequest, VerificationDetails } from '@spa/generated/contracts';
import { fmtCode, fmtDuration, fmtShortId } from '@spa/lib/format';
import { LIST_PAGE_ROWS, type PullRoute, type PullSearch } from '@spa/lib/investigation';
import { executionDetailsQueryOptions, reviewMembersQueryOptions, reviewSearchQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import {
  SidebarExtra,
  TopBarActions,
  TopBarTitle,
  useRecordRecent,
  useSidebarVisible,
  useTenantSession,
} from '@spa/routes/tenant/TenantLayout';
import { PullLink, pullPath } from './links';

const PAD = 'px-5 max-[740px]:px-3';
const MUTED = 'm-0 text-[13px] text-[var(--muted)]';

/** What a member came to: a refusal, its verdict, its status, or nothing recorded yet. */
function memberOutcome({ admission, execution }: PullRequestReviewMember): { readonly value: string; readonly label?: string } {
  if (admission === 'refused') return { value: 'refused' };
  if (!execution) return { value: 'admitted', label: 'Not recorded yet' };
  return { value: execution.verdict ?? execution.status };
}

/** A completed execution is the only one whose report can be read. */
const previewable = ({ execution }: PullRequestReviewMember) => execution?.status === 'completed' && Boolean(execution.result_id);

export default function PullPage({ route, search: requested }: { readonly route: PullRoute; readonly search: PullSearch }) {
  const { tenant, principal_id } = useTenantSession();
  const navigate = useNavigate();
  const recordRecent = useRecordRecent();
  const sidebar = useSidebarVisible();
  const timeZone = readTimeZoneMode();
  const pull = useMemo<ReviewedPullRequest>(
    () => ({ host: route.host, repository_id: route.repositoryId, number: route.number }),
    [route.host, route.number, route.repositoryId],
  );

  const history = useQuery(
    reviewSearchQueryOptions(tenant, principal_id, {
      scope: { kind: 'pull_request', pull_request: pull },
      limit: LIST_PAGE_ROWS,
      ...(requested.history && { cursor: requested.history }),
    }),
  );
  const reviews = history.data?.items ?? [];
  const latest = requested.history === undefined ? reviews[0]?.generation : undefined;
  const superseded = requested.latest !== undefined && latest !== undefined && requested.latest !== latest;
  const search: PullSearch = superseded ? {} : requested;
  const generation = search.generation ?? latest;
  const members = useQuery({
    ...reviewMembersQueryOptions(tenant, principal_id, {
      pull_request: pull,
      generation: generation ?? '',
      limit: LIST_PAGE_ROWS,
      ...(search.members && { cursor: search.members }),
      ...(search.around && { execution_id: search.around }),
    }),
    // While the history is being read again, the latest review is not known yet.
    enabled: generation !== undefined && (search.generation !== undefined || !history.isFetching),
  });
  const review = members.data?.review ?? reviews.find((each) => each.generation === generation);
  const items = members.data?.items ?? [];
  const member = items.find(({ execution_id }) => execution_id === search.execution);

  /** Following the latest, a choice inside it names it, so it cannot carry over to the next review. */
  const show = (next: PullSearch) => {
    const inside = next.members ?? next.around ?? next.execution;
    const search = { ...next, latest: next.generation === undefined && inside !== undefined ? latest : undefined };
    void navigate({ to: '.', search: search as never, resetScroll: false });
  };
  useEffect(() => {
    if (superseded) void navigate({ to: '.', search: {} as never, replace: true, resetScroll: false });
  }, [navigate, superseded]);
  const refresh = async () => {
    if (search.generation !== undefined) {
      await Promise.all([history.refetch(), members.refetch()]);
      return;
    }
    const { data } = await history.refetch();
    // Another latest review reads its own Verifiers.
    if (generation !== undefined && data?.items[0]?.generation === generation) await members.refetch({ cancelRefetch: false });
  };
  /** Another review keeps the page of history it was chosen from and nothing of the previous review. */
  const reviewSearch = (each: PullRequestReview): PullSearch =>
    each.generation === latest ? {} : { generation: each.generation, ...(search.history && { history: search.history }) };
  const { generation: pinned, history: historyCursor, members: membersCursor, around } = search;
  const place: PullSearch = {
    ...(pinned && { generation: pinned }),
    ...(historyCursor && { history: historyCursor }),
    ...(membersCursor && { members: membersCursor }),
    ...(around && { around }),
  };

  const name = review ? `${review.full_name} #${route.number}` : `#${route.number}`;
  useEffect(() => {
    if (!review) return;
    recordRecent({
      key: `pull:${tenant}:${pull.host}:${pull.repository_id}:${pull.number}`,
      href: pullPath(tenant, pull),
      label: `${review.full_name} #${pull.number}`,
    });
  }, [pull, recordRecent, review, tenant]);

  const reviewLabel = (each: PullRequestReview) =>
    `${each.head_sha.slice(0, 7)} · ${fmtCode(each.admission_cause)} · ${fmtTimestamp(each.observed_at, timeZone)}`;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <TopBarTitle title={name} version={review ? review.head_sha.slice(0, 7) : ''} />
      <TopBarActions>
        <Button
          type="button"
          size="xs"
          variant="ghost"
          disabled={history.isFetching || members.isFetching}
          onClick={() => void refresh()}
        >
          <RefreshCw size={14} aria-hidden="true" />
          Refresh
        </Button>
      </TopBarActions>
      <SidebarExtra>
        <ReviewSets
          pull={pull}
          reviews={reviews}
          latest={latest}
          generation={generation}
          searchFor={reviewSearch}
          pager={
            <HistoryPager
              first={historyCursor === undefined}
              next={history.data?.next_cursor}
              onFirst={() => show({ ...place, history: undefined, ...(generation && { generation }) })}
              onOlder={(cursor) => generation && show({ ...place, generation, history: cursor })}
            />
          }
        />
        {search.execution !== undefined && items.length > 0 && (
          <nav aria-label="Verifiers" className="mt-4">
            <h2 className={HEADING}>Verifiers</h2>
            {items.map((each) => {
              const { value, label } = memberOutcome(each);
              const { Icon, ink } = OUTCOMES[value] ?? NO_OUTCOME;
              const active = each.execution_id === search.execution;
              return (
                <button
                  key={each.execution_id}
                  type="button"
                  aria-current={active || undefined}
                  title={`${each.verifier.name} v${each.verifier.version}`}
                  onClick={() => show({ ...place, execution: each.execution_id })}
                  className={cn(ROW, active && ROW_ACTIVE)}
                >
                  <Icon size={14} aria-label={label ?? fmtCode(value)} className={cn('shrink-0', ink)} />
                  <span className="truncate">{each.verifier.name}</span>
                </button>
              );
            })}
          </nav>
        )}
      </SidebarExtra>

      <ReadState query={history} loading="Loading reviews…">
        {(page) =>
          page.items.length === 0 && generation === undefined ? (
            <EmptyState
              title="No reviews you can read"
              description="Nothing has reviewed this pull request, or its executions are outside your access."
            />
          ) : (
            !sidebar && (
              <div className={cn(PAD, 'flex flex-wrap items-center gap-2 border-b border-[var(--border)] py-2')}>
                <SelectMenu
                  ariaLabel="Review"
                  value={generation ?? ''}
                  placeholder="Pinned review"
                  options={reviews.map((each) => ({
                    value: each.generation,
                    label: `${reviewLabel(each)}${each.generation === latest ? ' · Latest' : ''}`,
                  }))}
                  onChange={(next) => {
                    const chosen = reviews.find((each) => each.generation === next);
                    if (chosen) show(reviewSearch(chosen));
                  }}
                  triggerClassName="max-w-full text-[13px]"
                />
                <HistoryPager
                  first={historyCursor === undefined}
                  next={history.data?.next_cursor}
                  onFirst={() => show({ ...place, history: undefined, ...(generation && { generation }) })}
                  onOlder={(cursor) => generation && show({ ...place, generation, history: cursor })}
                />
              </div>
            )
          )
        }
      </ReadState>

      {generation !== undefined && (
        <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
          {review && <ReviewHeader review={review} generation={generation} pinned={pinned !== undefined} pull={pull} />}
          <ReadState query={members} loading="Loading Verifiers…">
            {(page) => (
              <>
                {page.executions_problem && (
                  <div className={cn(PAD, 'pt-3')}>
                    <ProblemNotice problem={page.executions_problem} title="Execution results unavailable" />
                  </div>
                )}
                {page.judgments_problem && (
                  <div className={cn(PAD, 'pt-3')}>
                    <ProblemNotice problem={page.judgments_problem} title="Failed requirements unavailable" />
                  </div>
                )}
                {search.execution === undefined ? (
                  <Members items={page.items} onOpen={(execution) => show({ ...place, execution })} />
                ) : (
                  <>
                    <div className={cn(PAD, 'flex shrink-0 items-center border-b border-[var(--border)] py-1.5')}>
                      <Button type="button" size="xs" variant="ghost" onClick={() => show(place)}>
                        <ArrowLeft size={14} aria-hidden="true" />
                        All Verifiers
                      </Button>
                    </div>
                    {member ? (
                      <MemberReader
                        key={member.execution_id}
                        member={member}
                        search={search}
                        onShow={(change) => show({ ...place, execution: member.execution_id, ...change })}
                      />
                    ) : (
                      <div className="p-5">
                        <Notice title="This Verifier is not on this page of the review" />
                      </div>
                    )}
                  </>
                )}
                {search.execution === undefined && (membersCursor || around || page.next_cursor) && (
                  <div className={cn(PAD, 'flex items-center gap-2 py-2 text-[13px] text-[var(--muted)]')}>
                    <span role="status" className="mr-auto">
                      {page.items.length} of {page.review.admitted + page.review.refused} Verifiers
                    </span>
                    <Button type="button" size="xs" disabled={!membersCursor && !around} onClick={() => show({ ...place, members: undefined, around: undefined })}>
                      First page
                    </Button>
                    <Button
                      type="button"
                      size="xs"
                      disabled={!page.next_cursor}
                      onClick={() => page.next_cursor && show({ ...place, members: page.next_cursor, around: undefined })}
                    >
                      More Verifiers
                    </Button>
                  </div>
                )}
              </>
            )}
          </ReadState>
        </div>
      )}
    </div>
  );
}

/* ── Reviews ───────────────────────────────────────────────────────────── */

function HistoryPager({
  first,
  next,
  onFirst,
  onOlder,
}: {
  readonly first: boolean;
  readonly next: string | null | undefined;
  readonly onFirst: () => void;
  readonly onOlder: (cursor: string) => void;
}) {
  if (first && !next) return null;
  return (
    <span className="flex gap-2 py-1">
      <Button type="button" size="xs" disabled={first} onClick={onFirst}>
        Newest reviews
      </Button>
      <Button type="button" size="xs" disabled={!next} onClick={() => next && onOlder(next)}>
        Older reviews
      </Button>
    </span>
  );
}

/** Every review of the pull request on this page. Two of one commit differ by cause, time and set. */
function ReviewSets({
  pull,
  reviews,
  latest,
  generation,
  searchFor,
  pager,
}: {
  readonly pull: ReviewedPullRequest;
  readonly reviews: readonly PullRequestReview[];
  readonly latest: string | undefined;
  readonly generation: string | undefined;
  readonly searchFor: (review: PullRequestReview) => PullSearch;
  readonly pager: ReactNode;
}) {
  const timeZone = readTimeZoneMode();
  if (reviews.length === 0) return null;
  return (
    <nav aria-label="Review sets">
      <h2 className={HEADING}>Review sets</h2>
      {reviews.map((review) => {
        const active = review.generation === generation;
        return (
          <PullLink
            key={review.generation}
            pull={pull}
            search={searchFor(review)}
            className={cn(ROW, 'h-auto items-start py-1.5 hover:no-underline', active && ROW_ACTIVE)}
          >
            <span data-review-set={review.generation} data-current={active || undefined} className="grid min-w-0 flex-1 gap-0.5">
              <span className="flex items-center gap-2">
                <code className="font-mono text-[12.5px]">{review.head_sha.slice(0, 7)}</code>
                {review.generation === latest && <Badge tone="declare">Latest</Badge>}
              </span>
              <span className="text-[12.5px] font-normal text-[var(--muted)]">
                {fmtCode(review.admission_cause)}
                <br />
                {fmtTimestamp(review.observed_at, timeZone)}
              </span>
            </span>
          </PullLink>
        );
      })}
      {pager}
    </nav>
  );
}

function ReviewHeader({
  review,
  generation,
  pinned,
  pull,
}: {
  readonly review: PullRequestReview;
  readonly generation: string;
  readonly pinned: boolean;
  readonly pull: ReviewedPullRequest;
}) {
  return (
    <header data-review-generation={generation} className={cn(PAD, 'grid shrink-0 gap-1 border-b border-[var(--border)] py-3.5')}>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <h2 className="m-0 min-w-0 text-[17px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere]">{review.title}</h2>
        <a
          href={`https://${pull.host}/${review.full_name}/pull/${pull.number}`}
          target="_blank"
          rel="noreferrer"
          className={cn(LINK, 'inline-flex items-center gap-1 text-[13px]')}
        >
          View on GitHub
          <ArrowUpRight size={14} aria-hidden="true" />
        </a>
        {pinned && (
          <PullLink pull={pull} className="text-[13px]">
            Follow latest review
          </PullLink>
        )}
      </div>
      <p className={cn(MUTED, 'flex flex-wrap items-center gap-x-2 gap-y-1')}>
        <span>{review.full_name}</span>·<code className="font-mono text-[12.5px]">{review.head_sha.slice(0, 7)}</code>·
        <span>{fmtCode(review.admission_cause)}</span>·<span>{fmtTimestamp(review.observed_at, readTimeZoneMode())}</span>·
        <span>
          Policy <CardLink card={review.policy} className="text-[13px]" />
        </span>
        ·<span>Review {fmtShortId(generation)}</span>
      </p>
      <p className={MUTED} data-review-counts>
        {review.admitted} admitted · {review.refused} refused{review.refused > 0 && ' (never started)'}
      </p>
    </header>
  );
}

/* ── Verifiers ─────────────────────────────────────────────────────────── */

function MemberOutcome({ member }: { readonly member: PullRequestReviewMember }) {
  const { value, label } = memberOutcome(member);
  return <Outcome value={value} label={label} className={value === 'refused' ? 'text-[var(--warn-text)]' : undefined} />;
}

function Members({ items, onOpen }: { readonly items: readonly PullRequestReviewMember[]; readonly onOpen: (execution: string) => void }) {
  const [query, setQuery] = useState('');
  const needle = query.trim().toLowerCase();
  const shown = items.filter(({ verifier }) => `${verifier.name} ${verifier.version}`.toLowerCase().includes(needle));
  return (
    <section aria-label="Verifiers">
      <div className={cn(PAD, 'flex items-center gap-3 border-b border-[var(--border)] py-2')}>
        <h3 className="m-0 text-[14px] font-semibold">Verifiers</h3>
        <SearchInput label="Filter Verifiers on this page" placeholder="Filter this page…" value={query} onChange={setQuery} className="ml-auto max-w-[260px]" />
      </div>
      <table aria-label="Verifiers in this review" className="w-full table-fixed border-collapse text-left">
        <TableHead>
          <tr>
            <th scope="col" className={CELL}>
              Verifier
            </th>
            <th scope="col" className={cn(CELL, 'w-[24%] max-[740px]:w-[40%]')}>
              Result
            </th>
            <th scope="col" className={cn(CELL, WIDE, 'w-[40%]')}>
              Detail
            </th>
          </tr>
        </TableHead>
        <tbody>
          {shown.map((member) => (
            <TableRow
              key={member.execution_id}
              data-member={member.execution_id}
              data-admission={member.admission}
              className="h-10 border-[var(--border-soft)]"
            >
              <td className={CELL}>
                <button type="button" onClick={() => onOpen(member.execution_id)} className={cn(LINK, 'block max-w-full truncate')}>
                  {member.verifier.name}{' '}
                  <span className="font-mono text-[12px] font-normal text-[var(--muted)]">v{member.verifier.version}</span>
                </button>
              </td>
              <td className={CELL}>
                <MemberOutcome member={member} />
              </td>
              <td className={cn(CELL, WIDE, 'text-[var(--muted)]')}>
                {member.refusal_message ?? failedText(member.execution?.failed_requirements)}
              </td>
            </TableRow>
          ))}
        </tbody>
      </table>
      {shown.length === 0 && <p className={cn(MUTED, PAD, 'py-4')}>{items.length === 0 ? 'No Verifiers in this review.' : 'No Verifier on this page matches.'}</p>}
    </section>
  );
}

const failedText = (failed: readonly string[] | null | undefined) => (failed?.length ? `Failed: ${failed.join(', ')}` : '');

/** One Verifier in the review: why it was refused, how far it got, or its verdict and report. */
function MemberReader({
  member,
  search,
  onShow,
}: {
  readonly member: PullRequestReviewMember;
  readonly search: PullSearch;
  readonly onShow: (change: Pick<PullSearch, 'report' | 'finding' | 'feedbackCursor'>) => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const { verifier, execution, execution_id } = member;
  const resultId = execution?.result_id ?? null;
  const ready = previewable(member);
  const reading = ready && search.report === 1;
  const details = useQuery({
    ...executionDetailsQueryOptions(tenant, principal_id, execution_id, resultId),
    enabled: reading,
  });
  const failed = execution?.failed_requirements ?? [];
  return (
    <section aria-label={verifier.name} data-open-member={execution_id} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className={cn(PAD, 'flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-[var(--border)] py-3')}>
        <div className="min-w-0">
          <h3 className="m-0 text-[15px] font-semibold">
            <CardLink card={verifier} />
          </h3>
          <p className={MUTED}>
            {execution ? (
              <Link
                to={`/t/${encodeURIComponent(tenant)}/verify/executions/${encodeURIComponent(execution_id)}` as never}
                search={(resultId ? { result_id: resultId } : {}) as never}
                title={execution_id}
                className={cn(LINK, 'text-[13px]')}
              >
                Execution {fmtShortId(execution_id)}
              </Link>
            ) : (
              <span title={execution_id}>Execution {fmtShortId(execution_id)}</span>
            )}
            {execution && ` · ${fmtCode(execution.status)}`}
          </p>
        </div>
        <span className="ml-auto flex flex-wrap items-center gap-3">
          <MemberOutcome member={member} />
          {ready &&
            (reading ? (
              <Button type="button" size="xs" onClick={() => onShow({})}>
                <X size={14} aria-hidden="true" />
                Close report
              </Button>
            ) : (
              <Button type="button" size="xs" onClick={() => onShow({ report: 1 })}>
                Preview report
              </Button>
            ))}
        </span>
      </header>
      {member.admission === 'refused' ? (
        <div className="p-5">
          <Notice
            tone="warn"
            title="Refused at admission"
            detail={member.refusal_message ?? 'This Verifier never started.'}
            code={member.refusal_code ?? undefined}
          />
        </div>
      ) : !ready ? (
        <p className={cn(MUTED, 'p-5')}>
          {execution ? `This execution is ${fmtCode(execution.status).toLowerCase()}, so it has no report.` : 'This Verifier was admitted. Its execution is not recorded yet.'}
        </p>
      ) : !reading ? (
        <p className={cn(MUTED, 'p-5')}>
          {failed.length > 0 ? `${failedText(failed)}. ` : ''}
          Preview the report to read its findings and source.
        </p>
      ) : (
        <ReadState query={details} loading="Loading the report…">
          {(data) => (
            <>
              <Judgment details={data} status={execution?.status ?? ''} />
              <CodeReviewReport
                details={data}
                resultId={resultId}
                finding={search.finding}
                feedbackCursor={search.feedbackCursor}
                onFinding={(finding) => onShow({ report: 1, finding })}
                onFeedbackCursor={(feedbackCursor) => onShow({ report: 1, finding: search.finding, feedbackCursor })}
              />
            </>
          )}
        </ReadState>
      )}
    </section>
  );
}

/** Completion and findings first, then each requirement's own recorded outcome, then the steps that led there. */
function Judgment({ details, status }: { readonly details: VerificationDetails; readonly status: string }) {
  const { tenant } = useTenantSession();
  const selected = selectReport(details);
  const findings = selected.state === 'selected' ? selected.report.findings : null;
  return (
    <div className="grid gap-3 border-b border-[var(--border)] px-5 py-3 text-[13px] max-[740px]:px-3">
      <p data-report-lead className="m-0 flex flex-wrap items-center gap-x-3 gap-y-1 text-[14px] font-semibold">
        {fmtCode(status)}
        {findings && ` · ${findings.length} ${findings.length === 1 ? 'finding' : 'findings'}`}
        {findings && <SeverityTally findings={findings} />}
      </p>
      <ul aria-label="Requirements" className="m-0 grid list-none gap-1.5 p-0">
        {details.outcome.requirements.map((each, index) => (
          <li key={`${each.id}:${index}`} data-requirement={each.id} className="flex flex-wrap items-center gap-x-3 gap-y-0.5">
            <Outcome value={each.outcome} />
            <span className="min-w-0 [overflow-wrap:anywhere]">{each.statement}</span>
            {each.reason && <span className="min-w-0 text-[var(--muted)] [overflow-wrap:anywhere]">{each.reason}</span>}
          </li>
        ))}
      </ul>
      {details.outcome.steps.length > 0 && (
        <ol aria-label="Steps" className="m-0 flex list-none flex-wrap gap-x-4 gap-y-1 p-0">
          {details.outcome.steps.map((step) => {
            const { Icon, ink } = OUTCOMES[step.status] ?? NO_OUTCOME;
            return (
              <li key={step.id} data-step={step.id} title={step.reason ?? undefined} className="inline-flex items-center gap-1.5">
                <Icon size={14} aria-label={fmtCode(step.status)} className={ink} />
                <code className="font-mono text-[12.5px]">{step.id}</code>
                <span className="text-[var(--muted)]">{fmtDuration(step.duration_ms)}</span>
              </li>
            );
          })}
          <li>
            <Link
              to={`/t/${encodeURIComponent(tenant)}/verify/executions/${encodeURIComponent(details.execution_id)}` as never}
              search={{ view: 'graph' } as never}
              className={cn(LINK, 'text-[13px]')}
            >
              Open the workflow
            </Link>
          </li>
        </ol>
      )}
    </div>
  );
}
