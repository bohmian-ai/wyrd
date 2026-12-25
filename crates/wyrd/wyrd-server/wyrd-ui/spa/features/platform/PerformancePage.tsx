/**
 * How the Wyrd servers are running: the fleet, then memory, verification,
 * Bifrost and Gateway, from the metrics and traces the servers already emit.
 *
 * The telemetry status is read first and decides what follows. A configured
 * metrics backend is read in one batch per view, and a subsystem's slowest
 * traces in one search beside it. Choosing a replica, returning from one and
 * the page's own refresh read metrics alone. Nothing here reads a workspace.
 */
import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { TimelineChart, fmtClock } from '@spa/components/Charts';
import {
  EmptyState,
  LINK,
  MONO,
  Notice,
  ProblemNotice,
  SelectMenu,
  StatusBadge,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  MetricPanel,
  MetricSeries,
  MetricsQueryResponse,
  PanelSeries,
  TelemetryStatus,
  TraceSearchResponse,
} from '@spa/generated/contracts';
import { fmtBytes, fmtCode, fmtNumber } from '@spa/lib/format';
import { PLATFORM_PERFORMANCE, platformKeys } from '@spa/lib/platform';
import { SERIES_COLORS } from '@spa/lib/plot';
import { isWithdrawn } from '@spa/lib/problems';
import { rowClock } from '@spa/lib/time';
import { fmtSpanTime } from '@spa/features/trace/SpanInspector';
import { ReadProblem, ShellSlot, type Read } from './PlatformShell';
import {
  TRACE_SUBSYSTEM,
  latestValue,
  linePlot,
  metricsOptions,
  panelOutcome,
  panelSeries,
  slowestTracesOptions,
  telemetryStatusOptions,
  type Line,
} from './performance';
import { RANGES, SECTIONS, parsePerformanceSearch, type PerformanceSearch, type Section } from './performance-search';

const GIB = 2 ** 30;
const GRID = 'grid gap-4 min-[1040px]:grid-cols-2';
const NOTE = 'm-0 px-4 py-6 text-[13px] text-[var(--muted)]';
const ALL = 'All replicas';

/** Where a trace was opened from, so returning to that view shows the same rows. */
let leftAt: { readonly view: string; readonly top: number } | undefined;

