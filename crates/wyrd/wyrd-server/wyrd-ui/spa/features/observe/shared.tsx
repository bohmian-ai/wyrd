/** The rows, trends and small controls the Observe views draw alike. */
import type { ReactNode } from 'react';
import type { UseQueryResult } from '@tanstack/react-query';
import { ArrowDown, ArrowLeft, ArrowUp, ChevronsUpDown } from 'lucide-react';
import { TimelineChart, type PlotSeries, type Quantity, type TimePlot } from '@spa/components/Charts';
import { ReadState } from '@spa/components/FacetRail';
import { Button, FOCUS, cn } from '@spa/components/ui/core';
import type { TraceOriginState } from '@spa/generated/contracts';
import { fmtNumber } from '@spa/lib/format';
import type { TimeZoneMode, UtcRange } from '@spa/lib/time';

export type PageRead<T> = Pick<UseQueryResult<T, Error>, 'data' | 'error' | 'isFetching' | 'refetch'>;

/* ── Navigation and paging ─────────────────────────────────────────────── */

/** Where a trace opens, on one span when it is known, carrying the search to come back to. */
export function traceTarget(base: string, traceId: string, spanId?: string | null, origin?: TraceOriginState) {
  return {
    to: `${base}/observe/traces/${encodeURIComponent(traceId)}` as never,
    search: { ...(spanId && { span: spanId }), ...(origin && { origin }) } as never,
  };
}

const PAGE_SIZE = 50;

/** Where the page sits in the results → "51–100"; a page linked partway through has no known position. */
export function pageRange(shown: number, pagesBefore: number | undefined): string {
  if (shown === 0) return '0';
  if (pagesBefore === undefined) return `${shown} rows`;
  const before = pagesBefore * PAGE_SIZE;
  return `${fmtNumber(before + 1)}–${fmtNumber(before + shown)}`;
}

export function IconButton({
  label,
  title = label,
  disabled,
  onClick,
  children,
}: {
  readonly label: string;
  readonly title?: string;
  readonly disabled?: boolean;
  readonly onClick: (event: { readonly detail: number }) => void;
  readonly children: ReactNode;
}) {
  return (
    <Button
      type="button"
      size="xs"
      variant="ghost"
      aria-label={label}
      title={title}
      disabled={disabled}
      onClick={onClick}
      className="w-7 shrink-0 px-0"
    >
      {children}
    </Button>
  );
}

/** Undoes the last brushed range; absent until there is one. */
export function ResetZoom({
  investigation: { canResetZoom, resetZoom },
}: {
  readonly investigation: { readonly canResetZoom: boolean; readonly resetZoom: () => void };
}) {
  if (!canResetZoom) return null;
  return (
    <Button
      type="button"
      size="xs"
      variant="ghost"
      onClick={resetZoom}
      className="h-6 bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]"
    >
      <ArrowLeft size={13} aria-hidden="true" />
      Reset zoom
    </Button>
  );
}

/* ── Rows ──────────────────────────────────────────────────────────────── */

/** Whether row times need a date: the window touches more than one day in the viewer's zone. */
export function spansDays(range: UtcRange, timeZone: TimeZoneMode): boolean {
  const day = new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeZone: timeZone === 'utc' ? 'UTC' : undefined });
  return day.format(new Date(range.from)) !== day.format(new Date(range.to));
}

/** Row times to the second → "14:59:53", or "Dec 17, 14:59:53" when the window spans days. */
export function rowClock(range: UtcRange, timeZone: TimeZoneMode): Intl.DateTimeFormat {
  return new Intl.DateTimeFormat('en-US', {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23',
    ...(spansDays(range, timeZone) && { month: 'short', day: 'numeric' }),
    timeZone: timeZone === 'utc' ? 'UTC' : undefined,
  });
}

/** A column heading that sorts. `dir` is set only on the column in effect; `hint` marks the others as sortable. */
export function SortHeader({
  label,
  dir,
  hint = false,
  onSort,
  className,
}: {
  readonly label: string;
  readonly dir: 'asc' | 'desc' | undefined;
  readonly hint?: boolean;
  readonly onSort: () => void;
  readonly className?: string;
}) {
  const Icon = dir === 'desc' ? ArrowDown : dir === 'asc' ? ArrowUp : hint ? ChevronsUpDown : undefined;
  return (
    <th scope="col" aria-sort={dir && (dir === 'desc' ? 'descending' : 'ascending')} className={className}>
      <button
        type="button"
        onClick={onSort}
        className={cn(
          'inline-flex h-[26px] cursor-pointer items-center gap-1.5 rounded-sm border-0 bg-transparent p-0 text-[12px] font-medium text-[var(--muted)] hover:text-[var(--declare)]',
          dir && 'font-semibold text-[var(--declare)]',
          FOCUS,
        )}
      >
        {label}
        {Icon && <Icon size={13} aria-hidden="true" />}
      </button>
    </th>
  );
}

