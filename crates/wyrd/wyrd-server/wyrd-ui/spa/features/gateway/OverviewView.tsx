/**
 * Gateway overview: calls, failures, latency and known cost over one window,
 * and each deployment model's share of them.
 *
 * Every section is its own read over the same bounds, so a slow or refused one
 * leaves the rest usable. Paging the models reads that page alone.
 */
import type { ReactNode } from 'react';
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query';
import { ChevronRight, Database, RefreshCw } from 'lucide-react';
import { TimelineChart, type TimePlot } from '@spa/components/Charts';
import { NextPageButton, Segmented } from '@spa/components/library';
import { Button, EmptyState, FOCUS, FilterBar, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import { IconButton, bucketSeries, fmtInterval, type PageRead } from '@spa/features/observe/shared';
import { fmtSpanTime } from '@spa/features/trace/SpanInspector';
import type {
  GatewayKnownCost,
  GatewayModelUsage,
  GatewayUsageSection,
  GatewayUsageSummaryResponse,
} from '@spa/generated/contracts';
import { fmtCount, fmtMoney, fmtNumber } from '@spa/lib/format';
import { GATEWAY_WINDOWS, gatewayWindowOf, gatewayWindowRange, type GatewaySearch } from '@spa/lib/investigation';
import {
  gatewayOverviewViewQueryOptions,
  gatewayUsageModelsQueryOptions,
  gatewayUsageSummaryQueryOptions,
  queryKeys,
} from '@spa/lib/queries';
import type { UtcRange } from '@spa/lib/time';
import { PartProblem, useGatewayNavigate, utcClock, utcDay, type GatewayPageProps } from './shared';

type OverviewProps = GatewayPageProps & { readonly search: GatewaySearch & UtcRange };
type Section<K> = Extract<GatewayUsageSummaryResponse, { readonly section: K }>;

function useSection<K extends GatewayUsageSection>({ tenant, viewer, search }: OverviewProps, section: K): PageRead<Section<K>> {
  const { from, to, deployment } = search;
  return useQuery({
    ...gatewayUsageSummaryQueryOptions(tenant, viewer, { from, to, ...(deployment !== undefined && { deployment }), section }),
    // The server answers with the section it was asked for.
    select: (data) => data as Section<K>,
  });
}

export function OverviewView(props: OverviewProps) {
  const { tenant, viewer, base, search } = props;
  const { from, to, deployment, cursor } = search;
  const queryClient = useQueryClient();
  const go = useGatewayNavigate(base);
  const view = useInfiniteQuery(gatewayOverviewViewQueryOptions(tenant, viewer));
  const counts = useSection(props, 'counts');
  const costs = useSection(props, 'costs');
  const outcomes = useSection(props, 'outcomes');
  const latency = useSection(props, 'latency');
  const population = { from, to, ...(deployment !== undefined && { deployment }) };
  const models = useQuery({
    ...gatewayUsageModelsQueryOptions(tenant, viewer, { ...population, ...(cursor !== undefined && { cursor }) }),
    // Another page of the same calls keeps this one in place while it loads; other calls never do.
    placeholderData: (previous, query) => {
      const shown = query?.queryKey.at(-1);
      const same = typeof shown === 'object' && shown.from === from && shown.to === to && shown.deployment === deployment;
      return same ? previous : undefined;
    },
  });

  // The route admits no other window.
  const window = gatewayWindowOf(search) ?? GATEWAY_WINDOWS[1];
  const names = view.data?.pages.flatMap(({ deployments }) => deployments) ?? [];
  const recording = view.data?.pages[0]?.recording;

  /** Read up to now. Within one bucket the bounds do not move, so the same reads are asked for again. */
  function refresh() {
    const next = gatewayWindowRange(window);
    void queryClient.invalidateQueries({ queryKey: queryKeys.gatewayView(tenant, viewer, 'overview') });
    if (next.to === to) void queryClient.invalidateQueries({ queryKey: queryKeys.gatewayUsagePrefix(tenant, viewer) });
    else go({ ...search, ...next, cursor: undefined });
  }

  return (
    <>
      <FilterBar>
        <SelectMenu
          ariaLabel="Deployment"
          value={deployment ?? ''}
          options={[
            { value: '', label: 'All deployments' },
            ...[...new Set([...names, ...(deployment === undefined ? [] : [deployment])])].map((name) => ({ value: name, label: name })),
          ]}
          onChange={(name) => go({ ...search, deployment: name || undefined, cursor: undefined })}
          triggerClassName="max-w-[240px]"
        />
        <NextPageButton query={view}>More deployments</NextPageButton>
        <Segmented
          label="Window"
          options={GATEWAY_WINDOWS}
          value={window.value}
          onChange={(value) => {
            const chosen = GATEWAY_WINDOWS.find((each) => each.value === value) ?? window;
            go({ ...search, ...gatewayWindowRange(chosen), cursor: undefined });
          }}
        />
        <IconButton label="Refresh" onClick={refresh}>
          <RefreshCw size={14} aria-hidden="true" />
        </IconButton>
        <span className="ml-auto text-[12px] text-[var(--muted)] max-[760px]:hidden">
          {/* The end is exclusive, so the last day shown is the one before it. */}
          {utcDay(from)} – {utcDay(new Date(Date.parse(to) - 1))}, {new Date(Date.parse(to) - 1).getUTCFullYear()} UTC ·{' '}
          {fmtInterval(window.bucketMs)} intervals
        </span>
      </FilterBar>
      <PartProblem query={view} title="Deployment names are unavailable" className="min-h-0 border-b border-[var(--border)]" />

      <Totals counts={counts} costs={costs} />
      <Trends range={{ from, to }} outcomes={outcomes} latency={latency} />
      <Models
        query={models}
        paging={models.isPlaceholderData}
        onPage={(next) => go({ ...search, cursor: next })}
      />

      {recording && (
        <details className="group border-t border-[var(--border)] text-[13px]">
          <summary className={cn('flex cursor-pointer list-none items-center gap-2 px-[22px] py-3 font-medium', FOCUS, 'focus-visible:-outline-offset-2')}>
            <ChevronRight size={15} aria-hidden="true" className="text-[var(--muted)] group-open:rotate-90" />
            <Database size={15} aria-hidden="true" />
            Call recording
            <span className="font-normal text-[var(--muted)]">This server only</span>
          </summary>
          <p className="m-0 px-[22px] pb-3.5 text-[var(--muted)]">
            Rows staged for Bifrost <b className="font-semibold text-[var(--text)]">{fmtNumber(recording.staged)}</b>
            {recording.last_staged_at && ` · last ${utcDay(recording.last_staged_at)}, ${utcClock(recording.last_staged_at)}`}
            <span className="ml-5">
              Rows lost{' '}
              <b className={cn('font-semibold', recording.dropped > 0 ? 'text-[var(--danger-text)]' : 'text-[var(--text)]')}>
                {fmtNumber(recording.dropped)}
              </b>
              {recording.last_dropped_at && ` · last ${utcDay(recording.last_dropped_at)}, ${utcClock(recording.last_dropped_at)}`}
              {recording.last_drop_reason && ` · ${recording.last_drop_reason}`}
            </span>
          </p>
        </details>
      )}
    </>
  );
}

/* ── Totals ────────────────────────────────────────────────────────────── */

function Totals({ counts, costs }: { readonly counts: PageRead<Section<'counts'>>; readonly costs: PageRead<Section<'costs'>> }) {
  const calls = counts.data?.counts;
  const spend = costs.data?.costs;
  const currency = spend?.length === 1 ? spend[0].currency : null;
  return (
    <section aria-label="Totals" className="border-b border-[var(--border)]">
      <dl className="m-0 grid grid-cols-5 py-[15px] max-[760px]:grid-cols-3 max-[760px]:gap-y-3.5 max-[580px]:grid-cols-2">
        <Total query={counts} label="Requests">
          {calls && fmtNumber(calls.requests)}
        </Total>
        <Total query={counts} label="Failed" tone={calls?.failed ? 'text-[var(--danger-text)]' : undefined}>
          {calls && (
            <>
              {calls.requests === 0 ? '—' : `${((100 * calls.failed) / calls.requests).toFixed(2)}%`}
              <small className="ml-2 text-[12px] font-normal tracking-normal text-[var(--muted)]">
                {fmtNumber(calls.failed)} call{calls.failed === 1 ? '' : 's'}
              </small>
            </>
          )}
        </Total>
        <Total query={counts} label="Refused by policy">
          {calls && fmtNumber(calls.refused)}
        </Total>
        <Total query={costs} label={currency ? `Known cost · ${currency}` : 'Known cost'}>
          {spend && <Costs costs={spend} none="—" />}
        </Total>
        <Total query={counts} label="Unpriced calls" tone={calls?.unpriced ? 'text-[var(--warn-text)]' : undefined}>
          {calls && fmtNumber(calls.unpriced)}
        </Total>
      </dl>
      <PartProblem query={counts} title="Call counts unavailable for this window" />
      <PartProblem query={costs} title="Known cost unavailable for this window" />
    </section>
  );
}

function Total({
  query,
  label,
  tone,
  children,
}: {
  readonly query: PageRead<unknown>;
  readonly label: string;
  readonly tone?: string;
  readonly children: ReactNode;
}) {
  return (
    <div className="min-w-0 border-r border-[var(--border)] px-[22px] last:border-r-0 max-[1000px]:px-3">
      <dt className="text-[13px] font-medium text-[var(--muted)]">{label}</dt>
      <dd
        className={cn(
          'm-0 mt-[3px] text-[23px] leading-[1.24] font-semibold tracking-[-0.04em] tabular-nums max-[1000px]:text-[19px]',
          tone,
          query.data === undefined && 'text-[15px] leading-[28px] font-medium tracking-normal text-[var(--muted)]',
        )}
      >
        {query.data !== undefined ? children : query.error ? 'Unavailable' : <span aria-label={`Loading ${label}`}>…</span>}
      </dd>
    </div>
  );
}

/** One line per currency: amounts in different currencies are never added together. */
function Costs({ costs, none }: { readonly costs: readonly GatewayKnownCost[]; readonly none: ReactNode }) {
  if (costs.length === 0) return none;
  return costs.map(({ currency, amount }) => (
    <span key={currency} title={`${amount} ${currency}`} className="block">
      {fmtMoney(amount, currency)}
    </span>
  ));
}

/* ── Trends ────────────────────────────────────────────────────────────── */

const LANE_HEIGHT = 58;

function Trends({
  range,
  outcomes,
  latency,
}: {
  readonly range: UtcRange;
  readonly outcomes: PageRead<Section<'outcomes'>>;
  readonly latency: PageRead<Section<'latency'>>;
}) {
  const calls = outcomes.data && { intervalMs: outcomes.data.interval_ms, buckets: outcomes.data.buckets };
  const durations = latency.data && { intervalMs: latency.data.interval_ms, buckets: latency.data.buckets };
  const milliseconds = (seconds: number | null | undefined) => (typeof seconds === 'number' ? Math.round(seconds * 1000) : null);
  return (
    <section aria-label="Trends" className="grid gap-2.5 border-b border-[var(--border)] px-[22px] py-3.5 max-[760px]:px-3">
      {outcomes.error ? (
        <PartProblem query={outcomes} title="Calls by outcome unavailable for this window" />
      ) : (
        <>
          <Lane
            label="Successful calls"
            range={range}
            colors={['var(--series-3)']}
            plot={
              calls && {
                intervalMs: calls.intervalMs,
                mark: 'bar',
                series: [bucketSeries('succeeded', 'Succeeded', { kind: 'count' }, calls.buckets, (bucket) => bucket.succeeded)],
              }
            }
          />
          <Lane
            label="Failures and refusals"
            range={range}
            colors={['var(--failure)', 'var(--service-3)']}
            keyed
            // The lowest chart on screen labels the time axis.
            timeAxis={Boolean(latency.error)}
            plot={
              calls && {
                intervalMs: calls.intervalMs,
                mark: 'line',
                series: [
                  bucketSeries('failed', 'Failed', { kind: 'count' }, calls.buckets, (bucket) => bucket.failed),
                  bucketSeries('refused', 'Refused', { kind: 'count' }, calls.buckets, (bucket) => bucket.refused),
                ],
              }
            }
          />
        </>
      )}
      {latency.error ? (
        <PartProblem query={latency} title="Latency unavailable for this window" />
      ) : (
        <Lane
          label="Latency"
          range={range}
          colors={['var(--service-1)', 'var(--service-2)']}
          keyed
          timeAxis
          plot={
            durations && {
              intervalMs: durations.intervalMs,
              mark: 'line',
              series: [
                bucketSeries('p50', 'p50', { kind: 'milliseconds' }, durations.buckets, (bucket) => milliseconds(bucket.p50_seconds)),
                bucketSeries('p95', 'p95', { kind: 'milliseconds' }, durations.buckets, (bucket) => milliseconds(bucket.p95_seconds)),
              ],
            }
          }
        />
      )}
    </section>
  );
}

/** One measurement named beside its chart, sharing its cursor and time axis with the others. */
function Lane({
  label,
  range,
  colors,
  keyed = false,
  timeAxis = false,
  plot,
}: {
  readonly label: string;
  readonly range: UtcRange;
  readonly colors: readonly string[];
  /** Name each line beside the chart. */
  readonly keyed?: boolean;
  readonly timeAxis?: boolean;
  /** Absent while it loads. */
  readonly plot: Pick<TimePlot, 'intervalMs' | 'mark' | 'series'> | undefined;
}) {
  return (
    <div className="grid grid-cols-[156px_minmax(0,1fr)] items-center max-[760px]:grid-cols-[minmax(0,1fr)] max-[760px]:gap-2">
      <div className="max-[760px]:flex max-[760px]:gap-3.5">
        <span className="text-[13px] font-medium">{label}</span>
        {keyed && (
          <div className="mt-1 flex gap-2.5 text-[11px] text-[var(--muted)] max-[760px]:mt-0">
            {plot?.series.map((series, index) => (
              <span key={series.id} className="inline-flex items-center gap-1">
                <span aria-hidden="true" className="h-[3px] w-[13px]" style={{ backgroundColor: colors[index] }} />
                {series.label}
              </span>
            ))}
          </div>
        )}
      </div>
      <div className="min-w-0" style={{ minHeight: LANE_HEIGHT }}>
        {plot ? (
          <TimelineChart
            ariaLabel={label}
            syncKey="gateway-overview"
            timeZone="utc"
            height={LANE_HEIGHT}
            colors={colors}
            timeAxis={timeAxis}
            legend={false}
            plot={{ ...range, ...plot }}
          />
        ) : (
          <p role="status" className="m-0 py-4 text-[12.5px] text-[var(--muted)]">
            Loading {label.toLowerCase()}…
          </p>
        )}
      </div>
    </div>
  );
}

/* ── Deployment models ─────────────────────────────────────────────────── */

const MODEL_COLUMNS = ['Requests', 'Failed', 'Refused', 'p95', 'Input', 'Output', 'Cache read', 'Known cost'] as const;
const CELL = 'h-[38px] px-2.5 text-right whitespace-nowrap tabular-nums last:pr-[22px] max-[1000px]:px-2 max-[1000px]:text-[12px]';
const NAME_CELL = 'pl-[22px] text-left max-[760px]:sticky max-[760px]:left-0 max-[760px]:pl-3';

function Models({
  query,
  paging,
  onPage,
}: {
  readonly query: PageRead<{
    readonly models: readonly GatewayModelUsage[];
    readonly next?: string | null;
    readonly previous?: string | null;
    readonly tokens_problem?: { readonly title: string } | null;
    readonly costs_problem?: { readonly title: string } | null;
  }>;
  /** Another page is on its way, and the rows shown are the ones before it. */
  readonly paging: boolean;
  readonly onPage: (cursor: string) => void;
}) {
  const { data } = query;
  return (
    <section aria-label="Deployment and model" aria-busy={paging}>
      <header className="flex items-center gap-2 px-[22px] py-3 max-[760px]:px-3">
        <h2 className="m-0 text-[14px] font-semibold">Deployment and model</h2>
        <span className="ml-auto text-[12px] text-[var(--muted)] max-[760px]:hidden">Tokens · Input, output and cache read</span>
      </header>
      <PartProblem query={query} title="Deployment models unavailable for this window" />
      {data === undefined && !query.error && (
        <p role="status" className="m-0 border-t border-[var(--border)] px-[22px] py-4 text-[12.5px] text-[var(--muted)]">
          Loading deployment models…
        </p>
      )}
      {data && (data.tokens_problem || data.costs_problem) && (
        <p role="alert" className="m-0 bg-[var(--surface-2)] px-[22px] py-2.5 text-[13px] text-[var(--warn-text)]">
          {[data.tokens_problem && 'Tokens', data.costs_problem && 'Known costs'].filter(Boolean).join(' and ')} unavailable for these models:{' '}
          {(data.tokens_problem ?? data.costs_problem)?.title}
        </p>
      )}
      {data &&
        (data.models.length === 0 ? (
          <EmptyState title="No calls in this window" description="Calls appear here once the Gateway has recorded them." />
        ) : (
          <div className="overflow-x-auto">
            <table className={cn('w-full border-collapse text-[13px]', paging && 'opacity-60')}>
              <TableHead className="border-t">
                <tr>
                  <th scope="col" className={cn(CELL, NAME_CELL, 'h-[33px] bg-[var(--surface-2)] text-[12px]')}>
                    Deployment
                  </th>
                  <th scope="col" className={cn(CELL, 'h-[33px] text-left text-[12px]')}>
                    Model
                  </th>
                  {MODEL_COLUMNS.map((column) => (
                    <th key={column} scope="col" className={cn(CELL, 'h-[33px] text-[12px]')}>
                      {column}
                    </th>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {data.models.map((row) => (
                  <ModelRow key={`${row.deployment}/${row.model}`} row={row} costsFailed={Boolean(data.costs_problem)} />
                ))}
              </tbody>
            </table>
          </div>
        ))}
      {data && (data.previous || data.next) && (
        <nav aria-label="Model pages" className="flex justify-end gap-2 px-[22px] py-2.5">
          <Button type="button" size="xs" disabled={!data.previous || paging} onClick={() => data.previous && onPage(data.previous)}>
            Previous models
          </Button>
          <Button type="button" size="xs" disabled={!data.next || paging} onClick={() => data.next && onPage(data.next)}>
            Next models
          </Button>
        </nav>
      )}
    </section>
  );
}

function ModelRow({ row, costsFailed }: { readonly row: GatewayModelUsage; readonly costsFailed: boolean }) {
  const { counts, tokens, costs } = row;
  const count = (total: string | null | undefined) => (
    <td title={total ? fmtNumber(Number(total)) : 'Not reported'} className={CELL}>
      {total ? fmtCount(Number(total)) : '—'}
    </td>
  );
  return (
    <TableRow data-model={`${row.deployment}/${row.model}`}>
      <td className={cn(CELL, NAME_CELL, 'bg-[var(--bg)] font-medium')}>{row.deployment}</td>
      <td className={cn(CELL, 'text-left font-mono text-[12px] text-[var(--muted)]')}>{row.model}</td>
      <td className={CELL}>{fmtNumber(counts.requests)}</td>
      <td className={CELL}>{fmtNumber(counts.failed)}</td>
      <td className={CELL}>{fmtNumber(counts.refused)}</td>
      <td className={CELL}>{typeof row.p95_seconds === 'number' ? fmtSpanTime(row.p95_seconds * 1000) : '—'}</td>
      {count(tokens?.input_tokens)}
      {count(tokens?.output_tokens)}
      {count(tokens?.cache_read_input_tokens)}
      <td className={CELL}>
        {costsFailed || !costs ? (
          'Unavailable'
        ) : (
          <Costs costs={costs} none={counts.unpriced > 0 ? <span className="text-[var(--warn-text)]">Unknown</span> : '—'} />
        )}
        {costs && costs.length > 0 && counts.unpriced > 0 && (
          <small className="block text-[11px] text-[var(--warn-text)]">+ {fmtNumber(counts.unpriced)} unpriced</small>
        )}
      </td>
    </TableRow>
  );
}