export default function PerformancePage() {
  const search = parsePerformanceSearch(useSearch({ strict: false }));
  const navigate = useNavigate();
  const client = useQueryClient();
  const { section = 'overview', range = '6h', replica } = search;
  const view = `${section} ${range}`;
  const root = useRef<HTMLDivElement>(null);

  const status = useQuery(telemetryStatusOptions(section, range));
  /** Whether this view's own status answer permits reading further. */
  const ready = status.isSuccess && !status.isPlaceholderData && !status.isFetching;
  const configured = status.data !== undefined && status.data.metrics !== 'unconfigured';
  const traced = status.data?.traces.state === 'available';
  const metrics = useQuery({ ...metricsOptions(section, range, replica), enabled: ready && configured });
  const traces = useQuery({
    ...slowestTracesOptions(section, range),
    enabled: ready && traced && TRACE_SUBSYSTEM[section] !== undefined,
  });

  // Another replica's answer still holds the fleet, so its rows stay while this replica's lines are read.
  const [kept, setKept] = useState<{ readonly view: string; readonly answer: MetricsQueryResponse }>();
  // One permission covers every telemetry read: the client has dropped the others' answers, and this page its own copy.
  const refused = [status, metrics, traces].find(({ error }) => isWithdrawn(error));
  if (refused ? kept : metrics.data && metrics.data !== kept?.answer) {
    setKept(refused || !metrics.data ? undefined : { view, answer: metrics.data });
  }
  const known = metrics.data ?? kept?.answer;
  const answer = metrics.data ?? (kept?.view === view ? known : undefined);
  const replicas = replicaNames(panelSeries(panelOutcome(known, 'fleet_replicas', undefined)));
  const fleet = panelSeries(panelOutcome(answer, 'fleet_replicas', undefined));

  useLayoutEffect(() => {
    if (leftAt?.view === view) root.current?.closest('main')?.scrollTo({ top: leftAt.top });
    leftAt = undefined;
  }, []);

  if (refused) {
    return (
      <div className="mx-auto w-full max-w-[1500px] px-4 pt-[22px] pb-6 sm:px-[30px]">
        <h1 className="m-0 mb-4 text-[24px] font-semibold tracking-[-0.035em]">Performance</h1>
        <ReadProblem
          read={{
            error: refused.error,
            isFetching: refused.isFetching,
            // Everything starts over from the status, which again decides what follows.
            refetch: () => client.resetQueries({ queryKey: platformKeys.telemetry }),
          }}
        />
      </div>
    );
  }

  const change = (patch: PerformanceSearch) =>
    void navigate({ to: PLATFORM_PERFORMANCE, search: { ...search, ...patch } as never, resetScroll: false });
  const rangeLabel = RANGES.find(({ value }) => value === range)?.label ?? '';
  const board: Board = {
    answer,
    waiting: metrics.isPending,
    replica,
    replicas,
    rangeLabel,
    choose: (name) => change({ replica: name === replica ? undefined : name }),
  };

  return (
    <div ref={root} className="mx-auto w-full max-w-[1500px] px-4 pt-[22px] pb-6 sm:px-[30px]">
      <header className="mb-2 flex min-h-8 flex-wrap items-center justify-between gap-3">
        <h1 className="m-0 text-[24px] font-semibold tracking-[-0.035em]">Performance</h1>
        <div className="flex flex-wrap items-center gap-2.5">
          {configured && (
            <SelectMenu
              ariaLabel="Replica"
              align="end"
              value={replica ?? ''}
              onChange={(name) => change({ replica: name || undefined })}
              options={[
                { value: '', label: ALL },
                ...(replica === undefined || replicas.includes(replica) ? replicas : [...replicas, replica]).map((name) => ({
                  value: name,
                  label: name,
                })),
              ]}
            />
          )}
          {(configured || traced) && (
            <SelectMenu ariaLabel="Range" align="end" value={range} onChange={(value) => change({ range: value })} options={RANGES} />
          )}
        </div>
      </header>
      {(configured || traced) && (
        <Tabs
          aria-label="Performance sections"
          className="mb-4 gap-[22px]"
          tabs={SECTIONS}
          value={section}
          onChange={(id) => change({ section: id })}
        />
      )}
      {!status.data && !status.error && (
        <p role="status" className={NOTE}>
          Reading telemetry status…
        </p>
      )}
      <ReadProblem read={status} />
      {status.data && (
        <div className="grid min-w-0 gap-4">
          {!configured && (
            <EmptyState
              className="rounded-[8px] border border-[var(--border)]"
              title="No telemetry history is configured"
              description="Charts read history from the Prometheus-compatible backend that scrapes these servers. Name that backend in the server configuration to see them here."
            />
          )}
          {configured && (
            <>
              {metrics.error && <ReadProblem read={metrics} />}
              {fleet && <Freshness fleet={fleet} readAt={metrics.dataUpdatedAt || Date.now()} failing={metrics.isError} />}
              {(answer || !metrics.error) && <SectionBoard section={section} board={board} />}
              {answer && (
                <ShellSlot at="footer">
                  {interval(answer.step_seconds)}
                  <span className="px-3">·</span>
                  UTC
                </ShellSlot>
              )}
            </>
          )}
          {TRACE_SUBSYSTEM[section] !== undefined && (
            <SlowestTraces
              state={status.data.traces.state}
              read={traces}
              answer={traces.data}
              search={search}
              scope={`${section === 'memory' ? 'All subsystems' : (SECTIONS.find(({ id }) => id === section)?.label ?? '')} · ${ALL} · ${rangeLabel}`}
              onOpen={() => {
                leftAt = { view, top: root.current?.closest('main')?.scrollTop ?? 0 };
              }}
            />
          )}
        </div>
      )}
    </div>
  );
}

/** The chart resolution in words → "10 min intervals". */
const interval = (seconds: number) => (seconds % 3600 === 0 ? `${seconds / 3600} h intervals` : `${fmtNumber(seconds / 60)} min intervals`);

const replicaNames = (fleet: PanelSeries | undefined) =>
  [...new Set(fleet?.series.flatMap(({ labels }) => (labels.replica ? [labels.replica] : [])))].sort();

