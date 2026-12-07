import { useState } from 'react';
import { Link, useLoaderData, type LoaderFunctionArgs } from 'react-router';
import { fmt, spanRows, type Read, type ServerSpan, type ServerTraceDetail } from '$lib/performance';
import { upstreamProblem } from '$lib/server/problem';
import { Crumbs } from '~/components/Crumbs';
import { ConsoleProblem } from '~/components/platform/console';
import { BODY, CONTROL } from '~/components/repositories/parts';
import { Pill } from '~/components/settings/parts';
import { LiveTraceWaterfall } from '~/components/TraceWaterfall';
import { KeyValueList, Notice, PageHeader } from '~/components/ui/primitives';
import { consoleRead } from '~/server/platform';

/**
 * One platform trace page: its retained server spans, bounded by the server,
 * and the cursor of the next page. A refusal, an unknown trace or a failed
 * read takes the waterfall's place.
 */
export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, async (session, url) => {
    const traceId = args.params.traceId ?? '';
    const cursor = url.searchParams.get('cursor');
    const path = `/telemetry/traces/${encodeURIComponent(traceId)}${cursor ? `?cursor=${encodeURIComponent(cursor)}` : ''}`;
    const response = await session.api('GET', path, undefined, args.request.signal);
    const trace: Read<ServerTraceDetail> = response.ok ? { ok: true, data: (await response.json()) as ServerTraceDetail } : { ok: false, problem: await upstreamProblem(response) };
    return { traceId, paged: cursor !== null, trace };
  });
}

/** What Wyrd retained of one platform span: operation, subsystem, replica and outcome, never a workspace record or payload. */
function SpanFacts({ span }: { span: ServerSpan }) {
  return (
    <div className="grid gap-3 p-4">
      <p className="m-0 flex flex-wrap items-center gap-2 font-mono text-[13px] font-semibold text-[var(--text)] [overflow-wrap:anywhere]">
        {span.operation}
        <Pill tone={span.outcome === 'error' ? 'danger' : 'ok'} label={span.outcome === 'error' ? 'Error' : 'OK'} />
      </p>
      <KeyValueList
        items={[
          { label: 'Subsystem', value: span.subsystem, mono: true },
          { label: 'Replica', value: span.replica, mono: true },
          { label: 'Role', value: span.role, mono: true },
          { label: 'Version', value: span.version, mono: true },
          { label: 'Started', value: span.start_time, mono: true },
          { label: 'Duration', value: fmt.seconds(span.duration_ns / 1e9), mono: true },
          ...(span.http_method ? [{ label: 'HTTP', value: `${span.http_method}${span.http_status_code ? ` ${span.http_status_code}` : ''}`, mono: true }] : []),
          ...(span.error_code ? [{ label: 'Error code', value: span.error_code, mono: true }] : []),
          { label: 'Span', value: span.span_id, mono: true },
          ...(span.parent_span_id ? [{ label: 'Parent', value: span.parent_span_id, mono: true }] : []),
        ]}
      />
    </div>
  );
}

/**
 * Console → one trace: the server spans Wyrd retained for it, as the shared
 * waterfall. A trace never opens in a workspace's Observe.
 */
export default function PlatformTraceDetail() {
  const { traceId, paged, trace } = useLoaderData<typeof loader>();
  const spans = trace.ok ? trace.data.spans : [];
  const [selected, setSelected] = useState<string | undefined>(undefined);
  const span = spans.find((each) => each.span_id === selected) ?? spans.find((each) => !each.parent_span_id) ?? spans[0];
  const missing = trace.ok ? trace.data.coverage.missing_parents : 0;
  const base = `/platform/ui/traces/${encodeURIComponent(traceId)}`;
  return (
    <>
      <title>Performance · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Performance', href: '/platform/ui/performance' }, { label: traceId }]} />
      <PageHeader
        eyebrow="Platform trace view"
        title={<span className="font-mono text-[18px] [overflow-wrap:anywhere]">{`Trace ${traceId}`}</span>}
        actions={
          <Link className={CONTROL} to="/platform/ui/performance">
            Back to Performance
          </Link>
        }
      />
      <div className={BODY}>
        <Notice title="Platform spans only" detail="This view shows this trace's platform spans; workspace records and payloads are not included." />
        {!trace.ok ? (
          <ConsoleProblem issue={trace.problem} />
        ) : (
          <>
            {missing > 0 && (
              <div data-testid="trace-coverage">
                <Notice
                  tone="warn"
                  title={`${missing} ${missing === 1 ? 'span has a parent' : 'spans have parents'} this view does not hold`}
                  detail="A client span, or one not retained. Those spans start their own branch."
                />
              </div>
            )}
            <div className="flex h-[560px] flex-col overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
              <LiveTraceWaterfall
                waterfall={{ input: { traceId: trace.data.trace_id }, result: { state: 'populated', data: spanRows(trace.data) } }}
                selectedSpanId={span?.span_id}
                onSelectSpan={setSelected}
                detail={span ? <SpanFacts span={span} /> : <p className="m-0 px-4 py-8 text-center font-mono text-[12px] text-[var(--muted)]">No span on this page.</p>}
              />
            </div>
            {(trace.data.next_cursor || paged) && (
              <nav className="flex gap-2" aria-label="Trace pages">
                {paged && (
                  <Link className={CONTROL} to={base}>
                    First spans
                  </Link>
                )}
                {trace.data.next_cursor && (
                  <Link className={CONTROL} to={`${base}?cursor=${encodeURIComponent(trace.data.next_cursor)}`} data-testid="trace-next">
                    Later spans
                  </Link>
                )}
              </nav>
            )}
          </>
        )}
      </div>
    </>
  );
}
