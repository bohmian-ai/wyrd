/**
 * Observe overview: requests, error rate and latency over one time axis, the
 * window's totals, and the services and failures to look into next.
 *
 * Every section is its own read, so one failure leaves the rest usable.
 * Sorting the services reads nothing. The page's chrome belongs to `ObservePage`.
 */
import { useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { ArrowUpRight, CircleX, FileText, Server, Waypoints, type LucideIcon } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { EmptyState, FOCUS, LINK, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type {
  HomeServiceSummary,
  ObserveOverviewSectionKind,
  ObserveOverviewSectionResponse,
  ObserveSpanRow,
} from '@spa/generated/contracts';
import { fmtNumber } from '@spa/lib/format';
import { observeFilters, traceOrigin, type ObserveSearch } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { observeOverviewSectionQueryOptions } from '@spa/lib/queries';
import { rowClock, type UtcRange } from '@spa/lib/time';
import { fmtSpanTime, serviceLabel } from '@spa/features/trace/SpanInspector';
import type { PanelProps } from './ObservePage';
import { Meter, SortHeader, Trend, bucketSeries, fmtInterval, traceTarget, type PageRead, type TrendFrame } from './shared';

/** The sections on screen, each read on its own. */
export const OVERVIEW_SECTIONS = [
  'requests',
  'error_rate',
  'latency',
  'service_count',
  'log_totals',
  'services',
  'failures',
] as const satisfies readonly ObserveOverviewSectionKind[];

type Section<K> = Extract<ObserveOverviewSectionResponse, { readonly section: K }>;

export function overviewSectionOptions(
  tenant: string,
  viewer: string,
  search: ObserveSearch & UtcRange,
  section: ObserveOverviewSectionKind,
) {
  return observeOverviewSectionQueryOptions(tenant, viewer, {
    from: search.from,
    to: search.to,
    filters: observeFilters(search, 'overview'),
    section,
  });
}

function useSection<K extends (typeof OVERVIEW_SECTIONS)[number]>(
  { tenant, viewer, investigation }: PanelProps,
  section: K,
): PageRead<Section<K>> {
  return useQuery({
    ...overviewSectionOptions(tenant, viewer, investigation.view, section),
    // The server answers with the section it was asked for.
    select: (data) => data as Section<K>,
  });
}

const sum = <T,>(rows: readonly T[], value: (row: T) => number) => rows.reduce((total, row) => total + value(row), 0);
const percent = (value: number) => `${value.toFixed(2)}%`;
const counted = (count: number, noun: string) => `${fmtNumber(count)} ${noun}${count === 1 ? '' : 's'}`;

function errorRate(buckets: Section<'error_rate'>['buckets']): number | null {
  const count = sum(buckets, (bucket) => bucket.count);
  return count === 0 ? null : (100 * sum(buckets, (bucket) => bucket.errors)) / count;
}

const NOTE = 'text-[12px] text-[var(--muted)] max-[740px]:text-[11px]';

export function OverviewView(props: PanelProps) {
  const { timeZone, investigation } = props;
  const { view, brush } = investigation;
  const requests = useSection(props, 'requests');
  const errors = useSection(props, 'error_rate');
  const latency = useSection(props, 'latency');
  const services = useSection(props, 'service_count');
  const logs = useSection(props, 'log_totals');
  const ranked = useSection(props, 'services');
  const failures = useSection(props, 'failures');

  const frame: TrendFrame = {
    syncKey: 'observe-overview',
    range: view,
    timeZone,
    onBrush: brush,
    height: 58,
    className: 'grid-cols-[162px_minmax(0,1fr)] max-[740px]:grid-cols-[98px_minmax(0,1fr)]',
    valueClassName: 'text-[23px] max-[740px]:text-[17px]',
  };

  return (
    <>
      <section
        aria-label="Trends"
        className="grid gap-[17px] border-b border-[var(--border)] px-5 pt-[18px] pb-3 max-[740px]:px-3 max-[740px]:py-[15px]"
      >
        <Trend
          frame={frame}
          query={requests}
          label="Requests"
          title="Request volume"
          value={({ buckets }) => fmtNumber(sum(buckets, (bucket) => bucket.count))}
          note={<span className={NOTE}>Trace roots</span>}
          colors={['var(--level-info)']}
          plot={({ buckets, interval_ms }) => ({
            intervalMs: interval_ms,
            mark: 'bar',
            series: [bucketSeries('requests', 'Requests', { kind: 'count' }, buckets, (bucket) => bucket.count)],
          })}
        />
        <Trend
          frame={frame}
          query={errors}
          label="Error rate"
          title="Error rate"
          value={({ buckets }) => {
            const rate = errorRate(buckets);
            return rate === null ? '—' : percent(rate);
          }}
          failed={({ buckets }) => (errorRate(buckets) ?? 0) > 0}
          note={<span className={NOTE}>Failed roots</span>}
          colors={['var(--failure)']}
          plot={({ buckets, interval_ms }) => ({
            intervalMs: interval_ms,
            mark: 'line',
            series: [
              bucketSeries('error_rate', 'Error rate', { kind: 'percentage_points' }, buckets, (bucket) => bucket.error_rate),
            ],
          })}
        />
        <Trend
          frame={frame}
          query={latency}
          label="Latency · p95"
          title="Latency"
          value={({ buckets }) => <PeakLatency buckets={buckets} />}
          note={
            <>
              <span className={cn(NOTE, 'flex gap-3')}>
                <LineKey color="var(--service-2)">p95</LineKey>
                <LineKey color="var(--service-1)">p50</LineKey>
              </span>
              {latency.data && <span className={cn(NOTE, 'mt-1')}>{fmtInterval(latency.data.interval_ms)} intervals</span>}
            </>
          }
          colors={['var(--service-2)', 'var(--service-1)']}
          timeAxis
          plot={({ buckets, interval_ms }) => ({
            intervalMs: interval_ms,
            mark: 'line',
            series: [
              bucketSeries('p95', 'p95', { kind: 'milliseconds' }, buckets, (bucket) => bucket.p95_ms),
              bucketSeries('p50', 'p50', { kind: 'milliseconds' }, buckets, (bucket) => bucket.p50_ms),
            ],
          })}
        />
      </section>

      <section
        aria-label="Totals"
        className="flex min-h-[37px] flex-wrap items-center gap-x-[22px] gap-y-1 border-b border-[var(--border)] bg-[var(--surface-2)] px-5 py-1.5 text-[12px] text-[var(--text)] tabular-nums max-[740px]:gap-x-[15px] max-[740px]:px-3"
      >
        <Total Icon={Waypoints} query={requests} noun="failed requests">
          {({ buckets }) => counted(sum(buckets, (bucket) => bucket.errors), 'failed request')}
        </Total>
        <Total Icon={Server} query={services} noun="services">
          {(data) => counted(data.services, 'service')}
        </Total>
        <Total Icon={FileText} query={logs} noun="logs">
          {(data) => (
            <>
              {counted(data.logs, 'log')}
              <span className="ml-1.5 text-[var(--muted)]">{counted(data.errors, 'error log')}</span>
            </>
          )}
        </Total>
      </section>

      <div className="grid grid-cols-[minmax(0,1.65fr)_minmax(355px,1fr)] border-b border-[var(--border)] max-[1050px]:grid-cols-[minmax(0,1fr)]">
        <section
          aria-label="Services"
          className="min-w-0 border-r border-[var(--border)] max-[1050px]:border-r-0 max-[1050px]:border-b"
        >
          <SectionHead title="Services" count={ranked.data?.services.length} caption="Service entry spans" />
          <ReadState query={ranked} loading="Loading services…">
            {(data) =>
              data.services.length === 0 ? (
                <EmptyState title="No services in this window" />
              ) : (
                <ServicesTable services={data.services} onNarrow={(service) => investigation.apply({ service: [service] })} />
              )
            }
          </ReadState>
        </section>
        <section aria-label="Recent failures" className="min-w-0">
          <SectionHead title="Recent failures" caption="Trace roots" />
          <ReadState query={failures} loading="Loading failures…">
            {(data) =>
              data.failures.length === 0 ? (
                <p className="m-0 p-5 text-[13px] text-[var(--muted)]">No failed trace roots in this window</p>
              ) : (
                <Failures {...props} failures={data.failures.slice(0, MAX_FAILURES)} />
              )
            }
          </ReadState>
        </section>
      </div>
    </>
  );
}

/** The slowest bucket's p95. Percentiles of separate buckets cannot be combined into the window's, so it is named a peak. */
function PeakLatency({ buckets }: { readonly buckets: Section<'latency'>['buckets'] }) {
  const measured = buckets.flatMap(({ p95_ms }) => (typeof p95_ms === 'number' ? [p95_ms] : []));
  if (measured.length === 0) return '—';
  return (
    <span title="Highest p95 of any interval in this window">
      {fmtSpanTime(Math.max(...measured))}
      <small className="ml-1 text-[12px] font-normal tracking-normal text-[var(--muted)]">peak</small>
    </span>
  );
}

function LineKey({ color, children }: { readonly color: string; readonly children: ReactNode }) {
  return (
    <span className="inline-flex items-center gap-1">
      <span aria-hidden="true" className="h-0.5 w-[11px]" style={{ backgroundColor: color }} />
      {children}
    </span>
  );
}

function Total<T>({
  Icon,
  query,
  noun,
  children,
}: {
  readonly Icon: LucideIcon;
  readonly query: PageRead<T>;
  readonly noun: string;
  readonly children: (data: T) => ReactNode;
}) {
  return (
    <span className="inline-flex items-center gap-2">
      <Icon size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
      {query.data !== undefined ? (
        <span>{children(query.data)}</span>
      ) : query.error ? (
        <span role="alert" title={shownProblem(query.error).title}>
          {noun} unavailable{' '}
          <button
            type="button"
            aria-label={`Retry ${noun}`}
            disabled={query.isFetching}
            onClick={() => void query.refetch()}
            className={cn(LINK, 'text-[12px]')}
          >
            Retry
          </button>
        </span>
      ) : (
        <span className="text-[var(--muted)]">— {noun}</span>
      )}
    </span>
  );
}

function SectionHead({ title, count, caption }: { readonly title: string; readonly count?: number; readonly caption: string }) {
  return (
    <header className="flex h-[46px] items-center gap-2 border-b border-[var(--border)] px-5 max-[740px]:h-10 max-[740px]:px-3">
      <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h2>
      {count !== undefined && (
        <span className="rounded-[5px] bg-[var(--surface-2)] px-1.5 py-0.5 text-[12px] font-medium tabular-nums">{count}</span>
      )}
      <span className="ml-auto text-[12px] text-[var(--muted)]">{caption}</span>
    </header>
  );
}

/* ── Services ──────────────────────────────────────────────────────────── */

const SERVICE_COLUMNS = [
  { key: 'service_name', label: 'Service' },
  { key: 'operations', label: 'Entries' },
  { key: 'errors', label: 'Errors' },
  { key: 'error_percent', label: 'Error rate' },
  { key: 'p95_ms', label: 'p95' },
] as const;

export interface ServiceSort {
  readonly key: (typeof SERVICE_COLUMNS)[number]['key'];
  readonly dir: 'asc' | 'desc';
}

/** The listed services in order; equal rows go by name, and a service without a measurement is always last. */
export function sortServices(services: readonly HomeServiceSummary[], { key, dir }: ServiceSort): HomeServiceSummary[] {
  const sign = dir === 'asc' ? 1 : -1;
  return services.toSorted((a, b) => {
    const byName = a.service_name.localeCompare(b.service_name);
    if (key === 'service_name') return sign * byName;
    const [x, y] = [a[key] ?? null, b[key] ?? null];
    if (x === y) return byName;
    if (x === null || y === null) return x === null ? 1 : -1;
    return sign * (x - y);
  });
}

const NUMBER_CELL = 'h-9 px-[9px] text-right whitespace-nowrap last:pr-5 max-[740px]:last:pr-3';

function ServicesTable({
  services,
  onNarrow,
}: {
  readonly services: readonly HomeServiceSummary[];
  readonly onNarrow: (service: string) => void;
}) {
  const [sort, setSort] = useState<ServiceSort>({ key: 'error_percent', dir: 'desc' });
  const highest = Math.max(...services.map((service) => service.error_percent));
  const sortBy = (key: ServiceSort['key']) =>
    setSort((now) => ({
      key,
      dir: now.key === key ? (now.dir === 'desc' ? 'asc' : 'desc') : key === 'service_name' ? 'asc' : 'desc',
    }));
  return (
    <div className="overflow-auto max-[1050px]:max-h-[322px] max-[740px]:max-h-[240px]">
      <table className="w-full border-collapse text-[13px] tabular-nums">
        <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
          <tr>
            {SERVICE_COLUMNS.map(({ key, label }) => (
              <SortHeader
                key={key}
                label={label}
                dir={sort.key === key ? sort.dir : undefined}
                onSort={() => sortBy(key)}
                className={cn(NUMBER_CELL, 'h-8', key === 'service_name' && 'pl-5 text-left max-[740px]:pl-3')}
              />
            ))}
          </tr>
        </TableHead>
        <tbody>
          {sortServices(services, sort).map((service) => (
            <TableRow
              key={service.service_name}
              onClick={() => onNarrow(service.service_name)}
              className="cursor-pointer border-[var(--border-soft)] last:border-b-0"
            >
              <td title={service.service_name} className="h-9 max-w-[260px] pr-[9px] pl-5 max-[740px]:pl-3">
                {/* The row handles the click; the button makes it reachable by keyboard. */}
                <button
                  type="button"
                  className={cn(
                    'flex max-w-full cursor-pointer items-center gap-2 rounded-sm border-0 bg-transparent p-0 text-[13px] font-semibold text-[var(--text)]',
                    FOCUS,
                  )}
                >
                  <Server size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)] max-[740px]:hidden" />
                  <span className="truncate">{service.service_name}</span>
                </button>
              </td>
              <td className={NUMBER_CELL}>{fmtNumber(service.operations)}</td>
              <td className={NUMBER_CELL}>{fmtNumber(service.errors)}</td>
              <td className={NUMBER_CELL}>
                <span className="flex items-center justify-end gap-[9px]">
                  <Meter
                    share={highest > 0 ? service.error_percent / highest : 0}
                    color="var(--failure)"
                    className="w-[clamp(30px,4vw,73px)] max-[1180px]:hidden"
                  />
                  <span className={cn('min-w-[47px]', service.error_percent > 0 && 'text-[var(--danger-text)]')}>
                    {percent(service.error_percent)}
                  </span>
                </span>
              </td>
              <td className={NUMBER_CELL}>{typeof service.p95_ms === 'number' ? fmtSpanTime(service.p95_ms) : '—'}</td>
            </TableRow>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/* ── Failures ──────────────────────────────────────────────────────────── */

/** The newest that fit beside the services; Spans filtered to errors lists the rest. */
const MAX_FAILURES = 6;

function Failures({
  base,
  timeZone,
  investigation: { view },
  failures,
}: PanelProps & { readonly failures: readonly ObserveSpanRow[] }) {
  const clock = rowClock(view, timeZone);
  // Only the overview's own filters: it ignores any other a link carries.
  const origin = traceOrigin({ from: view.from, to: view.to, service: view.service, env: view.env }, 'spans');
  return (
    <ul className="m-0 list-none p-0">
      {failures.map((span) => (
        <li key={`${span.trace_id}:${span.span_id}`} className="border-b border-[var(--border-soft)] last:border-b-0">
          <Link
            {...traceTarget(base, span.trace_id, span.span_id, origin)}
            className={cn(
              'flex min-h-[59px] items-center gap-2.5 px-4 text-[13px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)] max-[740px]:px-3',
              FOCUS,
              'focus-visible:-outline-offset-2',
            )}
          >
            <CircleX size={15} aria-hidden="true" className="shrink-0 text-[var(--danger-text)]" />
            <span className="grid min-w-0 flex-1 gap-[3px]">
              <span className="truncate">
                <b className="mr-2 font-semibold">{serviceLabel(span.service_name)}</b>
                {span.name}
              </span>
              <span title={span.status_message ?? undefined} className="truncate text-[12px] text-[var(--muted)]">
                {span.status_message || 'Error'}
              </span>
            </span>
            <span className="grid shrink-0 gap-[3px] text-right text-[12px] text-[var(--muted)]">
              <time dateTime={span.start_time} title={span.start_time} className="font-mono">
                {clock.format(new Date(span.start_time))}
              </time>
              <span className="tabular-nums">{fmtSpanTime(span.duration_ms)}</span>
            </span>
            <ArrowUpRight size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
          </Link>
        </li>
      ))}
    </ul>
  );
}