/** Whether the newest sample is current, in the header and, when it is not, above the charts. */
function Freshness({ fleet, readAt, failing }: { fleet: PanelSeries; readAt: number; failing: boolean }) {
  const latest = fleet.latest_sample ? Date.parse(fleet.latest_sample) : null;
  const minutes = latest === null ? 0 : Math.round((readAt - latest) / 60_000);
  const live = fleet.freshness === 'live' && !failing;
  return (
    <>
      <ShellSlot at="header">
        <span
          className={cn('inline-flex items-center gap-1.5 text-[13px] font-semibold', live ? 'text-[var(--ok-text)]' : 'text-[var(--warn-text)]')}
        >
          <span aria-hidden="true" className="h-[7px] w-[7px] rounded-full bg-current" />
          {failing ? 'Not updating' : live ? 'Live' : latest === null ? 'No samples' : 'Stale'}
        </span>
        {latest !== null && <span className="text-[13px] whitespace-nowrap text-[var(--muted)] max-sm:hidden">{fmtClock(latest, 'utc')}</span>}
      </ShellSlot>
      {fleet.freshness === 'stale' && (
        <Notice
          tone="warn"
          title={`No new samples for ${fmtNumber(minutes)} minutes`}
          detail="Charts end at the last sample. The gap is missing data, not zero."
        />
      )}
    </>
  );
}

/* ── Panels ────────────────────────────────────────────────────────────── */

/** What every panel of a section draws from. */
interface Board {
  readonly answer: MetricsQueryResponse | undefined;
  readonly waiting: boolean;
  readonly replica: string | undefined;
  readonly replicas: readonly string[];
  readonly rangeLabel: string;
  readonly choose: (replica: string) => void;
}

function Panel({ title, aside, className, children }: { title: ReactNode; aside?: ReactNode; className?: string; children: ReactNode }) {
  return (
    <section className={cn('min-w-0 overflow-hidden rounded-[8px] border border-[var(--border)]', className)}>
      <header className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 px-4 pt-3 pb-2">
        <h2 className="m-0 text-[15px] font-semibold tracking-[-0.02em]">{title}</h2>
        <span className="text-[12px] text-[var(--muted)]">{aside}</span>
      </header>
      {children}
    </section>
  );
}

/** One panel's series drawn by `children`, or why there are none. */
function Served({
  board,
  panel,
  scoped = true,
  height,
  children,
}: {
  board: Board;
  panel: MetricPanel;
  scoped?: boolean;
  height?: number;
  children: (series: PanelSeries, answer: MetricsQueryResponse) => ReactNode;
}) {
  const outcome = panelOutcome(board.answer, panel, scoped ? board.replica : undefined);
  const series = panelSeries(outcome);
  if (board.answer && series) {
    return (
      <>
        {children(series, board.answer)}
        {series.truncated && <p className="m-0 px-4 pb-3 text-[12px] text-[var(--muted)]">More series than this panel shows.</p>}
      </>
    );
  }
  return (
    <div className="grid content-center px-4 pb-3" style={{ minHeight: height }}>
      {outcome && 'problem' in outcome ? (
        <ProblemNotice problem={outcome.problem} />
      ) : (
        <p role="status" className="m-0 text-center text-[13px] text-[var(--muted)]">
          {board.waiting ? 'Reading…' : 'Not read'}
        </p>
      )}
    </div>
  );
}

type Lines = (series: readonly MetricSeries[], board: Board) => Line[];

/** A replica keeps its color in every chart and in the fleet's rows. */
const colorOf = (board: Board, name: string | undefined) => Math.max(0, board.replicas.indexOf(name ?? ''));

const perReplica: Lines = (series, board) =>
  series.map((each) => ({ label: each.labels.replica ?? ALL, series: each, color: colorOf(board, each.labels.replica) }));

/** Active runs by replica, then everything queued, which belongs to none of them. */
const work: Lines = (series, board) => [
  ...perReplica(series.filter(({ labels }) => labels.status !== 'queued'), board),
  ...series.filter(({ labels }) => labels.status === 'queued').map((each) => ({ label: 'Queued', series: each, color: 'muted' as const })),
];

