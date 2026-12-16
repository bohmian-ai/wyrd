import { Suspense, useEffect, useMemo, useRef, type ReactNode } from 'react';
import { Await, Link, useFetcher, useLoaderData, useLocation, useNavigate, type LoaderFunctionArgs } from 'react-router';
import {
  DEFAULT_RANGE,
  RANGES,
  SECTIONS,
  TRACE_SUBSYSTEM,
  fmt,
  latestValue,
  onTimes,
  panelKey,
  panelReads,
  sampleTimes,
  type MetricsBatch,
  type MetricsResponse,
  type Panel,
  type Range,
  type Read,
  type Section as PerfSection,
  type TelemetryStatus,
  type TraceSummary,
} from '$lib/performance';
import type { PlatformSession } from '$lib/server/auth/platform-sessions';
import { refuse } from '$lib/server/auth/browser-sessions';
import { safeProblem, upstreamProblem, type WyrdProblem } from '$lib/server/problem';
import { Crumbs } from '~/components/Crumbs';
import { Seg } from '~/components/observe/Console';
import { ConsoleProblem } from '~/components/platform/console';
import { BODY, DataTable, LINK, MONO, NUM, TD } from '~/components/repositories/parts';
import { FOOT, Pill, SELECTED } from '~/components/settings/parts';
import { SeriesChart, type Series } from '~/components/settings/SeriesChart';
import { EmptyState, Notice, PageHeader, Section, Select, Tabs, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { consoleRead } from '~/server/platform';

/** Slowest traces per section. */
const TRACE_LIMIT = 5;
/** A visible page rereads its metrics every 15 seconds; a hidden one waits and rereads as soon as it is shown again. */
const REFRESH_MS = 15_000;

type Traces = Read<{ traces: TraceSummary[] }>;
/** One metrics read of a section, range and replica: every panel the section shows, keyed by `panelKey`. */
type Metrics = { view: string; panels: Record<string, Read<MetricsResponse>>; now: string };

/**
 * One metrics read carrying every panel the section shows, each once, over
 * one window. A failed panel takes its own place, a failed read every panel's.
 */
async function readMetrics(session: PlatformSession, section: PerfSection, range: Range, replica: string | null, signal: AbortSignal): Promise<Metrics['panels']> {
  const reads = panelReads(section, replica);
  const to = new Date();
  const from = new Date(to.getTime() - RANGES[range].seconds * 1000);
  const response = await session.api(
    'POST',
    '/telemetry/metrics/query',
    { panels: reads.map(({ panel, scoped }) => ({ panel, ...(scoped && replica ? { replica } : {}) })), from: from.toISOString(), to: to.toISOString(), step_seconds: RANGES[range].step },
    signal
  );
  const batch: Read<MetricsBatch> = response.ok ? { ok: true, data: (await response.json()) as MetricsBatch } : { ok: false, problem: await upstreamProblem(response) };
  return Object.fromEntries(
    reads.map(({ panel, scoped }, index): [string, Read<MetricsResponse>] => {
      if (!batch.ok) return [panelKey(panel, scoped), batch];
      const { from, to, step_seconds, panels } = batch.data;
      const outcome = panels[index].outcome;
      return [panelKey(panel, scoped), 'problem' in outcome ? { ok: false, problem: outcome.problem } : { ok: true, data: { ...outcome.series, panel, from, to, step_seconds } }];
    })
  );
}

/**
 * One section of Performance at one range and replica. Opening it, or
 * changing the section or range, reads the telemetry status, the section's
 * metrics and its slowest recent traces, which stream so the page never
 * waits on the search. A replica change and the page's 15-second refresh ask
 * with `only=metrics` and cost the one metrics read: they repeat neither the
 * status read nor the trace search.
 */
export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, async (session, url) => {
    const signal = args.request.signal;
    const param = url.searchParams;
    const section: PerfSection = SECTIONS.find(([key]) => key === param.get('section'))?.[0] ?? 'overview';
    const range: Range = (Object.keys(RANGES) as Range[]).find((key) => key === param.get('range')) ?? DEFAULT_RANGE;
    const replica = param.get('replica') || null;
    const view = `${section}|${range}|${replica ?? ''}`;
    const page = { section, range, replica, denied: null as WyrdProblem | null, status: null as TelemetryStatus | null, traces: null as Promise<Traces> | null };
    const metrics = async (): Promise<Metrics> => ({ view, panels: await readMetrics(session, section, range, replica, signal), now: new Date().toISOString() });
    if (param.get('only') === 'metrics') return { ...page, metrics: await metrics() };

    const answer = await session.api('GET', '/telemetry/status', undefined, signal);
    const none: Metrics = { view, panels: {}, now: new Date().toISOString() };
    if (answer.status === 403) return { ...page, denied: await upstreamProblem(answer), metrics: none };
    if (!answer.ok) await refuse(answer);
    const status = (await answer.json()) as TelemetryStatus;

    const subsystem = TRACE_SUBSYSTEM[section];
    let traces: Promise<Traces> | null = null;
    if (subsystem !== undefined && status.traces.state === 'available') {
      const to = new Date();
      const from = new Date(to.getTime() - RANGES[range].seconds * 1000);
      // Not awaited: the answer streams, so the metrics read starts without waiting on the search.
      traces = session
        .api('POST', '/telemetry/traces/search', { from: from.toISOString(), to: to.toISOString(), order: 'slowest', limit: TRACE_LIMIT, ...(subsystem ? { subsystem } : {}) }, signal)
        .then(async (response): Promise<Traces> => (response.ok ? { ok: true, data: (await response.json()) as { traces: TraceSummary[] } } : { ok: false, problem: await upstreamProblem(response) }))
        .catch((cause: unknown): Traces => ({ ok: false, problem: safeProblem(cause) }));
    }
    return { ...page, status, traces, metrics: status.metrics === 'unconfigured' ? none : await metrics() };
  });
}

