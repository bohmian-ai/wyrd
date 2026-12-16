/**
 * One trace as its own page: the waterfall, and the selected span's record in
 * a right pane. The loader reads both together (`TraceWaterfall`, and
 * `RecordDetail` for `?span=`) over the fixed bounds the link carries, and
 * `back` is the exact Observe list it was opened from. The URL's span is the
 * one selection; choosing another reads only its record, through
 * `observe/span` over the same bounds, and clearing it shows the trace's own
 * facts. A Thread link, a span of this trace included, opens its full URL
 * with the Service it names over the same bounds.
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { useFetcher, useLoaderData, useNavigate, useRevalidator, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import { RangeSchema, cellText, inputProblem, loadPanel, spanTree, type LoadContext, type Problem, type RecordDetailProps, type TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtCount, fmtDuration, fmtShortId } from 'wyrd-ai-ui/format';
import { appliedRange, closed, moved, readState, spanLogs, stateRange, traceHref, withClause, writeState, type ObserveState } from '$lib/observe-host';
import { requireTenantSession } from '~/server/session';
import { boardRevalidation } from '~/lib/revalidate';
import { writeDetail } from '$lib/cards-host';
import { LiveTraceWaterfall, type ThreadLinks, type TraceView } from '~/components/TraceWaterfall';
import { OWN_FRAME, SPAN_FETCHER, ShellFrame, spanReads } from '~/components/Shell';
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
  const viewer = session.principalId;
  if (!applied.success) return { tenantKey, viewer, traceId, spanId: null, range: undefined, problem: inputProblem('Observe', applied.error.issues[0]) as Problem, waterfall: undefined, record: undefined };
  /** The fixed bounds this trace was read over; a relative range resolves once, here. */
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
  return { tenantKey, viewer, traceId, spanId, range, problem: undefined, waterfall, record };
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
  const spanFetcher = useFetcher<typeof spanLoader>({ key: SPAN_FETCHER });
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;

  /** The Observe list this trace was opened from, exactly, when the link names one of this tenant's. */
  const asked = searchParams.get('back');
  const back = asked === `${base}/observe` || asked?.startsWith(`${base}/observe?`) ? asked : `${base}/observe`;
  const listed = readState(new URLSearchParams(back.split('?')[1] ?? ''));
  /** The list's state over the trace's fixed bounds, which every Observe link from here keeps. */
  const state = closed(data.range ? { ...listed, from: data.range.from, to: data.range.to, at: undefined } : listed);
  const observe = (next: ObserveState) => navigate(`${base}/observe?${writeState(moved(state, next))}`);

  /**
   * The trace read this page's span reads were asked under, the first read's
   * `seq` under it, and what the latest one asked for.
   */
  const reads = useRef<{ loaded: typeof data; first: number; key: string } | undefined>(undefined);
  /**
   * The shared span fetcher outlives this page, so it can still hold an
   * answer from an earlier visit, or one asked before the trace was last read
   * that settles after it. Only an answer to a read asked under the trace's
   * latest read counts: that read, a refusal included, is never covered by an
   * older record, and its viewer is never taken from one.
   */
  const answer = reads.current?.loaded === data && (spanFetcher.data?.seq ?? -1) >= reads.current.first ? spanFetcher.data : undefined;

  /**
   * The viewer the newest answer, the trace's or a span's, was read as. After
   * another tab signs in as someone else, a span read names the new viewer
   * before this page's trace is read again; every record read as anyone else
   * is then dropped, so a refusal is never undone by a previous viewer's
   * record on reselection. The trace read as the previous viewer is hidden
   * and read again as the new one. The shell reads the same span fetcher, so
   * its Recent follows the new viewer in the render the answer arrives in.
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

  const waterfall = !stale && data.waterfall && !('code' in data.waterfall) ? data.waterfall : undefined;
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

  // The URL's span is the one selection: a click, a key, the graph, a Thread link and history all change only it.
  const selectedSpanId = searchParams.get('span') ?? undefined;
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
  /** A record answered during this visit, for this trace read, as this viewer, so one read for another trace or viewer never shows here. */
  const fetched = answer?.viewer === viewer && answer.traceId === data.traceId ? answer : undefined;
  const loaded = data.viewer === viewer ? data.record : undefined;
  // Only the selected span's own record shows: while it is read, no other span's record stands in for it.
  const shownRecord = selectedSpanId ? ((fetched?.spanId === selectedSpanId ? fetched.record : undefined) ?? (data.spanId === selectedSpanId ? loaded : undefined)) : undefined;
  const spanPending = Boolean(selectedSpanId) && !shownRecord;
  /**
   * Whatever changed the span (a row, a same-trace Thread link, Back), a span
   * whose record this page has not read as this viewer is read once, by
   * viewer, trace and span, per trace read: a fresh trace read shows no span
   * read before it, so it never counts one as asked. The loader read its first
   * span; any other is read alone over the trace's fixed bounds.
   */
  useEffect(() => {
    const key = `${viewer}/${data.traceId}/${selectedSpanId}`;
    if (!selectedSpanId || !data.range || shownRecord || (reads.current?.loaded === data && reads.current.key === key)) return;
    const seq = ++spanReads.seq;
    spanReads.active = { seq, trace: data };
    reads.current = { loaded: data, first: reads.current?.loaded === data ? reads.current.first : seq, key };
    spanFetcher.load(`${base}/observe/span?${new URLSearchParams({ trace: data.traceId, span: selectedSpanId, from: data.range.from, to: data.range.to, seq: String(seq) })}`);
  }, [viewer, data, selectedSpanId, shownRecord]);

  const onFilterAction = (act: 'include' | 'exclude' | 'logs' | 'trace', val: string) => {
    if (act === 'include' || act === 'exclude') observe(withClause({ ...state, signal: 'traces' }, { column: 'name', value: val, ...(act === 'exclude' ? { not: true } : {}) }));
    else if (act === 'logs') observe(spanLogs(state, data.traceId, val));
    else if (data.range) navigate(traceHref(base, val, data.range, back));
  };

  /** A Thread relationship opens its exact Card, or its span over the fixed window this trace was read in, scoped to the Service it names. */
  const links: ThreadLinks = {
    card: (ref) => `${base}/cards/detail${writeDetail(ref)}`,
    span: (traceId, spanId, service) =>
      data.range ? traceHref(base, traceId, data.range, `${base}/observe?${writeState({ ...state, signal: 'traces', where: service ? [{ column: 'service_name', value: service }] : [], where_sql: '' })}`, spanId) : back,
  };

  /** The view the reader chose; the status line names only that view's shortcuts. */
  const [view, setView] = useState<TraceView>('waterfall');
  /** Waterfall and Tree rows move and fold by arrow keys; Graph nodes are buttons, reached by Tab and selected by Enter or a click. */
  const shortcuts = view === 'graph' ? 'Tab move · Enter or click select' : '↑↓ move · ←→ fold · Enter select';

  const rootName = summary?.root?.name ?? fmtShortId(data.traceId);
  const selectedName = spans.find((s) => s.spanId === selectedSpanId)?.name;
  const recordProblem = shownRecord && 'code' in shownRecord ? shownRecord : undefined;

  const facts = summary && (
    <div className="flex flex-col">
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
      status={spans.length ? `${fmtCount(spans.length)} spans${selectedName ? ` · ${selectedName}` : ''} · ${shortcuts}` : undefined}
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
        {stale ? null : data.problem ? (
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
            links={links}
            view={view}
            onViewChange={setView}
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
