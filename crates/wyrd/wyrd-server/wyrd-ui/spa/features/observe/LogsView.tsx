/**
 * Logs results: severity volume over the window, one page of records, and the
 * selected record docked beside or below them.
 *
 * The page's chrome (filters, range, Share) belongs to `ObservePage`. Selecting
 * a record is one read; wrapping, docking, column choices and inspector tabs
 * read nothing.
 */
import {
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import {
  AlignLeft,
  ArrowDown,
  ArrowLeft,
  ArrowLeftRight,
  ArrowRight,
  ArrowUp,
  ArrowUpRight,
  CircleDashed,
  CircleX,
  Columns2,
  Download,
  Info,
  PanelBottom,
  PanelRight,
  Terminal,
  TriangleAlert,
  Waypoints,
  X,
  type LucideIcon,
} from 'lucide-react';
import { TimelineChart } from '@spa/components/Charts';
import { HoldRegion, ReadState } from '@spa/components/FacetRail';
import { useDock, type Dock } from '@spa/components/dock';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import {
  Button,
  Checkbox,
  Dropdown,
  EmptyState,
  FOCUS,
  KeyValueList,
  TableHead,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  JsonValue,
  ObserveLogDetailRequest,
  ObserveLogRow,
  ObserveLogTimelineBucket,
} from '@spa/generated/contracts';
import { fmtNumber, fmtShortId } from '@spa/lib/format';
import { LOG_COLUMNS, observeFilters, type LogColumn } from '@spa/lib/investigation';
import { observeLogDetailQueryOptions, observeLogsTimelineQueryOptions } from '@spa/lib/queries';
import type { TimeZoneMode, UtcRange } from '@spa/lib/time';
import type { LogsPanelProps } from './ObservePage';

/* ── Severity ──────────────────────────────────────────────────────────── */

type Level = 'debug' | 'info' | 'warn' | 'error' | 'other';

interface LevelStyle {
  readonly label: string;
  readonly Icon: LucideIcon;
  readonly ink: string;
  /** Chart and legend color. */
  readonly color: string;
}

/** Severity groups in stacking order. */
const LEVELS: Readonly<Record<Level, LevelStyle>> = {
  debug: { label: 'Debug', Icon: Terminal, ink: 'text-[var(--muted)]', color: 'var(--muted)' },
  info: { label: 'Info', Icon: Info, ink: 'text-[var(--info-text)]', color: 'var(--level-info)' },
  warn: { label: 'Warn', Icon: TriangleAlert, ink: 'text-[var(--warn-text)]', color: 'var(--warn)' },
  error: { label: 'Error', Icon: CircleX, ink: 'text-[var(--danger-text)]', color: 'var(--failure)' },
  other: { label: 'Other', Icon: CircleDashed, ink: 'text-[var(--muted)]', color: 'var(--series-5)' },
};
const LEVEL_ORDER: readonly Level[] = ['debug', 'info', 'warn', 'error', 'other'];

const LEVEL_OF: Readonly<Record<string, Level | undefined>> = {
  TRACE: 'debug',
  DEBUG: 'debug',
  INFO: 'info',
  WARN: 'warn',
  WARNING: 'warn',
  ERROR: 'error',
  FATAL: 'error',
  CRITICAL: 'error',
};

function levelOf(severity: string | null | undefined): Level {
  return LEVEL_OF[severity?.toUpperCase() ?? ''] ?? 'other';
}

/** A recorded severity as its group's symbol and its own word, so FATAL and unfamiliar values keep their names. */
export function SeverityMark({ severity }: { readonly severity: string | null | undefined }) {
  const { Icon, ink } = LEVELS[levelOf(severity)];
  const text = severity || 'UNSET';
  return (
    <span title={text} className={cn('inline-flex max-w-full items-center gap-1.5 align-middle text-[13px] font-medium', ink)}>
      <Icon size={14} aria-hidden="true" className="shrink-0" />
      <span className="truncate">{text.charAt(0).toUpperCase() + text.slice(1).toLowerCase()}</span>
    </span>
  );
}

function levelCount(bucket: ObserveLogTimelineBucket, level: Level): number {
  return Object.entries(bucket.by_severity).reduce((sum, [text, count]) => (levelOf(text) === level ? sum + count : sum), 0);
}

/* ── Volume ────────────────────────────────────────────────────────────── */

const PLOT_HEIGHT = 77;

/** The window's log count and its severity stacked over time; dragging across it narrows the window. */
function Volume({ tenant, viewer, timeZone, investigation }: LogsPanelProps) {
  const { view, brush } = investigation;
  const query = useQuery(
    observeLogsTimelineQueryOptions(tenant, viewer, {
      from: view.from,
      to: view.to,
      filters: observeFilters(view, 'logs'),
    }),
  );
  const { data } = query;
  const levels = data
    ? LEVEL_ORDER.map((level) => {
        const counts = data.buckets.map((bucket) => levelCount(bucket, level));
        return { level, ...LEVELS[level], counts, total: counts.reduce((sum, count) => sum + count, 0) };
      }).filter(({ level, total }) => level !== 'other' || total > 0)
    : [];
  return (
    <section
      aria-label="Log volume"
      className="shrink-0 border-b border-[var(--border)] px-5 pt-3 pb-2 max-[740px]:px-3 max-[740px]:py-1.5"
    >
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
        <h1 className="m-0 text-[20px] font-bold tracking-[-0.035em] text-[var(--text)] max-[740px]:text-[17px]">
          {data ? `${fmtNumber(data.total)} ${data.total === 1 ? 'log' : 'logs'}` : 'Logs'}
        </h1>
        {investigation.canResetZoom && (
          <Button
            type="button"
            size="xs"
            variant="ghost"
            onClick={investigation.resetZoom}
            className="h-6 bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]"
          >
            <ArrowLeft size={13} aria-hidden="true" />
            Reset zoom
          </Button>
        )}
        <ul
          aria-label="Severity"
          className="m-0 ml-auto flex list-none flex-wrap items-center gap-x-[18px] gap-y-1 p-0 text-[12px] text-[var(--muted)] max-[740px]:gap-x-2"
        >
          {levels.map(({ level, label, color, total }) => (
            <li key={level} className="inline-flex items-center gap-1.5 whitespace-nowrap tabular-nums">
              <span aria-hidden="true" className="h-2 w-2 shrink-0 rounded-[2px]" style={{ backgroundColor: color }} />
              {label} {fmtNumber(total)}
            </li>
          ))}
        </ul>
      </div>
      <div className="mt-2 min-h-[93px]">
        <ReadState query={query} loading="Loading timeline…">
          {({ buckets, interval_ms }) => (
            <TimelineChart
              ariaLabel="Logs severity timeline"
              timeZone={timeZone}
              onBrush={brush}
              height={PLOT_HEIGHT}
              legend={false}
              colors={levels.map(({ color }) => color)}
              plot={{
                from: view.from,
                to: view.to,
                intervalMs: interval_ms,
                mark: 'bar',
                stacked: true,
                series: levels.map(({ level, label, counts }) => ({
                  id: level,
                  label,
                  quantity: { kind: 'count' },
                  points: buckets.map((bucket, index) => ({ at: bucket.bucket_start, value: counts[index] })),
                })),
              }}
            />
          )}
        </ReadState>
      </div>
    </section>
  );
}

/* ── Records ───────────────────────────────────────────────────────────── */

const PAGE_SIZE = 50;
const MIN_WIDTH = 80;
const MAX_WIDTH = 480;

interface Column {
  readonly label: string;
  /** Starting width in pixels; the message takes what the others leave. */
  readonly width?: number;
  readonly resizable?: true;
  /** Offered in the Columns menu. */
  readonly optional?: true;
  /** Width on a phone. Time and Service fold into the message there instead. */
  readonly narrow?: string;
}

const COLUMNS: Readonly<Record<LogColumn, Column>> = {
  time: { label: 'Time', width: 144, resizable: true },
  severity: { label: 'Level', width: 94, resizable: true, optional: true, narrow: 'max-[740px]:w-[85px] max-[740px]:pl-3' },
  service: { label: 'Service', width: 146, resizable: true, optional: true },
  body: { label: 'Message' },
  trace: { label: 'Trace', width: 66, optional: true, narrow: 'max-[740px]:w-[46px]' },
};
/** Room for "Dec 17, 14:59:46.557", when the window spans more than a day. */
const DATED_TIME_WIDTH = 204;

function logCell(log: ObserveLogRow, column: LogColumn): string {
  switch (column) {
    case 'time':
      return log.timestamp;
    case 'severity':
      return log.severity_text ?? '';
    case 'service':
      return log.service_name ?? '';
    case 'body':
      return log.body ?? '';
    case 'trace':
      return log.trace_id ?? '';
  }
}

function downloadCsv(columns: readonly LogColumn[], rows: readonly ObserveLogRow[]) {
  const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
  const lines = [columns, ...rows.map((log) => columns.map((column) => logCell(log, column)))].map((row) =>
    row.map(quote).join(','),
  );
  const url = URL.createObjectURL(new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' }));
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = 'logs.csv';
  anchor.click();
  URL.revokeObjectURL(url);
}

const CLOCK = {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  fractionalSecondDigits: 3,
  hourCycle: 'h23',
} as const;

/** Whether row times need a date: the window touches more than one day in the viewer's zone. */
function spansDays(range: UtcRange, timeZone: TimeZoneMode): boolean {
  const day = new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeZone: timeZone === 'utc' ? 'UTC' : undefined });
  return day.format(new Date(range.from)) !== day.format(new Date(range.to));
}

