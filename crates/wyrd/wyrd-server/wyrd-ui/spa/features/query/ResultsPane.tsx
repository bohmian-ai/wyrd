/** What one run returned: its rows, a drawing of them, what ran, and how the read completed. */
import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { ChevronDown, CircleCheck, CircleX, Download, Maximize2, Minimize2, PanelBottom, PanelRight, Save, X } from 'lucide-react';
import { OutcomeView, cellText, type PlotTable } from '@spa/components/Charts';
import { DockSplitter } from '@spa/components/DockSplitter';
import { useDock, type Dock } from '@spa/components/dock';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import {
  Badge,
  Button,
  Checkbox,
  Dropdown,
  EmptyState,
  FOCUS,
  Input,
  KeyValueList,
  Notice,
  ProblemNotice,
  SelectMenu,
  TableHead,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type { AnalyticsExecution, ChartDefinition, Visualization } from '@spa/generated/contracts';
import { IconButton } from '@spa/features/observe/shared';
import { downloadCsv } from '@spa/lib/csv';
import { fmtNumber } from '@spa/lib/format';
import { shownProblem } from '@spa/lib/problems';
import { fmtTimestamp, type TimeZoneMode } from '@spa/lib/time';
import { fullName, tablesIn, typeGroup, visualizationOfType, type ChartSketch } from './definition';

type ResultTab = 'results' | 'chart' | 'details' | 'profile';

export interface ResultsPaneProps {
  /** Null before the first run. */
  readonly run: {
    readonly id: number;
    readonly running: boolean;
    readonly error: Error | null;
    readonly execution: AnalyticsExecution | undefined;
    readonly elapsedMs: number | undefined;
    /** The statement or its selections changed since. */
    readonly stale: boolean;
  } | null;
  readonly table: PlotTable | null;
  readonly title: string;
  /** Saved identity of what ran, as Details names it. */
  readonly source: string;
  readonly shownRows: number;
  readonly timeZone: TimeZoneMode;
  /** The chart being edited, or how a query's result would be saved as one. */
  readonly chart: ChartDefinition;
  readonly isChart: boolean;
  readonly onChart: (next: ChartSketch) => void;
  /** Absent when the open definition is itself the chart. */
  readonly onSaveChart?: () => void;
  readonly onBrush: (from: string, to: string) => void;
  readonly expanded: boolean;
  readonly onExpand: () => void;
}

export function ResultsPane(props: ResultsPaneProps) {
  const { run, table, isChart, expanded, onExpand, shownRows } = props;
  const [tab, setTab] = useState<ResultTab>(isChart ? 'chart' : 'results');
  const execution = run?.execution;
  const failed = run?.error || (execution && execution.outcome.state !== 'populated');

  function download() {
    if (!table) return;
    downloadCsv('query-results.csv', [
      table.columns.map(({ name }) => name),
      ...table.rows.map((row) => row.map((cell) => (cell === null || cell === undefined ? '' : cellText(cell)))),
    ]);
  }

  const tabs = [
    {
      id: 'results' as const,
      label: (
        <>
          Results
          {table && (
            <span className="rounded-sm bg-[var(--surface-2)] px-1.5 text-[12px] font-medium text-[var(--muted)] tabular-nums">
              {fmtNumber(table.rows.length)}
            </span>
          )}
        </>
      ),
    },
    { id: 'chart' as const, label: 'Chart' },
    { id: 'details' as const, label: 'Details' },
    { id: 'profile' as const, label: 'Profile' },
  ];

  let body: ReactNode;
  if (tab === 'chart') body = <ChartTab {...props} />;
  else if (!run) {
    body = (
      <EmptyState title="Nothing has run yet" description="Run the query to see its rows. Opening a definition never runs it." />
    );
  } else if (run.error) {
    body = (
      <div className="p-4">
        <ProblemNotice problem={shownProblem(run.error)} />
      </div>
    );
  } else if (!execution) {
    body = (
      <p role="status" aria-busy="true" className="m-0 p-4 text-[13px] text-[var(--muted)]">
        Running…
      </p>
    );
  } else if (tab === 'details') body = <Details {...props} execution={execution} />;
  else if (tab === 'profile') body = <Profile execution={execution} elapsedMs={run.elapsedMs} />;
  else if (!table || table.rows.length === 0) {
    body = (
      <div className="p-4">
        <OutcomeView title={props.title} outcome={execution.outcome} range={execution.range} timeZone={props.timeZone} />
      </div>
    );
  } else body = <Rows key={run.id} table={table} shownRows={shownRows} />;

  return (
    <section aria-label="Query results" className="flex min-h-[180px] min-w-0 flex-1 flex-col">
      <div className="flex shrink-0 items-center gap-1 border-b border-[var(--border)] pr-3 max-[740px]:pr-1.5">
        <Tabs
          aria-label="Result views"
          tabs={tabs}
          value={tab}
          onChange={setTab}
          className="min-w-0 flex-1 gap-5 border-b-0 px-5 max-[740px]:gap-3.5 max-[740px]:px-3 [&>button]:text-[13px]"
        />
        {run?.stale && <Badge tone="warn">Edited since last run</Badge>}
        {run?.elapsedMs !== undefined && (
          <span
            title="From Run to the answer, as this browser measured it"
            className="inline-flex shrink-0 items-center gap-1.5 px-1.5 text-[12px] text-[var(--muted)] tabular-nums max-[950px]:hidden"
          >
            {failed ? (
              <CircleX size={14} role="img" aria-label="Failed" className="text-[var(--danger-text)]" />
            ) : (
              <CircleCheck size={14} role="img" aria-label="Completed" className="text-[var(--ok-text)]" />
            )}
            {fmtNumber(Math.round(run.elapsedMs))} ms
          </span>
        )}
        <IconButton label="Download CSV" title="Download every returned row as CSV" disabled={!table} onClick={download}>
          <Download size={15} aria-hidden="true" />
        </IconButton>
        <IconButton label={expanded ? 'Show the editor' : 'Expand results'} onClick={onExpand}>
          {expanded ? <Minimize2 size={14} aria-hidden="true" /> : <Maximize2 size={14} aria-hidden="true" />}
        </IconButton>
      </div>
      <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-auto">{body}</div>
    </section>
  );
}

const Null = () => <i className="text-[var(--muted)]">NULL</i>;

/* ── Rows ──────────────────────────────────────────────────────────────── */

const CELL = 'h-9 max-w-[420px] truncate px-3 font-mono text-[12px] whitespace-nowrap';

function Rows({ table, shownRows }: { readonly table: PlotTable; readonly shownRows: number }) {
  const [selected, setSelected] = useState<number | null>(null);
  const [dock, flipDock] = useDock();
  /** Percent of the work area each dock side takes. */
  const [shares, setShares] = useState<Readonly<Record<Dock, number>>>({ right: 32, bottom: 46 });
  const work = useRef<HTMLDivElement>(null);
  const rows = table.rows.slice(0, shownRows);
  // Showing fewer rows can drop the selected one from the table.
  const row = selected === null ? undefined : rows[selected];
  const open = row !== undefined;
  const numbers = table.columns.map(({ type }) => typeGroup(type ?? '') === 'number');

  /** The row takes focus back when the reader closed it from the keyboard. */
  function close(byKeyboard: boolean) {
    if (byKeyboard) work.current?.querySelector<HTMLElement>('tr[aria-selected="true"]')?.focus({ preventScroll: true });
    setSelected(null);
  }

  useEffect(() => {
    if (!open) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      if (event.target === document.body || work.current?.contains(event.target as Node)) close(true);
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [open]);

  // Docking below shortens the list; keep the selected row in it.
  useEffect(() => {
    if (selected !== null) work.current?.querySelector('tr[aria-selected="true"]')?.scrollIntoView({ block: 'nearest' });
  }, [selected, dock]);

  const toggle = (index: number) => setSelected(index === selected ? null : index);

  return (
    <div
      ref={work}
      className={cn('flex min-h-0 min-w-0 flex-1 max-[900px]:flex-col', dock === 'bottom' && 'flex-col')}
    >
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <div
          tabIndex={0}
          role="region"
          aria-label="Result rows"
          className={cn('min-h-0 flex-1 overflow-auto', FOCUS, 'focus-visible:-outline-offset-2')}
        >
          <table className="w-max min-w-full border-collapse text-left">
            <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
              <tr>
                <th scope="col" className={cn(CELL, 'w-12 pl-5 max-[740px]:pl-3')}>
                  #
                </th>
                {table.columns.map(({ name, type }, index) => (
                  <th key={index} scope="col" title={type} className={cn(CELL, numbers[index] && 'text-right')}>
                    {name}
                  </th>
                ))}
              </tr>
            </TableHead>
            <tbody>
              {rows.map((cells, index) => (
                <TableRow
                  key={index}
                  tabIndex={0}
                  selected={index === selected}
                  onClick={() => {
                    // Selecting text to copy is not opening the row.
                    if (!window.getSelection()?.toString()) toggle(index);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === 'Enter' && event.target === event.currentTarget) toggle(index);
                  }}
                  className={cn(
                    'cursor-pointer scroll-mt-[36px] border-[var(--border-soft)]',
                    index === selected &&
                      'bg-[var(--declare-soft)] hover:bg-[var(--declare-soft)] [&>:first-child]:shadow-[inset_3px_0_0_var(--declare)]',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  <th scope="row" className={cn(CELL, 'pl-5 font-normal text-[var(--muted)] max-[740px]:pl-3')}>
                    {index + 1}
                  </th>
                  {cells.map((cell, column) => (
                    <td
                      key={column}
                      className={cn(CELL, 'text-[var(--text)]', numbers[column] && 'text-right tabular-nums')}
                    >
                      {cell === null || cell === undefined ? <Null /> : cellText(cell)}
                    </td>
                  ))}
                </TableRow>
              ))}
            </tbody>
          </table>
        </div>
        {(rows.length < table.rows.length || table.truncated) && (
          <p role="status" className="m-0 shrink-0 border-t border-[var(--border)] px-5 py-1.5 text-[12px] text-[var(--muted)] max-[740px]:px-3">
            Showing {fmtNumber(rows.length)} of {fmtNumber(table.rows.length)} returned rows
            {table.truncated && ' · the server truncated this result'}
          </p>
        )}
      </div>
      {row && selected !== null && (
        <>
          <DockSplitter
            dock={dock}
            label="Resize row details"
            work={work}
            share={shares[dock]}
            min={20}
            max={70}
            onResize={(share) => setShares((now) => ({ ...now, [dock]: share }))}
            className="max-[900px]:hidden"
          />
          <RowInspector
            table={table}
            row={row}
            index={selected}
            dock={dock}
            share={shares[dock]}
            onFlipDock={flipDock}
            onClose={close}
          />
        </>
      )}
    </div>
  );
}

function RowInspector({
  table,
  row,
  index,
  dock,
  share,
  onFlipDock,
  onClose,
}: {
  readonly table: PlotTable;
  readonly row: readonly unknown[];
  readonly index: number;
  readonly dock: Dock;
  readonly share: number;
  readonly onFlipDock: () => void;
  readonly onClose: (byKeyboard: boolean) => void;
}) {
  const below = dock === 'bottom';
  const DockIcon = below ? PanelRight : PanelBottom;
  return (
    <aside
      aria-label={`Row ${index + 1}`}
      style={{ '--dock': `${share}%` } as CSSProperties}
      className={cn(
        'min-w-0 shrink-0 grow-0 basis-[var(--dock)] overflow-y-auto bg-[var(--bg)] px-4 pt-1.5 pb-4 max-[900px]:basis-[55%] max-[900px]:border-t max-[900px]:border-[var(--border)]',
        !below && 'min-[900px]:min-w-[260px]',
      )}
    >
      <div className="sticky top-0 z-[1] flex min-h-9 items-center gap-1 bg-[var(--bg)]">
        <h3 className="m-0 min-w-0 flex-1 truncate text-[14px] font-semibold text-[var(--text)]">Row {index + 1}</h3>
        <span className="contents max-[900px]:hidden">
          <IconButton label={below ? 'Dock right' : 'Dock below'} onClick={onFlipDock}>
            <DockIcon size={16} aria-hidden="true" />
          </IconButton>
        </span>
        <IconButton label="Close row" onClick={(event) => onClose(event.detail === 0)}>
          <X size={16} aria-hidden="true" />
        </IconButton>
      </div>
      <dl className={cn('m-0 grid gap-x-6 gap-y-2.5', below && 'min-[900px]:grid-cols-[repeat(auto-fill,minmax(220px,1fr))]')}>
        {table.columns.map(({ name, type }, column) => {
          const structured = structuredValue(row[column]);
          return (
            <div key={column} className={cn('min-w-0', structured !== null && 'col-span-full')}>
              <dt title={type} className="truncate font-mono text-[12px] text-[var(--muted)]">
                {name}
              </dt>
              <dd className="m-0 mt-0.5 font-mono text-[12.5px] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]">
                {row[column] === null || row[column] === undefined ? (
                  <Null />
                ) : structured !== null ? (
                  <CodeBlock code={JSON.stringify(structured, null, 2)} language="json" copyable maxHeight="max-h-[260px]" />
                ) : (
                  cellText(row[column])
                )}
              </dd>
            </div>
          );
        })}
      </dl>
    </aside>
  );
}

/** An object or list, whether the server sent it as one or as its JSON text; null for anything else. */
function structuredValue(cell: unknown): object | null {
  if (typeof cell === 'object') return cell;
  if (typeof cell !== 'string' || !/^\s*[[{]/.test(cell)) return null;
  try {
    const parsed: unknown = JSON.parse(cell);
    return typeof parsed === 'object' ? parsed : null;
  } catch {
    return null;
  }
}

/* ── Chart ─────────────────────────────────────────────────────────────── */

const VISUALIZATION_TYPES = [
  { value: 'timeseries', label: 'Time series' },
  { value: 'bar', label: 'Bar' },
  { value: 'stat', label: 'Stat' },
  { value: 'table', label: 'Table' },
] as const satisfies readonly { readonly value: Visualization['type']; readonly label: string }[];

/** Every column that can be chosen, including a chosen one the result does not have. */
function columnOptions(table: PlotTable | null, chosen: readonly (string | null | undefined)[]) {
  const names = new Set([...(table?.columns.map(({ name }) => name) ?? []), ...chosen]);
  return [...names].filter((name) => typeof name === 'string' && name !== '').map((name) => ({ value: String(name), label: String(name) }));
}

function ChartTab({ run, table, title, timeZone, chart, onChart, onSaveChart, onBrush }: ResultsPaneProps) {
  const { visualization } = chart;
  const unit = chart.unit ?? null;
  const plotted = visualization.type === 'timeseries' || visualization.type === 'bar' ? visualization : null;
  const incomplete = plotted !== null && (plotted.x === '' || plotted.y.length === 0);
  const draw = (next: Visualization) => onChart({ visualization: next, unit });
  const execution = run?.execution;

  function toggleY(name: string) {
    if (!plotted) return;
    draw({ ...plotted, y: plotted.y.includes(name) ? plotted.y.filter((each) => each !== name) : [...plotted.y, name] });
  }

  const trigger = 'max-w-[220px] px-2.5 text-[13px]';
  return (
    <>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-[var(--border)] px-5 py-2 max-[740px]:px-3">
        <SelectMenu
          ariaLabel="Chart type"
          prefix="Type"
          value={visualization.type}
          options={VISUALIZATION_TYPES}
          onChange={(type) => draw(visualizationOfType(type, visualization, table?.columns))}
          triggerClassName={trigger}
        />
        {plotted && (
          <>
            <SelectMenu
              ariaLabel="X column"
              prefix="X"
              placeholder="Choose"
              value={plotted.x}
              options={columnOptions(table, [plotted.x])}
              onChange={(x) => draw({ ...plotted, x })}
              triggerClassName={trigger}
            />
            <Dropdown
              panelLabel="Y columns"
              triggerLabel={`Y columns ${plotted.y.join(', ') || 'none chosen'}`}
              triggerClassName={cn(trigger, 'gap-1.5')}
              trigger={
                <>
                  <span className="font-normal text-[var(--muted)]">Y</span>
                  <span className="min-w-0 truncate">{plotted.y.join(', ') || 'Choose'}</span>
                  <ChevronDown size={13} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                </>
              }
              className="max-h-[260px]"
            >
              {() =>
                columnOptions(table, plotted.y).map(({ value }) => (
                  <Checkbox
                    key={value}
                    label={<span className="truncate">{value}</span>}
                    checked={plotted.y.includes(value)}
                    onChange={() => toggleY(value)}
                    className="flex h-8 w-full cursor-pointer rounded-md px-2.5 text-[13px] hover:bg-[var(--declare-soft)]"
                  />
                ))
              }
            </Dropdown>
          </>
        )}
        {visualization.type === 'timeseries' && (
          <>
            <SelectMenu
              ariaLabel="Series column"
              prefix="Series"
              value={visualization.series ?? ''}
              options={[{ value: '', label: 'None' }, ...columnOptions(table, [visualization.series])]}
              onChange={(series) => draw({ ...visualization, series: series || null })}
              triggerClassName={trigger}
            />
            <SelectMenu
              ariaLabel="Mark"
              prefix="Mark"
              value={visualization.mark ?? 'line'}
              options={[
                { value: 'line', label: 'Line' },
                { value: 'bar', label: 'Stacked bar' },
              ]}
              onChange={(mark) => draw({ ...visualization, mark })}
              triggerClassName={trigger}
            />
          </>
        )}
        {visualization.type === 'stat' && (
          <SelectMenu
            ariaLabel="Value column"
            prefix="Value"
            value={visualization.y ?? ''}
            options={[{ value: '', label: 'Only column' }, ...columnOptions(table, [visualization.y])]}
            onChange={(y) => draw({ type: 'stat', y: y || null })}
            triggerClassName={trigger}
          />
        )}
        {visualization.type !== 'table' && (
          <label className="inline-flex items-center gap-1.5 text-[13px] text-[var(--muted)]">
            Unit
            <Input
              value={unit ?? ''}
              placeholder="None"
              onChange={(event) => onChart({ visualization, unit: event.currentTarget.value || null })}
              className="w-[90px] text-[13px]"
            />
          </label>
        )}
        {onSaveChart && (
          <Button type="button" disabled={incomplete} onClick={onSaveChart} className="ml-auto text-[13px]">
            <Save size={14} aria-hidden="true" />
            Save as chart
          </Button>
        )}
      </div>
      <div className="min-w-0 px-5 py-4 max-[740px]:px-3">
        {run?.error ? (
          <ProblemNotice problem={shownProblem(run.error)} />
        ) : incomplete ? (
          <Notice title="Choose the columns to draw" detail="A plot needs an X column and at least one Y column." />
        ) : execution ? (
          <OutcomeView
            title={title}
            outcome={execution.outcome}
            chart={chart}
            range={execution.range}
            timeZone={timeZone}
            onBrush={onBrush}
            height={240}
          />
        ) : run ? (
          <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
            Running…
          </p>
        ) : (
          <EmptyState title="Nothing has run yet" description="Run the query to draw its result." />
        )}
      </div>
    </>
  );
}

/* ── Details and profile ───────────────────────────────────────────────── */

function Details({
  execution,
  table,
  source,
  timeZone,
}: Pick<ResultsPaneProps, 'table' | 'source' | 'timeZone'> & { readonly execution: AnalyticsExecution }) {
  const { executed, range, bucket, outcome } = execution;
  const tables = executed ? tablesIn(executed.sql).map(fullName) : [];
  return (
    <div className="grid content-start gap-5 px-5 py-4 max-[740px]:px-3">
      <KeyValueList
        className="max-w-[860px] text-[13px]"
        items={[
          { label: 'Ran', value: source },
          { label: 'Outcome', value: outcome.state },
          { label: 'Tables named', value: tables.join(', ') || '—', mono: true },
          { label: 'Rows returned', value: table ? fmtNumber(table.rows.length) : '—' },
          { label: 'Truncated', value: table ? (table.truncated ? 'Yes' : 'No') : '—' },
          { label: 'Range', value: `${fmtTimestamp(range.from, timeZone)} → ${fmtTimestamp(range.to, timeZone)}` },
          { label: 'Bucket', value: bucket },
          ...(executed?.params ?? []).map((param, index) => ({
            label: `Parameter $${index + 1}`,
            value: param === null ? <Null /> : String(param),
            mono: true,
          })),
        ]}
      />
      {table && (
        <section aria-label="Returned columns">
          <h3 className="m-0 mb-2 text-[13px] font-semibold text-[var(--text)]">Columns</h3>
          <KeyValueList
            className="max-w-[860px] text-[13px]"
            items={table.columns.map(({ name, type }) => ({ label: name, value: type ?? '—', mono: true }))}
          />
        </section>
      )}
      {executed && <CodeBlock code={executed.sql} language="sql" label="SQL that ran" copyable />}
    </div>
  );
}

/** The execution as the server answered it, with the rows left to their own tab. */
function Profile({ execution, elapsedMs }: { readonly execution: AnalyticsExecution; readonly elapsedMs: number | undefined }) {
  const { outcome } = execution;
  const result = outcome.state === 'populated' ? outcome.result : null;
  const response =
    result !== null && typeof result === 'object' && 'rows' in result && Array.isArray(result.rows)
      ? { ...execution, outcome: { ...outcome, result: { ...result, rows: `${result.rows.length} rows, shown in Results` } } }
      : execution;
  return (
    <div className="grid content-start gap-3 px-5 py-4 max-[740px]:px-3">
      <p className="m-0 text-[13px] text-[var(--muted)]">
        {elapsedMs !== undefined && `Answered in ${fmtNumber(Math.round(elapsedMs))} ms, measured in this browser. `}
        The server returns no query plan or stage timings for this run.
      </p>
      <CodeBlock code={JSON.stringify(response, null, 2)} language="json" label="Execution response" copyable maxHeight="max-h-none" />
    </div>
  );
}
