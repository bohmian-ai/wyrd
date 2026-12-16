import { Fragment, useState, useMemo } from 'react';
import { createPortal } from 'react-dom';
import { Link } from 'react-router';
import {
  EXECUTION_MARKS,
  EXECUTION_VERDICTS,
  STATUS_NAMES,
  cellText,
  columnLabel,
  isInstant,
  listSort,
  rowsCsv,
  shortId,
  shownColumns,
  signalColumns,
  sortColumns,
  type ListSort,
  type PullRequestRef,
  type QueryParam,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { fmtCount, fmtDuration } from 'wyrd-ai-ui/format';
import { columnIndex, numeric } from 'wyrd-ai-ui/plot';
import { cn } from './ui/primitives';
import type { useLiveHold } from '~/lib/board';

/** A span's recorded status as a glyph and its word, never a boxed badge or colour alone. */
export function SpanStatus({ code }: { code: number }) {
  const name = STATUS_NAMES[code] ?? String(code);
  if (code === 1)
    return (
      <span className="inline-flex items-center gap-1.5 whitespace-nowrap text-[var(--text)]">
        <span aria-hidden="true" className="text-[var(--ok-text)]">✓</span>
        {name}
      </span>
    );
  if (code === 2)
    return (
      <span className="inline-flex items-center gap-1.5 whitespace-nowrap font-medium text-[var(--danger-text)]">
        <span aria-hidden="true">✕</span>
        {name}
      </span>
    );
  return (
    <span className="inline-flex items-center gap-1.5 whitespace-nowrap text-[var(--muted)]">
      <span aria-hidden="true">○</span>
      {name}
    </span>
  );
}

/** The rows a list read actually returned, zero for an empty read; undefined while it loads or when it was refused. Never a total or an estimate. */
export function loadedRows(list: RecordTableProps | undefined): number | undefined {
  if (list?.result.state === 'populated') return list.result.data.rows.rows.length;
  return list?.result.state === 'empty' ? 0 : undefined;
}

/** A Live list's hold: its state, its Resume and the handlers of the region it watches. */
export type ListHold = Pick<ReturnType<typeof useLiveHold>, 'holding' | 'fresh' | 'resume' | 'region'>;

/** While Live holds a list: what arrived meanwhile, and Resume, which shows the latest rows. */
export function HoldNotice({ hold, noun }: { hold: ListHold; noun: string }) {
  if (!hold.holding) return null;
  return (
    <button
      type="button"
      onClick={hold.resume}
      className="flex w-full items-center gap-2 border-0 border-b border-[var(--border)] bg-[var(--declare-soft)] px-3.5 py-1.5 text-left text-[12px] text-[var(--declare)] cursor-pointer"
    >
      Live paused · {hold.fresh > 0 ? `↑ ${fmtCount(hold.fresh)} new ${noun}` : 'Resume'}
    </button>
  );
}

/** A list page's server cursors: the rows before and after it, when there are any. */
export type ListPage = { readonly older?: readonly QueryParam[]; readonly newer?: readonly QueryParam[] };
/** Which page a reader asked for: after or before one row's cursor values. */
export type PageAsk = { readonly after: readonly QueryParam[] } | { readonly before: readonly QueryParam[] };

/** Older/Newer by the server's cursors under a list; renders nothing on a list with one page. */
export function Pager({ page, shown, onPage }: { page: ListPage; shown: string; onPage: (ask: PageAsk) => void }) {
  if (!page.newer && !page.older) return null;
  const button = 'inline-flex h-7 items-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 font-sans text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer disabled:opacity-50';
  return (
    <nav aria-label="Pages" className="flex items-center justify-between gap-2 border-t border-[var(--border)] px-3.5 py-2 font-mono text-[12px] text-[var(--muted)]">
      <span>Showing {shown}</span>
      <span className="inline-flex gap-1.5">
        <button type="button" disabled={!page.newer} onClick={() => page.newer && onPage({ before: page.newer })} className={button}>
          ‹ Newer
        </button>
        <button type="button" disabled={!page.older} onClick={() => page.older && onPage({ after: page.older })} className={button}>
          Older ›
        </button>
      </span>
    </nav>
  );
}

interface LiveRecordTableProps {
  table: RecordTableProps;
  labels?: Readonly<Record<string, string>>;
  /** A row opened: an execution, a trace and span, or a log record by its exact key. */
  onOpen?: (target: { execution_id?: string; trace_id?: string; span_id?: string; log?: { time_unix_nano: string; wyrd_row_id: string } }) => void;
  onOpenPullRequest?: (ref: PullRequestRef) => void;
  onSort?: (sort: ListSort) => void;
  onColumns?: (columns: readonly string[]) => void;
  /** The columns Group by offers and the reader's choice, `undefined` ungrouping; absent, no Group by renders. */
  groupColumns?: readonly string[];
  onGroup?: (column: string | undefined) => void;
  /** Open in Query on the exact SQL and binds that read this table; absent, or before planning, it does not render. */
  queryHref?: (sql: string, params: readonly QueryParam[]) => string;
  /** Newer and Older: the page before the first row or after the last, by the server's cursors; absent, no pager renders. */
  onPage?: (page: PageAsk) => void;
  /** Where Wrap lines, Columns and CSV render, such as the host's list bar, instead of a bar above the table; `null` while the host mounts it. */
  controls?: HTMLElement | null;
  /** A results grid: 30px rows, tabular numerals, and a header pinned over a body that scrolls both ways. */
  dense?: boolean;
  /** A Live list's hold, which this table watches and offers to resume. */
  hold?: ListHold;
  /** Drawn on the page's surface, with no border or shadow of its own. */
  flush?: boolean;
}

/** A resized column's narrowest and widest width, and one arrow key's step, in pixels. */
const [MIN_WIDTH, MAX_WIDTH, RESIZE_STEP] = [48, 960, 16];

const NOUNS = {
  traces: ['trace', 'traces'],
  spans: ['span', 'spans'],
  logs: ['record', 'records'],
  metrics: ['point', 'points'],
  executions: ['execution', 'executions'],
} as const;

/**
 * 1:1 React port of `packages/ui/src/lib/components/RecordTable.svelte`
 * preserving exact canonical columns (`shownColumns`), `SPANS`/`ERRORS` trace count columns,
 * `DurationBar` with p95 coloring, `Status` & `Verdict` badges, `Group by` collapsible headers,
 * server sort, `Wrap lines`, `Columns`, `CSV`, and clickable rows.
 */
export function LiveRecordTable({
  table,
  labels = {},
  onOpen,
  onOpenPullRequest,
  onSort,
  onColumns,
  groupColumns,
  onGroup,
  queryHref,
  onPage,
  controls,
  dense,
  hold,
  flush,
}: LiveRecordTableProps) {
  const { input, result } = table;
  const signal = 'signal' in input ? input.signal : undefined;
  const nouns = signal ? NOUNS[signal] : (['row', 'rows'] as const);
  const counted = (n: number) => `${fmtCount(n)} ${nouns[n === 1 ? 0 : 1]}`;

  const [wrap, setWrap] = useState(false);
  const [colsOpen, setColsOpen] = useState(false);
  /** Columns the reader toggled here; any other column follows its default. */
  const [chosen, setChosen] = useState<ReadonlyMap<string, boolean>>(new Map());
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(new Set());
  /** Column widths the reader set here, in pixels; any other column takes its content's width. */
  const [widths, setWidths] = useState<Readonly<Record<string, number>>>({});
  const resize = (col: string, width: number) => setWidths((all) => ({ ...all, [col]: Math.max(MIN_WIDTH, Math.min(MAX_WIDTH, Math.round(width))) }));

  const loaded = result.state === 'populated' ? result.data : result.state === 'empty' ? { rows: result.data.rows, counts: undefined, page: undefined } : undefined;
  const page = onPage && loaded?.page;
  const rows = loaded?.rows;

  const projection = useMemo(() => ('signal' in input ? shownColumns(input) : undefined), [input]);
  const columns = useMemo(
    () => (rows ? (projection ?? rows.columns.map((c) => c.name)) : []),
    [rows, projection]
  );
  /** Session is shown by default only when it says something: a row on this page has one, or the list is grouped by it. */
  const sessionless = useMemo(() => {
    if (signal !== 'executions' || !rows || input.groupBy === 'group_id') return false;
    const at = columnIndex(rows, 'group_id');
    return rows.rows.every((r) => !r[at]);
  }, [signal, rows, input.groupBy]);
  const visible = useMemo(() => columns.filter((c) => chosen.get(c) ?? !(c === 'group_id' && sessionless)), [columns, chosen, sessionless]);

  const extrasBefore = signal === 'spans' ? 'duration_nano' : 'status_code';
  const extraCount = signal === 'traces' || signal === 'spans' ? 2 : 0;
  const extrasLast = !visible.includes(extrasBefore);

  const counts = loaded?.counts;
  const pendingCount = counts?.state === 'denied' || counts?.state === 'error' ? '—' : '…';
  const byTrace = useMemo(
    () =>
      new Map<string, [number, number]>(
        counts?.state === 'populated' ? counts.data.rows.map((r) => [String(r[0]), [numeric(r[1]), numeric(r[2])]]) : []
      ),
    [counts]
  );

  const longest = useMemo(
    () =>
      rows && signal && columns.includes('duration_nano')
        ? Math.max(0, ...rows.rows.map((r) => numeric(r[columnIndex(rows, 'duration_nano')]) / 1e6))
        : 0,
    [rows, signal, columns]
  );

  const p95 = useMemo(() => {
    if (!longest || !rows) return Infinity;
    const sorted = rows.rows.map((r) => numeric(r[columnIndex(rows, 'duration_nano')]) / 1e6).sort((a, b) => a - b);
    return sorted[Math.ceil(sorted.length * 0.95) - 1] ?? Infinity;
  }, [longest, rows]);

  const inputSort = 'sort' in input ? input.sort : undefined;
  const order = signal ? listSort(signal, 'signal' in input ? input.sort : undefined) : undefined;
  const sortKey = (col: string) => (signal === 'logs' && col === 'severity_text' ? 'severity_number' : col);
  const isSortable = (col: string) => Boolean(signal && onSort && sortColumns(signal).includes(sortKey(col)));
  const heading = (col: string) => (signal ? columnLabel(col) : col);
  const isId = (col: string) => signal === 'executions' && col !== 'group_id' && (col.endsWith('_id') || col.endsWith('_uid'));

  const handleSort = (col: string) => {
    if (!rows || !signal || !onSort) return;
    const key = sortKey(col);
    const val = rows.rows.map((r) => r[columnIndex(rows, key)]).find((v) => v !== null);
    const desc = order?.column === key ? !order.desc : isInstant(key) || typeof val === 'number';
    onSort({ column: key, desc });
  };

  const groups = useMemo(() => {
    if (!rows) return [];
    const at = input.groupBy ? columnIndex(rows, input.groupBy) : -1;
    const map = new Map<string, { value: unknown; members: (readonly unknown[])[] }>();
    for (const row of rows.rows) {
      const key = at < 0 ? '' : JSON.stringify(row[at] ?? null);
      const entry = map.get(key) ?? { value: row[at] ?? null, members: [] };
      entry.members.push(row);
      map.set(key, entry);
    }
    return Array.from(map.entries()).map(([key, { value, members }]) => ({
      key,
      members,
      caption: labels[String(value)] ?? cellText(input.groupBy ?? '', value),
    }));
  }, [rows, input.groupBy, labels]);

  const tally = (members: readonly (readonly unknown[])[]) => {
    if (!rows) return '';
    const at = columnIndex(rows, 'verdict');
    const n = (verdict: string | null) => members.filter((r) => r[at] === verdict).length;
    return [
      counted(members.length),
      ...EXECUTION_VERDICTS.filter((v) => n(v)).map((v) => `${n(v)} ${v}`),
      ...(n(null) ? [`${n(null)} no verdict`] : []),
    ].join(' · ');
  };

  const offeredColumns = onColumns && signal ? signalColumns(signal) : columns;
  /** The columns the reader last asked the host for, shown checked until the list read for them replaces `input`. */
  const [asked, setAsked] = useState<{ readonly input: typeof input; readonly columns: readonly string[] }>();
  const checked = asked?.input === input ? asked.columns : visible;
  const toggleCol = (col: string) => {
    if (onColumns && signal) {
      const next = offeredColumns.filter((c) => (c === col ? !checked.includes(c) : checked.includes(c)));
      if (!next.length) return;
      setAsked({ input, columns: next });
      onColumns(next);
      return;
    }
    if (visible.length > 1 || !visible.includes(col)) setChosen(new Map(chosen).set(col, !visible.includes(col)));
  };

  const downloadCsv = () => {
    if (!rows) return;
    const csv = rowsCsv(rows, visible);
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8' });
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = `wyrd-${signal ?? 'query'}.csv`;
    a.click();
  };

  const handleRowClick = (row: readonly unknown[]) => {
    if (!rows || !onOpen || !signal || signal === 'metrics') return;
    const at = (name: string) => {
      const i = columnIndex(rows, name);
      return i >= 0 ? row[i] : undefined;
    };
    if (signal === 'executions') {
      const id = at('execution_id');
      if (id) onOpen({ execution_id: String(id) });
    } else if (signal === 'logs') {
      const time = at('time_unix_nano');
      const id = at('wyrd_row_id');
      if (time !== undefined && id !== undefined) onOpen({ log: { time_unix_nano: String(time), wyrd_row_id: String(id) } });
    } else if (signal === 'traces' || signal === 'spans') {
      const tid = at('trace_id');
      const sid = at('span_id');
      if (tid) onOpen({ trace_id: String(tid), span_id: sid ? String(sid) : undefined });
    }
  };

  const pad = signal === 'executions' ? 'px-2' : 'px-3.5';
  // Collapsed borders do not travel with a pinned cell, so a pinned header draws its rule as a shadow.
  const head = cn(pad, 'h-7 py-0 whitespace-nowrap', dense && 'sticky top-0 z-10 bg-[var(--surface)] shadow-[inset_0_-1px_0_var(--border-soft)]');
  const cell = cn(pad, dense ? 'h-[30px] tabular-nums' : signal === 'spans' ? 'h-[34px]' : 'h-10', 'py-0');
  /** Execution columns that take exactly their content's width and never wrap or clip, so a pill is never cut mid-word. */
  const tight = (col: string) => signal === 'executions' && ['recorded_at', 'run_id', 'service_name', 'status', 'verdict'].includes(col);
  const pinned = (col: string) =>
    tight(col)
      ? cn('w-px whitespace-nowrap', col === 'verdict' && 'text-right')
      : signal === 'executions' && (col === 'verifier_card_uid' || col === 'subject_name')
        ? 'min-w-[200px]'
        : undefined;

  if (result.state === 'loading') {
    return (
      <div className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-4 py-8 text-center text-[12px] text-[var(--muted)]">
        Loading {nouns[1]}…
      </div>
    );
  }
  if (result.state === 'error' || result.state === 'denied') {
    return (
      <div className="rounded-[2px] border border-[var(--danger)]/40 bg-[var(--danger-soft)] px-4 py-4 text-[12px] text-[var(--danger-text)]">
        {result.problem.title}: {result.problem.detail}
      </div>
    );
  }
  if (!rows || rows.rows.length === 0) {
    return (
      <div className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-4 py-8 text-center text-[12px] text-[var(--muted)]">
        No {nouns[1]} recorded in this range.
      </div>
    );
  }

  const renderExtraHeads = () => {
    if (signal === 'traces') {
      return (
        <>
          <th scope="col" className={cn(head, 'text-right')}>
            spans
          </th>
          <th scope="col" className={cn(head, 'text-right')}>
            errors
          </th>
        </>
      );
    }
    if (signal === 'spans') {
      return (
        <>
          <th scope="col" className={head}>
            TRACE
          </th>
          <th scope="col" className={head}>
            PARENT
          </th>
        </>
      );
    }
    return null;
  };

  const renderExtraCells = (row: readonly unknown[]) => {
    if (signal === 'traces') {
      const tid = String(row[columnIndex(rows, 'trace_id')] ?? '');
      const tc = byTrace.get(tid);
      const errCount = tc ? tc[1] : undefined;
      return (
        <>
          <td className={cn(cell, 'text-right font-mono text-[12px] tabular-nums text-[var(--text)]')}>
            {tc ? fmtCount(tc[0]) : pendingCount}
          </td>
          <td
            className={cn(
              cell,
              'text-right font-mono text-[12px] tabular-nums',
              errCount && errCount > 0 ? 'font-medium text-[var(--danger-text)]' : 'text-[var(--text)]'
            )}
          >
            {tc ? fmtCount(tc[1]) : pendingCount}
          </td>
        </>
      );
    }
    if (signal === 'spans') {
      const tid = String(row[columnIndex(rows, 'trace_id')] ?? '');
      const pid = row[columnIndex(rows, 'parent_span_id')];
      return (
        <>
          <td className={cn(cell, 'font-mono text-[11.5px] text-[var(--muted)]')} title={tid}>
            {tid ? shortId(tid) : '—'}
          </td>
          <td className={cn(cell, 'font-mono text-[11.5px] text-[var(--muted)]')} title={pid ? String(pid) : undefined}>
            {pid ? shortId(String(pid)) : 'root'}
          </td>
        </>
      );
    }
    return null;
  };

  const renderCell = (col: string, row: readonly unknown[]) => {
    const idx = columnIndex(rows, col);
    const val = idx >= 0 ? row[idx] : null;
    const str = val === null || val === undefined ? '' : String(val);

    if (col === 'duration_nano') {
      const ms = val === null || val === undefined ? 0 : numeric(val) / 1e6;
      const pct = longest > 0 ? Math.max(1.5, Math.min(100, (ms / longest) * 100)) : 0;
      const isErr = columnIndex(rows, 'status_code') >= 0 && numeric(row[columnIndex(rows, 'status_code')]) === 2;
      const barColor = isErr ? 'var(--danger)' : ms >= p95 ? 'var(--observe)' : 'var(--declare)';
      return (
        <div className="flex items-center gap-2.5">
          <div className="h-[5px] w-24 rounded-[1px] bg-[var(--surface-2)]">
            <div className="h-full rounded-[1px]" style={{ width: `${pct}%`, background: barColor }} />
          </div>
          <span className="min-w-[44px] text-right font-mono text-[12px] tabular-nums text-[var(--text)]">
            {fmtDuration(Math.round(ms))}
          </span>
        </div>
      );
    }

    if (col === 'service_name') {
      return str ? (
        <span className="font-sans text-[var(--text)]">{str}</span>
      ) : (
        <span className="text-[var(--muted)]">{signal === 'executions' ? '—' : cellText(col, val)}</span>
      );
    }

    if (col === 'status_code') return <SpanStatus code={Number(val ?? 0)} />;

    if (signal === 'executions' && col === 'status') {
      const mark = EXECUTION_MARKS[str];
      const glyph = mark?.[0] ?? '';
      const label = mark?.[1] ?? str;
      const color =
        str === 'errored' || str === 'timed_out'
          ? 'text-[var(--danger-text)]'
          : str === 'completed'
            ? 'text-[var(--ok-text)]'
            : str === 'running' || str === 'pending'
              ? 'text-[var(--declare)]'
              : 'text-[var(--muted)]';
      return (
        <span className={cn('inline-flex items-center gap-1.5 text-[12px] whitespace-nowrap', color)}>
          {glyph && <span aria-hidden="true">{glyph}</span>}
          {label}
        </span>
      );
    }

    if (signal === 'executions' && col === 'pull_request' && typeof val === 'string') {
      if (!onOpenPullRequest) return <span className="font-mono text-[12px] text-[var(--declare)]">{val}</span>;
      const at = (name: string) => {
        const i = columnIndex(rows, name);
        return i >= 0 ? row[i] : undefined;
      };
      const host = at('pr_host');
      const repository_id = at('pr_repository_id');
      const generation = at('review_set');
      const repository = String(at('pr_repository') ?? '');
      const number = Number(at('pr_number') ?? 0);
      return (
        <button
          type="button"
          title={`Open the review sets of ${val}`}
          onClick={(e) => {
            e.stopPropagation();
            if (repository && number) {
              onOpenPullRequest({
                repository,
                number,
                ...(typeof host === 'string' && typeof repository_id === 'string' ? { host, repository_id } : {}),
                ...(typeof generation === 'string' ? { generation } : {}),
              });
            }
          }}
          className="border-0 bg-transparent p-0 font-mono text-[12px] text-[var(--declare)] hover:underline cursor-pointer"
        >
          {val}
        </button>
      );
    }

    if (signal === 'executions' && col === 'head' && typeof val === 'string') {
      return (
        <span className="font-mono text-[12px] text-[var(--muted)]" title={val}>
          {val.slice(0, 7)}
        </span>
      );
    }

    if (signal === 'executions' && col === 'verdict') {
      const mark = str ? EXECUTION_MARKS[str] : undefined;
      const color = str === 'passed' ? 'text-[var(--ok-text)]' : str === 'failed' ? 'text-[var(--danger-text)] font-medium' : 'text-[var(--muted)]';
      return (
        <span className={cn('inline-flex items-center gap-1.5 text-[12px] whitespace-nowrap', color)}>
          {mark?.[0] && <span aria-hidden="true">{mark[0]}</span>}
          {str ? (mark?.[1] ?? str) : 'no verdict'}
        </span>
      );
    }

    if (signal === 'executions' && (val === null || val === undefined)) {
      return <span className="text-[var(--muted)]">—</span>;
    }

    if (signal === 'executions' && col === 'verifier_card_uid') {
      const labeled = labels[str];
      return (
        <span className={cn('font-mono text-[12px]', labeled ? 'text-[var(--text)]' : 'text-[var(--declare)]')} title={labeled ?? str}>
          {labeled?.split('@')[0] ?? shortId(str)}
        </span>
      );
    }

    if (signal === 'executions' && col === 'subject_name') {
      return (
        <span className="text-[var(--text)]" title={str}>
          {str.split('@')[0]}
        </span>
      );
    }

    if (signal === 'executions' && col === 'recorded_at' && str) {
      const formatted = Date.now() - Date.parse(str) < 86_400_000 ? str.slice(11, 19) : cellText(col, val);
      return (
        <span className="font-mono text-[12px] tabular-nums text-[var(--text)]" title={str}>
          {formatted}
        </span>
      );
    }

    if (isId(col)) {
      const labeled = labels[str];
      const isLinkish = col === 'run_id' && Boolean(str);
      return (
        <span
          className={cn('font-mono text-[12px]', isLinkish ? 'text-[var(--declare)]' : str ? 'text-[var(--text)]' : 'text-[var(--muted)]')}
          title={str}
        >
          {labeled ?? (str ? shortId(str) : '—')}
        </span>
      );
    }

    const formatted = cellText(signal ? col : '', val);
    // Mono only for machine-shaped values: instants, identifiers and numbers; names and words stay in the interface face.
    const machine = isInstant(col) || col.endsWith('_id') || col.endsWith('_uid') || typeof val === 'number' || typeof val === 'bigint';
    return <span className={cn('text-[var(--text)]', machine && 'font-mono')}>{formatted}</span>;
  };

  const ordering = inputSort ? `by ${heading(inputSort.column)} ${inputSort.desc ? '↓' : '↑'}` : 'newest first';
  const toolButton =
    'inline-flex h-7 items-center rounded-[2px] border bg-[var(--surface)] px-2.5 font-sans text-[12px] hover:bg-[var(--surface-hover)] cursor-pointer';
  const tools = (
    <span className="relative flex min-w-0 flex-wrap gap-1.5">
      <button
        type="button"
        aria-pressed={wrap}
        onClick={() => setWrap((w) => !w)}
        className={cn(toolButton, wrap ? 'border-[var(--declare)] text-[var(--declare)]' : 'border-[var(--border)] text-[var(--text)]')}
      >
        Wrap lines
      </button>
      <button
        type="button"
        aria-expanded={colsOpen}
        onClick={() => setColsOpen((o) => !o)}
        className={cn(toolButton, 'border-[var(--border)] text-[var(--text)]')}
      >
        Columns
      </button>
      {groupColumns && onGroup && (
        <label className="inline-flex items-center gap-2 font-sans text-[12px] text-[var(--muted)]">
          Group by
          <select
            value={input.groupBy ?? ''}
            onChange={(e) => onGroup(e.target.value || undefined)}
            className="h-7 w-auto rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2 font-mono text-[12px] text-[var(--text)] cursor-pointer"
          >
            <option value="">none</option>
            {groupColumns.map((col) => (
              <option key={col} value={col}>
                {heading(col)}
              </option>
            ))}
          </select>
        </label>
      )}
      <button type="button" onClick={downloadCsv} className={cn(toolButton, 'border-[var(--border)] text-[var(--text)]')}>
        CSV
      </button>
      {queryHref && table.executed && (
        <Link to={queryHref(table.executed.sql, table.executed.params)} className={cn(toolButton, 'border-[var(--border)] text-[var(--declare)] no-underline')}>
          Open in Query ↗
        </Link>
      )}
      {colsOpen && (
        <div className="absolute top-[30px] right-0 z-30 min-w-[180px] rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-2 shadow-lg">
          <div className="mb-1.5 font-mono text-[10px] uppercase tracking-[0.06em] text-[var(--muted)]">Columns</div>
          <div className="space-y-1">
            {offeredColumns.map((col) => (
              <label key={col} className="flex items-center gap-2 font-sans text-[12px] text-[var(--text)] cursor-pointer">
                <input type="checkbox" checked={checked.includes(col)} onChange={() => toggleCol(col)} />
                <span>{heading(col)}</span>
              </label>
            ))}
          </div>
        </div>
      )}
    </span>
  );
  const { onScroll: _scroll, ...watched } = hold?.region ?? {};

  return (
    <div className={flush ? 'min-w-0 bg-[var(--surface)]' : 'min-w-0 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] shadow-[var(--card-shadow)]'}>
      {controls !== undefined ? (
        controls && createPortal(tools, controls)
      ) : (
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] px-3.5 py-2.5 text-[12px] text-[var(--text)]">
          <span>
            {counted(rows.rows.length)} · {ordering}
          </span>
          {tools}
        </div>
      )}

      {/* The pointer and focus watch spans the notice too, so its arrival or Resume never moves the watched edge under a still pointer. */}
      <div {...watched}>
        {hold && <HoldNotice hold={hold} noun={nouns[1]} />}
        <div className={cn('overflow-x-auto', dense && 'max-h-[70vh] overflow-y-auto')} onScroll={hold?.region.onScroll}>
          {/* Content-sized columns: a narrow viewport scrolls the table sideways instead of crushing its cells. */}
          <table className="w-full text-left">
            <thead>
              <tr className={cn('border-b border-[var(--border-soft)] text-[var(--muted)]', dense ? 'font-sans text-[11.5px]' : 'font-mono text-[11px] uppercase tracking-[0.06em]')}>
                {visible.map((col) => (
                  <Fragment key={col}>
                    {col === extrasBefore && renderExtraHeads()}
                    <th scope="col" className={cn(head, pinned(col), 'relative')} title={col} style={widths[col] ? { width: widths[col], minWidth: widths[col], maxWidth: widths[col] } : undefined}>
                      {isSortable(col) ? (
                        <button
                          type="button"
                          onClick={() => handleSort(col)}
                          className="inline-flex items-center gap-1 border-0 bg-transparent p-0 text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
                        >
                          {heading(col)}
                          {order?.column === sortKey(col) && <span>{order.desc ? '↓' : '↑'}</span>}
                        </button>
                      ) : (
                        heading(col)
                      )}
                      <span
                        role="separator"
                        tabIndex={0}
                        aria-orientation="vertical"
                        aria-label={`Resize ${heading(col)}`}
                        aria-valuenow={widths[col]}
                        aria-valuemin={MIN_WIDTH}
                        aria-valuemax={MAX_WIDTH}
                        onKeyDown={(e) => {
                          const step = e.key === 'ArrowRight' ? RESIZE_STEP : e.key === 'ArrowLeft' ? -RESIZE_STEP : 0;
                          if (!step) return;
                          e.preventDefault();
                          resize(col, (widths[col] ?? e.currentTarget.parentElement?.getBoundingClientRect().width ?? MIN_WIDTH) + step);
                        }}
                        onPointerDown={(e) => {
                          const [startX, startW] = [e.clientX, e.currentTarget.parentElement?.getBoundingClientRect().width ?? MIN_WIDTH];
                          const move = (ev: PointerEvent) => resize(col, startW + ev.clientX - startX);
                          const up = () => {
                            window.removeEventListener('pointermove', move);
                            window.removeEventListener('pointerup', up);
                          };
                          window.addEventListener('pointermove', move);
                          window.addEventListener('pointerup', up);
                        }}
                        className="absolute top-0 right-0 bottom-0 w-1.5 cursor-col-resize hover:bg-[var(--declare)]/40 focus-visible:bg-[var(--declare)]/40 focus-visible:outline-none"
                      />
                    </th>
                  </Fragment>
                ))}
                {extrasLast && renderExtraHeads()}
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-soft)] text-[12px]">
              {groups.map(({ key, caption, members }) => {
                const shut = collapsed.has(key);
                return (
                  <Fragment key={key || 'all'}>
                    {input.groupBy && (
                      <tr className="bg-[var(--surface-2)]/60">
                        <th colSpan={visible.length + extraCount} className="px-2.5 py-1.5 text-left font-sans text-[12px]">
                          <span className="inline-flex items-center gap-2">
                            {signal === 'executions' && (
                              <button
                                type="button"
                                onClick={() =>
                                  setCollapsed((prev) => {
                                    const next = new Set(prev);
                                    if (!next.delete(key)) next.add(key);
                                    return next;
                                  })
                                }
                                className="border-0 bg-transparent p-0 font-mono text-[var(--muted)] cursor-pointer"
                              >
                                {shut ? '▸' : '▾'}
                              </button>
                            )}
                            <strong className="text-[var(--text)]">{key === 'null' ? 'Ungrouped' : caption}</strong>
                            <span className="font-mono text-[11px] text-[var(--muted)]">
                              {signal === 'executions' ? tally(members) : `${members.length}`}
                            </span>
                          </span>
                        </th>
                      </tr>
                    )}
                    {!shut &&
                      members.map((row, idx) => (
                        <tr
                          key={idx}
                          onClick={() => handleRowClick(row)}
                          className={cn(
                            'transition-colors hover:bg-[var(--surface-hover)]',
                            onOpen && signal && signal !== 'metrics' && 'cursor-pointer'
                          )}
                        >
                          {visible.map((col) => (
                            <Fragment key={col}>
                              {col === extrasBefore && renderExtraCells(row)}
                              <td
                                className={cn(
                                  cell,
                                  pinned(col),
                                  !tight(col) && (wrap ? 'whitespace-normal break-words' : cn('truncate whitespace-nowrap', !widths[col] && 'max-w-[360px]'))
                                )}
                                style={widths[col] ? { maxWidth: widths[col] } : undefined}
                              >
                                {renderCell(col, row)}
                              </td>
                            </Fragment>
                          ))}
                          {extrasLast && renderExtraCells(row)}
                        </tr>
                      ))}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>
      {page && onPage && <Pager page={page} shown={counted(rows.rows.length)} onPage={onPage} />}
    </div>
  );
}
