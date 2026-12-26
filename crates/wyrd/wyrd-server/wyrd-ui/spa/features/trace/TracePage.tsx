/**
 * Trace detail: one workspace trace in the workbench, beside the selected
 * span's record and its correlated logs.
 *
 * Views share one set of spans, so switching between them reads nothing. The
 * search a trace was opened from travels with it as `origin`: it decides which
 * spans are marked as matches and where the return link goes.
 */
import { useEffect, useMemo, useState } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ArrowLeft, Link2 } from 'lucide-react';
import { ShareDialog } from '@spa/components/ShareDialog';
import { CONTROL, CopyButton, PageHeader, ProblemNotice, cn } from '@spa/components/ui/core';
import type { TraceShortLinkState } from '@spa/generated/contracts';
import { fmtShortId } from '@spa/lib/format';
import {
  observeSearchFromOrigin,
  traceSearchFromLink,
  type TraceSearch,
  type TraceSelection,
} from '@spa/lib/investigation';
import { traceSpansInfiniteQueryOptions } from '@spa/lib/queries';
import { readTimeZoneMode, unixNanoRange } from '@spa/lib/time';
import { TopBarActions, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { SpanInspector, Swatch, serviceColor, serviceLabel } from './SpanInspector';
import { TraceWorkbench, defaultSpanId } from './TraceWorkbench';

export default function TracePage({
  selection,
  shortLinkOverride,
}: {
  readonly selection?: TraceSelection;
  readonly shortLinkOverride?: TraceShortLinkState;
}) {
  const session = useTenantSession();
  const linked = useMemo(
    () => (shortLinkOverride ? traceSearchFromLink(shortLinkOverride) : null),
    [shortLinkOverride],
  );
  if (linked && !linked.ok) {
    return (
      <>
        <PageHeader title="Trace" />
        <div className="max-w-[640px] p-6">
          <ProblemNotice problem={linked.problem} />
        </div>
      </>
    );
  }
  const shown = linked?.value ?? selection;
  if (!shown) return null;
  return (
    <TraceInspector
      key={`${session.tenant}:${session.principal_id}:${shown.traceId}`}
      tenant={session.tenant}
      viewer={session.principal_id}
      selection={shown}
    />
  );
}

function TraceInspector({
  tenant,
  viewer,
  selection,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly selection: TraceSelection;
}) {
  const recordRecent = useRecordRecent();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const { traceId, origin } = selection;
  const [timeZone] = useState(readTimeZoneMode);

  const spansQuery = useInfiniteQuery(
    traceSpansInfiniteQueryOptions(
      tenant,
      viewer,
      traceId,
      origin
        ? { highlight_from: origin.from, highlight_to: origin.to, highlight_filters: origin.filters }
        : {},
    ),
  );

  const allSpans = useMemo(() => spansQuery.data?.pages.flatMap((page) => page.items) ?? [], [spansQuery.data]);
  const services = useMemo(() => [...new Set(allSpans.map((span) => span.service_name ?? ''))], [allSpans]);

  const hasSpans = allSpans.length > 0;
  useEffect(() => {
    if (!hasSpans) return;
    recordRecent({
      key: `trace:${tenant}:${traceId}`,
      href: `${base}/observe/traces/${encodeURIComponent(traceId)}`,
      label: `Trace ${fmtShortId(traceId)}`,
    });
  }, [base, hasSpans, recordRecent, tenant, traceId]);

  // The server reports the whole trace's bounds with the first page, however few spans are loaded.
  const first = spansQuery.data?.pages[0];
  const traceStart = first?.trace_start_time_unix_nano;
  const traceEnd = first?.trace_end_time_unix_nano;

  // Chosen from the first page alone, so loading more spans never moves the reader to another one.
  const openingSpan = useMemo(() => first && defaultSpanId(first.items), [first]);
  const spanId = selection.span ?? openingSpan;

  function update(patch: Partial<TraceSearch>) {
    const { traceId: _path, ...search } = { ...selection, ...patch };
    void navigate({
      to: `${base}/observe/traces/${encodeURIComponent(traceId)}` as never,
      search: Object.fromEntries(Object.entries(search).filter(([, value]) => value !== undefined)) as never,
      resetScroll: false,
    });
  }

  return (
    <>
      <TopBarActions>
        {origin && (
          <Link
            to={`${base}/observe` as never}
            search={observeSearchFromOrigin(origin) as never}
            aria-label="Back to results"
            title="Back to results"
            className={cn(CONTROL, 'border-transparent bg-transparent px-2 text-[13px]')}
          >
            <ArrowLeft size={16} aria-hidden="true" />
            <span className="max-[900px]:hidden">Back to results</span>
          </Link>
        )}
        <span className="relative inline-flex">
          <Link2 size={16} aria-hidden="true" className="pointer-events-none absolute top-2 left-2" />
          <CopyButton
            text={() => window.location.href}
            label="Copy link"
            className={cn(
              CONTROL,
              'border-transparent bg-transparent pr-2 pl-[30px] text-[13px] max-[521px]:w-8 max-[521px]:pr-0 max-[521px]:text-[0px]',
            )}
          />
        </span>
        <ShareDialog
          tenantKey={tenant}
          buildTarget={() => ({
            route_kind: 'trace',
            trace_id: traceId,
            span_id: spanId,
            view: selection.view,
            origin,
            log_scope: selection.logScope,
            log: selection.log,
          })}
        />
      </TopBarActions>

      <TraceWorkbench
        spans={allSpans}
        bounds={traceStart && traceEnd ? { start: traceStart, end: traceEnd } : null}
        read={spansQuery}
        title={`Trace ${fmtShortId(traceId)}`}
        source="service"
        spanId={spanId}
        view={selection.view ?? 'waterfall'}
        timeZone={timeZone}
        onView={(next) => update({ view: next === 'waterfall' ? undefined : next })}
        onSelect={(span) => update({ span, log: undefined })}
        inspector={(place) => (
          <SpanInspector
            {...place}
            tenant={tenant}
            viewer={viewer}
            base={base}
            timeZone={timeZone}
            selection={{ ...selection, span: place.spanId }}
            traceRange={traceStart && traceEnd ? unixNanoRange(traceStart, traceEnd) : null}
            // A link to a span's logs has to name the span, even one the reader never picked.
            onUpdate={(patch) => update({ span: place.spanId, ...patch })}
          />
        )}
      >
        {hasSpans && (
          <ul
            aria-label="Services"
            className="m-0 mt-auto flex min-h-6 shrink-0 list-none flex-wrap items-center justify-end gap-x-3 gap-y-0.5 border-t border-[var(--border)] bg-[var(--nav-surface)] px-3.5 py-0.5 text-[12px] text-[var(--muted)]"
          >
            {services.map((name) => (
              <li key={name} className="inline-flex min-w-0 items-center gap-1.5">
                <Swatch color={serviceColor(name)} />
                <span className="truncate">{serviceLabel(name)}</span>
              </li>
            ))}
          </ul>
        )}
      </TraceWorkbench>
    </>
  );
}