/**
 * A navigation that changes only the replica reruns no loader: the status and
 * slowest traces stay, and the page reads that replica's metrics alone through
 * its metrics-only read. Section, range, identity and form changes read again.
 */
export const shouldRevalidate = exceptParams('replica');

/** A served series' label, by the panel's closed dimension. */
const OPERATIONS: Record<string, string> = { write: 'Writes', query: 'Queries' };
const POOLS: Record<string, [string, string]> = {
  memtable: ['Active memtable', 'bifrost_scribe_active_memtable_bytes'],
  immutable_memtable: ['Immutable memtable', 'bifrost_scribe_immutable_memtable_bytes'],
  staging: ['Staging, live', 'bifrost_scribe_staging_live_bytes'],
  resources: ['Bifrost resources', 'bifrost_resource_current_bytes'],
};
const REFUSALS: Record<string, string> = { maintenance_failure: 'Maintenance task failures' };
const UNKNOWN = '—';
const GRID = 'grid grid-cols-[repeat(auto-fit,minmax(min(440px,100%),1fr))] gap-4';
const MUTED_CELL = cn(TD, 'text-[var(--muted)]');
const SOURCE = cn(TD, MONO, 'text-[var(--muted)]');

/** One panel as a chart: its served lines, the problem in their place, or what its absence means. `foot` names the metric it reads. */
function Chart({
  title,
  sub,
  response,
  lines,
  x,
  xFormat,
  yFormat,
  unit,
  metric,
  height = 220,
  threshold = null,
  absent,
}: {
  title: string;
  sub: string;
  response: Read<MetricsResponse> | undefined;
  lines: (response: MetricsResponse) => Series[];
  x: readonly number[];
  xFormat: (ms: number) => string;
  yFormat: (value: number) => string;
  unit: string;
  metric: string;
  height?: number;
  threshold?: { value: number; label: string } | null;
  absent?: string;
}) {
  // `lines` reads only the response and the shared sample times, so the series are rebuilt when either changes.
  const series = useMemo(() => (response?.ok ? lines(response.data) : []), [response, x]);
  return (
    <Section title={title} description={sub} padded={false} className="min-w-0">
      <div className="px-4 py-3">
        {!response ? (
          <EmptyState title={`Loading ${title.toLowerCase()}`} />
        ) : !response.ok ? (
          <ConsoleProblem issue={response.problem} />
        ) : absent && response.data.series.length === 0 ? (
          <EmptyState title={absent} description={`This deployment's scrape does not carry ${metric}. Managed memory and capacity above come from Bifrost's own series.`} />
        ) : (
          <SeriesChart label={title} x={x} xFormat={xFormat} series={series} yFormat={yFormat} unit={unit} height={height} threshold={threshold} />
        )}
      </div>
      <p className={cn(FOOT, 'm-0 justify-start font-mono text-[11px] [overflow-wrap:anywhere]')}>
        <span>{metric}</span>
        {response?.ok && response.data.truncated && <span>More series than the panel shows</span>}
      </p>
    </Section>
  );
}