/** How a row's number compares with the largest listed; the number itself is written beside it. */
export function Meter({ share, color, className }: { readonly share: number; readonly color: string; readonly className?: string }) {
  return (
    <span aria-hidden="true" className={cn('block h-[5px] shrink-0 rounded-[3px] bg-[var(--surface-2)]', className)}>
      {share > 0 && (
        <span
          className="block h-full min-w-[2px] rounded-[3px]"
          style={{ width: `${Math.min(1, share) * 100}%`, backgroundColor: color }}
        />
      )}
    </span>
  );
}

/* ── Trends ────────────────────────────────────────────────────────────── */

const INTERVALS = [
  [86_400_000, ' d'],
  [3_600_000, ' h'],
  [60_000, ' min'],
  [1_000, 's'],
] as const;

/** A bucket width in its largest whole unit → "30s" / "5 min" / "1 h". */
export function fmtInterval(ms: number): string {
  const [size, unit] = INTERVALS.find(([each]) => ms >= each && ms % each === 0) ?? [1, ' ms'];
  return `${fmtNumber(ms / size)}${unit}`;
}

/** One measurement of every bucket; a bucket without one is a gap. */
export function bucketSeries<T extends { readonly bucket_start: string }>(
  id: string,
  label: string,
  quantity: Quantity,
  buckets: readonly T[],
  value: (bucket: T) => number | null | undefined,
): PlotSeries {
  return { id, label, quantity, points: buckets.map((bucket) => ({ at: bucket.bucket_start, value: value(bucket) ?? null })) };
}

/** What the aligned trends of one page have in common. */
export interface TrendFrame {
  readonly syncKey: string;
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
  readonly onBrush: (from: string, to: string) => void;
  readonly height: number;
  /** Column widths of the label and its chart. */
  readonly className: string;
  readonly valueClassName: string;
}

/** One measurement named beside its chart. Only the lowest trend of a page labels the time axis. */
export function Trend<T>({
  frame,
  query,
  label,
  title,
  value,
  failed,
  note,
  colors,
  timeAxis = false,
  plot,
}: {
  readonly frame: TrendFrame;
  readonly query: PageRead<T>;
  readonly label: string;
  /** The chart's accessible name. */
  readonly title: string;
  readonly value: (data: T) => ReactNode;
  /** Whether the value reads as failure. */
  readonly failed?: (data: T) => boolean;
  readonly note?: ReactNode;
  readonly colors: readonly string[];
  readonly timeAxis?: boolean;
  readonly plot: (data: T) => Pick<TimePlot, 'intervalMs' | 'mark' | 'series'>;
}) {
  const { data } = query;
  const { range, height } = frame;
  return (
    <div className={cn('grid items-center', frame.className)}>
      <div className="grid min-w-0 content-start gap-px self-start leading-[1.3]">
        <span className="text-[13px] font-medium text-[var(--muted)] max-[740px]:text-[11px]">{label}</span>
        <strong
          className={cn(
            'font-bold tracking-[-0.04em] whitespace-nowrap text-[var(--text)] tabular-nums',
            frame.valueClassName,
            data !== undefined && failed?.(data) && 'text-[var(--danger-text)]',
          )}
        >
          {data === undefined ? '—' : value(data)}
        </strong>
        {note}
      </div>
      <div className="min-w-0" style={{ minHeight: height }}>
        <ReadState query={query} loading="Loading…">
          {(loaded) => (
            <TimelineChart
              ariaLabel={title}
              syncKey={frame.syncKey}
              timeZone={frame.timeZone}
              onBrush={frame.onBrush}
              height={height}
              colors={colors}
              timeAxis={timeAxis}
              legend={false}
              plot={{ from: range.from, to: range.to, ...plot(loaded) }}
            />
          )}
        </ReadState>
      </div>
    </div>
  );
}
