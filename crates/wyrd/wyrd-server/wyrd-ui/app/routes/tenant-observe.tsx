import { useEffect, useMemo, useRef, useState } from 'react';
import { Form, Link, redirect, useActionData, useFetcher, useLoaderData, useLocation, useNavigate, useNavigation, useRevalidator, useSearchParams } from 'react-router';
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import {
  SIGNALS,
  RangeSchema,
  columnLabel,
  inputProblem,
  loadMetric,
  loadPanel,
  validatePanel,
  KEY_COLUMNS,
  type FacetRailProps,
  type LoadContext,
  type Problem,
  type QueryParam,
  type RecordDetailProps,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtCount, fmtDuration, fmtNumber } from 'wyrd-ai-ui/format';
import type { observeSupport } from '$lib/server/support';
import {
  FACETS,
  PRESETS,
  appliedRange,
  clauseLabel,
  closed,
  groupColumns,
  isClause,
  listInputs,
  listSignal,
  logParam,
  moved,
  population,
  readState,
  serviceScope,
  stateRange,
  traceHref,
  withClause,
  writeState,
  zoomed,
  type ObserveState,
} from '$lib/observe-host';
import { Search, Filter, RotateCcw, X } from 'lucide-react';
import { requireTenantSession } from '~/server/session';
import { WyrdChart } from '~/components/CompactChart';
import { LiveRecordDetail } from '~/components/RecordDetail';
import { LiveRecordTable, loadedRows, type PageAsk } from '~/components/RecordTable';
import { LiveFacetRail } from '~/components/FacetRail';
import { TimePicker } from '~/components/TimePicker';
import { OWN_FRAME, SPAN_FETCHER, ScopeChip, ShellFrame, spanReads } from '~/components/Shell';
import { MetricsExplorer } from '~/components/observe/MetricsExplorer';
import { cn } from '~/components/ui/primitives';
import { boardRevalidation } from '~/lib/revalidate';
import { queryHref as openInQuery } from '~/lib/overview';
import { mergedRail, useBoard, useLiveHold } from '~/lib/board';
import type { loader as spanLoader } from './tenant-observe-span';
import { useThemeMode } from '~/lib/chartTheme';

/** This page supplies its own breadcrumb, time control and status line. */
export const handle = OWN_FRAME;

/** Selecting a log record or opening a facet reads only that; the list is not read again. A trace opens on its own page, so the obsolete `trace` and `span` params change nothing here. */
export const shouldRevalidate = boardRevalidation('log', 'facets', 'trace', 'span');

const DURATIONS = { p95: 'var(--observe)', p50: 'var(--declare)' } as const;
const LEVELS = {
  debug: 'var(--border)',
  info: 'var(--level-info)',
  warn: 'var(--warn)',
  error: 'var(--danger)',
  unset: 'var(--muted)',
} as const;

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const asked = closed(readState(url.searchParams));
  const signal = asked.signal;
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) {
    return {
      tenantKey,
      viewer: session.principalId,
      state: asked,
      range: undefined,
      problem: inputProblem('Observe', applied.error.issues[0]),
      list: undefined,
      series: undefined,
      record: undefined,
      openLogKey: null as string | null,
    };
  }

  const range = stateRange(asked, applied.data);
  // The state names the window its relative range resolved to, which paging and sorting keep.
  const listState = { ...asked, at: asked.from === undefined ? range.to : undefined };
  const context: LoadContext = {
    executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)),
    range,
    signal: request.signal,
  };
  const inputs = listInputs(listState);
  const rail = validatePanel('FacetRail', inputs.facets);
  if ('code' in rail) {
    return {
      tenantKey,
      viewer: session.principalId,
      state: listState,
      range,
      problem: rail,
      list: undefined,
      series: undefined,
      record: undefined,
      openLogKey: null as string | null,
    };
  }
  const listed = validatePanel('RecordTable', inputs.list);
  if ('code' in listed) {
    return {
      tenantKey,
      viewer: session.principalId,
      state: listState,
      range,
      problem: listed,
      list: undefined,
      series: undefined,
      record: undefined,
      openLogKey: null as string | null,
    };
  }

  // A trace opens on its own page; a list URL's trace or span names nothing here.
  const log = signal === 'logs' ? url.searchParams.get('log') : null;
  const metrics = signal === 'metrics';

  // Metrics reads the selected metric's series, and its recorded points only while their inspector is open;
  // its explorer reads the metric names itself, so choosing a calculation never reads them again. The
  // population's overview, timeline and facets are the board's own reads from `observe/support`.
  // A deep-linked log record is read alongside the list.
  const [list, record, series] = await Promise.all([
    !metrics || listState.points ? (loadPanel('RecordTable', listed.input, context) as Promise<RecordTableProps>) : undefined,
    log ? (loadPanel('RecordDetail', { log: logParam(log) }, context) as Promise<RecordDetailProps | Problem>) : undefined,
    inputs.series ? loadMetric(inputs.series, context) : undefined,
  ]);

  return { tenantKey, viewer: session.principalId, state: listState, range, problem: undefined, list, series, record, openLogKey: log };
}