/** One panel as a table of its served series; `children` answers the rows, and `empty` is said when there are none. */
function Tally({
  title,
  sub,
  columns,
  right,
  response,
  empty,
  foot,
  children,
}: {
  title: string;
  sub: string;
  columns: readonly string[];
  right: readonly string[];
  response: Read<MetricsResponse> | undefined;
  empty: string;
  foot?: string;
  children: (response: MetricsResponse) => ReactNode[];
}) {
  const rows = response?.ok ? children(response.data) : [];
  return (
    <Section title={title} description={sub} padded={false} className="min-w-0">
      {response && !response.ok ? (
        <div className="p-4">
          <ConsoleProblem issue={response.problem} />
        </div>
      ) : (
        <DataTable label={title} columns={columns} right={right} className="min-w-[420px]">
          {rows.length ? (
            rows
          ) : (
            <tr>
              <td colSpan={columns.length} className={MUTED_CELL}>
                {response ? empty : 'Reading…'}
              </td>
            </tr>
          )}
        </DataTable>
      )}
      {foot && <p className={cn(FOOT, 'm-0 justify-start font-mono text-[11px]')}>{foot}</p>}
    </Section>
  );
}

/** A section's slowest recent traces; each opens in the platform console, never a workspace's Observe. */
function Traces({ status, traces }: { status: TelemetryStatus; traces: Promise<Traces> | null }) {
  const note = (text: ReactNode) => (
    <tr>
      <td colSpan={4} className={MUTED_CELL}>
        {text}
      </td>
    </tr>
  );
  return (
    <Section title="Slowest recent traces" padded={false}>
      <DataTable label="Slowest recent traces" columns={['Operation', 'Replica', 'Duration', 'Trace']} right={['Duration']}>
        {status.traces.state !== 'available' || !traces ? (
          note(status.traces.state === 'unconfigured' ? 'This server does not collect its own traces.' : 'Trace collection is unavailable on this server.')
        ) : (
          <Suspense fallback={note('Reading traces…')}>
            <Await resolve={traces}>
              {(read) =>
                !read.ok ? (
                  <tr>
                    <td colSpan={4} className={TD}>
                      <ConsoleProblem issue={read.problem} />
                    </td>
                  </tr>
                ) : read.data.traces.length === 0 ? (
                  note('No slow traces in this range.')
                ) : (
                  read.data.traces.map((trace) => (
                    <tr key={trace.trace_id}>
                      <td className={cn(TD, MONO, 'whitespace-nowrap')}>{trace.operation}</td>
                      <td className={cn(TD, MONO, 'whitespace-nowrap')}>{trace.replica}</td>
                      <td className={NUM}>{fmt.seconds(trace.duration_ns / 1e9)}</td>
                      <td className={TD}>
                        <Link className={cn(LINK, MONO)} to={`/platform/ui/traces/${encodeURIComponent(trace.trace_id)}`} data-testid="platform-trace">
                          {trace.trace_id}
                        </Link>
                      </td>
                    </tr>
                  ))
                )
              }
            </Await>
          </Suspense>
        )}
      </DataTable>
      <p className={cn(FOOT, 'm-0 justify-start')}>Traces open in the platform console and show platform spans only, without workspace records or payloads.</p>
    </Section>
  );
}

