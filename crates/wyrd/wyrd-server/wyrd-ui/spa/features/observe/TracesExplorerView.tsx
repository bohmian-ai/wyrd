/**
 * Trace explorer results: matching spans, their errors and trace latency over
 * one time axis, above the traces or the spans of the same search.
 *
 * Both tabs share one summary, so switching between them reads only the other
 * list. Choosing columns reads nothing. The page's chrome (filters, range,
 * Share) belongs to `ObservePage`.
 */
import { useRef, type ReactNode } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { ArrowLeft, ArrowRight, CircleX, Columns2 } from 'lucide-react';
import { HoldRegion, ReadState } from '@spa/components/FacetRail';
import { Checkbox, Dropdown, EmptyState, FOCUS, TableHead, TableRow, Tabs, cn } from '@spa/components/ui/core';
import type {
  ObserveSpanRow,
  ObserveSpansSearchResponse,
  ObserveTraceRow,
  ObserveTraceSortField,
  ObserveTracesSearchResponse,
  ObserveTracesSummaryResponse,
} from '@spa/generated/contracts';
import { fmtNumber } from '@spa/lib/format';
import { SPAN_COLUMNS, TRACE_COLUMNS, observeFilters, traceOrigin, type SpanColumn, type TraceColumn } from '@spa/lib/investigation';
import { observeTracesSummaryQueryOptions } from '@spa/lib/queries';
import {
  SpanStatusMark,
  Swatch,
  fmtSpanTime,
  isError,
  serviceColors,
  serviceLabel,
  spanKind,
  spanSymbol,
  type ColorOf,
} from '@spa/features/trace/SpanInspector';
import type { PanelProps } from './ObservePage';
import {
  IconButton,
  Meter,
  ResetZoom,
  SortHeader,
  Trend,
  bucketSeries,
  fmtInterval,
  pageRange,
  rowClock,
  traceTarget,
  type PageRead,
  type TrendFrame,
} from './shared';

export type ExplorerTab = 'traces' | 'spans';

type Target = ReturnType<typeof traceTarget>;

/** What a cell needs beyond its own row. */
interface RowContext {
  readonly clock: Intl.DateTimeFormat;
  readonly colorOf: ColorOf;
  /** The longest duration listed, which the duration bars are measured against. */
  readonly longest: number;
  readonly target: Target;
}

interface Column<TRow> {
  readonly label: string;
  readonly sort?: ObserveTraceSortField;
  /** A right-aligned number. */
  readonly end?: true;
  /** Offered in the Columns menu. */
  readonly optional?: true;
  readonly cell: (row: TRow, context: RowContext) => ReactNode;
}

function Start({ at, clock }: { readonly at: string; readonly clock: Intl.DateTimeFormat }) {
  return (
    <time dateTime={at} title={at} className="font-mono text-[12px] text-[var(--muted)]">
      {clock.format(new Date(at))}
    </time>
  );
}

function Service({ name, colorOf }: { readonly name: string | null | undefined; readonly colorOf: ColorOf }) {
  return (
    <span className="inline-flex max-w-[220px] items-center gap-[7px] align-middle">
      <Swatch color={colorOf(name)} />
      <span title={serviceLabel(name)} className="truncate pr-1">
        {serviceLabel(name)}
      </span>
    </span>
  );
}

function OperationLink({ name, target }: { readonly name: string; readonly target: Target }) {
  return (
    <Link
      {...target}
      title={name}
      onClick={(event) => event.stopPropagation()}
      className={cn('truncate rounded-sm pr-1 font-medium text-[var(--text)] no-underline hover:underline', FOCUS)}
    >
      {name || '—'}
    </Link>
  );
}

function Duration({ ms, longest, failed }: { readonly ms: number; readonly longest: number; readonly failed: boolean }) {
  return (
    <span className="flex min-w-[106px] items-center justify-between gap-2">
      <Meter
        share={longest > 0 ? ms / longest : 0}
        color={failed ? 'var(--failure)' : 'var(--level-info)'}
        className="w-[clamp(40px,5vw,88px)]"
      />
      <span className="tabular-nums">{fmtSpanTime(ms)}</span>
    </span>
  );
}

/** The same place the operation links to, so the keyboard skips it. */
function TraceId({ id, target }: { readonly id: string; readonly target: Target }) {
  return (
    <Link
      {...target}
      tabIndex={-1}
      title={id}
      onClick={(event) => event.stopPropagation()}
      className="font-mono text-[12px] text-[var(--declare)] no-underline hover:underline"
    >
      {id.slice(0, 8)}
    </Link>
  );
}

const traceService = (trace: ObserveTraceRow) => trace.root_service ?? trace.services[0];

