import { useEffect, useMemo, useState } from 'react';
import { Form, Link, redirect, useActionData, useFetcher, useLoaderData, useNavigate, useSearchParams } from 'react-router';
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import {
  SIGNALS,
  RangeSchema,
  cellText,
  columnLabel,
  inputProblem,
  loadMetric,
  loadPanel,
  spanTree,
  validatePanel,
  KEY_COLUMNS,
  type FacetRailProps,
  type LoadContext,
  type Problem,
  type RecordDetailProps,
  type RecordTableProps,
  type TraceWaterfallProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtCount, fmtDuration, fmtNumber } from 'wyrd-ai-ui/format';
import type { observeSupport } from '$lib/server/support';
import {
  DETAIL_PARAMS,
  FACETS,
  PRESETS,
  appliedRange,
  closed,
  groupColumns,
  listInputs,
  listSignal,
  moved,
  population,
  readState,
  stateRange,
  writeState,
  zoomed,
  type ObserveState,
} from '$lib/observe-host';
import { Search, Filter, RotateCcw, X } from 'lucide-react';
import { requireTenantSession } from '~/server/session';
import { WyrdChart } from '~/components/CompactChart';
import { LiveTraceWaterfall } from '~/components/TraceWaterfall';
import { LiveRecordDetail } from '~/components/RecordDetail';
import { HoldNotice, LiveRecordTable, Pager, loadedRows, type PageAsk } from '~/components/RecordTable';
import { LiveFacetRail } from '~/components/FacetRail';
import { TimePicker } from '~/components/TimePicker';
import { OWN_FRAME, ScopeChip, ShellFrame } from '~/components/Shell';
import { MetricsExplorer } from '~/components/observe/MetricsExplorer';
import { Badge, cn } from '~/components/ui/primitives';
import { boardRevalidation } from '~/lib/revalidate';
import { mergedRail, useBoard, useLiveHold } from '~/lib/board';
import type { loader as spanLoader } from './tenant-observe-span';
import { useThemeMode } from '~/lib/chartTheme';

/** This page supplies its own breadcrumb, time control and status line. */
export const handle = OWN_FRAME;

