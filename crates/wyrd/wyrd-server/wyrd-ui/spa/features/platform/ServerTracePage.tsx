/**
 * One operational trace: the server spans Wyrd retained for it, in the shared
 * trace workbench. It shows registered operations, timing, replica and outcome
 * only, and never joins to a workspace's records.
 */
import { useMemo } from 'react';
import { Link, useNavigate, useParams, useSearch } from '@tanstack/react-router';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ArrowLeft, ChevronRight } from 'lucide-react';
import { KeyValueList, LINK, Tabs, cn } from '@spa/components/ui/core';
import type { ServerSpan, Subsystem, TraceSpanSummary } from '@spa/generated/contracts';
import { InspectorFrame, clockTime, fmtSpanTime } from '@spa/features/trace/SpanInspector';
import { TraceWorkbench, defaultSpanId, plural } from '@spa/features/trace/TraceWorkbench';
import { fmtShortId } from '@spa/lib/format';
import { PLATFORM_PERFORMANCE } from '@spa/lib/platform';
import { parseInstantNanos } from '@spa/lib/time';
import { ShellSlot } from './PlatformShell';
import { serverTraceOptions } from './performance';
import { SECTIONS, parsePerformanceSearch, parseServerTraceSearch, type ServerTraceSearch } from './performance-search';

const SUBSYSTEMS: Readonly<Record<Subsystem, string>> = {
  http: 'HTTP',
  verification: 'Verification',
  gateway: 'Gateway',
  bifrost: 'Bifrost',
  otlp: 'OTLP',
};

const nanos = (instant: string) => String(parseInstantNanos(instant) ?? 0n);

/** A server span as the workbench draws it: its operation is the name and its replica the source. */
function drawn(span: ServerSpan): TraceSpanSummary {
  return {
    trace_id: span.trace_id,
    span_id: span.span_id,
    parent_span_id: span.parent_span_id,
    name: span.operation,
    service_name: span.replica,
    // A request-edge span records its method; every other operation runs inside the server.
    kind: span.http_method ? 2 : 1,
    status_code: span.outcome === 'error' ? 2 : 1,
    start_time: span.start_time,
    start_time_unix_nano: nanos(span.start_time),
    end_time_unix_nano: nanos(span.end_time),
    duration_nano: span.duration_ns,
    duration_ms: span.duration_ns / 1_000_000,
    matched: false,
  };
}

export default function ServerTracePage() {
  const { traceId = '' }: { traceId?: string } = useParams({ strict: false });
  const search = parseServerTraceSearch(useSearch({ strict: false }));
  const navigate = useNavigate();
  const read = useInfiniteQuery(serverTraceOptions(traceId));

  const pages = read.data?.pages;
  const recorded = useMemo(() => pages?.flatMap((page) => page.spans) ?? [], [pages]);
  const spans = useMemo(() => recorded.map(drawn), [recorded]);
  const bounds = useMemo(() => {
    if (spans.length === 0) return null;
    const starts = spans.map((span) => BigInt(span.start_time_unix_nano));
    const ends = spans.map((span) => BigInt(span.end_time_unix_nano));
    return {
      start: String(starts.reduce((least, each) => (each < least ? each : least))),
      end: String(ends.reduce((most, each) => (each > most ? each : most))),
    };
  }, [spans]);
  // Chosen from the first page alone, so loading more spans never moves the reader to another one.
  const first = pages?.[0];
  const opening = useMemo(() => first && defaultSpanId(first.spans.map(drawn)), [first]);
  const missing = pages?.reduce((sum, page) => sum + page.coverage.missing_parents, 0) ?? 0;

  const update = (patch: Partial<ServerTraceSearch>) =>
    void navigate({ to: '.', search: { ...search, ...patch } as never, resetScroll: false });
  const from = SECTIONS.find(({ id }) => id === search.section)?.label ?? 'Performance';

  return (
    <>
      <ShellSlot at="header">
        <nav aria-label="Breadcrumb" className="mr-auto min-w-0">
          <ol className="m-0 flex list-none items-center gap-2 p-0 text-[14px] whitespace-nowrap text-[var(--muted)]">
            <li>
              <Link
                to={PLATFORM_PERFORMANCE}
                search={parsePerformanceSearch(search) as never}
                className={cn(LINK, 'inline-flex items-center gap-1.5 font-semibold')}
              >
                <ArrowLeft size={15} aria-hidden="true" />
                {from}
              </Link>
            </li>
            <li className="flex items-center gap-2 max-sm:hidden">
              <ChevronRight size={14} aria-hidden="true" />
              Operational trace
            </li>
            <li aria-current="page" className="flex min-w-0 items-center gap-2">
              <ChevronRight size={14} aria-hidden="true" className="shrink-0" />
              <code title={traceId} className="truncate text-[12px]">
                {traceId}
              </code>
            </li>
          </ol>
        </nav>
        <span className="text-[13px] whitespace-nowrap text-[var(--muted)] max-sm:hidden">Platform spans only</span>
      </ShellSlot>
      <ShellSlot at="footer">
        Sampled server diagnostics<span className="px-3">·</span>UTC
      </ShellSlot>
      <TraceWorkbench
        key={traceId}
        spans={spans}
        bounds={bounds}
        read={read}
        title={`Trace ${fmtShortId(traceId)}`}
        source="replica"
        spanId={search.span ?? opening}
        view={search.view ?? 'waterfall'}
        timeZone="utc"
        onView={(view) => update({ view: view === 'waterfall' ? undefined : view })}
        onSelect={(span) => update({ span })}
        inspector={({ spanId, listed, ...place }) => {
          const span = recorded.find((each) => each.span_id === spanId);
          return (
            <InspectorFrame summary={listed} kind="Platform span" {...place}>
              <Tabs
                aria-label="Span fields"
                value="overview"
                onChange={() => {}}
                tabs={[{ id: 'overview', label: 'Overview' }]}
                className="px-[19px] [&>button]:h-[38px] [&>button]:text-[13px]"
              />
              <div className="px-[19px] py-3">{span ? <SpanFacts span={span} /> : 'This span is not among those loaded.'}</div>
            </InspectorFrame>
          );
        }}
      >
        {missing > 0 && (
          <p role="status" className="m-0 shrink-0 border-t border-[var(--border)] px-5 py-1.5 text-[12px] text-[var(--muted)]">
            Partial trace: {plural(missing, 'span')} {missing === 1 ? 'names a parent' : 'name parents'} not retained here and{' '}
            {missing === 1 ? 'starts its' : 'start their'} own branch.
          </p>
        )}
      </TraceWorkbench>
    </>
  );
}

/** Everything Wyrd retained of one server span. */
function SpanFacts({ span }: { span: ServerSpan }) {
  const facts: readonly (readonly [string, string | null | undefined])[] = [
    ['Subsystem', SUBSYSTEMS[span.subsystem]],
    ['Replica', span.replica],
    ['Role', span.role],
    ['Version', span.version],
    ['Started (UTC)', clockTime(nanos(span.start_time), 'utc')],
    ['Ended (UTC)', clockTime(nanos(span.end_time), 'utc')],
    ['Duration', fmtSpanTime(span.duration_ns / 1_000_000)],
    ['HTTP', span.http_method && [span.http_method, span.http_status_code].filter(Boolean).join(' ')],
    ['Error code', span.error_code],
    ['Span ID', span.span_id],
    ['Parent ID', span.parent_span_id],
  ];
  return <KeyValueList items={facts.flatMap(([label, value]) => (value ? [{ label, value, mono: true }] : []))} />;
}