const TRACES: Readonly<Record<TraceColumn, Column<ObserveTraceRow>>> = {
  start: { label: 'Start', sort: 'start_time', cell: (trace, { clock }) => <Start at={trace.start_time} clock={clock} /> },
  service: { label: 'Root service', cell: (trace, { colorOf }) => <Service name={traceService(trace)} colorOf={colorOf} /> },
  operation: {
    label: 'Root operation',
    cell: (trace, { target }) => (
      <span className="flex max-w-[360px]">
        <OperationLink name={trace.root_name} target={target} />
      </span>
    ),
  },
  duration: {
    label: 'Duration',
    sort: 'duration',
    cell: (trace, { longest }) => <Duration ms={trace.duration_ms} longest={longest} failed={trace.error_count > 0} />,
  },
  spans: { label: 'Spans', end: true, optional: true, cell: (trace) => fmtNumber(trace.span_count) },
  matched: { label: 'Matched', end: true, optional: true, cell: (trace) => fmtNumber(trace.matching_span_count) },
  errors: {
    label: 'Errors',
    end: true,
    optional: true,
    cell: ({ error_count }) =>
      error_count > 0 ? (
        <span className="inline-flex items-center gap-1 align-middle text-[var(--danger-text)]">
          <CircleX size={14} aria-hidden="true" />
          {fmtNumber(error_count)}
        </span>
      ) : (
        <span className="text-[var(--muted)]">0</span>
      ),
  },
  trace: { label: 'Trace ID', optional: true, cell: (trace, { target }) => <TraceId id={trace.trace_id} target={target} /> },
};

const SPANS: Readonly<Record<SpanColumn, Column<ObserveSpanRow>>> = {
  start: { label: 'Start', sort: 'start_time', cell: (span, { clock }) => <Start at={span.start_time} clock={clock} /> },
  service: { label: 'Service', cell: (span, { colorOf }) => <Service name={span.service_name} colorOf={colorOf} /> },
  operation: {
    label: 'Operation',
    cell: (span, { colorOf, target }) => {
      const [Icon, meaning] = spanSymbol(span);
      return (
        <span className="flex max-w-[360px] items-center gap-[7px]">
          <span title={meaning} className="shrink-0" style={{ color: isError(span) ? 'var(--danger-text)' : colorOf(span.service_name) }}>
            <Icon size={14} role="img" aria-label={meaning} />
          </span>
          <OperationLink name={span.name} target={target} />
        </span>
      );
    },
  },
  duration: {
    label: 'Duration',
    sort: 'duration',
    cell: (span, { longest }) => <Duration ms={span.duration_ms} longest={longest} failed={isError(span)} />,
  },
  kind: { label: 'Kind', optional: true, cell: spanKind },
  status: { label: 'Status', optional: true, cell: (span) => <SpanStatusMark span={span} /> },
  trace: { label: 'Trace ID', optional: true, cell: (span, { target }) => <TraceId id={span.trace_id} target={target} /> },
};

