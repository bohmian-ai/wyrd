/**
 * Workspace Home (`/t/$tenantKey/`).
 *
 * Four independent sections, so one that is slow, denied or failed never
 * holds back another: the selected dashboard or the built-in starters, the
 * newest failed executions, the busiest observed Services, and registered
 * Cards. A shared Home shows exactly the dashboard and range it names.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ExternalLink, LayoutDashboard, RotateCcw } from 'lucide-react';
import { OutcomeView, Sparkline, formatQuantity, type TimePlot } from '@spa/components/Charts';
import { ShareDialog } from '@spa/components/ShareDialog';
import {
  Badge,
  Button,
  EmptyState,
  Input,
  Modal,
  Notice,
  PageHeader,
  ProblemNotice,
  Section,
  Select,
  TD,
} from '@spa/components/ui/core';
import type {
  AnalyticsAsset,
  DashboardDefinition,
  DashboardExecution,
  HomeServicesResponse,
  HomeShortLinkState,
  VerifySearchRequest,
} from '@spa/generated/contracts';
import { fmtCount, fmtShortId } from '@spa/lib/format';
import {
  deleteAnalyticsHome,
  postCreateAnalyticsAsset,
  putAnalyticsHome,
  putUpdateAnalyticsAsset,
} from '@spa/lib/http';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
  analyticsAssetsQueryOptions,
  cardInventoryQueryOptions,
  dashboardDefinitionExecutionQueryOptions,
  dashboardExecQueryOptions,
  executionStateQueryOptions,
  homeSelectionQueryOptions,
  homeServicesQueryOptions,
  publishSavedAsset,
  queryKeys,
  verifySearchQueryOptions,
} from '@spa/lib/queries';
import { fmtTimestamp, presetRange, readTimeZoneMode, validateUtcRange, type TimeZoneMode, type UtcRange } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

const HOME_RANGE_MS = 6 * 60 * 60_000;
const ACTION_LINK = 'text-[12px] font-medium text-[var(--declare)] no-underline hover:underline';
const EMPTY_DASHBOARD: DashboardDefinition = { default_range: { last: '6h' }, variables: [], panels: [] };

/** The one dashboard shown on Home, resolved before anything about it runs. */
type HomeView =
  | { readonly state: 'loading' }
  | { readonly state: 'refused'; readonly problem: ShownProblem; readonly retry: () => void }
  | { readonly state: 'starters' }
  | { readonly state: 'dashboard'; readonly asset: AnalyticsAsset };

/** Editing Home. Once `selecting`, the dashboard exists and only its selection remains to be made. */
type HomeEdit =
  | { readonly state: 'closed' }
  | { readonly state: 'editing'; readonly base: AnalyticsAsset | null; readonly definition: DashboardDefinition }
  | { readonly state: 'selecting'; readonly saved: AnalyticsAsset };

interface HomeRouteSearch {
  readonly from?: string;
  readonly to?: string;
  readonly dashboard?: string;
  readonly revision?: string | number;
}

function shownProblem(cause: unknown): ShownProblem {
  return cause instanceof SpaHttpError ? cause.problem : localFailureDisplay('network');
}

function Refusal({
  error,
  title,
  onRetry,
}: {
  readonly error: unknown;
  readonly title?: string;
  readonly onRetry: () => void;
}) {
  return (
    <div className="grid justify-items-start gap-2">
      <ProblemNotice title={title} problem={shownProblem(error)} />
      <Button type="button" size="xs" onClick={onRetry}>
        Retry
      </Button>
    </div>
  );
}

