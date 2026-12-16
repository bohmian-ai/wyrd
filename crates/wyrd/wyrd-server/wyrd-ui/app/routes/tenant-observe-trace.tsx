/**
 * One trace as its own page: the waterfall, and the selected span's record in
 * a right pane. The loader reads both together (`TraceWaterfall`, and
 * `RecordDetail` for `?span=`) over the fixed bounds the link carries, and
 * `back` is the exact Observe list it was opened from. The URL's span is the
 * one selection; choosing another reads only its record, through
 * `observe/span`, and clearing it shows the trace's own facts.
 */
import { useEffect, useMemo, useState } from 'react';
import { useFetcher, useLoaderData, useNavigate, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, cellText, inputProblem, loadPanel, spanTree, type LoadContext, type Problem, type RecordDetailProps, type TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtCount, fmtDuration, fmtShortId } from 'wyrd-ai-ui/format';
import { appliedRange, closed, moved, readState, spanLogs, stateRange, traceHref, withClause, writeState, type ObserveState } from '$lib/observe-host';
import { requireTenantSession } from '~/server/session';
import { boardRevalidation } from '~/lib/revalidate';
import { LiveTraceWaterfall } from '~/components/TraceWaterfall';
import { OWN_FRAME, ShellFrame } from '~/components/Shell';
import type { loader as spanLoader } from './tenant-observe-span';

/** This page supplies its own breadcrumb and status line. */
export const handle = OWN_FRAME;

/** Selecting a span reads only its record; the trace is not read again. */
export const shouldRevalidate = boardRevalidation('span');

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const traceId = params.traceId ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const asked = closed(readState(url.searchParams));
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) return { tenantKey, traceId, spanId: null, range: undefined, problem: inputProblem('Observe', applied.error.issues[0]) as Problem, waterfall: undefined, record: undefined };
  const range = stateRange(asked, applied.data);
  const context: LoadContext = {
    executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)),
    range,
    signal: request.signal,
  };
  const spanId = url.searchParams.get('span');
  const [waterfall, record] = await Promise.all([
    loadPanel('TraceWaterfall', { traceId, ...(spanId ? { spanId } : {}) }, context) as Promise<TraceWaterfallProps | Problem>,
    spanId ? (loadPanel('RecordDetail', { traceId, spanId }, context) as Promise<RecordDetailProps | Problem>) : undefined,
  ]);
  return { tenantKey, traceId, spanId, range, problem: undefined, waterfall, record };
}

const rootOf = (waterfall: TraceWaterfallProps | Problem | undefined) =>
  waterfall && !('code' in waterfall) && waterfall.result.state === 'populated' ? spanTree(waterfall.result.data).find((s) => s.depth === 0) : undefined;

export const meta = ({ data, params }: { data?: Awaited<ReturnType<typeof loader>>; params: { traceId?: string } }) => [
  { title: `${rootOf(data?.waterfall)?.name ?? params.traceId ?? 'Trace'} · Traces · Wyrd` },
];

