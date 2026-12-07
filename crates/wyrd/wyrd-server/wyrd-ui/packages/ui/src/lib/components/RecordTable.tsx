/**
 * Signal rows as typed cells: one row per root span for traces, one per span,
 * log record or metric point otherwise, or the rows of authored SQL. Trace
 * rows carry span and error counts read for the visible traces only.
 *
 * Only a signal list reads canonical columns: its headings are words and its
 * durations, statuses, instants and services are typed cells. Authored SQL keeps
 * its returned headings, whatever its aliases are called, with each column's
 * Arrow type beneath; rows are numbered in returned order, numbers are grouped
 * and right-aligned and an empty value reads NULL. Its footer counts rows and
 * columns and states the order.
 *
 * A live list holds what is on screen, rows and counts together, while the
 * reader hovers, focuses or scrolls it, after it opens a record until the
 * reader resumes, or while the host pauses it; it offers "↑ N new" instead of
 * moving rows under the pointer. The footer states the returned extent and
 * never a total it did not read.
 *
 * A trace, span or log list sorts on the server: a sortable heading asks the
 * host to read it again in that column's order, and Newer and Older ask for
 * the page before the first row or after the last. Authored SQL is refused
 * rather than truncated, so its rows are complete and sort in the page.
 *
 * Columns hides read columns; a host that passes `oncolumns` instead offers
 * every column the signal may show and reads the reader's choice again. CSV
 * saves the rows and columns on screen. A host that passes `controls` places
 * Wrap, Columns and CSV in that element, such as its list bar, instead of
 * above the table; a host `tools` node renders before them.
 *
 * Span rows show their shortened trace and parent span ids before Duration,
 * and trace rows their counts before Status; a log record's severity reads in
 * its level's colour, decided by the recorded severity number.
 *
 * An executions list reads Status and Verdict as separate pills; an execution
 * with no recorded verdict says so and never borrows one. Its ids are
 * shortened with the exact value as their title, and a host that passes
 * `labels` names a value it read, such as a Verifier Card UID, without
 * changing what a row holds or filters by. A row opens its exact execution.
 */
