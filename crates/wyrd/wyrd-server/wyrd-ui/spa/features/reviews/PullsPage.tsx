/**
 * Review → Pull requests (`/t/$tenantKey/pulls`): one row per review, newest
 * first, so two reviews of one head commit stay two rows. A page is one read
 * and claims no verdict for the review as a whole.
 */
import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { ArrowLeft, ArrowRight, TriangleAlert } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { InvestigationBar } from '@spa/components/InvestigationBar';
import { CELL, WIDE } from '@spa/components/library';
import { Button, EmptyState, ProblemNotice, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { PullRequestReview, SearchPullRequestReviewsRequest } from '@spa/generated/contracts';
import { fmtCode } from '@spa/lib/format';
import {
  LIST_PAGE_ROWS,
  PULLS_DEFAULT_RANGE_MS,
  pageRange,
  parsePullsSearch,
  useInvestigationLifecycle,
  withDefaultRange,
  type PullsSearch,
  type RawSearch,
} from '@spa/lib/investigation';
import { reviewSearchQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode, writeTimeZoneMode, type UtcRange } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { PullLink } from './links';

type AppliedPullsSearch = PullsSearch & UtcRange;

const request = ({ from, to, cursor }: AppliedPullsSearch): SearchPullRequestReviewsRequest => ({
  scope: { kind: 'window', from, to },
  limit: LIST_PAGE_ROWS,
  ...(cursor && { cursor }),
});

export default function PullsPage({ search }: { readonly search: AppliedPullsSearch }) {
  const { tenant, principal_id } = useTenantSession();
  const [timeZone, setTimeZone] = useState(readTimeZoneMode);
  const investigation = useInvestigationLifecycle<AppliedPullsSearch, PullRequestReview>({
    applied: search,
    path: `/t/${encodeURIComponent(tenant)}/pulls`,
    parse: (raw) => withDefaultRange(parsePullsSearch(raw as RawSearch), PULLS_DEFAULT_RANGE_MS),
    reads: (view) => ({ population: reviewSearchQueryOptions(tenant, principal_id, request(view)), support: [] }),
    rowIdentity: ({ generation }) => generation,
  });
  const { view, phase } = investigation;
  const reviews = useQuery(reviewSearchQueryOptions(tenant, principal_id, request(view)));
  const next = reviews.data?.next_cursor;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-2.5 max-[740px]:px-3">
        <h1 className="m-0 mr-auto text-[16px] font-semibold tracking-[-0.02em]">Pull requests</h1>
        <InvestigationBar
          variant="toolbar"
          tenantKey={tenant}
          range={view}
          onRangeChange={({ from, to }) => investigation.apply({ from, to })}
          timeZone={timeZone}
          onTimeZoneChange={(mode) => {
            setTimeZone(mode);
            writeTimeZoneMode(mode);
          }}
        />
      </div>
      {phase.status === 'rejected' && (
        <div className="p-4">
          <ProblemNotice problem={phase.problem} />
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-y-auto">
        <ReadState query={reviews} loading="Loading reviews…">
          {({ items }) =>
            items.length === 0 ? (
              <EmptyState
                title="No reviews in this window"
                description="A review appears when a pull request changes in a connected repository whose selected Card has Verifier bindings, if you can read its executions."
              />
            ) : (
              <table aria-label="Pull request reviews" className="w-full table-fixed border-collapse text-left">
                <TableHead>
                  <tr>
                    <th scope="col" className={CELL}>
                      Pull request
                    </th>
                    <th scope="col" className={cn(CELL, WIDE, 'w-[10%]')}>
                      Commit
                    </th>
                    <th scope="col" className={cn(CELL, WIDE, 'w-[15%]')}>
                      Started by
                    </th>
                    <th scope="col" className={cn(CELL, 'w-[10%] text-right max-[740px]:w-[19%]')}>
                      Admitted
                    </th>
                    <th scope="col" className={cn(CELL, 'w-[10%] text-right max-[740px]:w-[19%]')}>
                      Refused
                    </th>
                    <th scope="col" aria-sort="descending" className={cn(CELL, WIDE, 'w-[20%] text-right')}>
                      Reviewed · {timeZone === 'utc' ? 'UTC' : 'Local'} ↓
                    </th>
                  </tr>
                </TableHead>
                <tbody>
                  {items.map((review) => (
                    <TableRow key={review.generation} data-generation={review.generation} className="h-[52px] border-[var(--border-soft)]">
                      <td className={CELL}>
                        <PullLink
                          pull={review.pull_request}
                          search={{ generation: review.generation }}
                          className="block truncate font-semibold text-[var(--text)] hover:text-[var(--declare)]"
                        >
                          {review.title}
                        </PullLink>
                        <span className="block truncate text-[12.5px] text-[var(--muted)]">
                          {review.full_name} #{review.pull_request.number}
                        </span>
                        <span className="hidden truncate text-[12.5px] text-[var(--muted)] max-[740px]:block">
                          {review.head_sha.slice(0, 7)} · {fmtTimestamp(review.observed_at, timeZone)}
                        </span>
                      </td>
                      <td className={cn(CELL, WIDE, 'font-mono text-[12.5px]')} title={review.head_sha}>
                        {review.head_sha.slice(0, 7)}
                      </td>
                      <td className={cn(CELL, WIDE)}>{fmtCode(review.admission_cause)}</td>
                      <td className={cn(CELL, 'text-right tabular-nums')}>{review.admitted}</td>
                      <td className={cn(CELL, 'text-right tabular-nums', review.refused > 0 && 'font-medium text-[var(--warn-text)]')}>
                        <span className="inline-flex items-center gap-1.5">
                          {review.refused > 0 && <TriangleAlert size={14} aria-hidden="true" />}
                          {review.refused}
                        </span>
                      </td>
                      <td className={cn(CELL, WIDE, 'text-right text-[var(--muted)]')}>{fmtTimestamp(review.observed_at, timeZone)}</td>
                    </TableRow>
                  ))}
                </tbody>
              </table>
            )
          }
        </ReadState>
      </div>
      {reviews.data && (
        <footer className="flex min-h-[46px] shrink-0 items-center gap-2 border-t border-[var(--border)] px-5 text-[13px] text-[var(--muted)] max-[740px]:px-3">
          <span className="mr-auto max-[740px]:hidden">Refused executions did not start</span>
          <span role="status" className="tabular-nums">
            Reviews {pageRange(reviews.data.items.length, investigation.pagesBefore)}
          </span>
          <Button type="button" size="xs" disabled={!investigation.canGoNewer} onClick={investigation.newer}>
            <ArrowLeft size={14} aria-hidden="true" />
            Newer
          </Button>
          <Button type="button" size="xs" disabled={!next} onClick={() => next && investigation.older(next)}>
            Older
            <ArrowRight size={14} aria-hidden="true" />
          </Button>
        </footer>
      )}
    </div>
  );
}