export default function TenantObserveTrace() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const spanFetcher = useFetcher<typeof spanLoader>();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;

  /** The Observe list this trace was opened from, exactly, when the link names one of this tenant's. */
  const asked = searchParams.get('back');
  const back = asked === `${base}/observe` || asked?.startsWith(`${base}/observe?`) ? asked : `${base}/observe`;
  const listed = readState(new URLSearchParams(back.split('?')[1] ?? ''));
  /** The list's state over the trace's fixed bounds, which every Observe link from here keeps. */
  const state = closed(data.range ? { ...listed, from: data.range.from, to: data.range.to, at: undefined } : listed);
  const observe = (next: ObserveState) => navigate(`${base}/observe?${writeState(moved(state, next))}`);

  const waterfall = data.waterfall && !('code' in data.waterfall) ? data.waterfall : undefined;
  const spans = useMemo(() => (waterfall?.result.state === 'populated' ? spanTree(waterfall.result.data) : []), [waterfall]);
  const summary = useMemo(() => {
    if (waterfall?.result.state !== 'populated') return undefined;
    const startIdx = waterfall.result.data.columns.findIndex((c) => c.name === 'start_time_unix_nano');
    const first = startIdx >= 0 ? waterfall.result.data.rows.map((r) => String(r[startIdx])).sort()[0] : undefined;
    return {
      root: spans.find((s) => s.depth === 0),
      start: first === undefined ? undefined : cellText('start_time_unix_nano', first),
      duration: Math.max(0, ...spans.map((s) => s.startMs + s.durationMs)),
      errors: spans.filter((s) => s.error).length,
      services: [...new Set(spans.map((s) => s.service).filter((s): s is string => Boolean(s)))],
    };
  }, [waterfall, spans]);

  // The URL's span is the one selection: a click, a key, the graph and history all change only it.
  // The loader read its first span; any other is read alone, keyed by tenant, trace, bounds and span.
  const selectedSpanId = searchParams.get('span') ?? undefined;
  const spanHref = selectedSpanId && data.range && `${base}/observe/span?${new URLSearchParams({ trace: data.traceId, span: selectedSpanId, from: data.range.from, to: data.range.to })}`;
  const initial = selectedSpanId !== undefined && selectedSpanId === data.spanId ? data.record : undefined;
  const [requested, setRequested] = useState<string>();
  useEffect(() => {
    if (!spanHref || initial || requested === spanHref) return;
    setRequested(spanHref);
    spanFetcher.load(spanHref);
  }, [spanHref, initial]);
  const fetched = requested === spanHref && spanFetcher.state === 'idle' ? spanFetcher.data?.record : undefined;
  const shownRecord = initial ?? fetched;
  const spanPending = Boolean(selectedSpanId) && !shownRecord;
  const clearSpan = () => {
    const next = new URLSearchParams(searchParams);
    next.delete('span');
    setSearchParams(next, { preventScrollReset: true });
  };
  const selectSpan = (spanId: string) => {
    if (spanId === selectedSpanId) return;
    const next = new URLSearchParams(searchParams);
    next.set('span', spanId);
    setSearchParams(next, { preventScrollReset: true });
  };

  const onFilterAction = (act: 'include' | 'exclude' | 'logs' | 'trace', val: string) => {
    if (act === 'include' || act === 'exclude') observe(withClause({ ...state, signal: 'traces' }, { column: 'name', value: val, ...(act === 'exclude' ? { not: true } : {}) }));
    else if (act === 'logs') observe(spanLogs(state, data.traceId, val));
    else if (data.range) navigate(traceHref(base, val, data.range, back));
  };

  const rootName = summary?.root?.name ?? fmtShortId(data.traceId);
  const selectedName = spans.find((s) => s.spanId === selectedSpanId)?.name;
  const recordProblem = shownRecord && 'code' in shownRecord ? shownRecord : undefined;

  const facts = summary && (
    <div className="flex flex-col">
      <div className="border-b border-[var(--border-soft)] px-3.5 pt-3 pb-2.5">
        <p className="m-0 mb-1 text-[11.5px] text-[var(--muted)]">Trace</p>
        <h2 className="m-0 truncate text-[14px] font-semibold">{rootName}</h2>
      </div>
      <dl className="m-0 grid grid-cols-[92px_minmax(0,1fr)] gap-x-2.5 gap-y-[7px] px-3.5 py-3 text-[12.5px]">
        {(
          [
            ['Trace', <span className="font-mono text-[12px] [overflow-wrap:anywhere]">{data.traceId}</span>],
            ['Started', summary.start ?? '—'],
            ['Duration', fmtDuration(Math.round(summary.duration))],
            ['Spans', fmtCount(spans.length)],
            ['Errors', fmtCount(summary.errors)],
            ['Services', summary.services.join(', ') || '—'],
          ] as const
        ).map(([label, value]) => (
          <div key={label} className="contents">
            <dt className="text-[var(--muted)]">{label}</dt>
            <dd className="m-0 min-w-0 text-[var(--text)]">{value}</dd>
          </div>
        ))}
      </dl>
      <p className="m-0 px-3.5 text-[12px] text-[var(--muted)]">Select a span to read its record.</p>
    </div>
  );

  return (
    <ShellFrame
      crumbs={[{ label: 'Observe', to: back }, { label: 'Traces', to: back }, { label: rootName, title: data.traceId }]}
      status={spans.length ? `${fmtCount(spans.length)} spans${selectedName ? ` · ${selectedName}` : ''}` : undefined}
      scroll={false}
    >
      <div className="flex flex-none flex-wrap items-baseline gap-x-3.5 gap-y-1 px-4 pt-3.5 pb-3">
        <h1 className="m-0 text-[17px] font-semibold tracking-[-0.02em]">{rootName}</h1>
        <span className="flex flex-wrap items-baseline gap-x-3.5 text-[12px] text-[var(--muted)]">
          <span>
            trace <b className="font-mono font-normal text-[var(--text)]">{fmtShortId(data.traceId)}</b>
          </span>
          {summary && (
            <>
              {summary.start && (
                <span>
                  start <b className="font-mono font-normal text-[var(--text)]">{summary.start}</b>
                </span>
              )}
              <span>
                duration <b className="font-mono font-normal text-[var(--text)]">{fmtDuration(Math.round(summary.duration))}</b>
              </span>
              <span>
                <b className="font-mono font-normal text-[var(--text)]">{fmtCount(spans.length)}</b> spans
              </span>
              <span className={summary.errors ? 'text-[var(--danger-text)]' : undefined}>
                <b className="font-mono font-normal">{fmtCount(summary.errors)}</b> {summary.errors === 1 ? 'error' : 'errors'}
              </span>
            </>
          )}
        </span>
      </div>
      <div className="flex min-h-0 flex-1 flex-col border-t border-[var(--border-soft)]">
        {data.problem ? (
          <p className="m-0 px-4 py-6 font-mono text-[12px] text-[var(--danger-text)]">{data.problem.title}</p>
        ) : waterfall ? (
          <LiveTraceWaterfall
            waterfall={waterfall}
            record={shownRecord && !('code' in shownRecord) && !('log' in shownRecord.input) ? shownRecord : undefined}
            pending={spanPending}
            selectedSpanId={selectedSpanId}
            selectFirst={false}
            onSelectSpan={selectSpan}
            onClearSpan={clearSpan}
            onFilterAction={onFilterAction}
            detail={
              !selectedSpanId ? (
                (facts ?? undefined)
              ) : recordProblem ? (
                <p className="m-0 px-4 py-6 font-mono text-[12px] text-[var(--danger-text)]">{recordProblem.title}</p>
              ) : undefined
            }
          />
        ) : data.waterfall && 'code' in data.waterfall ? (
          <p className="m-0 px-4 py-6 font-mono text-[12px] text-[var(--danger-text)]">{data.waterfall.title}</p>
        ) : null}
      </div>
    </ShellFrame>
  );
}