export default function HomePage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: HomeShortLinkState;
} = {}) {
  const session = useTenantSession();
  const client = useQueryClient();
  const [tenant, viewer] = [session.tenant, session.principal_id];
  const base = `/t/${encodeURIComponent(tenant)}`;
  const search = useSearch({ strict: false }) as HomeRouteSearch;

  const [timeZone] = useState(() => readTimeZoneMode());
  const [defaultRange] = useState(() => presetRange(HOME_RANGE_MS));
  const [picking, setPicking] = useState(false);
  const [edit, setEdit] = useState<HomeEdit>({ state: 'closed' });

  const from = (shortLinkOverride ? shortLinkOverride.from : search.from) ?? undefined;
  const to = (shortLinkOverride ? shortLinkOverride.to : search.to) ?? undefined;
  const linked = validateUtcRange(from, to, HOME_RANGE_MS);
  const range = from === undefined && to === undefined ? defaultRange : linked.ok ? linked.range : null;

  const namedId = (shortLinkOverride ? shortLinkOverride.dashboard_id : search.dashboard) ?? null;
  const namedRevision = shortLinkOverride
    ? (shortLinkOverride.revision ?? null)
    : search.revision === undefined
      ? null
      : Number(search.revision);
  /** Whether this is the viewer's own Home, which only then can be changed. */
  const own = !shortLinkOverride && namedId === null;

  const selectionQuery = useQuery({ ...homeSelectionQueryOptions(tenant, viewer), enabled: own });
  const namedQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, namedId ?? '', namedRevision),
    enabled: namedId !== null,
    retry: false,
  });

  function resolve(): HomeView {
    if (!own && namedId === null) return { state: 'starters' };
    const query = own ? selectionQuery : namedQuery;
    if (query.isError) {
      return { state: 'refused', problem: shownProblem(query.error), retry: () => void query.refetch() };
    }
    if (!query.data) return { state: 'loading' };
    const asset = own ? (selectionQuery.data?.dashboard ?? null) : (namedQuery.data ?? null);
    return asset ? { state: 'dashboard', asset } : { state: 'starters' };
  }
  const view = resolve();

  const reset = useMutation({
    mutationFn: async () => {
      await deleteAnalyticsHome(tenant);
      await client.invalidateQueries({ queryKey: queryKeys.homeSelection(tenant, viewer) });
    },
    retry: false,
  });

  function customize() {
    if (view.state !== 'dashboard') {
      setEdit({ state: 'editing', base: null, definition: EMPTY_DASHBOARD });
      return;
    }
    const { asset } = view;
    if (asset.definition.kind !== 'dashboard') return;
    // Without edit access the change is saved as the viewer's own copy.
    setEdit({
      state: 'editing',
      base: asset.summary.access.edit ? asset : null,
      definition: asset.definition.spec,
    });
  }

  const shareReason = !range
    ? 'This link has no valid range.'
    : view.state === 'dashboard' || view.state === 'starters'
      ? null
      : 'Home is not ready to share.';

  return (
    <>
      <PageHeader
        title={session.tenant_name}
        eyebrow={`workspace · ${tenant}`}
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {own && (
              <>
                <Button type="button" size="xs" onClick={() => setPicking(true)}>
                  <LayoutDashboard size={13} aria-hidden="true" />
                  Select dashboard
                </Button>
                <Button
                  type="button"
                  size="xs"
                  disabled={view.state === 'loading' || view.state === 'refused'}
                  onClick={customize}
                >
                  Customize home
                </Button>
                {(view.state === 'dashboard' || view.state === 'refused') && (
                  <Button type="button" size="xs" disabled={reset.isPending} onClick={() => reset.mutate()}>
                    <RotateCcw size={13} aria-hidden="true" />
                    Reset to starters
                  </Button>
                )}
              </>
            )}
            <ShareDialog
              tenantKey={tenant}
              disabledReason={shareReason}
              rangeSummary={
                range ? `${fmtTimestamp(range.from, timeZone)} → ${fmtTimestamp(range.to, timeZone)}` : undefined
              }
              buildTarget={() =>
                shareReason || !range
                  ? null
                  : {
                      route_kind: 'home',
                      from: range.from,
                      to: range.to,
                      ...(view.state === 'dashboard'
                        ? { dashboard_id: view.asset.summary.id, revision: view.asset.revision }
                        : {}),
                    }
              }
            />
          </div>
        }
      />

      <div className="grid gap-5 p-6">
        {reset.isError && <ProblemNotice problem={shownProblem(reset.error)} />}
        {!range && !linked.ok && <ProblemNotice problem={linked.problem} />}

        <Section
          title={
            view.state === 'dashboard'
              ? view.asset.title
              : view.state === 'starters'
                ? 'Workspace Starters'
                : 'Home dashboard'
          }
          actions={
            view.state === 'dashboard' ? (
              <Link
                to={`${base}/dashboards/${encodeURIComponent(view.asset.summary.id)}` as never}
                className={ACTION_LINK}
              >
                Open dashboard
              </Link>
            ) : undefined
          }
        >
          {view.state === 'loading' ? (
            <p role="status" className="m-0 text-[12.5px] text-[var(--muted)]">
              Loading Home dashboard…
            </p>
          ) : view.state === 'refused' ? (
            <div className="grid justify-items-start gap-2">
              <ProblemNotice problem={view.problem} />
              <Button type="button" size="xs" onClick={view.retry}>
                Retry
              </Button>
            </div>
          ) : !range ? null : view.state === 'starters' ? (
            <StarterPanels range={range} timeZone={timeZone} />
          ) : (
            <SavedPanels asset={view.asset} range={range} timeZone={timeZone} />
          )}
        </Section>

        {range && (
          <div className="grid gap-5 lg:grid-cols-2">
            <FailedExecutions range={range} timeZone={timeZone} />
            <ObservedServices range={range} />
          </div>
        )}

        <RegisteredCards timeZone={timeZone} />
      </div>

      {picking && <DashboardPicker onClose={() => setPicking(false)} />}
      {edit.state !== 'closed' && (
        <HomeEditor edit={edit} onChange={setEdit} onClose={() => setEdit({ state: 'closed' })} />
      )}
    </>
  );
}