/** p95 for every replica, or p50 and p95 for the selected one. */
const quantiles: Lines = (series, board) =>
  series.map((each, index) => {
    const quantile = `p${Number(each.labels.quantile) * 100}`;
    return board.replica === undefined
      ? { label: `${each.labels.replica ?? ALL} ${quantile}`, series: each, color: colorOf(board, each.labels.replica) }
      : { label: quantile, series: each, color: index };
  });

/** One line per value of `key`; a known value keeps its place and color whatever else is served. */
const labelled =
  (key: string, names: Readonly<Record<string, string>>): Lines =>
  (series) => {
    const known = Object.keys(names);
    const others = series.map(({ labels }) => labels[key]).filter((value) => !known.includes(value));
    const order = [...known, ...others];
    return series
      .map((each) => ({
        label: names[each.labels[key]] ?? fmtCode(each.labels[key] ?? 'all'),
        series: each,
        color: order.indexOf(each.labels[key]),
      }))
      .sort((a, b) => a.color - b.color);
  };

const single =
  (label: string, color = 0): Lines =>
  (series) =>
    series.map((each) => ({ label, series: each, color }));

function Chart({
  board,
  title,
  unit,
  panel,
  lines,
  scale,
  height = 100,
  absent,
  className,
}: {
  board: Board;
  title: string;
  unit: string;
  panel: MetricPanel;
  lines: Lines;
  scale?: number;
  height?: number;
  /** What it means that the backend holds no such series. */
  absent?: string;
  className?: string;
}) {
  return (
    <Panel title={title} aside={unit} className={className}>
      <Served board={board} panel={panel} height={height + 48}>
        {({ series }, answer) => {
          const drawn = lines(series, board);
          return absent && drawn.length === 0 ? (
            <EmptyState title={absent} className="py-8" />
          ) : (
            <div className="px-4 pb-2.5">
              <TimelineChart
                plot={linePlot(answer, drawn, scale)}
                colors={drawn.map(({ color }) => (color === 'muted' ? 'var(--muted)' : SERIES_COLORS[color % SERIES_COLORS.length]))}
                height={height}
                ariaLabel={title}
                timeZone="utc"
              />
            </div>
          );
        }}
      </Served>
    </Panel>
  );
}

function Bar({ share, className }: { share: number; className?: string }) {
  return (
    <span
      aria-hidden="true"
      className={cn('mr-2.5 inline-block h-1.5 w-[78px] overflow-hidden rounded-[3px] bg-[var(--declare-soft)] align-middle', className)}
    >
      <span className="block h-full bg-[var(--declare)] opacity-70" style={{ width: `${Math.max(0, Math.min(1, share)) * 100}%` }} />
    </span>
  );
}