export function TracesExplorerView({
  tab,
  traces,
  spans,
  ...panel
}: PanelProps & {
  readonly tab: ExplorerTab;
  readonly traces: PageRead<ObserveTracesSearchResponse>;
  readonly spans: PageRead<ObserveSpansSearchResponse>;
}) {
  const { tenant, viewer, base, timeZone, investigation } = panel;
  const { view, live, show, visit } = investigation;
  const summary = useQuery(
    observeTracesSummaryQueryOptions(tenant, viewer, { from: view.from, to: view.to, filters: observeFilters(view, tab) }),
  );
  const query = tab === 'traces' ? traces : spans;
  // Rows are held from the list on screen, and changing tabs stops Live.
  const held = live.status === 'held' ? live.rows : undefined;
  const traceRows = (held as readonly ObserveTraceRow[] | undefined) ?? traces.data?.items ?? [];
  const spanRows = (held as readonly ObserveSpanRow[] | undefined) ?? spans.data?.items ?? [];
  const rows = tab === 'traces' ? traceRows : spanRows;

  // Kept in order of appearance while the explorer is open, so paging, sorting and changing tabs never recolor a service.
  const services = useRef<string[]>([]);
  const listed = tab === 'traces' ? traceRows.map(traceService) : spanRows.map((span) => span.service_name);
  for (const name of listed) if (!services.current.includes(name ?? '')) services.current.push(name ?? '');
  const colorOf = serviceColors(services.current);

  const all: readonly (TraceColumn | SpanColumn)[] = tab === 'traces' ? TRACE_COLUMNS : SPAN_COLUMNS;
  const defs: Readonly<Partial<Record<string, { readonly label: string; readonly optional?: true }>>> =
    tab === 'traces' ? TRACES : SPANS;
  const shown: readonly string[] = view.cols ?? all;
  function toggleColumn(column: string) {
    const next = all.filter((each) => (each === column) !== shown.includes(each));
    show({ cols: next.length === all.length ? undefined : next });
  }

  const table = { investigation, colorOf, clock: rowClock(view, timeZone) };
  const origin = traceOrigin(view, tab);
  const { data } = summary;
  const count = (id: ExplorerTab, total: number | undefined) =>
    total !== undefined && (
      <span
        className={cn(
          'rounded-sm bg-[var(--surface-2)] px-[5px] py-px text-[12px] font-medium tabular-nums',
          id === tab && 'bg-[var(--declare-soft)]',
        )}
      >
        {fmtNumber(total)}
      </span>
    );

  return (
    <>
      <Summary {...panel} query={summary} />

      {/* Raised so the Columns menu opens over the sticky heading. */}
      <div className="relative z-[5] flex min-h-[45px] shrink-0 flex-wrap items-center gap-x-2 border-b border-[var(--border)] px-5 text-[13px] max-[740px]:gap-x-1 max-[740px]:px-3">
        <Tabs
          aria-label="Results"
          value={tab}
          onChange={(next) => {
            if (next !== tab) visit({ tab: next, cols: undefined });
          }}
          tabs={[
            { id: 'traces', label: <>Traces {count('traces', data?.matching_traces)}</> },
            { id: 'spans', label: <>Spans {count('spans', data?.matching_spans)}</> },
          ]}
          className="mr-auto gap-[15px] self-stretch border-b-0 max-[740px]:gap-2.5 [&>button]:h-[45px]"
        />
        <ResetZoom investigation={investigation} />
        {data && (
          <span className="px-1.5 text-[var(--muted)] max-[740px]:hidden">{fmtInterval(data.interval_ms)} buckets</span>
        )}
        <Dropdown
          align="end"
          panelLabel="Visible columns"
          triggerVariant="ghost"
          triggerClassName="h-7 gap-1.5 px-2 text-[13px]"
          trigger={
            <>
              <Columns2 size={15} aria-hidden="true" />
              Columns
            </>
          }
        >
          {() =>
            all
              .filter((column) => defs[column]?.optional)
              .map((column) => (
                <Checkbox
                  key={column}
                  label={defs[column]?.label}
                  checked={shown.includes(column)}
                  onChange={() => toggleColumn(column)}
                  className="flex h-8 w-full cursor-pointer rounded-md px-2.5 text-[13px] hover:bg-[var(--surface-hover)]"
                />
              ))
          }
        </Dropdown>
        {query.data && (
          <span className="flex items-center gap-1">
            <span className="px-1.5 text-[var(--text)] tabular-nums">{pageRange(rows.length, investigation.pagesBefore)}</span>
            <IconButton label="Newer" title="Previous page" disabled={!investigation.canGoNewer} onClick={investigation.newer}>
              <ArrowLeft size={16} aria-hidden="true" />
            </IconButton>
            <IconButton
              label="Older"
              title="Next page"
              disabled={!query.data.next_cursor}
              onClick={() => query.data?.next_cursor && investigation.older(query.data.next_cursor)}
            >
              <ArrowRight size={16} aria-hidden="true" />
            </IconButton>
          </span>
        )}
      </div>

      <div className="flex min-h-[255px] flex-1 flex-col">
        <ReadState<unknown> query={query} loading={`Loading ${tab}…`}>
          {() =>
            rows.length === 0 ? (
              <EmptyState
                title={`No ${tab} in window`}
                description={`No ${tab} matched the active window and filters.`}
                className="flex-1"
              />
            ) : (
              <HoldRegion live={live.status} onHold={investigation.hold} className="max-h-none min-h-0 flex-1">
                {tab === 'traces' ? (
                  <ResultsTable
                    {...table}
                    label="Traces"
                    columns={TRACE_COLUMNS.filter((column) => shown.includes(column)).map((column) => TRACES[column])}
                    rows={traceRows}
                    rowProps={(trace) => ({ 'data-trace-id': trace.trace_id })}
                    failed={(trace) => trace.error_count > 0}
                    target={(trace) => traceTarget(base, trace.trace_id, undefined, origin)}
                  />
                ) : (
                  <ResultsTable
                    {...table}
                    label="Spans"
                    columns={SPAN_COLUMNS.filter((column) => shown.includes(column)).map((column) => SPANS[column])}
                    rows={spanRows}
                    rowProps={(span) => ({ 'data-span-key': `${span.trace_id}:${span.span_id}` })}
                    failed={isError}
                    target={(span) => traceTarget(base, span.trace_id, span.span_id, origin)}
                  />
                )}
              </HoldRegion>
            )
          }
        </ReadState>
      </div>
    </>
  );
}

