/**
 * Verify investigation workbench: the executions of one window and filter, with
 * their timeline, failure rate, and facets.
 *
 * The list, the summary, and each facet are read on their own, so rows never
 * wait for charts and one failure hides nothing else. Paging, sorting, and
 * grouping reload only the list.
 */
import { useMemo, useState } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowDown, ArrowUp, X } from 'lucide-react';
import { TimelineChart } from '@spa/components/Charts';
import { FacetRail, HoldRegion, PageControls, PredicateBar, ReadState } from '@spa/components/FacetRail';
import { InvestigationBar } from '@spa/components/InvestigationBar';
import {
  Badge,
  Button,
  EmptyState,
  PageHeader,
  ProblemNotice,
  Section,
  Select,
} from '@spa/components/ui/core';
import type {
  ShortLinkTargetVerify,
  VerifyExecutionRow,
  VerifyFacetField,
  VerifyGroupBy,
  VerifySearchRequest,
  VerifyShortLinkState,
  VerifySummaryRequest,
} from '@spa/generated/contracts';
import { fmtCount, fmtDuration, fmtShortId } from '@spa/lib/format';
import {
  VERIFY_DEFAULT_RANGE_MS,
  VERIFY_FACETS,
  VERIFY_GROUPS,
  VERIFY_SORTS,
  parseVerifySearch,
  useInvestigationLifecycle,
  verifyFilters,
  verifySearchFromLink,
  withDefaultRange,
  type InvestigationReads,
  type VerifySearch,
  type VerifySelectionKey,
} from '@spa/lib/investigation';
import {
  executionStateQueryOptions,
  facetFieldQueryOptions,
  verifySearchQueryOptions,
  verifySummaryQueryOptions,
  type FacetKeyInput,
} from '@spa/lib/queries';
import {
  fmtTimestamp,
  readTimeZoneMode,
  writeTimeZoneMode,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

type AppliedVerifySearch = VerifySearch & UtcRange;

const FACETS: Readonly<Record<VerifyFacetField, { readonly title: string; readonly key: VerifySelectionKey }>> = {
  verdict: { title: 'Verdict', key: 'verdict' },
  status: { title: 'Status', key: 'status' },
  verifier_card_uid: { title: 'Verifier', key: 'verifier' },
  service_name: { title: 'Service', key: 'service' },
  subject_name: { title: 'Subject', key: 'subject' },
  repository: { title: 'Repository', key: 'repository' },
  run_id: { title: 'Run', key: 'run' },
  group_id: { title: 'Group', key: 'group' },
  pull_request: { title: 'Pull Request', key: 'pr' },
};

const DEFAULT_FACETS: readonly VerifyFacetField[] = ['verdict', 'status'];

const GROUPS: Readonly<Record<VerifyGroupBy, { readonly label: string; readonly missing: string }>> = {
  subject_name: { label: 'Subject', missing: 'No subject' },
  service_name: { label: 'Service', missing: 'No service' },
  run_id: { label: 'Run', missing: 'No run' },
  group_id: { label: 'Group', missing: 'No group' },
  pull_request: { label: 'Pull Request', missing: 'No PR' },
};

const SORT_LABELS: Readonly<Record<(typeof VERIFY_SORTS)[number], string>> = {
  recorded_at: 'Recorded',
  ended_at: 'Ended',
  started_at: 'Started',
  duration_ms: 'Duration',
  status: 'Status',
  verdict: 'Verdict',
  subject_name: 'Subject',
  service_name: 'Service',
};

const parseSearch = (raw: object) =>
  withDefaultRange(parseVerifySearch({ ...raw }), VERIFY_DEFAULT_RANGE_MS);

function searchRequest(search: AppliedVerifySearch): VerifySearchRequest {
  return {
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    sort: search.sort ?? 'recorded_at',
    direction: search.dir ?? 'desc',
    ...(search.groupBy ? { group_by: search.groupBy } : {}),
    limit: 50,
    ...(search.cursor ? { cursor: search.cursor } : {}),
    include_labels: true,
  };
}

function summaryRequest(search: AppliedVerifySearch): VerifySummaryRequest {
  return {
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    series: ['timeline', 'verdicts', 'top_verifiers'],
  };
}

function facetInput(search: AppliedVerifySearch, field: VerifyFacetField): FacetKeyInput {
  return {
    domain: 'verify',
    field,
    from: search.from,
    to: search.to,
    filters: verifyFilters(search),
    search: '',
    limit: 10,
    cursor: null,
  };
}

function pageReads(tenant: string, viewer: string, search: AppliedVerifySearch): InvestigationReads {
  const facets = search.facetOpen === 0 ? [] : (search.facets ?? DEFAULT_FACETS);
  return {
    population: verifySearchQueryOptions(tenant, viewer, searchRequest(search)),
    support: [
      verifySummaryQueryOptions(tenant, viewer, summaryRequest(search)),
      ...facets.map((field) => facetFieldQueryOptions(tenant, viewer, facetInput(search, field))),
    ],
  };
}

function shareTarget(search: AppliedVerifySearch): ShortLinkTargetVerify {
  return {
    route_kind: 'verify',
    from: search.from,
    to: search.to,
    where_sql: search.where,
    service: search.service?.[0],
    statuses: search.status,
    verdicts: search.verdict,
    verifiers: search.verifier,
    repositories: search.repository,
    subjects: search.subject,
    runs: search.run,
    groups: search.group,
    pull_requests: search.pr,
    sort: search.sort,
    dir: search.dir,
    group_by: search.groupBy,
    facets: search.facets,
    facet_open: search.facetOpen === 0 ? false : undefined,
  };
}

function toggled(values: readonly string[] | undefined, value: string): string[] | undefined {
  const next = values?.includes(value) ? values.filter((each) => each !== value) : [...(values ?? []), value];
  return next.length > 0 ? next : undefined;
}

function verdictTone(verdict: string | null | undefined, status: string) {
  if (verdict === 'pass' || verdict === 'passed') return 'ok' as const;
  if (verdict === 'fail' || verdict === 'failed' || verdict === 'error' || status === 'errored')
    return 'danger' as const;
  if (verdict === 'inconclusive' || status === 'waiting' || status === 'retrying') return 'warn' as const;
  return 'neutral' as const;
}

export default function VerifyPage({
  search,
  shortLinkOverride,
}: {
  readonly search?: VerifySearch;
  readonly shortLinkOverride?: VerifyShortLinkState;
}) {
  const session = useTenantSession();
  const applied = useMemo(
    () =>
      shortLinkOverride
        ? withDefaultRange(verifySearchFromLink(shortLinkOverride), VERIFY_DEFAULT_RANGE_MS)
        : parseSearch(search ?? {}),
    [search, shortLinkOverride],
  );
  if (!applied.ok) {
    return (
      <>
        <PageHeader title="Verify" />
        <div className="max-w-[640px] p-6">
          <ProblemNotice problem={applied.problem} />
        </div>
      </>
    );
  }
  return (
    <VerifyInvestigation
      key={`${session.tenant}:${session.principal_id}`}
      tenant={session.tenant}
      viewer={session.principal_id}
      applied={applied.value}
    />
  );
}

function VerifyInvestigation({
  tenant,
  viewer,
  applied,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly applied: AppliedVerifySearch;
}) {
  const queryClient = useQueryClient();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const [timeZone, setTimeZone] = useState<TimeZoneMode>(readTimeZoneMode);
  const investigation = useInvestigationLifecycle<AppliedVerifySearch, VerifyExecutionRow>({
    applied,
    path: `${base}/verify`,
    parse: parseSearch,
    reads: (search) => pageReads(tenant, viewer, search),
    rowIdentity: (row) => row.execution_id,
  });
  const { view, live, apply, show, brush } = investigation;

  const listQuery = useQuery(verifySearchQueryOptions(tenant, viewer, searchRequest(view)));
  const summaryQuery = useQuery(verifySummaryQueryOptions(tenant, viewer, summaryRequest(view)));

  const expandedFacets = view.facets ?? DEFAULT_FACETS;
  const services = view.service ?? [];
  const sort = view.sort ?? 'recorded_at';
  const dir = view.dir ?? 'desc';
  const { groupBy } = view;
  const plotBounds = { from: view.from, to: view.to };

  return (
    <div className="flex min-h-full flex-col">
      <PageHeader
        title="Verify"
        eyebrow={`executions · ${tenant}`}
        actions={
          <InvestigationBar
            tenantKey={tenant}
            range={view}
            onRangeChange={({ from, to }) => apply({ from, to })}
            canResetRange={investigation.canResetZoom}
            onResetRange={investigation.resetZoom}
            timeZone={timeZone}
            onTimeZoneChange={(next) => {
              setTimeZone(next);
              writeTimeZoneMode(next);
            }}
            live={live.status !== 'paused'}
            onLiveToggle={investigation.setLive}
            liveHeld={live.status === 'held'}
            liveArrivals={live.status === 'held' ? live.arrivals.size : 0}
            onLiveResume={investigation.resume}
            shareTarget={() => (services.length > 1 ? null : shareTarget(view))}
            shareDisabledReason={
              services.length > 1 ? 'A shared Verify link holds one service. Select one to share.' : null
            }
            openInQuery={
              listQuery.data?.executed_sql
                ? { sql: listQuery.data.executed_sql, params: listQuery.data.executed_params }
                : undefined
            }
          />
        }
      />

      <PredicateBar
        ariaLabel="Verify WHERE filter"
        placeholder="WHERE predicate, e.g. subject_name = 'alpha-prompt' AND verdict = 'fail'"
        phase={investigation.phase}
        committed={view.where}
        draft={investigation.draft}
        onDraft={investigation.setDraft}
        onApply={investigation.applyDraft}
      >
        {services.map((service) => (
          <Badge key={service} tone="declare" className="gap-1.5 py-1 text-[12px]">
            <span>Service: {service}</span>
            <button
              type="button"
              aria-label={`Remove service filter ${service}`}
              onClick={() => apply({ service: toggled(services, service) })}
              className="inline-flex cursor-pointer items-center border-0 bg-transparent p-0 text-current"
            >
              <X size={12} />
            </button>
          </Badge>
        ))}
      </PredicateBar>

      <div className="flex min-h-0 flex-1">
        <FacetRail
          tenantKey={tenant}
          viewerId={viewer}
          open={view.facetOpen !== 0}
          onToggleOpen={() => show({ facetOpen: view.facetOpen === 0 ? undefined : 0 })}
          fields={VERIFY_FACETS.map((id) => ({
            id,
            title: FACETS[id].title,
            selected: view[FACETS[id].key] ?? [],
          }))}
          expandedFields={expandedFacets}
          onToggleField={(id) => show({ facets: toggledFacet(expandedFacets, id) })}
          onToggleValue={(id, value) => {
            const { key } = FACETS[id];
            const patch: Partial<VerifySearch> = {};
            patch[key] = toggled(view[key], value);
            apply(patch);
          }}
          facetInput={(id) => facetInput(view, id)}
        />

        <div className="min-w-0 flex-1 space-y-4 p-4">
          <div className="grid gap-4 lg:grid-cols-2">
            <Section title="Executions">
              <ReadState query={summaryQuery} loading="Loading timeline…">
                {(summary) =>
                  summary.buckets_problem ? (
                    <ProblemNotice problem={summary.buckets_problem} />
                  ) : (
                    <TimelineChart
                      ariaLabel="Verify executions timeline"
                      timeZone={timeZone}
                      onBrush={brush}
                      plot={{
                        ...plotBounds,
                        intervalMs: summary.interval_ms,
                        mark: 'bar',
                        stacked: true,
                        series: [
                          {
                            id: 'other',
                            label: 'Not failed',
                            quantity: { kind: 'count' },
                            points: summary.buckets.map((bucket) => ({
                              at: bucket.bucket_start,
                              value: bucket.total - bucket.failed - bucket.error,
                            })),
                          },
                          {
                            id: 'failed',
                            label: 'Failed or errored',
                            quantity: { kind: 'count' },
                            points: summary.buckets.map((bucket) => ({
                              at: bucket.bucket_start,
                              value: bucket.failed + bucket.error,
                            })),
                          },
                        ],
                      }}
                    />
                  )
                }
              </ReadState>
            </Section>

            <Section
              title="Failure rate"
              actions={
                typeof summaryQuery.data?.total_executions === 'number' ? (
                  <span className="font-mono text-[12px] text-[var(--muted)]">
                    {fmtCount(summaryQuery.data.total_executions)} executions
                  </span>
                ) : undefined
              }
            >
              <ReadState query={summaryQuery} loading="Loading failure rate…">
                {(summary) =>
                  summary.buckets_problem ? (
                    <ProblemNotice problem={summary.buckets_problem} />
                  ) : (
                    <TimelineChart
                      ariaLabel="Verify failure rate timeline"
                      timeZone={timeZone}
                      onBrush={brush}
                      plot={{
                        ...plotBounds,
                        intervalMs: summary.interval_ms,
                        mark: 'line',
                        series: [
                          {
                            id: 'failure_rate',
                            label: 'Failure rate',
                            quantity: { kind: 'fraction' },
                            points: summary.buckets.map((bucket) => ({
                              at: bucket.bucket_start,
                              value: bucket.failure_rate ?? null,
                            })),
                          },
                        ],
                      }}
                    />
                  )
                }
              </ReadState>
            </Section>
          </div>

          <Section
            title="Executions"
            padded={false}
            actions={
              <div className="flex flex-wrap items-center gap-2">
                <Select
                  aria-label="Group executions by"
                  value={groupBy ?? ''}
                  onChange={(event) =>
                    apply({ groupBy: VERIFY_GROUPS.find((each) => each === event.currentTarget.value) })
                  }
                  className="h-7 w-auto text-[12px]"
                >
                  <option value="">No grouping</option>
                  {VERIFY_GROUPS.map((group) => (
                    <option key={group} value={group}>
                      Group by {GROUPS[group].label}
                    </option>
                  ))}
                </Select>
                <Select
                  aria-label="Sort executions by"
                  value={sort}
                  onChange={(event) =>
                    apply({ sort: VERIFY_SORTS.find((each) => each === event.currentTarget.value) })
                  }
                  className="h-7 w-auto text-[12px]"
                >
                  {VERIFY_SORTS.map((field) => (
                    <option key={field} value={field}>
                      {SORT_LABELS[field]}
                    </option>
                  ))}
                </Select>
                <Button
                  type="button"
                  size="xs"
                  aria-label={`Sort direction ${dir}`}
                  onClick={() => apply({ dir: dir === 'desc' ? 'asc' : 'desc' })}
                >
                  {dir === 'desc' ? <ArrowDown size={12} /> : <ArrowUp size={12} />}
                  {dir.toUpperCase()}
                </Button>
              </div>
            }
          >
            <ReadState query={listQuery} loading="Loading executions…">
              {(page) => {
                const rows = live.status === 'held' ? live.rows : page.items;
                return (
                  <>
                    {rows.length === 0 ? (
                      <EmptyState
                        title="No executions found"
                        description="No executions matched the active window and filters."
                      />
                    ) : (
                      <HoldRegion live={live.status} onHold={investigation.hold}>
                        <table className="w-full border-collapse text-left">
                          <thead>
                            <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
                              <th className="px-3 py-2 font-medium">Verdict</th>
                              <th className="px-3 py-2 font-medium">Execution</th>
                              <th className="px-3 py-2 font-medium">Subject</th>
                              {services.length !== 1 && <th className="px-3 py-2 font-medium">Service</th>}
                              <th className="px-3 py-2 font-medium">Verifier</th>
                              <th className="px-3 py-2 font-medium">Duration</th>
                              <th className="px-3 py-2 font-medium">Recorded</th>
                            </tr>
                          </thead>
                          <tbody className="divide-y divide-[var(--border-soft)]">
                            {[...groupRows(rows, groupBy)].map(([label, members]) => (
                              <GroupBlock
                                key={label ?? ''}
                                groupLabel={label}
                                colSpan={services.length === 1 ? 6 : 7}
                                rows={members}
                                hideService={services.length === 1}
                                base={base}
                                timeZone={timeZone}
                                onPrefetch={(row) =>
                                  void queryClient.prefetchQuery(
                                    executionStateQueryOptions(tenant, viewer, row.execution_id, row.result_id ?? null),
                                  )
                                }
                              />
                            ))}
                          </tbody>
                        </table>
                      </HoldRegion>
                    )}
                    <PageControls
                      summary={`Showing ${rows.length} rows`}
                      canGoNewer={investigation.canGoNewer}
                      onNewer={investigation.newer}
                      nextCursor={page.next_cursor}
                      onOlder={investigation.older}
                    />
                  </>
                );
              }}
            </ReadState>
          </Section>
        </div>
      </div>
    </div>
  );
}

function toggledFacet(expanded: readonly VerifyFacetField[], field: VerifyFacetField): VerifyFacetField[] {
  return expanded.includes(field) ? expanded.filter((each) => each !== field) : [...expanded, field];
}

function groupRows(
  rows: readonly VerifyExecutionRow[],
  groupBy: VerifyGroupBy | undefined,
): Map<string | undefined, VerifyExecutionRow[]> {
  const groups = new Map<string | undefined, VerifyExecutionRow[]>();
  for (const row of rows) {
    const label = groupBy ? (row[groupBy] ?? GROUPS[groupBy].missing) : undefined;
    const members = groups.get(label);
    if (members) members.push(row);
    else groups.set(label, [row]);
  }
  return groups;
}

function GroupBlock({
  groupLabel,
  colSpan,
  rows,
  hideService,
  base,
  timeZone,
  onPrefetch,
}: {
  readonly groupLabel?: string;
  readonly colSpan: number;
  readonly rows: readonly VerifyExecutionRow[];
  readonly hideService: boolean;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly onPrefetch: (row: VerifyExecutionRow) => void;
}) {
  return (
    <>
      {groupLabel && (
        <tr className="bg-[var(--surface-2)]">
          <td colSpan={colSpan} className="px-3 py-1.5 text-[12px] font-semibold text-[var(--text)]">
            {groupLabel} ({rows.length})
          </td>
        </tr>
      )}
      {rows.map((row) => (
        <tr
          key={row.execution_id}
          data-execution-id={row.execution_id}
          className="h-9 hover:bg-[var(--surface-hover)]"
        >
          <td className="px-3 py-1.5 whitespace-nowrap">
            <Badge tone={verdictTone(row.verdict, row.status)}>
              {row.verdict ?? row.status}
            </Badge>
          </td>
          <td className="px-3 py-1.5 whitespace-nowrap">
            <Link
              to={`${base}/verify/executions/${encodeURIComponent(row.execution_id)}` as never}
              search={(row.result_id ? { result_id: row.result_id } : {}) as never}
              onMouseEnter={() => onPrefetch(row)}
              className="font-mono text-[12px] font-medium text-[var(--declare)] no-underline hover:underline"
            >
              {fmtShortId(row.execution_id)}
            </Link>
          </td>
          <td className="px-3 py-1.5 text-[12.5px]">{row.subject_name ?? '—'}</td>
          {!hideService && (
            <td className="px-3 py-1.5 text-[12.5px]">{row.service_name ?? '—'}</td>
          )}
          <td className="px-3 py-1.5 text-[12.5px]">
            {row.verifier_name
              ? `${row.verifier_name}@${row.verifier_version ?? ''}`
              : row.verifier_card_uid
                ? fmtShortId(row.verifier_card_uid)
                : '—'}
          </td>
          <td className="px-3 py-1.5 font-mono text-[12px] tabular-nums text-[var(--muted)]">
            {row.duration_ms !== null && row.duration_ms !== undefined
              ? fmtDuration(Math.round(row.duration_ms))
              : '—'}
          </td>
          <td className="px-3 py-1.5 font-mono text-[11.5px] whitespace-nowrap text-[var(--muted)]">
            {fmtTimestamp(row.recorded_at, timeZone)}
          </td>
        </tr>
      ))}
    </>
  );
}