export async function action({ params, request }: ActionFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const form = await request.formData();
  const draft = String(form.get('where_sql') ?? '');
  const state = closed(readState(url.searchParams));
  if (!draft.trim()) {
    return redirect(`${url.pathname}?${writeState(moved(state, { ...state, where_sql: '' }))}`);
  }
  const table = SIGNALS[listSignal(state)].table;
  const at = table.lastIndexOf('.');
  const [result] = await nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)).run(
    [{ op: 'bifrost.validate_predicate', namespace: table.slice(0, at), name: table.slice(at + 1), expression: draft }],
    request.signal
  );
  if (!result.ok) return { draft, problem: result.problem };
  return redirect(`${url.pathname}?${writeState(moved(state, { ...state, where_sql: result.value.expression }))}`);
}

export default function TenantObserve() {
  const data = useLoaderData<typeof loader>();
  const actionData = useActionData<typeof action>();
  const navigate = useNavigate();
  const themeMode = useThemeMode();
  const [filtersOpen, setFiltersOpen] = useState(true);
  const [logPanelWidth, setLogPanelWidth] = useState(440);
  const [listTools, setListTools] = useState<HTMLElement | null>(null);
  const [searchParams, setSearchParams] = useSearchParams();
  const location = useLocation();
  const navigation = useNavigation();
  /** A navigation to another workspace is under way, whose explorer and filters this one must not stand in for. */
  const leaving = navigation.state === 'loading' && !navigation.location.pathname.startsWith(`/t/${encodeURIComponent(data.tenantKey)}/`);
  /** The shared record fetcher the shell also reads, so the viewer a log answer names reaches Recent in the render that delivers it. */
  const logFetcher = useFetcher<typeof spanLoader>({ key: SPAN_FETCHER });
  /** The list read this page's log reads were asked under, the first read's `seq` under it, and the latest one's `seq`, viewer and log URL. */
  const reads = useRef<{ loaded: typeof data; first: number; seq: number; viewer: string; href: string } | undefined>(undefined);
  /**
   * The shared fetcher outlives this page, and a log read asked before the
   * list was last read can settle after it. Only an answer to a read asked
   * under the latest list read counts, so a late answer read as a previous
   * viewer never names the viewer nor covers the record or refusal the newer
   * list read brought.
   */
  const answer = reads.current?.loaded === data && (logFetcher.data?.seq ?? -1) >= reads.current.first ? logFetcher.data : undefined;

  /**
   * The viewer the newest answer, the list's or a log record's, was read as.
   * After another tab signs in as someone else, a log read names the new
   * viewer before this page's list is read again; the list, and every record
   * read as anyone else, is then hidden, and the list is read again as them.
   */
  const [latest, setLatest] = useState({ loaded: data, fetched: answer, viewer: data.viewer });
  const answered = latest.loaded !== data || latest.fetched !== answer;
  const viewer = answered ? (latest.fetched !== answer && answer ? answer.viewer : data.viewer) : latest.viewer;
  if (answered) setLatest({ loaded: data, fetched: answer, viewer });
  const stale = data.viewer !== viewer;
  const revalidator = useRevalidator();
  // A navigation that reruns no loader (Back to another selection) cancels the read again; it is asked again until it lands.
  useEffect(() => {
    if (stale && revalidator.state === 'idle') void revalidator.revalidate();
  }, [stale, revalidator.state]);

  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const current = data.state;
  const isLogs = current.signal === 'logs';
  const label = { traces: 'Traces', logs: 'Logs', metrics: 'Metrics' }[current.signal];
  const metrics = current.signal === 'metrics';
  const boardFacets: readonly string[] = FACETS[listSignal(current)] ?? [];
  // Opened facets live in the URL, which a toggle changes without rerunning the loader; every facet starts closed.
  const opened = searchParams.get('facets');
  const activeFacets = metrics || opened === null ? [] : opened.split(',').filter((c) => boardFacets.includes(c));

  // The population's support and each opened facet over the list's own tenant and window: read when they change, never for a page, sort or column.
  const counts = data.range && writeState({ ...population(current), from: data.range.from, to: data.range.to });
  const supportHref = (facet?: string) => {
    const search = new URLSearchParams(counts || undefined);
    if (facet) search.set('facet', facet);
    return `${base}/observe/support?${search}`;
  };
  const board = useBoard<Awaited<ReturnType<typeof observeSupport>>, FacetRailProps>({
    scope: counts && !data.problem && !metrics ? `${data.tenantKey}\n${data.viewer}\n${counts}` : undefined,
    support: () => supportHref(),
    facet: (column) => supportHref(column),
    facets: activeFacets,
    live: current.live,
    data,
    at: current.at,
  });
  const support = { value: board.support?.value, problem: board.support?.problem };
  const rail = useMemo(
    () => mergedRail(activeFacets, Object.fromEntries(Object.entries(board.facets).map(([column, read]) => [column, read.value]))),
    [board.facets],
  );
  // A facet that failed inside an answered read is named on its own; its siblings stay in the rail.
  const failedFacets = activeFacets.flatMap((column) => {
    const result = board.facets[column]?.value?.result;
    return result?.state === 'error' || result?.state === 'denied' ? [{ ...result.problem, title: `${columnLabel(column)} · ${result.problem.title}` }] : [];
  });
  const boardProblems = [support.problem, ...Object.values(board.facets).map((read) => read.problem), ...failedFacets].filter((p) => p !== undefined);

  // Live holds the list on screen while its reader works with it; a new workspace, population or list choice shows its own.
  const selectedLog = isLogs ? searchParams.get('log') : null;
  const detailOpen = Boolean(selectedLog);
  const hold = useLiveHold(data.list, {
    live: current.live,
    scope: `${data.tenantKey}\n${data.viewer}\n${writeState({ ...current, at: undefined, live: false })}`,
    opened: detailOpen,
    keys: (list) => {
      if (list?.result.state !== 'populated') return [];
      const rows = list.result.data.rows;
      const at = KEY_COLUMNS[listSignal(current)].map((name) => rows.columns.findIndex((c) => c.name === name));
      return rows.rows.map((row) => JSON.stringify(at.map((i) => row[i])));
    },
  });
  const list = stale ? undefined : hold.shown;
  const brushed = ({ from, to }: { from: string; to: string }) => go(zoomed(current, Date.parse(from), Date.parse(to)));
  const onPage = (page: PageAsk) => go({ ...closed(current), page: 'after' in page ? { after: [...page.after] } : { before: [...page.before] } });

  /** `params` with the reader's facet choice: none chosen keeps the defaults, and an explicit empty choice stays empty. */
  const withFacets = (params: URLSearchParams) => {
    if (opened !== null) params.set('facets', activeFacets.join(','));
    return params;
  };
  const buildUrl = (next: ObserveState, extra?: Record<string, string | null>) => {
    const params = withFacets(writeState(moved(current, next)));
    if (extra) {
      for (const [k, v] of Object.entries(extra)) {
        if (v === null) params.delete(k);
        else params.set(k, v);
      }
    }
    return `${base}/observe?${params.toString()}`;
  };
  const go = (next: ObserveState, extra?: Record<string, string | null>) => navigate(buildUrl(next, extra));

  const toggleFacetColumn = (col: string) => {
    const open = activeFacets.includes(col);
    const next = new URLSearchParams(searchParams);
    next.set('facets', (open ? activeFacets.filter((c) => c !== col) : [...activeFacets, col]).join(','));
    setSearchParams(next, { replace: true, preventScrollReset: true });
  };

  const toggleWhere = (column: string, value: string | number | boolean | null, not = false) => {
    const exists = current.where.some((w) => w.column === column && w.value === value && Boolean(w.not) === not);
    go(
      exists
        ? { ...closed(current), where: current.where.filter((w) => !(w.column === column && w.value === value && Boolean(w.not) === not)) }
        : withClause(current, { column, value, ...(not ? { not: true } : {}) }),
    );
  };

  const zoom = (factor: number) => {
    if (!data.range) return;
    const [from, to] = [Date.parse(data.range.from), Date.parse(data.range.to)];
    const [centre, half] = [(from + to) / 2, ((to - from) * factor) / 2];
    go(zoomed(current, centre - half, centre + half));
  };

  /** Another signal over this range, with the list and metric choices that belong to this one cleared. */
  const signalHref = (sig: ObserveState['signal']) =>
    `${base}/observe?${writeState({
      ...closed(current),
      at: undefined,
      signal: sig,
      where: [],
      where_sql: '',
      group: undefined,
      columns: undefined,
      sort: undefined,
      page: undefined,
      agg: undefined,
      by: undefined,
      apart: undefined,
      view: undefined,
      points: false,
    }).toString()}`;

  /** The exact list URL a trace, Query or other handoff returns to. */
  const here = `${location.pathname}${location.search}`;
  /** A trace opens as its own page over this list's fixed bounds, and Back returns to this exact list. */
  const openTrace = (traceId: string, spanId?: string) => data.range && navigate(traceHref(base, traceId, data.range, here, spanId));
  const queryHref = (sql: string, params: readonly QueryParam[]) => openInQuery(base, { sql, params: [...params] }, here);

  // The open log record lives in the URL and is read alone over the list's frozen bounds; the list is not read again.
  // A deep link's record came with the list; any other selection is read once per list read, by viewer, bounds and log key.
  // Only a record read as the current viewer shows, so Back never redisplays a previous viewer's record.
  const logHref = selectedLog && data.range && `${base}/observe/span?${new URLSearchParams({ log: selectedLog, from: data.range.from, to: data.range.to })}`;
  const initialLog = selectedLog !== null && selectedLog === data.openLogKey && data.viewer === viewer ? data.record : undefined;
  const fetchedLog = answer && answer.viewer === viewer && answer.seq === reads.current?.seq && reads.current.href === logHref ? answer.record : undefined;
  const logRecord = initialLog ?? fetchedLog;
  useEffect(() => {
    if (!logHref || logRecord || (reads.current?.loaded === data && reads.current.viewer === viewer && reads.current.href === logHref)) return;
    const seq = ++spanReads.seq;
    spanReads.active = { seq, trace: data };
    reads.current = { loaded: data, first: reads.current?.loaded === data ? reads.current.first : seq, seq, viewer, href: logHref };
    logFetcher.load(`${logHref}&seq=${seq}`);
  }, [viewer, data, logHref, logRecord]);

  const openLog = (key: { time_unix_nano: string; wyrd_row_id: string }) => {
    const next = new URLSearchParams(searchParams);
    next.set('log', JSON.stringify(key));
    setSearchParams(next, { preventScrollReset: true });
  };
  const closeDetail = () => {
    const next = new URLSearchParams(searchParams);
    next.delete('log');
    setSearchParams(next, { preventScrollReset: true });
  };

  useEffect(() => {
    if (!detailOpen) return;
    const onKeyDown = (event: KeyboardEvent) => event.key === 'Escape' && closeDetail();
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  /** The open log record's actions: filter by its Service, or open its trace. */
  const handleDetailAction = (act: 'include' | 'exclude' | 'logs' | 'trace', val: string) => {
    if (act === 'include' || act === 'exclude') toggleWhere('service_name', val, act === 'exclude');
    else if (act === 'trace') openTrace(val);
  };

  const startLogResize = (e: React.PointerEvent<HTMLDivElement>) => {
    const startX = e.clientX;
    const startW = logPanelWidth;
    const onMove = (ev: PointerEvent) => {
      setLogPanelWidth(Math.max(360, Math.min(720, Math.round(startW + (startX - ev.clientX)))));
    };
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  };

  const totals = useMemo(() => {
    const read = support.value?.overview?.totals;
    if (read?.state !== 'populated' || !data.range) return undefined;
    const row = read.data.rows[0];
    if (!row) return undefined;
    const at = (name: string) => Number(row[read.data.columns.findIndex((c) => c.name === name)] ?? 0);
    const traces = at('traces');
    const minutes = Math.max(1, (Date.parse(data.range.to) - Date.parse(data.range.from)) / 60_000);
    return {
      spans: at('spans'),
      traces,
      errorTraces: at('error_traces'),
      errorShare: traces ? (at('error_traces') / traces) * 100 : 0,
      p95: Math.round(at('p95_ms')),
      minutes,
    };
  }, [support.value, data.range]);

  const renderFacetRail = () => (
    <div className="space-y-3">
      {rail && <LiveFacetRail rail={rail} onFilter={(c, v) => toggleWhere(c, v)} />}
      <ul className="m-0 flex flex-col gap-0.5 list-none p-0" aria-label="Facets">
        {boardFacets.map((col) => {
          const open = activeFacets.includes(col);
          return (
            <li key={col}>
              <button
                type="button"
                aria-expanded={open}
                onClick={() => toggleFacetColumn(col)}
                className="border-0 bg-transparent py-1 text-left font-mono text-[11px] uppercase tracking-[0.06em] whitespace-nowrap text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
              >
                {open ? '−' : '+'} {columnLabel(col)}
              </button>
            </li>
          );
        })}
      </ul>
    </div>
  );

  /** A Service the list is scoped to, as a Service's Observe link applies it: one plain equality filter, removed by its chip alone. */
  const scope = serviceScope(current.where);
  const filters = current.where.filter((w) => w !== scope);
  /** The rows the shown list returned, zero included, apart from the range's estimated totals. */
  const loaded = current.signal === 'metrics' ? undefined : loadedRows(list);
  const tool = 'inline-flex h-[26px] items-center justify-center rounded-[2px] border-0 bg-[var(--surface-2)] px-2 text-[12.5px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer disabled:opacity-50';
  const signals = [
    ['traces', 'Traces'],
    ['logs', 'Logs'],
    ['metrics', 'Metrics'],
  ] as const;

  return (
    // One surface per workspace: another tenant mounts its own, so no draft, chip or pane choice crosses over.
    <ShellFrame
      key={data.tenantKey}
      crumbs={[{ label: 'Observe', to: `${base}/observe/overview` }, { label }]}
      status={
        !stale && (loaded !== undefined || totals) ? (
          <>
            {loaded !== undefined && `${fmtCount(loaded)} ${listSignal(current)} loaded`}
            {loaded !== undefined && totals && ' · '}
            {totals && (
              <>
                ≈{fmtNumber(totals.traces)} traces in range · <span className={totals.errorShare > 0 ? 'text-[var(--danger-text)]' : ''}>{fmtNumber(totals.errorShare)}% error</span> · p95{' '}
                {fmtDuration(totals.p95)}
              </>
            )}
          </>
        ) : undefined
      }
      tools={
        <>
          {!leaving && scope && <ScopeChip service={String(scope.value)} remove={buildUrl({ ...closed(current), where: filters })} />}
          <span className="inline-flex gap-px">
            <button type="button" aria-label="Zoom out" disabled={!data.range} onClick={() => zoom(2)} className={cn(tool, 'w-[26px]')}>
              −
            </button>
            <button type="button" aria-label="Zoom in" disabled={!data.range} onClick={() => zoom(0.5)} className={cn(tool, 'w-[26px]')}>
              +
            </button>
          </span>
          <button type="button" aria-label="Reset zoom" disabled={!current.from} onClick={() => go({ ...closed(current), from: undefined, to: undefined })} className={cn(tool, 'w-[26px]')}>
            <RotateCcw className="h-3.5 w-3.5" />
          </button>
          <TimePicker
            range={appliedRange(current)}
            zone={current.tz}
            presets={PRESETS}
            onApply={(range, tz) => go({ ...closed(current), tz, ...('last' in range ? { last: range.last, from: undefined, to: undefined } : range) })}
          />
          <button type="button" aria-pressed={current.live} onClick={() => go({ ...closed(current), live: !current.live })} className={cn(tool, 'gap-1.5')}>
            <span className={cn('h-2 w-2 rounded-full border', current.live ? 'border-[var(--ok)] bg-[var(--ok)]' : 'border-[var(--muted)]')} />
            Live
          </button>
        </>
      }
    >
      <h1 className="sr-only">Observe · {label}</h1>
      {/* One toolbar: the WHERE editor with its applied filters and Clear, then the signal it reads. */}
      <div className="flex min-h-9 items-center gap-2 border-b border-[var(--border-soft)] bg-[var(--surface-2)] px-4 py-1">
        <Form method="post" className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5 font-mono text-[12px] text-[var(--muted)]">
          <Search className="h-3.5 w-3.5 shrink-0" />
          <label htmlFor="where_sql" className="select-none text-[11px] uppercase tracking-[0.04em]">
            WHERE
          </label>
          {!leaving &&
            filters.map((clause, idx) => (
              <span key={idx} className="inline-flex h-5 items-center gap-1 rounded-[2px] bg-[var(--surface-hover)] px-1.5 text-[11.5px] text-[var(--text)]">
                <code>{clauseLabel(clause)}</code>
                <Link
                  to={buildUrl({ ...closed(current), where: current.where.filter((w) => w !== clause) })}
                  aria-label={isClause(clause) ? `Remove ${clause.column} filter` : undefined}
                  className="text-[var(--muted)] no-underline hover:text-[var(--text)]"
                >
                  ×
                </Link>
              </span>
            ))}
          <input
            id="where_sql"
            name="where_sql"
            defaultValue={actionData?.draft ?? current.where_sql}
            placeholder={isLogs ? "severity_number >= 13 AND body LIKE '%slow%'" : "service_name = 'support-desk'"}
            className="h-6 min-w-[200px] flex-1 border-0 bg-transparent font-mono text-[12px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
          />
          {!leaving && filters.length > 0 && (
            <Link to={buildUrl({ ...closed(current), where: scope ? [scope] : [] })} className="font-sans text-[12px] text-[var(--declare)] no-underline hover:underline">
              Clear
            </Link>
          )}
          <kbd className="rounded-[2px] border border-[var(--border)] px-1.5 font-mono text-[11px]">/</kbd>
        </Form>
        <nav aria-label="Signal" className="flex flex-none items-center gap-1 text-[12.5px]">
          {signals.map(([sig, name]) => (
            <Link
              key={sig}
              to={signalHref(sig)}
              aria-current={current.signal === sig ? 'page' : undefined}
              className={cn('px-2 no-underline', current.signal === sig ? 'font-medium text-[var(--text)]' : 'text-[var(--muted)] hover:text-[var(--text)]')}
            >
              {name}
            </Link>
          ))}
        </nav>
      </div>

      {actionData?.problem && (
        <p className="m-0 border-b border-[var(--border-soft)] px-4 py-2 font-mono text-[12px] text-[var(--danger-text)]" role="alert">
          Not applied: {actionData.problem.detail ?? actionData.problem.title} ({actionData.problem.code})
        </p>
      )}

      {board.pending && !support.value && !support.problem && (
        <p role="status" className="m-0 border-b border-[var(--border-soft)] px-4 py-2 font-mono text-[12px] text-[var(--muted)]">
          Reading {isLogs ? 'timeline' : 'overview'}…
        </p>
      )}
      {boardProblems.map((issue, i) => (
        <p key={i} role="alert" className="m-0 border-b border-[var(--border-soft)] bg-[var(--danger-soft)] px-4 py-2 font-mono text-[12px] text-[var(--danger-text)]">
          {issue.title}: {issue.detail}
        </p>
      ))}
      {/* A list read as a previous viewer, with its charts, shows nothing until it is read again as the current one. */}
      {stale ? null : data.problem ? (
        <div className="m-4 font-mono text-[12px] text-[var(--danger-text)]">
          {data.problem.title}: {data.problem.detail}
        </div>
      ) : current.signal === 'metrics' && data.range ? (
        // One explorer per workspace: another tenant mounts its own, and the outgoing one hides as soon as that navigation starts.
        leaving ? null : (
          <div className="px-6 py-4">
            <MetricsExplorer key={data.tenantKey} base={base} state={current} range={data.range} series={data.series} points={data.list} href={buildUrl} go={(next) => void go(next)} queryHref={queryHref} />
          </div>
        )
      ) : isLogs ? (
        <div className="flex flex-col gap-4 px-6 py-4 pb-6">
          {/* Logs Severity Timeline */}
          {support.value?.timeline && (
            <WyrdChart
              chart={support.value.timeline}
              title={`${support.value.timeline.input.title ?? 'Logs'} · drag to zoom`}
              bars
              colors={LEVELS}
              themeMode={themeMode}
              onRangeSelect={brushed}
            />
          )}

          {/* Logs work region: facet rail and the scannable logs table. The open record floats over the right edge, so the table never narrows. */}
          <div className="flex flex-col gap-4 lg:flex-row lg:items-start">
            <div className="w-full shrink-0 lg:w-[172px]">{renderFacetRail()}</div>

            <div className="min-w-0 flex-1">
              {list && (
                <LiveRecordTable
                  table={list}
                  hold={hold}
                  onSort={(sort) => go({ ...closed(current), sort })}
                  onPage={onPage}
                  onColumns={(columns) => go({ ...closed(current), columns })}
                  groupColumns={groupColumns(current)}
                  onGroup={(group) => go({ ...closed(current), group })}
                  queryHref={queryHref}
                  onOpen={({ log }) => log && openLog(log)}
                />
              )}
            </div>
          </div>
        </div>
      ) : (
        <>
          {/* Traces: one contiguous strip of the three RED charts. */}
          {support.value?.overview && (
            <section className="grid grid-cols-3 divide-x divide-[var(--border-soft)] border-b border-[var(--border-soft)]" aria-label="Overview" title="Drag across any chart to zoom all three">
              <WyrdChart
                flat
                chart={support.value.overview.spans}
                title="Spans / min"
                bars
                colors={{ spans: 'var(--declare)' }}
                headline={totals ? { value: fmtNumber(totals.spans / totals.minutes), detail: `≈${fmtNumber(totals.traces)} traces` } : undefined}
                themeMode={themeMode}
                onRangeSelect={brushed}
              />
              <WyrdChart
                flat
                chart={support.value.overview.errors}
                title="Errors"
                bars
                colors={{ errors: 'var(--danger)' }}
                headline={totals ? { value: `≈${fmtNumber(totals.errorTraces)}`, detail: `${fmtNumber(totals.errorShare)}% of traces`, tone: 'var(--danger)' } : undefined}
                themeMode={themeMode}
                onRangeSelect={brushed}
              />
              <WyrdChart
                flat
                chart={support.value.overview.duration}
                title="Duration"
                colors={DURATIONS}
                headline={totals ? { value: `p95 ${fmtDuration(totals.p95)}` } : undefined}
                themeMode={themeMode}
                onRangeSelect={brushed}
              />
            </section>
          )}

          {/* The 196px facet pane beside the list's tools and rows. */}
          <div className={cn('grid items-stretch', filtersOpen ? 'grid-cols-[196px_minmax(0,1fr)]' : 'grid-cols-1')}>
            {filtersOpen && <div className="min-w-0 border-r border-[var(--border-soft)] px-3 py-3">{renderFacetRail()}</div>}
            <div className="min-w-0">
              {/* The list's tools wrap onto further lines as the pane narrows, growing the bar rather than overlapping the table below. */}
              <div data-list-tools className="flex min-h-9 flex-wrap items-center gap-x-3 gap-y-1 border-b border-[var(--border-soft)] px-4 py-1 text-[12.5px]">
                <span className="inline-flex self-stretch">
                  {(['traces', 'spans'] as const).map((m) => (
                    <button
                      key={m}
                      type="button"
                      aria-pressed={current.mode === m}
                      onClick={() => go({ ...closed(current), mode: m, group: undefined, columns: undefined })}
                      className={cn(
                        'relative border-0 bg-transparent px-2 text-[12.5px] cursor-pointer',
                        current.mode === m
                          ? 'font-medium text-[var(--text)] after:absolute after:right-2 after:bottom-0 after:left-2 after:h-[1.5px] after:bg-[var(--text)] after:content-[""]'
                          : 'text-[var(--muted)] hover:text-[var(--text)]'
                      )}
                    >
                      {m}
                    </button>
                  ))}
                </span>
                <button type="button" aria-expanded={filtersOpen} onClick={() => setFiltersOpen((o) => !o)} className={cn(tool, 'ml-auto gap-1.5', filtersOpen && 'bg-[var(--surface-hover)]')}>
                  <Filter className="h-3 w-3" />
                  Filters{current.where.length ? ` · ${current.where.length}` : ''}
                </button>
                {/* The list's own Group by, Columns, CSV and Open in Query. */}
                <span ref={setListTools} className="flex min-w-0 max-w-full" />
              </div>
              {list && (
                <LiveRecordTable
                  table={list}
                  hold={hold}
                  controls={listTools}
                  dense
                  flush
                  onSort={(sort) => go({ ...closed(current), sort })}
                  onPage={onPage}
                  onColumns={(columns) => go({ ...closed(current), columns })}
                  groupColumns={groupColumns(current)}
                  onGroup={(group) => go({ ...closed(current), group })}
                  queryHref={queryHref}
                  onOpen={({ trace_id, span_id }) => {
                    if (trace_id) openTrace(trace_id, span_id);
                  }}
                />
              )}
            </div>
          </div>
        </>
      )}

      {/* Log record: fixed to the right edge, non-modal, no scrim. */}
      {selectedLog && (
        <aside
          aria-label="Log record"
          className="fixed top-0 right-0 bottom-0 z-30 flex max-w-full flex-col border-l border-[var(--border)] bg-[var(--surface)] shadow-[-8px_0_24px_rgba(0,0,0,0.18)]"
          style={{ width: logPanelWidth }}
        >
          <div
            role="separator"
            aria-orientation="vertical"
            aria-label="Resize log record"
            aria-valuenow={logPanelWidth}
            aria-valuemin={360}
            aria-valuemax={720}
            onPointerDown={startLogResize}
            className="absolute top-0 bottom-0 -left-1 z-10 w-2 cursor-col-resize hover:bg-[var(--declare)]/40"
          />
          <header className="flex shrink-0 items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5">
            <p className="m-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">Log record</p>
            <button
              type="button"
              aria-label="Close log record"
              onClick={closeDetail}
              className="border-0 bg-transparent p-0 text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </header>
          <div className="min-h-0 flex-1 overflow-y-auto p-3.5">
            {!logRecord ? (
              <p role="status" className="m-0 font-mono text-[12px] text-[var(--muted)]">
                Reading record…
              </p>
            ) : 'code' in logRecord ? (
              <p role="alert" className="m-0 font-mono text-[12px] text-[var(--danger-text)]">
                {logRecord.title}
              </p>
            ) : (
              <LiveRecordDetail record={logRecord} onFilterAction={handleDetailAction} />
            )}
          </div>
        </aside>
      )}

    </ShellFrame>
  );
}