/**
 * Console → Performance: how the Wyrd servers are running, from the metrics
 * and traces they already emit. Section, range and replica live in the URL
 * and apply to every chart. Gauges and percentiles draw one line per replica;
 * counters are summed by the server. Every figure is a served value: the
 * latest point of a served series, or the server's own in-range total or peak.
 */
export default function PlatformPerformance() {
  const data = useLoaderData<typeof loader>();
  const { pathname, search } = useLocation();
  const navigate = useNavigate();
  const refresh = useFetcher<typeof loader>();
  const { section, range, status } = data;
  // The replica is the URL's: changing it reruns no loader, so the page data still names the one it first read.
  const replica = new URLSearchParams(search).get('replica') || null;
  const view = `${section}|${range}|${replica ?? ''}`;
  const charted = status !== null && status.metrics !== 'unconfigured';
  /** Whether the page's own read is of the shown view; otherwise the metrics-only read supplies it. */
  const loaded = data.metrics.view === view;
  /** Whether a metrics-only read is running, read by the tick, which outlives renders. */
  const reading = useRef(false);
  reading.current = refresh.state !== 'idle';
  /** The view and page read shown before: a view chosen since, without the page reading again, is read at once. */
  const shown = useRef({ view, now: data.metrics.now });

  useEffect(() => {
    const chosen = shown.current.view !== view && shown.current.now === data.metrics.now;
    shown.current = { view, now: data.metrics.now };
    if (!charted) return;
    const params = new URLSearchParams(search);
    params.set('only', 'metrics');
    const reread = () => void refresh.load(`${pathname}?${params}`);
    // Back to the page's own view rereads it too, as that read may be long stale; a newer load replaces any still running for an older view.
    if (chosen) reread();
    const tick = () => {
      if (document.visibilityState === 'visible' && !reading.current) reread();
    };
    const timer = setInterval(tick, REFRESH_MS);
    document.addEventListener('visibilitychange', tick);
    return () => {
      clearInterval(timer);
      document.removeEventListener('visibilitychange', tick);
    };
    // The fetcher is the same reader across renders; only the view it rereads changes.
  }, [charted, pathname, search]);

  // A metrics-only read counts only for the view it read, and, over the page's own read of that view, only when newer.
  // A view neither has read yet shows every panel loading rather than another replica's lines.
  const fresh = refresh.data?.metrics;
  const metrics: Metrics =
    fresh && fresh.view === view && (!loaded || fresh.now > data.metrics.now) ? fresh : loaded ? data.metrics : { view, panels: {}, now: data.metrics.now };

  /** A link to this page with `changes` applied; `null` removes a parameter. */
  const here = (changes: Record<string, string | null>) => {
    const params = new URLSearchParams(search);
    for (const [key, value] of Object.entries(changes)) {
      if (value === null) params.delete(key);
      else params.set(key, value);
    }
    const query = params.toString();
    return `${pathname}${query ? `?${query}` : ''}`;
  };

  /** One panel read of the page; scoped reads follow the replica selection. */
  const read = (panel: Panel, scoped = true): Read<MetricsResponse> | undefined => metrics.panels[panelKey(panel, scoped && replica !== null)];
  const fleet = read('fleet_replicas', false);
  const x = useMemo(() => (fleet?.ok ? sampleTimes(fleet.data) : []), [fleet]);
  const xFormat = range === '7d' ? fmt.day : fmt.clock;
  const replicas = fleet?.ok ? [...new Set(fleet.data.series.map((s) => s.labels.replica).filter(Boolean))].sort() : [];
  const latest = fleet?.ok && fleet.data.latest_sample ? Date.parse(fleet.data.latest_sample) : null;
  const stale = fleet?.ok === true && fleet.data.freshness === 'stale';
  const staleMinutes = latest === null ? 0 : Math.round((Date.parse(metrics.now) - latest) / 60_000);

  const perReplica = replica === null ? 'one line per replica' : `${replica} only`;
  const summed = replica === null ? `sum of ${replicas.length} replicas` : `${replica} only`;
  const percentiles = replica === null ? 'p95, one line per replica' : `p50 and p95, ${replica}`;

  const replicaLines = (response: MetricsResponse): Series[] => response.series.map((s) => ({ label: s.labels.replica ?? 'all replicas', values: onTimes(s, x) }));
  /** Percentile lines: p95 per replica for every replica, p50 and p95 for one. */
  const quantileLines = (response: MetricsResponse): Series[] =>
    response.series
      .filter((s) => (replica === null ? s.labels.quantile === '0.95' : s.labels.quantile === '0.5' || s.labels.quantile === '0.95'))
      .map((s) => ({ label: replica === null ? `${s.labels.replica} p95` : `p${Number(s.labels.quantile) * 100}`, values: onTimes(s, x) }));
  const labelled =
    (key: string, names: Record<string, string> = {}) =>
    (response: MetricsResponse): Series[] =>
      response.series.map((s) => ({ label: names[s.labels[key]] ?? s.labels[key] ?? 'all', values: onTimes(s, x) }));
  const single =
    (label: string) =>
    (response: MetricsResponse): Series[] =>
      response.series.map((s) => ({ label, values: onTimes(s, x) }));
  const work = (response: MetricsResponse): Series[] => response.series.map((s) => ({ label: s.labels.status === 'queued' ? 'Queued' : `${s.labels.replica} active`, values: onTimes(s, x) }));

  /** The configured managed-memory capacity drawn on the in-use charts: the selected replica's, or the one every replica shares. */
  const capacity = read('managed_memory_capacity', false);
  const plan = useMemo(() => {
    if (!capacity?.ok) return null;
    const values = capacity.data.series
      .filter((s) => replica === null || s.labels.replica === replica)
      .map(latestValue)
      .filter((v): v is number => v !== null);
    const distinct = [...new Set(values)];
    return distinct.length === 1 ? { value: distinct[0], label: `Plan, ${fmt.gibValue(distinct[0])} GiB` } : null;
  }, [capacity, replica]);

  /** Overview's replica table: every replica at its own latest served sample. */
  const by = (panel: Panel) => {
    const response = read(panel, false);
    return (name: string) => (response?.ok ? latestValue(response.data.series.find((s) => s.labels.replica === name && s.labels.status !== 'queued')) : null);
  };
  const totals = (response: MetricsResponse, key: string) => response.series.map((s) => ({ key: s.labels[key] ?? '', count: latestValue(s) }));
  const count = (value: number | null) => (value === null ? UNKNOWN : fmt.int(value));
  const chart = { x, xFormat };

  return (
    <>
      <title>Performance · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Performance' }]} />
      <PageHeader title="Performance" description="How the Wyrd servers are running: memory, verification, Bifrost and Gateway." />
      {data.denied ? (
        <div className={BODY} data-testid="perf-denied">
          <Notice tone="warn" title="You can't view platform performance" detail="Reading platform telemetry is a separate platform permission. Ask another platform admin to grant it." code={data.denied.code} />
        </div>
      ) : (
        status && (
          <>
            {charted || status.traces.state === 'available' ? (
              <Tabs aria-label="Performance sections" className="px-3" tabs={SECTIONS.map(([id, label]) => ({ id, label }))} value={section} onChange={(id) => void navigate(here({ section: id === 'overview' ? null : id }), { preventScrollReset: true })} />
            ) : null}
            <div className={BODY}>
              {!charted && (
                <Section data-testid="perf-unconfigured">
                  <EmptyState
                    title="No telemetry history is configured"
                    description="Performance charts read history from the Prometheus-compatible backend that scrapes these servers. Each server's own metrics endpoint holds only current values, so connect that backend in the server configuration to see charts here."
                  />
                </Section>
              )}
              {(charted || status.traces.state === 'available') && (
                <>
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
                    <Seg label="Range" items={(Object.keys(RANGES) as Range[]).map((key) => ({ key, label: RANGES[key].label, current: range === key, to: here({ range: key === DEFAULT_RANGE ? null : key }) }))} />
                    {charted && (
                      <>
                        <Select className="w-auto" aria-label="Replica" value={replica ?? 'all'} onChange={(event) => void navigate(here({ replica: event.target.value === 'all' ? null : event.target.value }), { preventScrollReset: true })}>
                          <option value="all">All replicas</option>
                          {replicas.map((name) => (
                            <option key={name} value={name}>
                              {name}
                            </option>
                          ))}
                          {replica !== null && !replicas.includes(replica) && <option value={replica}>{replica}</option>}
                        </Select>
                        <span className="flex flex-wrap items-center gap-x-2.5 gap-y-1 font-mono text-[12px] text-[var(--muted)]" data-testid="perf-freshness">
                          {latest === null ? (
                            <>
                              <Pill tone="off" label="No samples" />
                              No sample in this range
                            </>
                          ) : stale ? (
                            <>
                              <Pill tone="warn" label="Stale" />
                              {`Latest sample ${fmt.clock(latest)} UTC, ${staleMinutes} min ago`}
                            </>
                          ) : (
                            <>
                              <Pill tone="ok" label="Live" />
                              {`Latest sample ${fmt.clock(latest)} UTC`}
                            </>
                          )}
                        </span>
                      </>
                    )}
                  </div>

                  {stale && (
                    <div data-testid="perf-stale">
                      <Notice tone="warn" title={`No new samples for ${staleMinutes} minutes`} detail="Charts end at the last sample; the gap is missing data, not zero." />
                    </div>
                  )}
                  {fleet && !fleet.ok && <ConsoleProblem issue={fleet.problem} />}

                  {!charted ? (
                    section !== 'overview' && <Traces status={status} traces={data.traces} />
                  ) : section === 'overview' ? (
                    <>
                      <Section title="Replicas" description="at the latest sample" padded={false}>
                        <DataTable label="Replicas" columns={['Replica', 'Managed memory', 'Verification runs active', 'Bifrost requests / s', 'Gateway calls / s']} right={['Managed memory', 'Verification runs active', 'Bifrost requests / s', 'Gateway calls / s']}>
                          {replicas.length ? (
                            (() => {
                              const [memory, limit, active, bifrost, gateway] = (['managed_memory', 'managed_memory_capacity', 'verification_work', 'bifrost_requests_by_replica', 'gateway_requests_by_replica'] as const).map(by);
                              return replicas.map((name) => (
                                <tr key={name} className={replica === name ? SELECTED : undefined}>
                                  <td className={cn(TD, 'whitespace-nowrap')}>
                                    <Link className={cn(LINK, MONO)} to={here({ replica: replica === name ? null : name })} preventScrollReset>
                                      {name}
                                    </Link>
                                  </td>
                                  <td className={NUM} data-metric="memory">{`${memory(name) === null ? UNKNOWN : fmt.gibValue(memory(name)!)} GiB of ${limit(name) === null ? UNKNOWN : fmt.gibValue(limit(name)!)} GiB`}</td>
                                  <td className={NUM} data-metric="active">
                                    {count(active(name))}
                                  </td>
                                  <td className={NUM} data-metric="bifrost">
                                    {bifrost(name) === null ? UNKNOWN : fmt.rate(bifrost(name)!)}
                                  </td>
                                  <td className={NUM} data-metric="gateway">
                                    {gateway(name) === null ? UNKNOWN : fmt.rate(gateway(name)!)}
                                  </td>
                                </tr>
                              ));
                            })()
                          ) : (
                            <tr>
                              <td colSpan={5} className={MUTED_CELL}>
                                No replica was scraped in this range.
                              </td>
                            </tr>
                          )}
                        </DataTable>
                      </Section>
                      <div className={GRID}>
                        <Chart {...chart} title="Managed memory in use" sub={perReplica} response={read('managed_memory')} lines={replicaLines} yFormat={fmt.gibValue} unit="GiB" metric="bifrost_resource_memory_bytes" height={180} threshold={plan} />
                        <Chart {...chart} title="Verification runs" sub={`queued, and active ${perReplica}`} response={read('verification_work')} lines={work} yFormat={fmt.compact} unit="runs" metric="wyrd_verification_queue_depth · wyrd_verification_active_runs" height={180} />
                        <Chart {...chart} title="Bifrost requests" sub={summed} response={read('bifrost_requests')} lines={labelled('operation', OPERATIONS)} yFormat={fmt.rate} unit="per second" metric="bifrost_gate_requests_total" height={180} />
                        <Chart {...chart} title="Gateway calls" sub={summed} response={read('gateway_requests')} lines={labelled('outcome')} yFormat={fmt.rate} unit="per second" metric="wyrd_gateway_requests_total" height={180} />
                      </div>
                    </>
                  ) : section === 'memory' ? (
                    <>
                      <div className={GRID}>
                        <Chart {...chart} title="Managed memory in use" sub={perReplica} response={read('managed_memory')} lines={replicaLines} yFormat={fmt.gibValue} unit="GiB" metric={'bifrost_resource_memory_bytes{kind="governed_used"} · bifrost_resource_memory_bytes{kind="managed"}'} threshold={plan} />
                        <Chart {...chart} title="Memory pressure" sub={`resource acquisitions that were refused, ${summed}`} response={read('memory_pressure')} lines={single('Acquisitions refused')} yFormat={fmt.rate} unit="per second" metric={'bifrost_resource_acquisitions_total{result="refused"}'} />
                        <Chart {...chart} title="Process memory" sub={`resident, ${perReplica}`} response={read('process_memory')} lines={replicaLines} yFormat={fmt.gibValue} unit="GiB" metric="process_resident_memory_bytes" absent="Process metrics not collected" />
                        <Chart {...chart} title="Process CPU" sub={`cores in use, ${perReplica}`} response={read('process_cpu')} lines={replicaLines} yFormat={fmt.cores} unit="cores" metric="process_cpu_seconds_total" absent="Process metrics not collected" />
                      </div>
                      <Tally title="Where memory is held" sub={summed} columns={['Pool', 'Now', 'Peak in range', 'Metric']} right={['Now', 'Peak in range']} response={read('memory_pools')} empty="No pool reported in this range.">
                        {(pools) => {
                          const peaks = read('memory_pool_peaks');
                          return pools.series.map((s) => {
                            const now = latestValue(s);
                            const peak = peaks?.ok ? latestValue(peaks.data.series.find((p) => p.labels.pool === s.labels.pool)) : null;
                            return (
                              <tr key={s.labels.pool}>
                                <td className={TD}>{POOLS[s.labels.pool]?.[0] ?? s.labels.pool}</td>
                                <td className={NUM}>{now === null ? UNKNOWN : fmt.gib(now)}</td>
                                <td className={NUM}>{peak === null ? UNKNOWN : fmt.gib(peak)}</td>
                                <td className={SOURCE}>{POOLS[s.labels.pool]?.[1] ?? ''}</td>
                              </tr>
                            );
                          });
                        }}
                      </Tally>
                      <Traces status={status} traces={data.traces} />
                    </>
                  ) : section === 'verification' ? (
                    <>
                      <div className={GRID}>
                        <Chart {...chart} title="Queued and active runs" sub={`queued in total; active ${perReplica}`} response={read('verification_work')} lines={work} yFormat={fmt.compact} unit="runs" metric="wyrd_verification_queue_depth · wyrd_verification_active_runs" />
                        <Chart {...chart} title="Run duration" sub={percentiles} response={read('verification_duration')} lines={quantileLines} yFormat={fmt.seconds} unit="seconds" metric="wyrd_verification_run_duration_seconds" />
                        <Chart {...chart} title="Run attempts" sub={summed} response={read('verification_attempts')} lines={single('Attempts')} yFormat={fmt.rate} unit="per second" metric="wyrd_verification_run_attempts_total" />
                        <Tally
                          title="Unsuccessful runs"
                          sub={`in range, by outcome, ${summed}`}
                          columns={['Outcome', 'Runs']}
                          right={['Runs']}
                          response={read('verification_failures')}
                          empty="No unsuccessful runs in this range."
                          foot="wyrd_verification_run_failures_total. A completed failed judgment is not counted here."
                        >
                          {(failures) =>
                            totals(failures, 'outcome').map((f) => (
                              <tr key={f.key}>
                                <td className={cn(TD, MONO)}>{f.key}</td>
                                <td className={NUM}>{count(f.count)}</td>
                              </tr>
                            ))
                          }
                        </Tally>
                      </div>
                      <Traces status={status} traces={data.traces} />
                    </>
                  ) : section === 'bifrost' ? (
                    <>
                      <div className={GRID}>
                        <Chart {...chart} title="Gate requests" sub={`writes and queries, ${summed}`} response={read('bifrost_requests')} lines={labelled('operation', OPERATIONS)} yFormat={fmt.rate} unit="per second" metric="bifrost_gate_requests_total" />
                        <Chart {...chart} title="Gate request duration" sub={percentiles} response={read('bifrost_duration')} lines={quantileLines} yFormat={fmt.seconds} unit="seconds" metric="bifrost_gate_request_duration_seconds" />
                        <Chart {...chart} title="Publication latency" sub={percentiles} response={read('bifrost_publication')} lines={quantileLines} yFormat={fmt.seconds} unit="seconds" metric="bifrost_scribe_persistence_publication_seconds" />
                        <Chart {...chart} title="Maintenance" sub={`tasks running, ${summed}`} response={read('bifrost_maintenance')} lines={single('Active maintenance tasks')} yFormat={fmt.compact} unit="tasks" metric="bifrost_forge_active_tasks" />
                      </div>
                      <Tally title="Refusals and failures" sub={`in range, ${summed}`} columns={['Reason', 'Count', 'Metric']} right={['Count']} response={read('bifrost_refusals')} empty="No refusals or failures in this range.">
                        {(refusals) =>
                          totals(refusals, 'reason').map((r) => (
                            <tr key={r.key}>
                              <td className={TD}>{REFUSALS[r.key] ?? r.key}</td>
                              <td className={NUM}>{count(r.count)}</td>
                              <td className={SOURCE}>{r.key === 'maintenance_failure' ? 'bifrost_forge_task_failures_total' : 'bifrost_gate_rejections_total'}</td>
                            </tr>
                          ))
                        }
                      </Tally>
                      <Traces status={status} traces={data.traces} />
                    </>
                  ) : (
                    <>
                      <div className={GRID}>
                        <Chart {...chart} title="Calls by outcome" sub={summed} response={read('gateway_requests')} lines={labelled('outcome')} yFormat={fmt.rate} unit="per second" metric="wyrd_gateway_requests_total{operation, outcome}" />
                        <Chart {...chart} title="Call duration" sub={percentiles} response={read('gateway_duration')} lines={quantileLines} yFormat={fmt.seconds} unit="seconds" metric="wyrd_gateway_request_duration_seconds{operation, outcome}" />
                      </div>
                      <Tally title="Failures by adapter" sub={`in range, ${summed}`} columns={['Adapter or step', 'Failures', 'Metric']} right={['Failures']} response={read('gateway_failures')} empty="No failures in this range.">
                        {(failures) =>
                          totals(failures, 'class').map((f) => (
                            <tr key={f.key}>
                              <td className={TD}>{f.key === 'credential' ? 'Credential resolution' : f.key}</td>
                              <td className={NUM}>{count(f.count)}</td>
                              <td className={SOURCE}>{f.key === 'credential' ? 'wyrd_gateway_secret_resolution_failures_total' : 'wyrd_gateway_provider_failures_total'}</td>
                            </tr>
                          ))
                        }
                      </Tally>
                      <Traces status={status} traces={data.traces} />
                    </>
                  )}
                </>
              )}
            </div>
          </>
        )
      )}
    </>
  );
}