import { Fragment, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import type { ActionProps, QueryResult } from '../contract.js';
import {
  EXECUTION_VERDICTS,
  KEY_COLUMNS,
  LIST_LIMIT,
  STATUS_NAMES,
  cellText,
  rowsCsv,
  columnLabel,
  isInstant,
  listSort,
  severityLevel,
  shortId,
  shownColumns,
  signalColumns,
  sortColumns,
  type ListSort,
  type RecordTableProps
} from '../loaders.js';
import { fmtCount, fmtNumber } from '../format.js';
import { columnIndex, numeric } from '../plot.js';
import ActionButton from './ActionButton.js';
import ActionNote from './ActionNote.js';
import StatusMark from './StatusMark.js';
import DurationBar from './DurationBar.js';
import EmptyState from './EmptyState.js';
import StatusPill, { type Tone } from './StatusPill.js';
import './RecordTable.css';

type Props = RecordTableProps &
  ActionProps & {
    paused?: boolean;
    oncolumns?: (columns: readonly string[]) => void;
    controls?: HTMLElement;
    tools?: ReactNode;
    labels?: Readonly<Record<string, string>>;
    more?: { total: number; next?: () => void };
  };

type Row = readonly unknown[];
/** What a populated list holds; an empty one holds its rows alone. */
type Data = Extract<RecordTableProps['result'], { state: 'populated' }>['data'];
interface Held {
  data: Data;
  columns: readonly string[] | undefined;
  executed: RecordTableProps['executed'];
}

const TONES: Record<number, Tone> = { 0: 'neutral', 1: 'ok', 2: 'danger' };
const NOUNS = { traces: ['trace', 'traces'], spans: ['span', 'spans'], logs: ['record', 'records'], metrics: ['point', 'points'], executions: ['execution', 'executions'] } as const;
const UNSETTLED = 'No result of this direct execution is retained.';
const NUMERIC = /^(U?Int|Float|Decimal)/;
const same = (a: readonly string[] | undefined, b: readonly string[] | undefined) => JSON.stringify(a) === JSON.stringify(b);
const durationMs = (data: QueryResult, row: Row) => numeric(row[columnIndex(data, 'duration_nano')]) / 1e6;
/** Class names joined, skipping the ones switched off; `undefined` when none remain. */
const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(' ') || undefined;

export default function RecordTable({ input, executed, result, actions = {}, onaction, paused = false, oncolumns, controls, tools: hostTools, labels = {}, more }: Props) {
  /** Groups the reader collapsed, by key. */
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  /**
   * Rows, counts, columns and executed query on screen while the reader holds
   * a live list. A changed projection replaces the snapshot once a read that
   * carries every new column lands, so headings, cells, CSV and Open in Query
   * always describe one read.
   */
  const [heldState, setHeld] = useState<Held>();
  const [reading, setReading] = useState(false);
  /** A record opened from this list, until the reader resumes. */
  const [opened, setOpened] = useState(false);
  /** Columns the reader hid with Columns; reads are unchanged. */
  const [hidden, setHidden] = useState<ReadonlySet<string>>(() => new Set());
  const [wrap, setWrap] = useState(false);
  /** Authored SQL's in-page order, until the reader picks another. */
  const [local, setLocal] = useState<ListSort>();

  const signal = 'signal' in input ? input.signal : undefined;
  const nouns = signal ? NOUNS[signal] : (['row', 'rows'] as const);
  const noun = nouns[1];
  /** `n` rows in words: "1 trace", "2 traces". */
  const counted = (n: number) => `${fmtCount(n)} ${nouns[n === 1 ? 0 : 1]}`;
  /** An execution's outcome columns, Status and Verdict, keep a fixed width at the right of the row. */
  const pinned = (column: string) => (signal === 'executions' && (column === 'status' || column === 'verdict') ? `wyrd-record-table-pin wyrd-record-table-pin-${column}` : undefined);
  /** Execution columns that hold a UUID: shown shortened, or as the name the host read for it. A session id is the caller's own text and is shown whole. */
  const isId = (column: string) => signal === 'executions' && column !== 'group_id' && (column.endsWith('_id') || column.endsWith('_uid'));
  /** The columns before which a span row's ids and a trace row's counts render; absent from the view, they end the row. */
  const extrasBefore = signal === 'spans' ? 'duration_nano' : 'status_code';
  const extraCount = signal === 'traces' || signal === 'spans' ? 2 : 0;
  const loaded: Data | undefined = result.state === 'populated' ? result.data : result.state === 'empty' ? { rows: result.data.rows } : undefined;
  const latest = loaded?.rows;

  /** The signal list's column projection; authored SQL has none. */
  const projection = 'signal' in input ? shownColumns(input) : undefined;
  const holding = input.live === true && (paused || reading || opened);
  // The snapshot follows `holding` before anything is drawn: it is decided during render and stored for the next one.
  let held = heldState;
  if (!holding) held = undefined;
  else if (loaded && (!held || (!same(held.columns, projection) && (projection ?? []).every((column) => columnIndex(loaded.rows, column) >= 0)))) held = { data: loaded, columns: projection, executed };
  if (held !== heldState) setHeld(held);
  const shown = held?.data ?? loaded;
  const query = held ? held.executed : executed;
  const rows = shown?.rows;
  function resume() {
    setHeld(undefined);
    setReading(false);
    setOpened(false);
  }

  const columns: readonly string[] = rows ? ((held ? held.columns : projection) ?? rows.columns.map((column) => column.name)) : [];
  const visible = columns.filter((column) => !hidden.has(column));
  const extrasLast = !visible.includes(extrasBefore);
  const heading = (column: string) => (signal ? columnLabel(column) : column);
  /** The order the rows are read in, in words. */
  const ordering = 'sort' in input && input.sort ? `by ${heading(input.sort.column)} ${input.sort.desc ? '↓' : '↑'}` : 'newest first';
  const text = (column: string, value: unknown) => cellText(signal ? column : '', value);
  /** When an execution was accepted: the clock time alone within the last day, else the date too. */
  const recorded = (value: string) => (Date.now() - Date.parse(value) < 86_400_000 ? value.slice(11, 19) : text('recorded_at', value));
  /** A group of executions in words: how many, then how many of each recorded verdict and how many with none. */
  function tally(members: readonly Row[]) {
    const at = rows ? columnIndex(rows, 'verdict') : -1;
    const n = (verdict: string | null) => members.filter((row) => row[at] === verdict).length;
    return [counted(members.length), ...EXECUTION_VERDICTS.filter((verdict) => n(verdict)).map((verdict) => `${n(verdict)} ${verdict}`), ...(n(null) ? [`${n(null)} no verdict`] : [])].join(' · ');
  }

  const keyOf = (data: QueryResult, row: Row) => {
    const keys = signal ? KEY_COLUMNS[signal].map((name) => row[columnIndex(data, name)]) : [];
    return JSON.stringify(keys.length ? keys : row);
  };
  const before = held?.data.rows;
  let fresh = 0;
  if (before && latest && before !== latest) {
    const seen = new Set(before.rows.map((row) => keyOf(before, row)));
    fresh = latest.rows.filter((row) => !seen.has(keyOf(latest, row))).length;
  }

  const counts = shown?.counts;
  /** A count cell before its read lands, or after it was refused. */
  const pending = counts?.state === 'denied' || counts?.state === 'error' ? '—' : '…';
  const byTrace = new Map<string, number[]>(counts?.state === 'populated' ? counts.data.rows.map((row): [string, number[]] => [String(row[0]), [numeric(row[1]), numeric(row[2])]]) : []);
  const longest = rows && signal && columns.includes('duration_nano') ? Math.max(0, ...rows.rows.map((row) => numeric(row[columnIndex(rows, 'duration_nano')]) / 1e6)) : 0;
  /** The listed rows' 95th-percentile duration; a row above it draws its bar in the p95 colour. */
  let p95 = Infinity;
  if (longest && rows) {
    const durations = rows.rows.map((row) => durationMs(rows, row)).sort((a, b) => a - b);
    p95 = durations[Math.ceil(durations.length * 0.95) - 1];
  }
  /** A canonical span row whose recorded status is OTLP error; a listed trace also reads as an error when it counts any error span. */
  const erring = (data: QueryResult, row: Row) => (signal === 'traces' || signal === 'spans') && columnIndex(data, 'status_code') >= 0 && numeric(row[columnIndex(data, 'status_code')]) === 2;

  const page = shown?.page;
  /** A metric point list that returned its whole limit may have older rows it did not read. */
  const limited = signal === 'metrics' && rows !== undefined && rows.rows.length >= (input.limit ?? LIST_LIMIT);

  /** The applied order: the list's server sort, or authored SQL's in-page one. */
  const order = signal ? listSort(signal, 'signal' in input ? input.sort : undefined) : local;
  /** The column a heading sorts by: a log's severity by its number, so levels order by rank. */
  const sortKey = (column: string) => (signal === 'logs' && column === 'severity_text' ? 'severity_number' : column);
  const sortable = (column: string) => (signal ? onaction !== undefined && sortColumns(signal).includes(sortKey(column)) : true);
  /** Sort by `column`: the other direction when it is the sort, else newest or largest first for times and numbers, A to Z otherwise. */
  function sort(head: string) {
    if (!rows) return;
    const column = sortKey(head);
    const value = rows.rows.map((row) => row[columnIndex(rows, column)]).find((each) => each !== null);
    const next = { column, desc: order?.column === column ? !order.desc : (signal !== undefined && isInstant(column)) || typeof value === 'number' };
    if (signal) onaction?.({ name: 'record.sort', input: next });
    else setLocal(next);
  }
  /** Rows in their order: as read for a signal list, else sorted in the page with empty values last. */
  let sorted: readonly Row[] = [];
  if (rows) {
    if (signal || !local) sorted = rows.rows;
    else {
      const { column, desc } = local;
      const at = columnIndex(rows, column);
      const compare = (a: unknown, b: unknown) => (typeof a === 'number' && typeof b === 'number' ? a - b : String(a).localeCompare(String(b)));
      sorted = [...rows.rows].sort((a, b) => (a[at] === null ? (b[at] === null ? 0 : 1) : b[at] === null ? -1 : (desc ? -1 : 1) * compare(a[at], b[at])));
    }
  }

  /** Authored SQL's returned position of each row, kept under an in-page sort. */
  const numbers = new Map<Row, number>(rows?.rows.map((row, at): [Row, number] => [row, at + 1]) ?? []);
  const typeOf = (column: string) => (rows ? rows.columns[columnIndex(rows, column)]?.data_type : undefined) ?? '';
  const isNumber = (column: string) => !signal && NUMERIC.test(typeOf(column));
  /** An authored number grouped, at most three fraction digits; an integer too wide for a double keeps every digit. */
  function sqlText(column: string, value: unknown): string {
    if (!isNumber(column)) return text(column, value);
    if (typeof value === 'number') return fmtNumber(value);
    if (typeof value === 'string' && /^-?\d+$/.test(value)) return BigInt(value).toLocaleString('en-US');
    return text(column, value);
  }

  /**
   * Rows split by the groupBy column, groups in first-seen order. Groups are
   * keyed by the typed value; a caption shared by distinct values gains the value's
   * JSON spelling, so formatting never merges or confuses groups.
   */
  const groupBy = input.groupBy;
  let groups: { key: string; members: Row[]; caption: string }[] = [];
  if (rows) {
    const at = groupBy ? columnIndex(rows, groupBy) : -1;
    const grouped = new Map<string, { value: unknown; members: Row[] }>();
    for (const row of sorted) {
      const key = at < 0 ? '' : JSON.stringify(row[at] ?? null);
      const group = grouped.get(key) ?? { value: row[at] ?? null, members: [] };
      group.members.push(row);
      grouped.set(key, group);
    }
    const captions = [...grouped.values()].map(({ value }) => labels[String(value)] ?? text(groupBy ?? '', value));
    groups = [...grouped].map(([key, { value, members }], index) => {
      const caption = captions[index];
      return { key, members, caption: captions.indexOf(caption) === captions.lastIndexOf(caption) ? caption : `${caption} (${JSON.stringify(value)})` };
    });
  }

  const openState = actions['record.open'];
  const openable = signal !== undefined && signal !== 'metrics' && onaction !== undefined;
  function open(data: QueryResult, row: Row) {
    if (!openable || openState?.state === 'pending' || openState?.state === 'unavailable') return;
    const at = (name: string) => row[columnIndex(data, name)];
    const target =
      signal === 'executions'
        ? { execution_id: at('execution_id') }
        : signal === 'logs'
          ? { log: { time_unix_nano: at('time_unix_nano'), wyrd_row_id: at('wyrd_row_id') } }
          : { trace_id: at('trace_id'), span_id: at('span_id') };
    setOpened(input.live === true);
    onaction?.({ name: 'record.open', input: target });
  }

  /** Open the reviews of the row's pull request by the provider identity its review record holds, pinned to the generation that admitted the execution. */
  function openPull(data: QueryResult, row: Row) {
    const at = (name: string) => row[columnIndex(data, name)];
    const [host, repository_id, generation] = [at('pr_host'), at('pr_repository_id'), at('review_set')];
    onaction?.({
      name: 'pull_request.open',
      input: {
        repository: String(at('pr_repository')),
        number: Number(at('pr_number')),
        ...(typeof host === 'string' && typeof repository_id === 'string' ? { host, repository_id } : {}),
        ...(typeof generation === 'string' ? { generation } : {})
      }
    });
  }

  /** The columns Columns offers: every column of the signal when the host reads the choice, else the read ones. */
  const offeredColumns = oncolumns && signal ? signalColumns(signal) : columns;
  const isShown = (column: string) => visible.includes(column);
  /** Show or hide `column`; false when the change was refused because no column would remain. */
  function toggle(column: string): boolean {
    if (oncolumns && signal) {
      const next = offeredColumns.filter((each) => (each === column ? !isShown(each) : isShown(each)));
      if (next.length) oncolumns(next);
      return next.length > 0;
    }
    const next = new Set(hidden);
    if (!next.delete(column)) next.add(column);
    setHidden(next);
    return true;
  }

  const extraHeads = () => (
    <>
      {signal === 'traces' && (
        <>
          <th scope="col" className="wyrd-record-table-head wyrd-record-table-number">
            spans
          </th>
          <th scope="col" className="wyrd-record-table-head wyrd-record-table-number">
            errors
          </th>
        </>
      )}
      {signal === 'spans' && (
        <>
          <th scope="col" className="wyrd-record-table-head" title="trace_id">
            Trace
          </th>
          <th scope="col" className="wyrd-record-table-head" title="parent_span_id">
            Parent
          </th>
        </>
      )}
    </>
  );

  const extras = (data: QueryResult, row: Row, traceCounts: number[] | undefined) => {
    if (signal === 'traces')
      return (
        <>
          <td className="wyrd-record-table-cell wyrd-record-table-number">{traceCounts ? fmtCount(traceCounts[0]) : pending}</td>
          <td className={cx('wyrd-record-table-cell wyrd-record-table-number', (traceCounts?.[1] ?? 0) > 0 && 'wyrd-record-table-errors')}>{traceCounts ? fmtCount(traceCounts[1]) : pending}</td>
        </>
      );
    if (signal === 'spans') {
      const trace = String(row[columnIndex(data, 'trace_id')]);
      const parent = row[columnIndex(data, 'parent_span_id')];
      return (
        <>
          <td className="wyrd-record-table-cell">
            <span className="wyrd-record-table-id" title={trace}>
              {shortId(trace)}
            </span>
          </td>
          <td className="wyrd-record-table-cell">{parent === null ? <span className="wyrd-record-table-null">root</span> : <span title={String(parent)}>{shortId(String(parent))}</span>}</td>
        </>
      );
    }
    return null;
  };

  /** Wrap, Columns and CSV. The CSV is the rows on screen as RFC 4180, cells as their exact returned text. */
  const tools = () => (
    <>
      <button type="button" className="wyrd-record-table-tool" aria-pressed={wrap} onClick={() => setWrap(!wrap)}>
        Wrap lines
      </button>
      <details className="wyrd-record-table-columns">
        <summary className="wyrd-record-table-summary">Columns</summary>
        <fieldset className="wyrd-record-table-fieldset">
          <legend className="wyrd-record-table-legend">Shown columns</legend>
          {offeredColumns.map((column) => (
            <label key={column} className="wyrd-record-table-option" title={column}>
              {/* The box is controlled: a refused change, hiding the last column, leaves it as listed. */}
              <input
                type="checkbox"
                checked={isShown(column)}
                onChange={() => {
                  toggle(column);
                }}
              />{' '}
              {heading(column)}
            </label>
          ))}
        </fieldset>
      </details>
      <a className="wyrd-record-table-csv" href={`data:text/csv;charset=utf-8,${encodeURIComponent(rows ? rowsCsv(rows, visible) : '')}`} download={`${signal}.csv`}>
        CSV
      </a>
    </>
  );

  const cell = (data: QueryResult, row: Row, column: string, value: unknown) => {
    if (signal === 'executions' && column === 'verdict') return value != null ? <StatusMark value={String(value)} badge /> : <span className="wyrd-record-table-null">none</span>;
    if (signal === 'executions' && column === 'status') return <StatusMark value={String(value)} title={value === 'not recorded' ? UNSETTLED : undefined} />;
    if (signal === 'executions' && column === 'pull_request' && typeof value === 'string')
      return (
        <button
          type="button"
          className="wyrd-record-table-pull"
          title={`Open the review sets of ${value}`}
          onClick={(event) => {
            event.stopPropagation();
            openPull(data, row);
          }}
        >
          {value}
        </button>
      );
    if (signal === 'executions' && column === 'head' && typeof value === 'string')
      return (
        <span className="wyrd-record-table-id" title={value}>
          {value.slice(0, 7)}
        </span>
      );
    if (signal === 'executions' && value === null) return <span className="wyrd-record-table-null">—</span>;
    if (signal === 'executions' && column === 'recorded_at')
      return (
        <time dateTime={String(value)} title={String(value)}>
          {recorded(String(value))}
        </time>
      );
    if (signal === 'executions' && column === 'verifier_card_uid')
      return (
        <span className={cx(!labels[String(value)] && 'wyrd-record-table-id')} title={labels[String(value)] ?? String(value)}>
          {labels[String(value)]?.split('@')[0] ?? shortId(String(value))}
        </span>
      );
    if (!signal)
      return value === null ? (
        <span className="wyrd-record-table-null wyrd-record-table-sqlnull">NULL</span>
      ) : (
        <span title={typeof value === 'string' && String(value).length > 40 ? String(value) : undefined}>{sqlText(column, value)}</span>
      );
    if (value === null) return <span className="wyrd-record-table-null">{text(column, value)}</span>;
    if (column === 'duration_nano') return <DurationBar ms={Math.round(numeric(value) / 1e6)} max={longest} />;
    const status = STATUS_NAMES[numeric(value)];
    if (column === 'status_code' && status) return <StatusPill tone={TONES[numeric(value)]} label={status} />;
    if (signal === 'logs' && column === 'severity_text') return <span className={`wyrd-record-table-level-${severityLevel(row[columnIndex(data, 'severity_number')])}`}>{text(column, value)}</span>;
    if (column === 'service_name')
      return (
        <span className="wyrd-record-table-chip" title={String(value)}>
          {String(value)}
        </span>
      );
    if (isId(column))
      return (
        <span className={cx(!labels[String(value)] && 'wyrd-record-table-id')} title={String(value)}>
          {labels[String(value)] ?? shortId(String(value))}
        </span>
      );
    if (isInstant(column))
      return (
        <time dateTime={String(value)} title={String(value)}>
          {text(column, value)}
        </time>
      );
    return <span title={typeof value === 'string' && value.length > 40 ? value : undefined}>{text(column, value)}</span>;
  };

  if (rows && rows.rows.length > 0) {
    const toolbar = (
      <span className="wyrd-record-table-tools">
        {hostTools}
        {tools()}
      </span>
    );
    return (
      <div className="wyrd-record-table" data-signal={signal ?? 'sql'}>
        {input.live && (
          <p className="wyrd-record-table-live" role="status">
            {holding ? (
              <button type="button" className="wyrd-record-table-resume" onClick={resume}>
                Live paused{opened ? ' while a record is open' : reading ? ' while you read' : ''} · {fresh > 0 ? `↑ ${fresh} new ${noun}` : 'Resume'}
              </button>
            ) : (
              <span className="wyrd-record-table-quiet">Live</span>
            )}
          </p>
        )}
        {(counts?.state === 'denied' || counts?.state === 'error') && (
          <p className="wyrd-record-table-note" role="note">
            Span and error counts unavailable: {counts.problem.title} ({counts.problem.code})
          </p>
        )}
        <div className="wyrd-record-table-frame">
          {signal && controls ? (
            // Keeps the tools inside the host's element while this list is mounted.
            createPortal(toolbar, controls)
          ) : signal && !more ? (
            <div className="wyrd-record-table-bar">
              <span>
                {counted(rows.rows.length)} · {ordering}
              </span>
              {toolbar}
            </div>
          ) : null}
          <div
            className={cx('wyrd-record-table-scroll', wrap && 'wyrd-record-table-wrap')}
            role="region"
            aria-label={`${signal ?? 'Query'} rows`}
            tabIndex={0}
            onScroll={(event) => setReading(event.currentTarget.scrollTop > 0)}
            onMouseEnter={() => setReading(true)}
            onMouseLeave={(event) => setReading(event.currentTarget.scrollTop > 0)}
            onFocus={() => setReading(true)}
            onBlur={(event) => setReading(event.currentTarget.contains(event.relatedTarget as Node | null) || event.currentTarget.scrollTop > 0)}
          >
            <table className="wyrd-record-table-grid">
              <thead>
                <tr>
                  {!signal && (
                    <th scope="col" className="wyrd-record-table-head wyrd-record-table-rn">
                      <span className="wyrd-record-table-sr-only">Row</span>
                    </th>
                  )}
                  {visible.map((column) => (
                    <Fragment key={column}>
                      {column === extrasBefore && extraHeads()}
                      <th
                        scope="col"
                        className={cx('wyrd-record-table-head', pinned(column), isNumber(column) && 'wyrd-record-table-number')}
                        title={signal ? column : `${column} · ${typeOf(column)}`}
                        aria-sort={order?.column === sortKey(column) ? (order.desc ? 'descending' : 'ascending') : undefined}
                      >
                        {!signal ? (
                          <button type="button" className="wyrd-record-table-sort wyrd-record-table-typed" onClick={() => sort(column)}>
                            <span className="wyrd-record-table-hn">
                              <span>{column}</span>
                              <span className="wyrd-record-table-ht">{typeOf(column)}</span>
                            </span>
                            <span className="wyrd-record-table-arrow" aria-hidden="true">
                              {order?.column === column ? (order.desc ? '↓' : '↑') : '↕'}
                            </span>
                          </button>
                        ) : sortable(column) ? (
                          <button type="button" className="wyrd-record-table-sort" onClick={() => sort(column)}>
                            {heading(column)}
                            {order?.column === sortKey(column) && <span aria-hidden="true">{order.desc ? ' ↓' : ' ↑'}</span>}
                          </button>
                        ) : (
                          heading(column)
                        )}
                      </th>
                    </Fragment>
                  ))}
                  {extrasLast && extraHeads()}
                </tr>
              </thead>
              <tbody>
                {groups.map(({ key, caption, members }) => {
                  const shut = collapsed.has(key);
                  return (
                    <Fragment key={key}>
                      {groupBy &&
                        (signal === 'executions' ? (
                          <tr className="wyrd-record-table-group">
                            <th scope="rowgroup" className="wyrd-record-table-head" colSpan={visible.length + extraCount}>
                              <span className="wyrd-record-table-ghead">
                                <button
                                  type="button"
                                  className="wyrd-record-table-toggle"
                                  aria-expanded={!shut}
                                  aria-label={`${shut ? 'Expand' : 'Collapse'} ${caption}`}
                                  onClick={() => setCollapsed(new Set(shut ? [...collapsed].filter((each) => each !== key) : [...collapsed, key]))}
                                >
                                  {shut ? '▸' : '▾'}
                                </button>
                                {key === 'null' ? (
                                  <>
                                    <b>Ungrouped</b>
                                    <span className="wyrd-record-table-null">no {heading(groupBy).toLowerCase()}</span>
                                  </>
                                ) : (
                                  <b>{caption}</b>
                                )}
                                <span className="wyrd-record-table-null wyrd-record-table-tally">{tally(members)}</span>
                              </span>
                            </th>
                          </tr>
                        ) : (
                          <tr className="wyrd-record-table-group">
                            <th scope="rowgroup" className="wyrd-record-table-head" colSpan={visible.length + extraCount}>
                              {heading(groupBy)} = {caption} · {members.length}
                            </th>
                          </tr>
                        ))}
                      {(shut ? [] : members).map((row, index) => {
                        const traceCounts = byTrace.get(String(row[columnIndex(rows, 'trace_id')]));
                        return (
                          <tr
                            key={index}
                            className={cx(
                              'wyrd-record-table-row',
                              openable && 'wyrd-record-table-openable',
                              (erring(rows, row) || (traceCounts?.[1] ?? 0) > 0) && 'wyrd-record-table-error',
                              longest > 0 && durationMs(rows, row) > p95 && 'wyrd-record-table-slow'
                            )}
                            tabIndex={openable ? 0 : undefined}
                            onClick={() => open(rows, row)}
                            onKeyDown={(event) => {
                              if (event.key === 'Enter') open(rows, row);
                            }}
                          >
                            {!signal && <td className="wyrd-record-table-cell wyrd-record-table-rn">{numbers.get(row)}</td>}
                            {visible.map((column) => (
                              <Fragment key={column}>
                                {column === extrasBefore && extras(rows, row, traceCounts)}
                                <td className={cx('wyrd-record-table-cell', signal && column === 'name' && 'wyrd-record-table-name', isNumber(column) && 'wyrd-record-table-number', pinned(column))}>
                                  {cell(rows, row, column, row[columnIndex(rows, column)])}
                                </td>
                              </Fragment>
                            ))}
                            {extrasLast && extras(rows, row, traceCounts)}
                          </tr>
                        );
                      })}
                    </Fragment>
                  );
                })}
              </tbody>
            </table>
          </div>
          {more ? (
            <p className="wyrd-record-table-foot">
              <span>
                Showing {fmtCount(rows.rows.length)} of {fmtCount(more.total)} · {ordering}
                {!more.next && rows.rows.length < more.total ? ` · narrow the range or filters to read older ${noun}` : ''}
              </span>
              {more.next && (
                <button type="button" className="wyrd-record-table-next" onClick={more.next}>
                  Show {Math.min(LIST_LIMIT, more.total - rows.rows.length)} more
                </button>
              )}
            </p>
          ) : page ? (
            <nav className="wyrd-record-table-foot wyrd-record-table-pager" aria-label="Pages">
              <span>
                Showing {counted(rows.rows.length)}
                {signal === 'spans' && openable ? ' · a trace id opens that trace' : ''}
              </span>
              {onaction && (
                <span className="wyrd-record-table-pages">
                  <button type="button" className="wyrd-record-table-page" disabled={!page.newer} onClick={() => page.newer && onaction?.({ name: 'record.page', input: { before: page.newer } })}>
                    ‹ Newer
                  </button>
                  <button type="button" className="wyrd-record-table-page" disabled={!page.older} onClick={() => page.older && onaction?.({ name: 'record.page', input: { after: page.older } })}>
                    Older ›
                  </button>
                </span>
              )}
            </nav>
          ) : !signal ? (
            <p className="wyrd-record-table-foot wyrd-record-table-sqlfoot">
              <span>
                {fmtCount(rows.rows.length)} {rows.rows.length === 1 ? 'row' : 'rows'} · {visible.length} {visible.length === 1 ? 'column' : 'columns'}
              </span>
              <span>{local ? `sorted by ${local.column} in the page` : 'in returned order'}</span>
            </p>
          ) : (
            <p className="wyrd-record-table-foot">
              Showing {counted(rows.rows.length)}
              {limited ? ` · newest ${fmtCount(rows.rows.length)} read, older ${noun} not read` : ''}
            </p>
          )}
        </div>
        <ActionNote state={openState} />
        {query && !more && onaction && (
          <span className="wyrd-record-table-query">
            <ActionButton variant="link" label="Open in Query" icon="↗" state={actions['record.open_in_query']} onclick={() => onaction?.({ name: 'record.open_in_query', input: query })} />
          </span>
        )}
      </div>
    );
  }
  if (result.state === 'empty') return <EmptyState state="empty" title={result.reason} />;
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${signal ?? 'query'} rows`} />;
  if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
  return null;
}
