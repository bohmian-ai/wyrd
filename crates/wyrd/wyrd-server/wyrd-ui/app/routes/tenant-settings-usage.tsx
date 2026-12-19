import { useMemo, useState } from 'react';
import { useLoaderData, useLocation, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import { Seg, guidance, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, MONO, NUM, TD } from '~/components/repositories/parts';
import { SeriesChart } from '~/components/settings/SeriesChart';
import { FOOT, Pill, STATS } from '~/components/settings/parts';
import { MetricCard, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { requireTenantSession } from '~/server/session';

/** The closed source vocabulary of `GET /v1/tenants/{tenantKey}/usage`. */
type UsageSource = CardTypes.UsageSource;
/** One UTC calendar month a person can pick. */
type Period = { key: string; start: number; end: number };

/** The current UTC calendar month of `now` and the two before it, newest first. */
function periods(now: number): Period[] {
  const today = new Date(now);
  return [0, 1, 2].map((back) => {
    const start = Date.UTC(today.getUTCFullYear(), today.getUTCMonth() - back, 1);
    const end = Date.UTC(today.getUTCFullYear(), today.getUTCMonth() - back + 1, 1);
    return { key: new Date(start).toISOString().slice(0, 7), start, end };
  });
}

/** Chart or Table shows the month already read. */
export const shouldRevalidate = exceptParams('view');

/**
 * One read of the picked month's daily usage. The server sums every source
 * and day in one grouped query; this page only lays the answer out. A refusal
 * or unavailable accounting is its safe problem, never zero usage.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const now = Date.now();
  const choices = periods(now);
  const period = choices.find(({ key }) => key === url.searchParams.get('period')) ?? choices[0];
  const shown = { tenant: { key: session.tenantKey, name: session.tenantName }, viewer: session.principalId, now, periods: choices, period };
  const range = new URLSearchParams({ from: new Date(period.start).toISOString(), to: new Date(period.end).toISOString(), granularity: 'day' });
  try {
    return { ...shown, report: await read<CardTypes.UsageReport>(session, `/usage?${range}`), problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { ...shown, report: null, problem: safeProblem(cause) as ShownProblem };
  }
}

const DAY = 86_400_000;
const LABELS: Record<UsageSource, [string, string]> = {
  traces: ['Traces', 'Spans accepted by trace ingest'],
  logs: ['Logs', 'Log records accepted by ingest'],
  metrics: ['Metrics', 'Metric points accepted by ingest'],
  verification: ['Verification evidence', 'Evidence that verification runs retain'],
  gateway: ['Gateway capture', 'Prompts and responses LLM Gateway captures'],
  custom_data: ['Custom data', 'Rows appended to your own Bifrost tables'],
  other_managed: ['Other managed data', 'Other rows Wyrd stores for this workspace'],
};
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const int = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const two = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const one = new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 });
const pad = (n: number) => String(n).padStart(2, '0');
/** Decimal gigabytes: 1 GB = 1,000,000,000 bytes. */
const gb = (n: number) => `${two.format(n / 1e9)} GB`;
const bytes = (n: number) => `${int.format(n)} bytes`;
const pct = (n: number) => `${one.format(n * 100)}%`;
const day = (ms: number) => `${new Date(ms).getUTCDate()} ${MONTHS[new Date(ms).getUTCMonth()]}`;
const instant = (ms: number) => {
  const d = new Date(ms);
  return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}, ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC`;
};
const monthName = (start: number) => new Date(start).toLocaleString('en-US', { month: 'long', year: 'numeric', timeZone: 'UTC' });
/** The chart's axis unit, by the largest day it draws. */
const SCALES = [
  [1e9, 'GB'],
  [1e6, 'MB'],
  [1e3, 'kB'],
  [1, 'bytes'],
] as const;
const AXIS = Object.fromEntries(SCALES.map(([size, unit]) => [unit, (v: number) => one.format(v / size)])) as Record<(typeof SCALES)[number][1], (v: number) => string>;

/**
 * Settings → Usage: what this workspace sends Wyrd to store in a calendar
 * month, counted once when it is accepted, with retained storage reported
 * apart. The server sums every day and source; this page lays the answer out.
 * Days not counted yet, before accounting started, or past history retention
 * show no value, never zero. Stored bytes are the server's measure; the
 * accepted data they hold and the compression are not measured, never
 * inferred. Plans, allowances and charges are not part of this page.
 */
export default function TenantSettingsUsage() {
  const data = useLoaderData<typeof loader>();
  const location = useLocation();
  const { period: p, report, now } = data;
  const here = (params: Record<string, string | null>) => {
    const query = new URLSearchParams(location.search);
    for (const [key, value] of Object.entries(params)) {
      if (value === null) query.delete(key);
      else query.set(key, value);
    }
    return `${location.pathname}${query.size ? `?${query}` : ''}`;
  };
  const view = new URLSearchParams(location.search).get('view') === 'table' ? 'table' : 'chart';
  /** Sources the chart legend hides; kept here so Table then Chart keeps the selection. */
  const [hidden, setHidden] = useState<ReadonlySet<string>>(new Set());
  const toggle = (label: string) =>
    setHidden((was) => {
      const next = new Set(was);
      if (!next.delete(label)) next.add(label);
      return next;
    });
  const open = now < p.end;
  const partial = open ? Math.floor((now - p.start) / DAY) : -1;
  /** The first instant with a value: accounting start or history retention, whichever is later. */
  const counted = report ? Math.max(Date.parse(report.accounting_start), Date.parse(report.retained_from)) : Infinity;
  const totals = report?.totals ?? [];
  /** Every server source, in the server's order: the chart, tables and CSV never regroup them. */
  const { days, series } = useMemo(() => {
    const days = Array.from({ length: Math.round((p.end - p.start) / DAY) }, (_, d) => p.start + d * DAY);
    const byDay = new Map(report?.buckets.map((bucket) => [`${Date.parse(bucket.start)}|${bucket.source}`, bucket.bytes]));
    const series = (report?.totals ?? []).map(({ source }) => ({
      key: source,
      label: LABELS[source][0],
      values: days.map((start) => (start >= now || start + DAY <= counted ? null : (byDay.get(`${start}|${source}`) ?? 0))),
    }));
    return { days, series };
  }, [p, report, now, counted]);
  const dayTotal = (d: number) => series.reduce((sum, s) => sum + (s.values[d] ?? 0), 0);
  const top = Math.max(0, ...days.map((_, d) => dayTotal(d)));
  const [, unit] = SCALES.find(([size]) => top >= size) ?? SCALES[3];
  const csv = `data:text/csv;charset=utf-8,${encodeURIComponent(`${['date_utc,source,accepted_bytes', ...(report?.buckets ?? []).map((b) => `${b.start.slice(0, 10)},${b.source},${b.bytes}`)].join('\n')}\n`)}`;
  const fresh = report?.freshness;
  const through = fresh ? (fresh.oldest_pending_at ?? fresh.last_projected_at) : null;
  const ago = (ms: number) => {
    const minutes = Math.max(0, Math.floor((now - ms) / 60_000));
    if (minutes < 60) return `${minutes} min ago`;
    return minutes < 1440 ? `${Math.floor(minutes / 60)} h ago` : `${Math.floor(minutes / 1440)} d ago`;
  };
  const muted = 'text-[var(--muted)]';

  return (
    <>
      <title>{`Usage · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        title="Usage"
        description={`What ${data.tenant.name} sends Wyrd to store, counted once when Wyrd accepts it.`}
        actions={
          report && (
            <a className={CONTROL} href={csv} download={`${data.tenant.key}-usage-${p.key}.csv`} data-testid="usage-csv">
              Export CSV
            </a>
          )
        }
      />
      <div className={BODY}>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
          <Seg label="Billing period" items={data.periods.map((q, i) => ({ key: q.key, label: monthName(q.start), current: q.key === p.key, to: here({ period: i === 0 ? null : q.key }) }))} />
          <span className={cn('flex flex-wrap gap-x-3 gap-y-1 font-mono text-[11.5px]', muted)} data-testid="usage-freshness">
            <span>
              {day(p.start)} – {day(p.end - 1)} {new Date(p.start).getUTCFullYear()}, UTC
            </span>
            {report && fresh && (
              <>
                {!open ? (
                  <span>Closed period</span>
                ) : through && fresh.last_projected_at ? (
                  <span>
                    Counted through {instant(Date.parse(through))} · updated {ago(Date.parse(fresh.last_projected_at))}
                  </span>
                ) : (
                  <span>Not counted yet</span>
                )}
                {fresh.pending_summaries > 0 && (
                  <span data-testid="usage-pending">
                    {int.format(fresh.pending_summaries)} {fresh.pending_summaries === 1 ? 'summary' : 'summaries'} still being counted
                  </span>
                )}
                {counted > p.start && <span>Counted from {instant(counted)}</span>}
              </>
            )}
          </span>
        </div>

        {data.problem ? (
          <div data-testid="usage-problem">
            {data.problem.status === 403 ? (
              <Notice
                tone="warn"
                title="You can't read usage in this workspace"
                detail="Reading usage needs the usage:read permission. Ask a workspace administrator to grant it."
                code={data.problem.code}
              />
            ) : (
              <Notice tone="danger" title="Usage is unavailable" detail={`${guidance(data.problem)} Usage is not shown as zero while it cannot be read.`} code={data.problem.code} />
            )}
          </div>
        ) : (
          report && (
            <>
              <Section
                padded={false}
                title="Accepted ingress"
                actions={
                  <>
                    <span className="text-[13px]">
                      <b data-testid="usage-total">{gb(report.total_bytes)}</b> <span className={cn(MONO, muted)}>{bytes(report.total_bytes)}</span>
                    </span>
                    {report.provisional && (
                      <span data-testid="usage-provisional">
                        <Pill tone="info" label="May still grow" />
                      </span>
                    )}
                    <Seg
                      label="Show as"
                      items={[
                        { key: 'chart', label: 'Chart', current: view === 'chart', to: here({ view: null }) },
                        { key: 'table', label: 'Table', current: view === 'table', to: here({ view: 'table' }) },
                      ]}
                    />
                  </>
                }
              >
                {view === 'chart' ? (
                  <div className="p-4">
                    <SeriesChart bars label={`Accepted ingress per day, ${monthName(p.start)}`} x={days} series={series} xFormat={day} yFormat={AXIS[unit]} unit={unit} hidden={hidden} onToggle={toggle} />
                  </div>
                ) : (
                  <DataTable label="Accepted ingress per day" columns={['Day (UTC)', ...series.map((s) => s.label), 'Total']} right={[...series.map((s) => s.label), 'Total']}>
                    {days.map(
                      (start, d) =>
                        series.some((s) => s.values[d] !== null) && (
                          <tr key={start}>
                            <td className={cn(TD, 'whitespace-nowrap')}>
                              {day(start)}
                              {d === partial ? ' (so far)' : ''}
                            </td>
                            {series.map((s) => (
                              <td key={s.key} className={NUM} title={bytes(s.values[d] ?? 0)}>
                                {gb(s.values[d] ?? 0)}
                              </td>
                            ))}
                            <td className={cn(NUM, 'font-semibold')} title={bytes(dayTotal(d))}>
                              {gb(dayTotal(d))}
                            </td>
                          </tr>
                        ),
                    )}
                  </DataTable>
                )}
              </Section>

              <Section padded={false} title="By source">
                <DataTable label="Accepted ingress by source" columns={['Source', 'What counts', 'Accepted', 'Bytes', 'Share']} right={['Accepted', 'Bytes', 'Share']}>
                  {totals.map((t) => (
                    <tr key={t.source}>
                      <td className={cn(TD, 'font-medium whitespace-nowrap')}>{LABELS[t.source][0]}</td>
                      <td className={cn(TD, 'text-[12.5px]', muted)}>{LABELS[t.source][1]}</td>
                      <td className={NUM}>{gb(t.bytes)}</td>
                      <td className={cn(NUM, muted)}>{bytes(t.bytes)}</td>
                      <td className={NUM}>{report.total_bytes ? pct(t.bytes / report.total_bytes) : '—'}</td>
                    </tr>
                  ))}
                </DataTable>
                <p className={cn(FOOT, 'm-0')}>Storing, publishing, compacting, replaying, replicating and reading accepted data never count again. A retried submission counts once.</p>
              </Section>

              <Section
                title="Retained storage"
                description="All periods, now. Reported apart from ingress."
                actions={
                  report.storage.provisional && (
                    <span data-testid="retained-provisional">
                      <Pill tone="info" label="May still change" />
                    </span>
                  )
                }
                data-testid="retained"
              >
                <div className={STATS}>
                  <MetricCard label="Stored, compressed" value={<span data-testid="retained-stored">{gb(report.storage.stored_bytes)}</span>} detail={bytes(report.storage.stored_bytes)} />
                  <MetricCard label="Accepted data it holds" value={<span className={muted}>Not measured</span>} detail="Accepted ingress above is exact" />
                  <MetricCard label="Compression" value={<span className={muted}>Not measured</span>} detail="accepted ÷ stored" />
                </div>
              </Section>
            </>
          )
        )}
      </div>
    </>
  );
}