/** One record's instant in full → "17 Dec 2026 · 14:59:46.328 UTC". */
function fullTime(iso: string, timeZone: TimeZoneMode): string {
  const zone = timeZone === 'utc' ? 'UTC' : undefined;
  const at = new Date(iso);
  const day = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', year: 'numeric', timeZone: zone });
  const clock = new Intl.DateTimeFormat('en-US', { ...CLOCK, timeZone: zone });
  return `${day.format(at)} · ${clock.format(at)} ${timeZone === 'utc' ? 'UTC' : 'Local'}`;
}

/** Where the page sits in the results → "51–100"; a page linked partway through has no known position. */
function pageRange(shown: number, pagesBefore: number | undefined): string {
  if (shown === 0) return '0';
  if (pagesBefore === undefined) return `${shown} rows`;
  const before = pagesBefore * PAGE_SIZE;
  return `${fmtNumber(before + 1)}–${fmtNumber(before + shown)}`;
}

function traceTarget(base: string, traceId: string, spanId: string | null | undefined) {
  return {
    to: `${base}/observe/traces/${encodeURIComponent(traceId)}` as never,
    search: (spanId ? { span: spanId } : {}) as never,
  };
}

export function LogsView(props: LogsPanelProps) {
  const { tenant, viewer, base, timeZone, investigation, query } = props;
  const { view, live, apply, show } = investigation;
  const [dock, flipDock] = useDock();
  /** Percent of the work area each dock side takes. */
  const [shares, setShares] = useState<Readonly<Record<Dock, number>>>({ right: 36, bottom: 48 });
  const work = useRef<HTMLDivElement>(null);

  const columns = view.cols ?? LOG_COLUMNS;
  const wrap = view.wrap === 1;
  const dir = view.dir ?? 'desc';
  const page = query.data;
  const rows = live.status === 'held' ? live.rows : (page?.items ?? []);
  const { log } = view;
  const open = log !== undefined;

  /** The record's row takes focus back when the reader closed it from the keyboard. */
  function close(byKeyboard: boolean) {
    if (byKeyboard) work.current?.querySelector<HTMLElement>('tr[aria-selected="true"]')?.focus({ preventScroll: true });
    show({ log: undefined });
  }

  // Escape closes the record from the results, or from the page when nothing holds focus; menus and editors keep their own.
  const closeRef = useRef(close);
  closeRef.current = close;
  useEffect(() => {
    if (!open) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      if (event.target === document.body || work.current?.contains(event.target as Node)) closeRef.current(true);
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [open]);

  // Docking below shortens the list; keep the selected row in it. A row already in view does not move.
  const selectedId = log?.row_id;
  const loaded = page !== undefined;
  useEffect(() => {
    if (selectedId) work.current?.querySelector('tr[aria-selected="true"]')?.scrollIntoView({ block: 'nearest' });
  }, [selectedId, dock, loaded]);

  function resize(share: number) {
    setShares((now) => ({ ...now, [dock]: Math.max(28, Math.min(68, share)) }));
  }

  function resizeByPointer(event: ReactPointerEvent) {
    const box = work.current?.getBoundingClientRect();
    if (!box || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
    resize(
      100 *
        (dock === 'right' ? (box.right - event.clientX) / box.width : (box.bottom - event.clientY) / box.height),
    );
  }

  function resizeByKey(event: ReactKeyboardEvent) {
    const step = { ArrowLeft: 3, ArrowUp: 3, ArrowRight: -3, ArrowDown: -3 }[event.key];
    if (step === undefined) return;
    event.preventDefault();
    resize(shares[dock] + step);
  }

  function toggleColumn(column: LogColumn) {
    const next = LOG_COLUMNS.filter((each) => (each === column ? !columns.includes(each) : columns.includes(each)));
    show({ cols: next.length === LOG_COLUMNS.length ? undefined : next });
  }

  return (
    <>
      <Volume {...props} />

      {/* Raised so the Columns menu opens over the sticky heading. */}
      <div className="relative z-[5] flex min-h-[46px] shrink-0 flex-wrap items-center justify-end gap-x-2 gap-y-1 border-b border-[var(--border)] px-5 py-1.5 max-[740px]:gap-x-1 max-[740px]:px-3">
        <h2 className="m-0 mr-auto text-[14px] font-semibold text-[var(--text)] max-[740px]:sr-only">Records</h2>
        <Button
          type="button"
          size="xs"
          variant="ghost"
          aria-pressed={wrap}
          onClick={() => show({ wrap: wrap ? undefined : 1 })}
          className={cn(wrap && 'bg-[var(--declare-soft)] text-[var(--declare)]')}
        >
          <AlignLeft size={15} aria-hidden="true" />
          Wrap
        </Button>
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
          {() => (
            <>
              {LOG_COLUMNS.filter((column) => COLUMNS[column].optional).map((column) => (
                <Checkbox
                  key={column}
                  label={COLUMNS[column].label}
                  checked={columns.includes(column)}
                  onChange={() => toggleColumn(column)}
                  className="flex h-8 w-full cursor-pointer rounded-md px-2.5 text-[13px] hover:bg-[var(--surface-hover)]"
                />
              ))}
              <div className="mt-1 border-t border-[var(--border)] pt-1">
                <Button
                  type="button"
                  variant="ghost"
                  onClick={() => show({ cols: [...columns].reverse() })}
                  className="w-full justify-start px-2.5 text-[13px]"
                >
                  <ArrowLeftRight size={14} aria-hidden="true" />
                  Flip columns
                </Button>
              </div>
            </>
          )}
        </Dropdown>
        <IconButton label="Download CSV" onClick={() => downloadCsv(columns, rows)}>
          <Download size={15} aria-hidden="true" />
        </IconButton>
        {page && (
          <>
            <span className="px-1.5 text-[13px] text-[var(--text)] tabular-nums">
              {pageRange(rows.length, investigation.pagesBefore)}
            </span>
            <IconButton label="Newer" title="Previous page" disabled={!investigation.canGoNewer} onClick={investigation.newer}>
              <ArrowLeft size={16} aria-hidden="true" />
            </IconButton>
            <IconButton
              label="Older"
              title="Next page"
              disabled={!page.next_cursor}
              onClick={() => page.next_cursor && investigation.older(page.next_cursor)}
            >
              <ArrowRight size={16} aria-hidden="true" />
            </IconButton>
          </>
        )}
      </div>

      <div
        ref={work}
        className={cn(
          'flex min-h-[420px] flex-1 max-[900px]:flex-col',
          dock === 'bottom' && 'flex-col',
          open && 'max-[900px]:flex-none',
        )}
      >
        <div className={cn('flex min-h-0 min-w-0 flex-1 flex-col', open && 'max-[900px]:h-[240px] max-[900px]:flex-none')}>
          <ReadState query={query} loading="Loading logs…">
            {() =>
              rows.length === 0 ? (
                <EmptyState
                  title="No logs in window"
                  description="No logs matched the active window and filters."
                  className="flex-1"
                />
              ) : (
                <HoldRegion live={live.status} onHold={investigation.hold} className="max-h-none min-h-0 flex-1">
                  <LogsTable
                    base={base}
                    rows={rows}
                    columns={columns}
                    wrap={wrap}
                    dir={dir}
                    range={view}
                    timeZone={timeZone}
                    selectedId={selectedId}
                    onSort={() => apply({ dir: dir === 'desc' ? 'asc' : 'desc' })}
                    onToggle={(row) =>
                      show({ log: row.row_id === selectedId ? undefined : { row_id: row.row_id, timestamp: row.timestamp } })
                    }
                  />
                </HoldRegion>
              )
            }
          </ReadState>
        </div>

        {log && (
          <>
            <div
              role="separator"
              tabIndex={0}
              aria-label="Resize log record"
              aria-orientation={dock === 'right' ? 'vertical' : 'horizontal'}
              aria-valuemin={28}
              aria-valuemax={68}
              aria-valuenow={Math.round(shares[dock])}
              onPointerDown={(event) => event.currentTarget.setPointerCapture(event.pointerId)}
              onPointerMove={resizeByPointer}
              onKeyDown={resizeByKey}
              className={cn(
                'relative z-[2] shrink-0 touch-none bg-[var(--border)] select-none after:absolute hover:bg-[var(--declare)] focus-visible:bg-[var(--declare)] focus-visible:outline-none max-[900px]:hidden',
                dock === 'right'
                  ? 'w-px cursor-col-resize after:-inset-x-1 after:inset-y-0'
                  : 'h-px cursor-row-resize after:inset-x-0 after:-inset-y-1',
              )}
            />
            <LogInspector
              tenant={tenant}
              viewer={viewer}
              base={base}
              timeZone={timeZone}
              log={log}
              listed={rows.find((row) => row.row_id === log.row_id)}
              dock={dock}
              share={shares[dock]}
              onFlipDock={flipDock}
              onClose={close}
            />
          </>
        )}
      </div>
    </>
  );
}

function IconButton({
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

/** One page of records under a sticky heading. Resized widths stay with this table and are never shared. */
function LogsTable({
  base,
  rows,
  columns,
  wrap,
  dir,
  range,
  timeZone,
  selectedId,
  onSort,
  onToggle,
}: {
  readonly base: string;
  readonly rows: readonly ObserveLogRow[];
  readonly columns: readonly LogColumn[];
  readonly wrap: boolean;
  readonly dir: 'asc' | 'desc';
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
  readonly selectedId: string | undefined;
  readonly onSort: () => void;
  readonly onToggle: (row: ObserveLogRow) => void;
}) {
  const [widths, setWidths] = useState<Partial<Record<LogColumn, number>>>({});
  const dated = spansDays(range, timeZone);
  const clock = new Intl.DateTimeFormat('en-US', {
    ...CLOCK,
    ...(dated && { month: 'short', day: 'numeric' }),
    timeZone: timeZone === 'utc' ? 'UTC' : undefined,
  });
  const widthOf = (column: LogColumn) =>
    widths[column] ?? (column === 'time' && dated ? DATED_TIME_WIDTH : COLUMNS[column].width);
  const resize = (column: LogColumn, by: number) =>
    setWidths((now) => ({
      ...now,
      [column]: Math.max(MIN_WIDTH, Math.min(MAX_WIDTH, (now[column] ?? widthOf(column) ?? MIN_WIDTH) + by)),
    }));
  const Arrow = dir === 'desc' ? ArrowDown : ArrowUp;
  // On a phone the message carries the time and Service, unless the link hides the message.
  const folds = columns.includes('body');
  const narrow = (column: LogColumn) =>
    folds && (column === 'time' || column === 'service') ? 'max-[740px]:hidden' : COLUMNS[column].narrow;
  const pad = (index: number) => cn('px-3 max-[740px]:px-1.5', index === 0 && 'pl-5');

  function cell(log: ObserveLogRow, column: LogColumn, index: number) {
    const at = clock.format(new Date(log.timestamp));
    const className = cn(
      'h-9 text-[14px] text-[var(--text)]',
      pad(index),
      narrow(column),
      wrap ? 'py-[7px] align-top [overflow-wrap:anywhere]' : 'truncate py-0',
    );
    switch (column) {
      case 'time':
        return (
          <td
            key={column}
            title={log.timestamp}
            className={cn(className, 'font-mono text-[13px] tracking-[-0.03em] whitespace-nowrap text-[var(--muted)] tabular-nums')}
          >
            {at}
          </td>
        );
      case 'severity':
        return (
          <td key={column} className={className}>
            <SeverityMark severity={log.severity_text} />
          </td>
        );
      case 'service':
        return (
          <td key={column} title={log.service_name ?? undefined} className={className}>
            {log.service_name ?? '—'}
          </td>
        );
      case 'body':
        return (
          <td
            key={column}
            title={wrap ? undefined : (log.body ?? undefined)}
            className={cn(className, 'max-[740px]:py-1 max-[740px]:text-[13px]', wrap && 'whitespace-pre-wrap')}
          >
            <small className="hidden truncate text-[11px] text-[var(--muted)] max-[740px]:block">
              {at}
              <span className="ml-2.5">{log.service_name ?? '—'}</span>
            </small>
            {log.body || '—'}
          </td>
        );
      case 'trace':
        return (
          <td key={column} className={cn(className, 'px-0 text-center max-[740px]:px-0')}>
            {log.trace_id && (
              <Link
                {...traceTarget(base, log.trace_id, log.span_id)}
                onClick={(event) => event.stopPropagation()}
                aria-label={`Open trace ${fmtShortId(log.trace_id)}`}
                title={log.span_id ? 'Open linked span' : 'Open trace'}
                className={cn(
                  'inline-flex h-7 w-7 items-center justify-center rounded-md align-middle text-[var(--declare)] hover:bg-[var(--surface-hover)]',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                <Waypoints size={15} aria-hidden="true" />
              </Link>
            )}
          </td>
        );
    }
  }

  return (
    <table
      aria-label="Log records"
      className="w-full min-w-[600px] table-fixed border-collapse text-left max-[740px]:min-w-0"
    >
      <colgroup>
        {columns.map((column) => {
          const width = widthOf(column);
          return (
            <col
              key={column}
              style={width === undefined ? undefined : ({ '--column': `${width}px` } as CSSProperties)}
              className={cn(width !== undefined && 'w-[var(--column)]', narrow(column))}
            />
          );
        })}
      </colgroup>
      {/* A collapsed border scrolls away from a sticky heading; an inset shadow does not. */}
      <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
        <tr>
          {columns.map((column, index) => {
            const { label, resizable } = COLUMNS[column];
            return (
              <th
                key={column}
                scope="col"
                aria-sort={column === 'time' ? (dir === 'desc' ? 'descending' : 'ascending') : undefined}
                className={cn(
                  'relative h-[34px] text-[13px] font-medium whitespace-nowrap text-[var(--muted)]',
                  pad(index),
                  narrow(column),
                  column === 'trace' && 'px-0 text-center max-[740px]:px-0',
                )}
              >
                {column === 'time' ? (
                  <button
                    type="button"
                    title={dir === 'desc' ? 'Newest first' : 'Oldest first'}
                    onClick={onSort}
                    className={cn(
                      'inline-flex h-[26px] cursor-pointer items-center gap-1.5 rounded-sm border-0 bg-transparent p-0 font-semibold text-[var(--declare)]',
                      FOCUS,
                    )}
                  >
                    {label}
                    <Arrow size={14} aria-hidden="true" />
                  </button>
                ) : (
                  label
                )}
                {resizable && (
                  <span
                    role="separator"
                    tabIndex={0}
                    aria-orientation="vertical"
                    aria-label={`Resize ${label}`}
                    aria-valuemin={MIN_WIDTH}
                    aria-valuemax={MAX_WIDTH}
                    aria-valuenow={widthOf(column)}
                    onPointerDown={(event) => event.currentTarget.setPointerCapture(event.pointerId)}
                    onPointerMove={(event) => {
                      if (event.currentTarget.hasPointerCapture(event.pointerId)) resize(column, event.movementX);
                    }}
                    onKeyDown={(event) => {
                      if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
                      event.preventDefault();
                      resize(column, event.key === 'ArrowRight' ? 20 : -20);
                    }}
                    className={cn(
                      'group absolute inset-y-0 right-0 flex w-2 cursor-col-resize touch-none justify-end py-[9px] select-none max-[740px]:hidden',
                      FOCUS,
                      'focus-visible:-outline-offset-2',
                    )}
                  >
                    <span className="border-r border-transparent group-hover:border-[var(--declare)]" />
                  </span>
                )}
              </th>
            );
          })}
        </tr>
      </TableHead>
      <tbody>
        {rows.map((log) => {
          const failed = levelOf(log.severity_text) === 'error';
          const selected = log.row_id === selectedId;
          return (
            <TableRow
              key={log.row_id}
              data-log-id={`${log.time_unix_nano}:${log.row_id}`}
              tabIndex={0}
              failed={failed}
              selected={selected}
              onClick={() => {
                // Selecting text to copy is not opening the row.
                if (!window.getSelection()?.toString()) onToggle(log);
              }}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && event.target === event.currentTarget) onToggle(log);
              }}
              className={cn(
                'cursor-pointer scroll-mt-[34px] border-[var(--border-soft)]',
                selected && 'bg-[var(--declare-soft)] hover:bg-[var(--declare-soft)]',
                // An error keeps its red bar while selected; the fill already says which row is open.
                selected && !failed && '[&>:first-child]:shadow-[inset_3px_0_0_var(--declare)]',
                FOCUS,
                'focus-visible:-outline-offset-2',
              )}
            >
              {columns.map((column, index) => cell(log, column, index))}
            </TableRow>
          );
        })}
      </tbody>
    </table>
  );
}

/* ── Inspector ─────────────────────────────────────────────────────────── */

type InspectorTab = 'attributes' | 'resource' | 'raw';

const INSPECTOR_TABS: readonly { readonly id: InspectorTab; readonly label: string }[] = [
  { id: 'attributes', label: 'Attributes' },
  { id: 'resource', label: 'Resource' },
  { id: 'raw', label: 'Raw' },
];

/** The selected record. What the list already knows shows at once; attributes arrive with the record's own read. */
function LogInspector({
  tenant,
  viewer,
  base,
  timeZone,
  log,
  listed,
  dock,
  share,
  onFlipDock,
  onClose,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly log: ObserveLogDetailRequest;
  /** The record's row on the current page; a linked record may be on another. */
  readonly listed: ObserveLogRow | undefined;
  readonly dock: Dock;
  readonly share: number;
  readonly onFlipDock: () => void;
  readonly onClose: (byKeyboard: boolean) => void;
}) {
  const [tab, setTab] = useState<InspectorTab>('attributes');
  const query = useQuery(observeLogDetailQueryOptions(tenant, viewer, log));
  const row = query.data?.row ?? listed;
  const below = dock === 'bottom';
  const DockIcon = below ? PanelRight : PanelBottom;
  /** Raw already spells out the trace and span, and its JSON needs the full width. */
  const linked = tab !== 'raw' && row?.trace_id ? { traceId: row.trace_id, spanId: row.span_id } : undefined;

  return (
    <aside
      aria-label="Log record"
      style={{ '--dock': `${share}%` } as CSSProperties}
      className={cn(
        'min-w-0 shrink-0 grow-0 basis-[var(--dock)] overflow-x-hidden overflow-y-auto bg-[var(--bg)] max-[900px]:basis-auto max-[900px]:border-t max-[900px]:border-[var(--border)]',
        below
          ? 'min-h-[200px] min-[900px]:grid min-[900px]:grid-cols-[310px_minmax(0,1fr)] min-[900px]:content-start'
          : 'min-[900px]:min-w-[330px]',
      )}
    >
      <div className="min-w-0 px-5 pt-2.5 pb-2 max-[900px]:pt-1.5">
        <div className="flex min-h-8 items-center gap-3">
          {row && <SeverityMark severity={row.severity_text} />}
          <b className="min-w-0 flex-1 truncate text-[14px] font-semibold text-[var(--text)]">
            {row ? (row.service_name ?? '—') : 'Log record'}
          </b>
          <IconButton label={below ? 'Dock right' : 'Dock below'} onClick={onFlipDock}>
            <DockIcon size={16} aria-hidden="true" />
          </IconButton>
          <IconButton label="Close record" onClick={(event) => onClose(event.detail === 0)}>
            <X size={16} aria-hidden="true" />
          </IconButton>
        </div>
        {row && (
          <p className="m-0 mt-1 font-mono text-[14px] leading-[1.45] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]">
            {row.body || '—'}
          </p>
        )}
        <time dateTime={log.timestamp} title={log.timestamp} className="mt-1.5 block text-[12px] text-[var(--muted)]">
          {fullTime(log.timestamp, timeZone)}
        </time>
      </div>

      <div className="min-w-0">
        <Tabs
          aria-label="Log record fields"
          value={tab}
          onChange={setTab}
          tabs={INSPECTOR_TABS}
          className="gap-[18px] px-5 [&>button]:text-[13px]"
        />
        <div className={cn('grid gap-4 px-5 py-4', below && linked && 'min-[1100px]:grid-cols-[minmax(0,1fr)_240px] min-[1100px]:gap-[30px]')}>
          <div className="min-w-0">
            <ReadState query={query} loading="Loading full record…">
              {(record) =>
                tab === 'raw' ? (
                  <CodeBlock code={JSON.stringify(record, null, 2)} language="json" copyable />
                ) : (
                  <Fields
                    value={tab === 'attributes' ? record.attributes : record.resource_attributes}
                    empty={tab === 'attributes' ? 'No attributes recorded.' : 'No resource attributes recorded.'}
                  />
                )
              }
            </ReadState>
          </div>
          {linked && (
            <section
              aria-label="Trace context"
              className={cn('min-w-0 border-t border-[var(--border)] pt-3.5', below && 'min-[1100px]:border-t-0 min-[1100px]:pt-0')}
            >
              <h3 className="m-0 mb-2 text-[13px] font-semibold text-[var(--text)]">Trace context</h3>
              <Link
                {...traceTarget(base, linked.traceId, linked.spanId)}
                className={cn(
                  'flex items-center gap-1.5 rounded-sm text-[13px] font-medium text-[var(--declare)] no-underline hover:underline',
                  FOCUS,
                )}
              >
                <Waypoints size={15} aria-hidden="true" />
                Open trace
                <ArrowUpRight size={15} aria-hidden="true" className="ml-auto" />
              </Link>
              <p className="m-0 mt-2 flex flex-wrap gap-x-3 gap-y-1 text-[12px] text-[var(--muted)]">
                <span>
                  Trace{' '}
                  <code title={linked.traceId} className="ml-1 font-mono text-[11px]">
                    {fmtShortId(linked.traceId)}
                  </code>
                </span>
                {linked.spanId && (
                  <span>
                    Span{' '}
                    <code title={linked.spanId} className="ml-1 font-mono text-[11px]">
                      {linked.spanId}
                    </code>
                  </span>
                )}
              </p>
            </section>
          )}
        </div>
      </div>
    </aside>
  );
}

/** A JSON object as one row per key; any other shape is shown as recorded. */
function Fields({ value, empty }: { readonly value: JsonValue | undefined; readonly empty: string }) {
  if (value === undefined || value === null) return <p className="m-0 text-[13px] text-[var(--muted)]">{empty}</p>;
  if (typeof value !== 'object' || Array.isArray(value)) {
    return <CodeBlock code={JSON.stringify(value, null, 2)} language="json" copyable />;
  }
  const entries = Object.entries(value);
  if (entries.length === 0) return <p className="m-0 text-[13px] text-[var(--muted)]">{empty}</p>;
  return (
    <KeyValueList
      items={entries.map(([key, field]) => ({
        label: <span className="[overflow-wrap:anywhere]">{key}</span>,
        value: typeof field === 'string' ? field || '""' : JSON.stringify(field),
      }))}
      className="gap-y-[9px] font-mono text-[12px] leading-[1.5] [&>div]:grid-cols-[minmax(96px,42%)_minmax(0,1fr)]"
    />
  );
}