/* ── Dashboard panels ──────────────────────────────────────────────────── */

function StarterPanels({ range, timeZone }: { readonly range: UtcRange; readonly timeZone: TimeZoneMode }) {
  const session = useTenantSession();
  const query = useQuery(
    dashboardDefinitionExecutionQueryOptions(session.tenant, session.principal_id, {
      preset: 'home_starters',
      selections: { range: { from: range.from, to: range.to } },
    }),
  );
  const panels = query.data?.panels.map((panel) => ({ id: panel.id, title: panel.title ?? panel.id }));
  return <PanelGrid query={query} panels={panels ?? []} timeZone={timeZone} />;
}

function SavedPanels({
  asset,
  range,
  timeZone,
}: {
  readonly asset: AnalyticsAsset;
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
}) {
  const session = useTenantSession();
  const definition = asset.definition.kind === 'dashboard' ? asset.definition.spec : null;
  const panels = definition?.panels ?? [];
  const query = useQuery({
    ...dashboardExecQueryOptions(
      session.tenant,
      session.principal_id,
      {
        dashboardId: asset.summary.id,
        panels,
        variables: definition?.variables,
        selections: { range: { from: range.from, to: range.to } },
        variableText: {},
      },
      asset.revision,
    ),
    enabled: panels.length > 0,
  });
  if (!definition) return <ProblemNotice problem={localFailureDisplay('malformed')} />;
  if (panels.length === 0) {
    return <EmptyState title="Empty dashboard" description="This dashboard has no panels yet." className="py-6" />;
  }
  return (
    <PanelGrid
      query={query}
      panels={panels.map((panel) => ({ id: panel.id, title: panel.title ?? panel.id }))}
      timeZone={timeZone}
    />
  );
}

function PanelGrid({
  query,
  panels,
  timeZone,
}: {
  readonly query: {
    readonly data: DashboardExecution | undefined;
    readonly error: Error | null;
    readonly refetch: () => unknown;
  };
  readonly panels: readonly { readonly id: string; readonly title: string }[];
  readonly timeZone: TimeZoneMode;
}) {
  const execution = query.data;
  if (query.error) return <Refusal error={query.error} onRetry={() => void query.refetch()} />;
  if (!execution) {
    return (
      <p role="status" className="m-0 text-[12.5px] text-[var(--muted)]">
        Loading overview panels…
      </p>
    );
  }
  return (
    <div className="grid gap-4 md:grid-cols-2">
      {panels.map(({ id, title }) => {
        const result = execution.panels.find((panel) => panel.id === id);
        return (
          <div key={id} className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-3">
            <h3 className="m-0 mb-2 text-[13px] font-semibold text-[var(--text)]">{title}</h3>
            {result ? (
              <OutcomeView
                title={title}
                outcome={result.outcome}
                chart={result.chart}
                range={execution.range}
                timeZone={timeZone}
              />
            ) : (
              <ProblemNotice problem={localFailureDisplay('malformed')} />
            )}
          </div>
        );
      })}
    </div>
  );
}