/** Selecting a span or opening a facet reads only that; the list is not read again. */
export const shouldRevalidate = boardRevalidation('span', 'facets');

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
  const viewer = session.principalId;
  const asked = closed(readState(url.searchParams));
  const signal = asked.signal;
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) {
    return {
      tenantKey,
      viewer,
      state: asked,
      range: undefined,
      problem: inputProblem('Observe', applied.error.issues[0]),
      list: undefined,
      series: undefined,
      waterfall: undefined,
      record: undefined,
      openTraceId: null as string | null,
      openSpanId: null as string | null,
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
      viewer,
      state: listState,
      range,
      problem: rail,
      list: undefined,
      series: undefined,
      waterfall: undefined,
      record: undefined,
      openTraceId: null as string | null,
      openSpanId: null as string | null,
      openLogKey: null as string | null,
    };
  }
  const listed = validatePanel('RecordTable', inputs.list);
  if ('code' in listed) {
    return {
      tenantKey,
      viewer,
      state: listState,
      range,
      problem: listed,
      list: undefined,
      series: undefined,
      waterfall: undefined,
      record: undefined,
      openTraceId: null as string | null,
      openSpanId: null as string | null,
      openLogKey: null as string | null,
    };
  }

  const [traceId, spanId, logParam] = DETAIL_PARAMS.map((k) => url.searchParams.get(k));
  const metrics = signal === 'metrics';

  let parsedLog: unknown = undefined;
  if (logParam) {
    try {
      parsedLog = JSON.parse(logParam);
    } catch {
      parsedLog = logParam;
    }
  }

  // Metrics reads the selected metric's series, and its recorded points only while their inspector is open;
  // its explorer reads the metric names itself, so choosing a calculation never reads them again. The
  // population's overview, timeline and facets are the board's own reads from `observe/support`.
  const [list, waterfall, logRecord, series] = await Promise.all([
    !metrics || listState.points ? (loadPanel('RecordTable', listed.input, context) as Promise<RecordTableProps>) : undefined,
    traceId
      ? (loadPanel('TraceWaterfall', { traceId, ...(spanId ? { spanId } : {}) }, context) as Promise<
          TraceWaterfallProps | Problem
        >)
      : undefined,
    logParam
      ? (loadPanel('RecordDetail', { log: parsedLog }, context) as Promise<RecordDetailProps | Problem>)
      : undefined,
    inputs.series ? loadMetric(inputs.series, context) : undefined,
  ]);

  let spanRecord: RecordDetailProps | Problem | undefined = logRecord;
  let effectiveSpanId = spanId;
  if (traceId && !logParam) {
    if (!effectiveSpanId && waterfall && !('code' in waterfall) && waterfall.result.state === 'populated') {
      const tree = spanTree(waterfall.result.data);
      effectiveSpanId = tree[0]?.spanId ?? null;
    }
    if (effectiveSpanId) {
      spanRecord = (await loadPanel('RecordDetail', { traceId, spanId: effectiveSpanId }, context)) as
        | RecordDetailProps
        | Problem;
    }
  }

  return {
    tenantKey,
    viewer,
    state: listState,
    range,
    problem: undefined,
    list,
    series,
    waterfall,
    record: spanRecord,
    openTraceId: traceId,
    openSpanId: effectiveSpanId,
    openLogKey: logParam,
  };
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
  const spanFetcher = useFetcher<typeof spanLoader>();

  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const current = data.state;
  const isLogs = current.signal === 'logs';
  const label = { traces: 'Traces', logs: 'Logs', metrics: 'Metrics' }[current.signal];
  const metrics = current.signal === 'metrics';
  const boardFacets: readonly string[] = FACETS[listSignal(current)] ?? [];
  // Opened facets live in the URL, which a toggle changes without rerunning the loader; Logs opens Level and Service by default.
  const opened = searchParams.get('facets');
  const activeFacets = metrics ? [] : (opened === null ? (isLogs ? ['severity_text', 'service_name'] : []) : opened.split(',')).filter((c) => boardFacets.includes(c));

  // The population's support and each opened facet over the list's own tenant and window: read when they change, never for a page, sort or column.
  const counts = data.range && writeState({ ...population(current), from: data.range.from, to: data.range.to });
  const supportHref = (facet?: string) => {
    const search = new URLSearchParams(counts || undefined);
    if (facet) search.set('facet', facet);
    return `${base}/observe/support?${search}`;
  };
  const board = useBoard<Awaited<ReturnType<typeof observeSupport>>, FacetRailProps>({
    scope: counts && !data.problem && !metrics ? `${data.tenantKey}\n${counts}` : undefined,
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
  const boardProblems = [support.problem, ...Object.values(board.facets).map((read) => read.problem)].filter((p) => p !== undefined);

  // Live holds the list on screen while its reader works with it; a new workspace, population or list choice shows its own.
  const detailOpen = Boolean(data.openTraceId || data.openLogKey);
  const hold = useLiveHold(data.list, {
    live: current.live,
    scope: `${data.tenantKey}\n${writeState({ ...current, at: undefined, live: false })}`,
    opened: detailOpen,
    keys: (list) => {
      if (list?.result.state !== 'populated') return [];
      const rows = list.result.data.rows;
      const at = KEY_COLUMNS[listSignal(current)].map((name) => rows.columns.findIndex((c) => c.name === name));
      return rows.rows.map((row) => JSON.stringify(at.map((i) => row[i])));
    },
  });
  const list = hold.shown;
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
    const nextWhere = exists
      ? current.where.filter((w) => !(w.column === column && w.value === value && Boolean(w.not) === not))
      : [...current.where, { column, value, ...(not ? { not: true } : {}) }];
    go({ ...closed(current), where: nextWhere });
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

  /** A trace opens as its own page, carrying this list's search so its reads use the same range and Back returns here. */
  const openTrace = (traceId: string, spanId?: string) => {
    const next = withFacets(writeState(closed(current)));
    if (spanId) next.set('span', spanId);
    navigate(`${base}/observe/traces/${encodeURIComponent(traceId)}?${next.toString()}`);
  };

  const openLog = (keyObj: { time_unix_nano: string; wyrd_row_id: string }) => {
    const next = withFacets(writeState(current));
    next.set('log', JSON.stringify(keyObj));
    next.delete('trace');
    next.delete('span');
    navigate(`${base}/observe?${next.toString()}`);
  };

  const closeDetail = () => {
    navigate(`${base}/observe?${withFacets(writeState(closed(current)))}`);
  };

  // The selected span lives in the URL; its record is read alone, so no page loader re-runs.
  const selectedSpanId = data.openTraceId ? (searchParams.get('span') ?? data.openSpanId ?? undefined) : undefined;
  const selectSpan = (spanId: string) => {
    const next = new URLSearchParams(searchParams);
    next.set('span', spanId);
    setSearchParams(next, { replace: true, preventScrollReset: true });
    spanFetcher.load(`${base}/observe/span?${next}`);
  };
  const fetchedSpan = spanFetcher.data?.spanId === selectedSpanId ? spanFetcher.data?.record : undefined;
  const spanRecord = fetchedSpan ?? (data.openSpanId === selectedSpanId ? data.record : undefined);
  const spanPending = Boolean(selectedSpanId) && !spanRecord;
  // While the selected span's record is read, the last one shown stays, dimmed.
  const shownRecord = spanRecord ?? spanFetcher.data?.record ?? data.record;

  useEffect(() => {
    if (!detailOpen) return;
    const onKeyDown = (event: KeyboardEvent) => event.key === 'Escape' && closeDetail();
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  const handleDetailAction = (act: 'include' | 'exclude' | 'logs' | 'trace', val: string) => {
    if (act === 'include') toggleWhere(isLogs ? 'service_name' : 'name', val, false);
    else if (act === 'exclude') toggleWhere(isLogs ? 'service_name' : 'name', val, true);
    else if (act === 'logs') {
      navigate(
        `${base}/observe?${writeState({
          ...closed(current),
          at: undefined,
          signal: 'logs',
          where: [{ column: 'span_id', value: val }],
          where_sql: '',
        }).toString()}`
      );
    } else if (act === 'trace') {
      const next = writeState({ ...closed(current), at: undefined, signal: 'traces', where: [], where_sql: '' });
      navigate(`${base}/observe/traces/${encodeURIComponent(val)}?${next.toString()}`);
    }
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

  const traceSummary = useMemo(() => {
    const wf = data.waterfall;
    if (!wf || 'code' in wf || wf.result.state !== 'populated') return undefined;
    const spans = spanTree(wf.result.data);
    const root = spans.find((s) => s.depth === 0);
    const startIdx = wf.result.data.columns.findIndex((c) => c.name === 'start_time_unix_nano');
    const first = startIdx >= 0 ? wf.result.data.rows.map((r) => String(r[startIdx])).sort()[0] : undefined;
    return {
      root,
      start: first === undefined ? undefined : cellText('start_time_unix_nano', first),
      duration: Math.max(0, ...spans.map((s) => s.startMs + s.durationMs)),
      spans: spans.length,
      errors: spans.filter((s) => s.error).length,
    };
  }, [data.waterfall]);

  const logTableData = isLogs && list?.result.state === 'populated' ? list.result.data.rows : undefined;
  const logCols = logTableData?.columns ?? [];
  const logRows = logTableData?.rows ?? [];
  const logPage = isLogs && list?.result.state === 'populated' ? list.result.data.page : undefined;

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
  const scope = current.where.find((w) => w.column === 'service_name' && !w.not && typeof w.value === 'string');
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
    <ShellFrame
      crumbs={[{ label: 'Observe', to: `${base}/observe/overview` }, { label }]}
      status={
        loaded !== undefined || totals ? (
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
          {scope && <ScopeChip service={String(scope.value)} remove={buildUrl({ ...closed(current), where: filters })} />}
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
          {filters.map((clause, idx) => (
            <span key={`${clause.column}-${idx}`} className="inline-flex h-5 items-center gap-1 rounded-[2px] bg-[var(--surface-hover)] px-1.5 text-[11.5px] text-[var(--text)]">
              <code>
                {clause.column} {clause.not ? '≠' : '='} {JSON.stringify(clause.value)}
              </code>
              <Link
                to={buildUrl({ ...closed(current), where: current.where.filter((w) => w !== clause) })}
                aria-label={`Remove ${clause.column} filter`}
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
          {filters.length > 0 && (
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
        {data.problem ? (
          <div className="m-4 font-mono text-[12px] text-[var(--danger-text)]">
            {data.problem.title}: {data.problem.detail}
          </div>
        ) : current.signal === 'metrics' && data.range ? (
          <div className="px-6 py-4">
            <MetricsExplorer base={base} state={current} range={data.range} series={data.series} points={data.list} href={buildUrl} go={(next) => void go(next)} />
          </div>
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

              <div className="min-w-0 flex-1 overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)] shadow-[var(--card-shadow)]">
                <HoldNotice hold={hold} noun="records" />
                {logRows.length > 0 ? (
                  <div className="overflow-x-auto" {...hold.region}>
                    <table className="w-full text-left">
                      <thead>
                        <tr className="border-b border-[var(--border)] bg-[var(--surface-2)]/50 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">
                          <th className="w-[144px] px-3 py-2 font-normal whitespace-nowrap">Time</th>
                          <th className="w-[68px] px-2 py-2 font-normal whitespace-nowrap">Level</th>
                          <th className="w-[112px] px-2 py-2 font-normal whitespace-nowrap">Service</th>
                          <th className="px-3 py-2 font-normal">Message</th>
                          <th className="w-[100px] px-3 py-2 font-normal text-right">Trace</th>
                        </tr>
                      </thead>
                      <tbody className="divide-y divide-[var(--border-soft)]/70">
                        {logRows.map((row, rIdx) => {
                          const timeIdx = logCols.findIndex((c) => c.name === 'time_unix_nano');
                          const rowIdIdx = logCols.findIndex((c) => c.name === 'wyrd_row_id');
                          const sevTextIdx = logCols.findIndex((c) => c.name === 'severity_text');
                          const sevNumIdx = logCols.findIndex((c) => c.name === 'severity_number');
                          const svcIdx = logCols.findIndex((c) => c.name === 'service_name');
                          const bodyIdx = logCols.findIndex((c) => c.name === 'body_text' || c.name === 'body');
                          const excIdx = logCols.findIndex((c) => c.name === 'exception_type');
                          const tIdx = logCols.findIndex((c) => c.name === 'trace_id');

                          const keyObj =
                            timeIdx >= 0 && rowIdIdx >= 0
                              ? { time_unix_nano: String(row[timeIdx]), wyrd_row_id: String(row[rowIdIdx]) }
                              : null;
                          const serialized = keyObj ? JSON.stringify(keyObj) : '';

                          const sevNum = sevNumIdx >= 0 ? Number(row[sevNumIdx] ?? 0) : 0;
                          const sevText =
                            (sevTextIdx >= 0 ? String(row[sevTextIdx] ?? '') : '').toUpperCase() ||
                            (sevNum >= 17 ? 'ERROR' : sevNum >= 13 ? 'WARN' : sevNum >= 9 ? 'INFO' : 'DEBUG');
                          const isErr = sevNum >= 17 || sevText.includes('ERR') || sevText.includes('FATAL');
                          const isWarn = !isErr && (sevNum >= 13 || sevText.includes('WARN'));
                          const isDebug = !isErr && !isWarn && ((sevNum > 0 && sevNum < 9) || sevText.includes('DEBUG'));

                          const timeStr = timeIdx >= 0 ? cellText('time_unix_nano', row[timeIdx]) : '';
                          const svcStr = svcIdx >= 0 ? String(row[svcIdx] ?? '') : '';
                          const bodyStr = bodyIdx >= 0 ? String(row[bodyIdx] ?? '') : '';
                          const excStr = excIdx >= 0 && row[excIdx] ? String(row[excIdx]) : '';
                          const logTraceId = tIdx >= 0 && row[tIdx] ? String(row[tIdx]) : '';

                          return (
                            <tr
                              key={serialized || rIdx}
                              onClick={() => keyObj && openLog(keyObj)}
                              className={cn(
                                'cursor-pointer border-l-[3px] transition-colors',
                                isErr
                                  ? 'border-l-[var(--danger)] bg-[var(--danger-soft)]/35 hover:bg-[var(--danger-soft)]/60'
                                  : isWarn
                                    ? 'border-l-[var(--warn)] bg-[var(--warn-soft)]/25 hover:bg-[var(--warn-soft)]/50'
                                    : isDebug
                                      ? 'border-l-transparent opacity-70 hover:bg-[var(--surface-hover)] hover:opacity-100'
                                      : 'border-l-[var(--declare)]/40 hover:bg-[var(--surface-hover)]',
                                data.openLogKey === serialized && 'bg-[var(--declare-soft)] opacity-100'
                              )}
                            >
                              <td className="px-3 py-2 font-mono text-[11.5px] tabular-nums text-[var(--muted)] whitespace-nowrap">
                                {timeStr}
                              </td>
                              <td className="px-2 py-2 whitespace-nowrap">
                                <Badge tone={isErr ? 'danger' : isWarn ? 'warn' : isDebug ? 'neutral' : 'declare'}>
                                  {sevText}
                                </Badge>
                              </td>
                              <td className="px-2 py-2 font-mono text-[11.5px] text-[var(--text)] whitespace-nowrap">
                                {svcStr}
                              </td>
                              <td className="px-3 py-2">
                                <div className="flex flex-wrap items-center gap-2">
                                  <span className={cn('text-[13px]', isErr ? 'font-medium text-[var(--text)]' : 'text-[var(--text)]')}>
                                    {bodyStr}
                                  </span>
                                  {excStr && (
                                    <Badge tone="danger" className="text-[10.5px]">
                                      {excStr}
                                    </Badge>
                                  )}
                                </div>
                              </td>
                              <td className="px-3 py-2 text-right whitespace-nowrap">
                                {logTraceId && (
                                  <button
                                    type="button"
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      handleDetailAction('trace', logTraceId);
                                    }}
                                    className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-1.5 py-0.5 font-mono text-[10.5px] text-[var(--declare)] hover:border-[var(--declare)] cursor-pointer"
                                  >
                                    {logTraceId.slice(0, 8)} →
                                  </button>
                                )}
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                    {logPage && <Pager page={logPage} shown={`${fmtCount(logRows.length)} ${logRows.length === 1 ? 'record' : 'records'}`} onPage={onPage} />}
                  </div>
                ) : (
                  <p className="px-4 py-8 text-center font-mono text-[12px] text-[var(--muted)]">
                    No log records in this range.
                  </p>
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
                <div className="flex h-9 items-center gap-3 border-b border-[var(--border-soft)] px-4 text-[12.5px]">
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
                  <label className="ml-auto inline-flex items-center gap-2 text-[var(--muted)]">
                    Group by
                    <select
                      aria-label="Group by"
                      value={current.group ?? ''}
                      onChange={(e) => go({ ...closed(current), group: e.target.value || undefined })}
                      className="h-[26px] w-auto rounded-[2px] border-0 bg-[var(--surface-2)] px-2 font-mono text-[12px] text-[var(--text)] cursor-pointer"
                    >
                      <option value="">none</option>
                      {groupColumns(current).map((col) => (
                        <option key={col} value={col}>
                          {columnLabel(col)}
                        </option>
                      ))}
                    </select>
                  </label>
                  <button type="button" aria-expanded={filtersOpen} onClick={() => setFiltersOpen((o) => !o)} className={cn(tool, 'gap-1.5', filtersOpen && 'bg-[var(--surface-hover)]')}>
                    <Filter className="h-3 w-3" />
                    Filters{current.where.length ? ` · ${current.where.length}` : ''}
                  </button>
                  <span ref={setListTools} className="inline-flex" />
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
      {data.openLogKey && data.record && (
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
            {'code' in data.record ? (
              <p className="m-0 font-mono text-[12px] text-[var(--danger-text)]">{data.record.title}</p>
            ) : (
              <LiveRecordDetail record={data.record} onFilterAction={handleDetailAction} />
            )}
          </div>
        </aside>
      )}

      {/* Trace: one flat surface from the nav edge, in three bands (header, toolbar, split). */}
      {data.openTraceId && (
        <section
          role="dialog"
          aria-label="Trace"
          className="fixed top-0 right-0 bottom-0 left-[var(--nav-w,0px)] z-40 flex flex-col bg-[var(--surface)]"
        >
          <header className="flex shrink-0 items-start justify-between gap-3 border-b border-[var(--border)] px-4 py-3">
            <div className="min-w-0">
              <p className="m-0 flex flex-wrap items-center gap-2 text-[15px] font-semibold text-[var(--text)]">
                <strong>{traceSummary?.root?.name ?? 'Trace'}</strong>
                {traceSummary && traceSummary.errors > 0 && <Badge tone="danger">error</Badge>}
                {traceSummary?.root?.service && <Badge tone="declare">{traceSummary.root.service}</Badge>}
              </p>
              <p className="m-0 mt-1 font-mono text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">
                trace {data.openTraceId}
                {traceSummary && (
                  <>
                    {traceSummary.start ? ` · ${traceSummary.start}` : ''} · {fmtDuration(Math.round(traceSummary.duration))} ·{' '}
                    {fmtCount(traceSummary.spans)} spans · {fmtCount(traceSummary.errors)}{' '}
                    {traceSummary.errors === 1 ? 'error' : 'errors'}
                  </>
                )}
              </p>
            </div>
            <button
              type="button"
              aria-label="Close trace"
              onClick={closeDetail}
              className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-[2px] border border-transparent bg-transparent text-[var(--muted)] hover:border-[var(--border)] hover:text-[var(--text)] cursor-pointer"
            >
              <X className="h-4 w-4" />
            </button>
          </header>
          {data.waterfall && !('code' in data.waterfall) ? (
            <LiveTraceWaterfall
              waterfall={data.waterfall}
              record={shownRecord && !('code' in shownRecord) && !('log' in shownRecord.input) ? shownRecord : undefined}
              pending={spanPending}
              selectedSpanId={selectedSpanId}
              onSelectSpan={selectSpan}
              onFilterAction={handleDetailAction}
            />
          ) : data.waterfall ? (
            <p className="m-0 px-4 py-6 font-mono text-[12px] text-[var(--danger-text)]">{data.waterfall.title}</p>
          ) : null}
        </section>
      )}
    </ShellFrame>
  );
}