/** Three measurements of the search over one time axis; dragging across any of them narrows the window. */
function Summary({
  timeZone,
  investigation: { view, brush },
  query,
}: PanelProps & { readonly query: PageRead<ObserveTracesSummaryResponse> }) {
  const frame: TrendFrame = {
    syncKey: 'observe-explorer',
    range: view,
    timeZone,
    onBrush: brush,
    height: 48,
    className: 'grid-cols-[150px_minmax(0,1fr)] max-[740px]:grid-cols-[104px_minmax(0,1fr)]',
    valueClassName: 'text-[19px] max-[740px]:text-[16px]',
  };
  return (
    <section
      aria-label="Summary"
      className="grid shrink-0 gap-3 border-b border-[var(--border)] px-5 py-[13px] max-[740px]:px-3"
    >
      <Trend
        frame={frame}
        query={query}
        label="Matching spans"
        title="Matching spans"
        value={(data) => fmtNumber(data.matching_spans)}
        colors={['var(--level-info)']}
        plot={({ buckets, interval_ms }) => ({
          intervalMs: interval_ms,
          mark: 'bar',
          series: [bucketSeries('spans', 'Matching spans', { kind: 'count' }, buckets, (bucket) => bucket.span_count)],
        })}
      />
      <Trend
        frame={frame}
        query={query}
        label="Span errors"
        title="Span errors"
        value={(data) => fmtNumber(data.error_spans)}
        failed={(data) => data.error_spans > 0}
        colors={['var(--failure)']}
        plot={({ buckets, interval_ms }) => ({
          intervalMs: interval_ms,
          mark: 'bar',
          series: [bucketSeries('errors', 'Span errors', { kind: 'count' }, buckets, (bucket) => bucket.error_count)],
        })}
      />
      <Trend
        frame={frame}
        query={query}
        label="Trace p95"
        title="Trace p95"
        value={(data) => (typeof data.p95_ms === 'number' ? fmtSpanTime(data.p95_ms) : '—')}
        colors={['var(--service-2)']}
        timeAxis
        plot={({ buckets, interval_ms }) => ({
          intervalMs: interval_ms,
          mark: 'line',
          series: [bucketSeries('p95', 'Trace p95', { kind: 'milliseconds' }, buckets, (bucket) => bucket.p95_ms)],
        })}
      />
    </section>
  );
}

function ResultsTable<TRow extends ObserveTraceRow | ObserveSpanRow>({
  label,
  columns,
  rows,
  rowProps,
  failed,
  target,
  colorOf,
  clock,
  investigation: { view, apply },
}: Pick<PanelProps, 'investigation'> &
  Pick<RowContext, 'colorOf' | 'clock'> & {
    readonly label: string;
    readonly columns: readonly Column<TRow>[];
    readonly rows: readonly TRow[];
    /** The row's identity, for tests and tools. */
    readonly rowProps: (row: TRow) => Readonly<Record<`data-${string}`, string>>;
    readonly failed: (row: TRow) => boolean;
    readonly target: (row: TRow) => Target;
  }) {
  const navigate = useNavigate();
  const sort = view.sort ?? 'start_time';
  const dir = view.dir ?? 'desc';
  const longest = Math.max(...rows.map((row) => row.duration_ms));
  const pad = 'px-2.5 whitespace-nowrap first:pl-5 last:pr-5 max-[1300px]:px-[7px] max-[740px]:first:pl-3';
  return (
    <table aria-label={label} className="w-full border-collapse text-left text-[13px] text-[var(--text)]">
      {/* A collapsed border scrolls away from a sticky heading; an inset shadow does not. */}
      <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
        <tr>
          {columns.map((column) => {
            const { sort: field } = column;
            const className = cn(pad, 'h-[33px] text-[12px] font-medium text-[var(--muted)]', column.end && 'text-right');
            return field ? (
              <SortHeader
                key={column.label}
                hint
                label={column.label}
                dir={field === sort ? dir : undefined}
                onSort={() => apply({ sort: field, dir: field === sort && dir === 'desc' ? 'asc' : 'desc' })}
                className={className}
              />
            ) : (
              <th key={column.label} scope="col" className={className}>
                {column.label}
              </th>
            );
          })}
        </tr>
      </TableHead>
      <tbody>
        {rows.map((row) => {
          const context: RowContext = { clock, colorOf, longest, target: target(row) };
          const identity = rowProps(row);
          return (
            <TableRow
              key={Object.values(identity)[0]}
              {...identity}
              failed={failed(row)}
              onClick={() => {
                // Selecting text to copy is not opening the row.
                if (!window.getSelection()?.toString()) void navigate(context.target);
              }}
              className="cursor-pointer border-[var(--border-soft)]"
            >
              {columns.map((column) => (
                <td key={column.label} className={cn(pad, 'h-9', column.end && 'text-right tabular-nums')}>
                  {column.cell(row, context)}
                </td>
              ))}
            </TableRow>
          );
        })}
      </tbody>
    </table>
  );
}