/* ── Independent sections ──────────────────────────────────────────────── */

function FailedExecutions({ range, timeZone }: { readonly range: UtcRange; readonly timeZone: TimeZoneMode }) {
  const session = useTenantSession();
  const client = useQueryClient();
  const [tenant, viewer] = [session.tenant, session.principal_id];
  const base = `/t/${encodeURIComponent(tenant)}`;
  const request: VerifySearchRequest = {
    from: range.from,
    to: range.to,
    filters: { verdicts: ['failed'] },
    sort: 'recorded_at',
    direction: 'desc',
    limit: 10,
    include_labels: true,
  };
  const query = useQuery(verifySearchQueryOptions(tenant, viewer, request));

  let body: ReactNode;
  if (query.isError) {
    body = (
      <div className="p-4">
        <Refusal error={query.error} onRetry={() => void query.refetch()} />
      </div>
    );
  } else if (query.isPending) {
    body = <p className="m-0 p-4 text-[12.5px] text-[var(--muted)]">Loading recent failures…</p>;
  } else if (query.data.items.length === 0) {
    body = <EmptyState title="No recent failures" description="No failed executions in this range." />;
  } else {
    body = (
      <div className="overflow-x-auto">
        <table className="w-full border-collapse text-left">
          <thead>
            <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
              <th className="px-4 py-2 font-medium">Execution</th>
              <th className="px-4 py-2 font-medium">Subject / Verifier</th>
              <th className="px-4 py-2 font-medium">Recorded</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-soft)]">
            {query.data.items.map((row) => (
              <tr key={`${row.execution_id}:${row.result_id ?? ''}`} className="hover:bg-[var(--surface-hover)]">
                <td className={TD}>
                  <Link
                    to={`${base}/verify/executions/${encodeURIComponent(row.execution_id)}` as never}
                    search={(row.result_id ? { result_id: row.result_id } : {}) as never}
                    onMouseEnter={() => {
                      void client.prefetchQuery(
                        executionStateQueryOptions(tenant, viewer, row.execution_id, row.result_id ?? null),
                      );
                    }}
                    className="font-mono text-[12px] font-medium text-[var(--declare)] no-underline hover:underline"
                  >
                    {fmtShortId(row.execution_id)}
                  </Link>
                  <div className="mt-0.5">
                    <Badge tone="danger">{row.verdict ?? row.status}</Badge>
                  </div>
                </td>
                <td className={TD}>
                  <div className="font-medium text-[var(--text)]">{row.subject_name ?? row.service_name ?? '—'}</div>
                  <div className="text-[11.5px] text-[var(--muted)]">
                    {row.verifier_name
                      ? `${row.verifier_name}@${row.verifier_version ?? ''}`
                      : row.verifier_card_uid
                        ? fmtShortId(row.verifier_card_uid)
                        : '—'}
                  </div>
                </td>
                <td className={TD}>
                  <span className="font-mono text-[11.5px] text-[var(--muted)]">
                    {fmtTimestamp(row.recorded_at, timeZone)}
                  </span>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  }

  return (
    <Section
      title="Failed executions"
      aria-label="Failed executions"
      padded={false}
      actions={
        <div className="flex items-center gap-2">
          {query.data?.executed_sql && (
            <Link
              to={`${base}/query` as never}
              search={
                {
                  sql: query.data.executed_sql,
                  params: JSON.stringify(query.data.executed_params ?? []),
                } as never
              }
              className={`inline-flex items-center gap-1 ${ACTION_LINK}`}
            >
              <ExternalLink size={12} aria-hidden="true" />
              Query
            </Link>
          )}
          <Link to={`${base}/verify` as never} className={ACTION_LINK}>
            View all
          </Link>
        </div>
      }
    >
      {body}
    </Section>
  );
}

/** One Service's operations over the server's buckets, or null when it has no trend. */
function trendPlot(response: HomeServicesResponse, serviceName: string, range: UtcRange): TimePlot | null {
  const trend = response.trends.find((each) => each.service_name === serviceName);
  if (!trend) return null;
  return {
    from: range.from,
    to: range.to,
    intervalMs: response.interval_ms,
    mark: 'bar',
    series: [
      {
        id: serviceName,
        label: serviceName,
        quantity: { kind: 'count' },
        points: response.bucket_starts.map((at, index) => ({ at, value: trend.counts[index] ?? null })),
      },
    ],
  };
}

function ObservedServices({ range }: { readonly range: UtcRange }) {
  const session = useTenantSession();
  const base = `/t/${encodeURIComponent(session.tenant)}`;
  const query = useQuery(
    homeServicesQueryOptions(session.tenant, session.principal_id, { from: range.from, to: range.to }),
  );

  let body: ReactNode;
  if (query.isError) {
    body = (
      <div className="p-4">
        <Refusal error={query.error} onRetry={() => void query.refetch()} />
      </div>
    );
  } else if (query.isPending) {
    body = <p className="m-0 p-4 text-[12.5px] text-[var(--muted)]">Loading observed services…</p>;
  } else if (query.data.services.length === 0) {
    body = <EmptyState title="No observed services" description="No trace activity in this range." />;
  } else {
    const response = query.data;
    body = (
      <>
        {response.trends_problem && (
          <div className="grid justify-items-start gap-2 border-b border-[var(--border-soft)] p-3">
            <ProblemNotice title="Service trends unavailable" problem={response.trends_problem} />
            <Button type="button" size="xs" disabled={query.isFetching} onClick={() => void query.refetch()}>
              Retry
            </Button>
          </div>
        )}
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left">
            <thead>
              <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
                <th className="px-4 py-2 font-medium">Service</th>
                <th className="px-4 py-2 font-medium">Spans</th>
                <th className="px-4 py-2 font-medium">Error rate</th>
                <th className="px-4 py-2 font-medium">P95</th>
                <th className="px-4 py-2 font-medium">Trend</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-soft)]">
              {response.services.map((service) => {
                const trend = response.trends_problem ? null : trendPlot(response, service.service_name, range);
                return (
                  <tr key={service.service_name} className="hover:bg-[var(--surface-hover)]">
                    <td className={TD}>
                      <Link
                        to={`${base}/verify` as never}
                        search={{ service: [service.service_name] } as never}
                        className="font-medium text-[var(--declare)] no-underline hover:underline"
                      >
                        {service.service_name}
                      </Link>
                    </td>
                    <td className={TD}>
                      <span className="font-mono tabular-nums">{fmtCount(service.operations)}</span>
                    </td>
                    <td className={TD}>
                      <span className="font-mono tabular-nums">
                        {formatQuantity(service.error_percent, { kind: 'percentage_points' })}
                      </span>
                    </td>
                    <td className={TD}>
                      <span className="font-mono tabular-nums">
                        {service.p95_ms === null || service.p95_ms === undefined
                          ? '—'
                          : formatQuantity(service.p95_ms, { kind: 'milliseconds' })}
                      </span>
                    </td>
                    <td className={TD}>
                      {trend ? <Sparkline plot={trend} ariaLabel={`${service.service_name} spans over time`} /> : '—'}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </>
    );
  }

  return (
    <Section
      title="Observed services"
      aria-label="Observed services"
      padded={false}
      actions={
        <Link to={`${base}/observe` as never} className={ACTION_LINK}>
          Open Observe
        </Link>
      }
    >
      {body}
    </Section>
  );
}

function RegisteredCards({ timeZone }: { readonly timeZone: TimeZoneMode }) {
  const session = useTenantSession();
  const query = useQuery(cardInventoryQueryOptions(session.tenant, session.principal_id));
  return (
    <Section title="Cards by kind" aria-label="Cards by kind">
      {query.isError ? (
        <Refusal
          title={
            query.error instanceof SpaHttpError && query.error.status === 403 ? 'No access to Cards' : undefined
          }
          error={query.error}
          onRetry={() => void query.refetch()}
        />
      ) : query.isPending ? (
        <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading registered Cards…</p>
      ) : (
        <div className="grid gap-4">
          <div className="flex flex-wrap gap-2">
            {query.data.counts.map((entry) => (
              <div
                key={entry.kind}
                className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] px-3 py-2"
              >
                <div className="text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">{entry.kind}</div>
                <div className="mt-0.5 font-mono text-[16px] font-semibold tabular-nums">{fmtCount(entry.count)}</div>
              </div>
            ))}
          </div>
          {query.data.recent.length > 0 && (
            <div>
              <h3 className="m-0 mb-2 text-[12px] font-semibold uppercase tracking-[0.06em] text-[var(--muted)]">
                Recently registered
              </h3>
              <ul className="m-0 grid list-none gap-1 p-0 text-[12.5px]">
                {query.data.recent.slice(0, 8).map((card) => (
                  <li key={card.card_uid} className="flex items-center justify-between gap-2">
                    <span className="font-mono">
                      {card.kind}/{card.name}@{String(card.version)}
                    </span>
                    <span className="font-mono text-[11.5px] text-[var(--muted)]">
                      {fmtTimestamp(card.created_at, timeZone)}
                    </span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}
    </Section>
  );
}

/* ── Choosing and editing Home ─────────────────────────────────────────── */

/** Make a saved dashboard the viewer's Home. */
function useSelectHome() {
  const session = useTenantSession();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (dashboardId: string) => {
      await putAnalyticsHome(session.tenant, { dashboard_id: dashboardId });
      await client.invalidateQueries({
        queryKey: queryKeys.homeSelection(session.tenant, session.principal_id),
      });
    },
    retry: false,
  });
}

function DashboardPicker({ onClose }: { readonly onClose: () => void }) {
  const session = useTenantSession();
  const [picked, setPicked] = useState('');
  const dashboards = useQuery(analyticsAssetsQueryOptions(session.tenant, session.principal_id, 'dashboard'));
  const select = useSelectHome();
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !select.isPending) onClose();
      }}
      title="Select Home dashboard"
      footer={
        <>
          <Button type="button" disabled={select.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button
            type="button"
            variant="primary"
            disabled={!picked || select.isPending}
            onClick={() => select.mutate(picked, { onSuccess: onClose })}
          >
            {select.isPending ? 'Saving…' : 'Set as Home'}
          </Button>
        </>
      }
    >
      <div className="grid gap-3">
        {select.isError && <ProblemNotice problem={shownProblem(select.error)} />}
        {dashboards.isError ? (
          <Refusal error={dashboards.error} onRetry={() => void dashboards.refetch()} />
        ) : dashboards.isPending ? (
          <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading dashboards…</p>
        ) : (
          <Select
            aria-label="Saved dashboard"
            value={picked}
            onChange={(event) => setPicked(event.currentTarget.value)}
          >
            <option value="">Choose a dashboard…</option>
            {dashboards.data.assets.map((item) => (
              <option key={item.id} value={item.id}>
                {item.title}
              </option>
            ))}
          </Select>
        )}
      </div>
    </Modal>
  );
}

function HomeEditor({
  edit,
  onChange,
  onClose,
}: {
  readonly edit: Exclude<HomeEdit, { state: 'closed' }>;
  readonly onChange: (next: HomeEdit) => void;
  readonly onClose: () => void;
}) {
  const session = useTenantSession();
  const client = useQueryClient();
  const base = edit.state === 'editing' ? edit.base : null;
  const [title, setTitle] = useState(base?.title ?? 'Workspace Home');
  const [description, setDescription] = useState(base?.description ?? '');
  const select = useSelectHome();
  const save = useMutation({
    mutationFn: async (input: Extract<HomeEdit, { state: 'editing' }>): Promise<AnalyticsAsset> => {
      const body = {
        title: title.trim(),
        description: description.trim() || null,
        definition: { kind: 'dashboard', spec: input.definition },
      } as const;
      const saved = input.base
        ? await putUpdateAnalyticsAsset(session.tenant, input.base.summary.id, {
            ...body,
            base_revision: input.base.revision,
          })
        : await postCreateAnalyticsAsset(session.tenant, body);
      publishSavedAsset(client, session.tenant, session.principal_id, saved);
      return saved;
    },
    retry: false,
  });
  const busy = save.isPending || select.isPending;
  const conflict = base !== null && save.error instanceof SpaHttpError && save.error.status === 409;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (busy) return;
    if (edit.state === 'selecting') {
      select.mutate(edit.saved.summary.id, { onSuccess: onClose });
      return;
    }
    if (!title.trim()) return;
    save.mutate(edit, {
      onSuccess: (saved) => {
        // An updated dashboard is already the viewer's Home; a new one still has to be selected.
        if (edit.base) {
          onClose();
          return;
        }
        onChange({ state: 'selecting', saved });
        select.mutate(saved.summary.id, { onSuccess: onClose });
      },
    });
  }

  function reloadLatest() {
    void client.invalidateQueries({ queryKey: queryKeys.homeSelection(session.tenant, session.principal_id) });
    onClose();
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !busy) onClose();
      }}
      title={base ? 'Customize Home dashboard' : 'Create & select Home dashboard'}
      footer={
        <>
          {conflict && (
            <Button type="button" onClick={reloadLatest}>
              Reload latest and discard edits
            </Button>
          )}
          <Button type="button" disabled={busy} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form="home-editor" variant="primary" disabled={busy}>
            {busy ? 'Saving…' : edit.state === 'selecting' ? 'Retry selection' : base ? 'Save' : 'Save & select'}
          </Button>
        </>
      }
    >
      <form id="home-editor" onSubmit={submit} className="grid gap-3">
        {save.isError && <ProblemNotice problem={shownProblem(save.error)} />}
        {select.isError && <ProblemNotice problem={shownProblem(select.error)} />}
        {edit.state === 'selecting' ? (
          <Notice
            tone="info"
            title={select.isError ? 'Dashboard created, not yet your Home' : 'Selecting your new dashboard'}
            detail="The dashboard is saved. Retrying only selects it and never creates another."
          />
        ) : (
          <>
            <label className="grid gap-1 text-[12.5px] font-medium">
              Name
              <Input required value={title} onChange={(event) => setTitle(event.currentTarget.value)} />
            </label>
            <label className="grid gap-1 text-[12.5px] font-medium">
              Description
              <Input value={description} onChange={(event) => setDescription(event.currentTarget.value)} />
            </label>
            {edit.definition.panels.length > 0 && (
              <PanelEditor
                definition={edit.definition}
                onChange={(definition) => onChange({ ...edit, definition })}
              />
            )}
          </>
        )}
      </form>
    </Modal>
  );
}

/** Rename or remove panels; charts, variables, range and layout are carried unchanged. */
function PanelEditor({
  definition,
  onChange,
}: {
  readonly definition: DashboardDefinition;
  readonly onChange: (next: DashboardDefinition) => void;
}) {
  const { panels } = definition;
  return (
    <fieldset className="m-0 grid gap-2 border-0 p-0">
      <legend className="mb-1 p-0 text-[12.5px] font-medium">Panels</legend>
      {panels.map((panel) => (
        <div key={panel.id} className="flex items-center gap-2">
          <Input
            aria-label={`Title of panel ${panel.id}`}
            value={panel.title ?? ''}
            placeholder={panel.id}
            onChange={(event) => {
              const title = event.currentTarget.value || null;
              onChange({
                ...definition,
                panels: panels.map((each) => (each.id === panel.id ? { ...each, title } : each)),
              });
            }}
          />
          <Button
            type="button"
            size="xs"
            variant="ghost"
            aria-label={`Remove panel ${panel.id}`}
            onClick={() => onChange({ ...definition, panels: panels.filter((each) => each.id !== panel.id) })}
          >
            Remove
          </Button>
        </div>
      ))}
    </fieldset>
  );
}