/** A panel's in-range totals or pools over every replica, one row each, under the charts. */
function Breakdown({
  board,
  title,
  panel,
  fields,
  empty,
  row,
}: {
  board: Board;
  title: string;
  panel: MetricPanel;
  /** Column headings; the first names the row and `Metric` its source. */
  fields: readonly string[];
  empty: string;
  row: (series: MetricSeries, most: number) => readonly ReactNode[];
}) {
  return (
    <Panel title={title} aside={board.replica === undefined ? board.rangeLabel : `${ALL} · ${board.rangeLabel}`}>
      <Served board={board} panel={panel} scoped={false} height={76}>
        {({ series }) => {
          const most = Math.max(1, ...series.map((each) => latestValue(each) ?? 0));
          return series.length === 0 ? (
            <p className={NOTE}>{empty}</p>
          ) : (
            <Table aria-label={title}>
              <TableHead>
                <tr>
                  {fields.map((field, at) => (
                    <TableHeaderCell key={field} className={cn('px-4', at > 0 && field !== 'Metric' ? 'text-right' : 'text-left')}>
                      {field}
                    </TableHeaderCell>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {series.map((each) => {
                  const cells = row(each, most);
                  return (
                    <TableRow key={JSON.stringify(each.labels)}>
                      {cells.map((cell, at) => (
                        <TableCell
                          key={fields[at]}
                          className={cn(
                            'px-4 whitespace-nowrap tabular-nums',
                            fields[at] === 'Metric' ? cn(MONO, 'text-[12px] text-[var(--muted)]') : at > 0 && 'text-right',
                          )}
                        >
                          {cell}
                        </TableCell>
                      ))}
                    </TableRow>
                  );
                })}
              </tbody>
            </Table>
          );
        }}
      </Served>
    </Panel>
  );
}

/** An in-range total beside its share of the largest one. */
function total(series: MetricSeries, most: number): ReactNode {
  const value = latestValue(series);
  return value === null ? (
    '—'
  ) : (
    <>
      <Bar share={value / most} />
      {fmtNumber(Math.round(value))}
    </>
  );
}

const bytes = (value: number | null) => (value === null ? '—' : fmtBytes(value));
const rate = (value: number | null) => (value === null ? '—' : fmtNumber(Math.round(value * 100) / 100));

/* ── Sections ──────────────────────────────────────────────────────────── */

const OPERATIONS = { query: 'Queries', write: 'Writes' };
const OUTCOMES = { succeeded: 'Succeeded', failed: 'Failed', cancelled: 'Cancelled' };

/** Each memory pool's name and the gauge it is read from. */
const POOLS: Readonly<Record<string, readonly [string, string] | undefined>> = {
  memtable: ['Active memtable', 'bifrost_scribe_active_memtable_bytes'],
  immutable_memtable: ['Immutable memtable', 'bifrost_scribe_immutable_memtable_bytes'],
  staging: ['Staging, live', 'bifrost_scribe_staging_live_bytes'],
  resources: ['Bifrost resources', 'bifrost_resource_current_bytes'],
};

function SectionBoard({ section, board }: { section: Section; board: Board }) {
  switch (section) {
    case 'overview':
      return (
        <>
          <Fleet board={board} />
          <div className={GRID}>
            <Chart board={board} title="Managed memory" unit="GiB" panel="managed_memory" lines={perReplica} scale={GIB} />
            <Chart board={board} title="Verification runs" unit="runs" panel="verification_work" lines={work} />
            <Chart board={board} title="Bifrost requests" unit="requests / s" panel="bifrost_requests" lines={labelled('operation', OPERATIONS)} />
            <Chart board={board} title="Gateway calls" unit="calls / s" panel="gateway_requests" lines={labelled('outcome', OUTCOMES)} />
          </div>
        </>
      );
    case 'memory': {
      const peaks = panelSeries(panelOutcome(board.answer, 'memory_pool_peaks', undefined));
      return (
        <>
          <div className={GRID}>
            <Chart board={board} title="Managed memory in use" unit="GiB" panel="managed_memory" lines={perReplica} scale={GIB} />
            <Chart board={board} title="Memory pressure" unit="refusals / s" panel="memory_pressure" lines={single('Acquisitions refused', 3)} />
            <Chart
              board={board}
              title="Process memory"
              unit="resident GiB"
              panel="process_memory"
              lines={perReplica}
              scale={GIB}
              absent="Process metrics are not collected"
            />
            <Chart
              board={board}
              title="Process CPU"
              unit="cores"
              panel="process_cpu"
              lines={perReplica}
              absent="Process metrics are not collected"
            />
          </div>
          <Breakdown
            board={board}
            title="Where memory is held"
            panel="memory_pools"
            fields={['Pool', 'Now', 'Peak in range', 'Metric']}
            empty="No pool reported in this range."
            row={(series) => {
              const { pool } = series.labels;
              const [name, metric] = POOLS[pool] ?? [fmtCode(pool), ''];
              return [name, bytes(latestValue(series)), bytes(latestValue(peaks?.series.find(({ labels }) => labels.pool === pool))), metric];
            }}
          />
        </>
      );
    }
    case 'verification':
      return (
        <>
          <div className={GRID}>
            <Chart board={board} title="Queued and active runs" unit="runs" panel="verification_work" lines={work} />
            <Chart board={board} title="Run duration" unit="seconds" panel="verification_duration" lines={quantiles} />
            <Chart
              board={board}
              title="Run attempts"
              unit="attempts / s"
              panel="verification_attempts"
              lines={single('Attempts')}
              className="min-[1040px]:col-span-2"
            />
          </div>
          <Breakdown
            board={board}
            title="Unsuccessful runs"
            panel="verification_failures"
            fields={['Outcome', 'Runs']}
            empty="No unsuccessful runs in this range."
            row={(series, most) => [fmtCode(series.labels.outcome), total(series, most)]}
          />
        </>
      );
    case 'bifrost':
      return (
        <>
          <div className={GRID}>
            <Chart board={board} title="Gate requests" unit="requests / s" panel="bifrost_requests" lines={labelled('operation', OPERATIONS)} />
            <Chart board={board} title="Gate request duration" unit="seconds" panel="bifrost_duration" lines={quantiles} />
            <Chart board={board} title="Publication latency" unit="seconds" panel="bifrost_publication" lines={quantiles} />
            <Chart board={board} title="Maintenance" unit="tasks" panel="bifrost_maintenance" lines={single('Active maintenance tasks')} />
          </div>
          <Breakdown
            board={board}
            title="Refusals and failures"
            panel="bifrost_refusals"
            fields={['Reason', 'Count', 'Metric']}
            empty="No refusals or failures in this range."
            row={(series, most) => {
              const { reason } = series.labels;
              return reason === 'maintenance_failure'
                ? ['Maintenance task failures', total(series, most), 'bifrost_forge_task_failures_total']
                : [fmtCode(reason), total(series, most), 'bifrost_gate_rejections_total'];
            }}
          />
        </>
      );
    case 'gateway':
      return (
        <>
          <div className={GRID}>
            <Chart board={board} title="Calls by outcome" unit="calls / s" panel="gateway_requests" lines={labelled('outcome', OUTCOMES)} height={168} />
            <Chart board={board} title="Call duration" unit="seconds" panel="gateway_duration" lines={quantiles} height={168} />
          </div>
          <Breakdown
            board={board}
            title="Failures by adapter"
            panel="gateway_failures"
            fields={['Adapter or step', 'Failures', 'Metric']}
            empty="No failures in this range."
            row={(series, most) =>
              series.labels.class === 'credential'
                ? ['Credential resolution', total(series, most), 'wyrd_gateway_secret_resolution_failures_total']
                : [fmtCode(series.labels.class), total(series, most), 'wyrd_gateway_provider_failures_total']
            }
          />
        </>
      );
  }
}

/** Every replica at its newest sample, whichever one the charts follow. */
function Fleet({ board }: { board: Board }) {
  const newest = (panel: MetricPanel, name: string) =>
    latestValue(
      panelSeries(panelOutcome(board.answer, panel, undefined))?.series.find(
        ({ labels }) => labels.replica === name && labels.status !== 'queued',
      ),
    );
  const latest = panelSeries(panelOutcome(board.answer, 'fleet_replicas', undefined))?.latest_sample;
  return (
    <Panel
      title={
        <>
          Replicas
          {board.answer && <span className="pl-3 font-normal text-[var(--muted)]">{board.replicas.length}</span>}
        </>
      }
      aside={latest && `Latest sample · ${fmtClock(Date.parse(latest), 'utc')}`}
    >
      <Served board={board} panel="fleet_replicas" scoped={false} height={100}>
        {() =>
          board.replicas.length === 0 ? (
            <p className={NOTE}>No replica was scraped in this range.</p>
          ) : (
            <Table aria-label="Replicas">
              <TableHead>
                <tr>
                  <TableHeaderCell className="px-4 text-left">Replica</TableHeaderCell>
                  {['Managed memory', 'Active runs', 'Bifrost requests / s', 'Gateway calls / s'].map((field) => (
                    <TableHeaderCell key={field} className="px-4 text-right">
                      {field}
                    </TableHeaderCell>
                  ))}
                </tr>
              </TableHead>
              <tbody className="tabular-nums">
                {board.replicas.map((name) => {
                  const [used, capacity] = [newest('managed_memory', name), newest('managed_memory_capacity', name)];
                  const runs = newest('verification_work', name);
                  return (
                    <TableRow key={name} selected={name === board.replica}>
                      <TableCell className="px-4 whitespace-nowrap">
                        <button
                          type="button"
                          aria-pressed={name === board.replica}
                          onClick={() => board.choose(name)}
                          className={cn(LINK, MONO, 'inline-flex cursor-pointer items-center gap-2.5 border-0 bg-transparent p-0', name !== board.replica && 'text-[var(--text)]')}
                        >
                          <span
                            aria-hidden="true"
                            className="h-[7px] w-[7px] rounded-full"
                            style={{ backgroundColor: SERIES_COLORS[colorOf(board, name) % SERIES_COLORS.length] }}
                          />
                          {name}
                        </button>
                      </TableCell>
                      <TableCell className="px-4 text-right whitespace-nowrap">
                        {used !== null && capacity !== null && <Bar share={used / capacity} className="bg-[var(--border)]" />}
                        {bytes(used)} <span className="text-[13px] text-[var(--muted)]">/ {bytes(capacity)}</span>
                      </TableCell>
                      <TableCell className="px-4 text-right">{runs === null ? '—' : fmtNumber(runs)}</TableCell>
                      <TableCell className="px-4 text-right">{rate(newest('bifrost_requests_by_replica', name))}</TableCell>
                      <TableCell className="px-4 text-right">{rate(newest('gateway_requests_by_replica', name))}</TableCell>
                    </TableRow>
                  );
                })}
              </tbody>
            </Table>
          )
        }
      </Served>
    </Panel>
  );
}

/* ── Slowest traces ────────────────────────────────────────────────────── */

/** The longest server traces of a subsystem. Each opens in this console, never in a workspace. */
function SlowestTraces({
  state,
  read,
  answer,
  search,
  scope,
  onOpen,
}: {
  state: TelemetryStatus['traces']['state'];
  read: Read;
  answer: TraceSearchResponse | undefined;
  search: PerformanceSearch;
  scope: string;
  onOpen: () => void;
}) {
  const clock = answer && rowClock(answer, 'utc');
  const longest = answer?.traces[0]?.duration_ns ?? 1;
  return (
    <Panel title="Slowest sampled traces" aside={scope}>
      <p className="m-0 px-4 pb-3 text-[12px] text-[var(--muted)]">
        Ranked by the duration of the first retained server span. Times are UTC.
      </p>
      {state !== 'available' ? (
        <p className={NOTE}>
          {state === 'unconfigured' ? 'These servers do not collect their own traces.' : 'Trace collection is unavailable on this server.'}
        </p>
      ) : read.error ? (
        <div className="px-4">
          <ReadProblem read={read} />
        </div>
      ) : !answer || !clock ? (
        <p role="status" className={NOTE}>
          Reading traces…
        </p>
      ) : answer.traces.length === 0 ? (
        <p className={NOTE}>No sampled traces in this range.</p>
      ) : (
        <Table aria-label="Slowest sampled traces">
          <TableHead>
            <tr>
              {['Operation', 'Replica', 'Started', 'Outcome', 'Duration ↓'].map((field) => (
                <TableHeaderCell key={field} className="px-4 text-left">
                  {field}
                </TableHeaderCell>
              ))}
              <TableHeaderCell className="px-4 text-right">Trace ID</TableHeaderCell>
            </tr>
          </TableHead>
          <tbody className="whitespace-nowrap tabular-nums">
            {answer.traces.map((trace) => (
              <TableRow key={trace.trace_id}>
                <TableCell className="px-4">
                  <Link
                    to={`${PLATFORM_PERFORMANCE}/traces/${encodeURIComponent(trace.trace_id)}` as never}
                    search={search as never}
                    onClick={onOpen}
                    className={cn(LINK, MONO)}
                  >
                    {trace.operation}
                  </Link>
                </TableCell>
                <TableCell className={cn('px-4', MONO)}>{trace.replica}</TableCell>
                <TableCell className="px-4">{clock.format(new Date(trace.start_time))}</TableCell>
                <TableCell className="px-4">
                  <StatusBadge tone={trace.outcome === 'error' ? 'danger' : 'ok'}>{trace.outcome === 'error' ? 'Error' : 'OK'}</StatusBadge>
                </TableCell>
                <TableCell className="px-4 font-semibold">
                  <Bar share={trace.duration_ns / longest} />
                  {fmtSpanTime(trace.duration_ns / 1_000_000)}
                </TableCell>
                <TableCell className={cn('px-4 text-right', MONO)} title={trace.trace_id}>
                  {trace.trace_id.slice(0, 12)}…
                </TableCell>
              </TableRow>
            ))}
          </tbody>
        </Table>
      )}
    </Panel>
  );
}
