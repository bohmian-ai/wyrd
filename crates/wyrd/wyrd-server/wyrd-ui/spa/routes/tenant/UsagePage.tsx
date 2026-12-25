/**
 * Settings → Usage (`/t/$tenantKey/settings/usage`), matching
 * `design/new_style/usage/review.md` layout C.
 *
 * One report per UTC calendar month. Switching the view, hiding a source and
 * exporting use the report already read. The server measures and prices; this
 * page lays its answer out, and a measure the server could not prove reads as
 * unknown, never as zero. Bytes stay exact integers in every sum, label and
 * export; only a chart coordinate or a share is a rounded number.
 */
import { useState, type ReactNode } from 'react';
import { useNavigate } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { Download } from 'lucide-react';
import { TimelineChart, formatQuantity, type TimePlot } from '@spa/components/Charts';
import { Segmented } from '@spa/components/library';
import {
  Button,
  FOCUS,
  Notice,
  PageHeader,
  Section,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import type { UsageEstimate, UsageReport, UsageSource } from '@spa/generated/contracts';
import { downloadCsv } from '@spa/lib/csv';
import { fmtBytes, fmtInstant, fmtNumber } from '@spa/lib/format';
import type { UsageSearch } from '@spa/lib/investigation';
import { problemGuidance, shownProblem } from '@spa/lib/problems';
import { usageQueryOptions } from '@spa/lib/queries';
import { ManageStorage } from './ManageStorage';
import { SubscriptionSection } from './SubscriptionSection';
import { useTenantSession } from './TenantLayout';

const DAY_MS = 24 * 60 * 60_000;
const GIB = 1024 ** 3;

/** Every source's name, what the server counts in it, and its colour. */
const SOURCES: Record<UsageSource, { readonly label: string; readonly counts: string; readonly color: string }> = {
  traces: { label: 'Traces', counts: 'Accepted spans', color: 'var(--declare)' },
  logs: { label: 'Logs', counts: 'Log records', color: 'var(--service-1)' },
  metrics: { label: 'Metrics', counts: 'Metric points', color: 'var(--service-2)' },
  verification: { label: 'Verification evidence', counts: 'Retained run evidence', color: 'var(--service-3)' },
  gateway: { label: 'Gateway', counts: 'Gateway records', color: 'var(--series-3)' },
  custom_data: { label: 'Custom data', counts: 'Rows in custom Bifrost tables', color: 'var(--series-5)' },
  other_managed: { label: 'Other managed data', counts: 'Other managed rows', color: 'var(--muted)' },
};

/** Chart units, by the largest day drawn. */
const SCALES = [
  [GIB, 'GiB'],
  [1024 ** 2, 'MiB'],
  [1024, 'KiB'],
  [1, 'bytes'],
] as const;

const NUMERIC = 'text-right tabular-nums whitespace-nowrap';
const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
const FIGURE = 'm-0 text-[23px] font-semibold tracking-[-0.03em] tabular-nums text-[var(--text)]';

/** One UTC calendar month. */
interface Month {
  readonly key: string;
  readonly name: string;
  readonly startMs: number;
  readonly endMs: number;
}

function utcMonth(year: number, index: number): Month {
  const startMs = Date.UTC(year, index, 1);
  return {
    key: new Date(startMs).toISOString().slice(0, 7),
    name: new Intl.DateTimeFormat('en-US', { month: 'long', timeZone: 'UTC' }).format(startMs),
    startMs,
    endMs: Date.UTC(year, index + 1, 1),
  };
}

const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
const DATE = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });

/** An exact decimal charge as money; one too small to show says so instead of reading as zero. */
function money(amount: string, currency: string): string {
  const format = new Intl.NumberFormat('en-US', { style: 'currency', currency });
  const text = format.format(amount as `${number}`);
  const smallest = 10 ** -(format.resolvedOptions().maximumFractionDigits ?? 2);
  return Number(amount) > 0 && Number(amount) < smallest ? `<${format.format(smallest)}` : text;
}

/** Exact byte-microseconds as GiB-months of a whole calendar month. */
function gibMonths(byteMicroseconds: string, month: Month): string {
  const value = Number(byteMicroseconds) / (GIB * (month.endMs - month.startMs) * 1000);
  return formatQuantity(value, { kind: 'metric', unit: 'GiB-months' });
}

/** One period figure of the right column. */
function Figure({ title, provisional, children }: { readonly title: string; readonly provisional?: boolean; readonly children: ReactNode }) {
  return (
    <Section
      title={title}
      aria-label={title}
      className="[&>header]:bg-[var(--surface-2)]"
      actions={provisional && <span className="text-[13px] text-[var(--muted)]">Provisional</span>}
    >
      <div className="grid gap-1.5">{children}</div>
    </Section>
  );
}

function Charge({ label, amount, currency, total }: { readonly label: string; readonly amount: string | null | undefined; readonly currency: string; readonly total?: boolean }) {
  return (
    <div className={cn('flex justify-between gap-3 text-[13px]', total && 'mt-1 border-t border-[var(--border)] pt-2')}>
      <dt>{label}</dt>
      <dd className="m-0 font-semibold tabular-nums" title={amount ? `${amount} ${currency}` : undefined}>
        {amount ? money(amount, currency) : 'Unknown'}
      </dd>
    </div>
  );
}

function Charges({ estimate, month }: { readonly estimate: UsageEstimate | null | undefined; readonly month: Month }) {
  if (!estimate) {
    return (
      <Figure title="Estimated charges">
        <p className={NOTE}>No pricing configured</p>
      </Figure>
    );
  }
  const { currency } = estimate;
  return (
    <Figure title="Estimated charges" provisional={estimate.provisional}>
      <dl className="m-0 grid gap-1">
        <Charge label="Monthly base" amount={estimate.base_amount} currency={currency} />
        <Charge label="Ingress" amount={estimate.ingress_amount} currency={currency} />
        <Charge label="Standalone storage" amount={estimate.storage_amount} currency={currency} />
        <Charge label={`Total · ${currency}`} amount={estimate.total_amount} currency={currency} total />
      </dl>
      <p className={NOTE}>
        {month.name} {new Date(month.startMs).getUTCFullYear()} · Before tax and model calls
      </p>
      {!estimate.total_amount && <p className={NOTE}>A charge is unknown until its whole month is measured.</p>}
    </Figure>
  );
}

export default function UsagePage({ search }: { readonly search: UsageSearch }) {
  const session = useTenantSession();
  const navigate = useNavigate();
  const [now] = useState(() => Date.now());
  const [hidden, setHidden] = useState<ReadonlySet<UsageSource>>(new Set());

  const today = new Date(now);
  const months = [0, 1, 2].map((back) => utcMonth(today.getUTCFullYear(), today.getUTCMonth() - back));
  const [year, index] = (search.month ?? months[0].key).split('-').map(Number);
  const month = utcMonth(year, index - 1);
  const view = search.view ?? 'chart';

  const query = useQuery(
    usageQueryOptions(session.tenant, session.principal_id, {
      from: new Date(month.startMs).toISOString(),
      to: new Date(month.endMs).toISOString(),
      granularity: 'day',
    }),
  );
  const report = query.data;

  function show(next: UsageSearch) {
    const merged = { ...search, ...next };
    void navigate({
      to: `/t/${encodeURIComponent(session.tenant)}/settings/usage` as never,
      search: {
        ...(merged.month && merged.month !== months[0].key && { month: merged.month }),
        ...(merged.view === 'table' && { view: merged.view }),
      } as never,
      resetScroll: false,
    });
  }

  function exportCsv(from: UsageReport) {
    const rows = from.buckets.map((bucket) => [bucket.start.slice(0, 10), bucket.source, String(bucket.bytes)]);
    downloadCsv(`${session.tenant}-usage-${month.key}.csv`, [['date_utc', 'source', 'accepted_bytes'], ...rows]);
  }

  return (
    <>
      <PageHeader
        title={
          <span className="flex flex-wrap items-center gap-x-5 gap-y-2">
            Usage
            <Segmented
              label="Month"
              className="tracking-normal"
              options={months.map(({ key, name }) => ({ value: key, label: name }))}
              value={month.key}
              onChange={(key) => show({ month: key })}
            />
          </span>
        }
        actions={
          report && (
            <Button type="button" onClick={() => exportCsv(report)}>
              <Download size={15} aria-hidden="true" />
              Export CSV
            </Button>
          )
        }
      />
      <div className="@container grid grid-cols-1 gap-4 p-4 sm:px-6">
        {session.hosted_billing && <SubscriptionSection session={session} />}
        {report ? (
          <Report
            report={report}
            month={month}
            now={now}
            view={view}
            onView={(next) => show({ view: next })}
            hidden={hidden}
            onToggle={(source) => {
              const next = new Set(hidden);
              if (!next.delete(source)) next.add(source);
              // The chart always draws at least one source.
              if (next.size < report.totals.length) setHidden(next);
            }}
          />
        ) : query.isError ? (
          <Unavailable error={query.error} retrying={query.isFetching} onRetry={() => void query.refetch()} />
        ) : (
          <p role="status" className={NOTE}>
            Loading {month.name} usage…
          </p>
        )}
      </div>
    </>
  );
}

/** Why there is no report: a refusal and a failed read are different problems, and neither is zero usage. */
function Unavailable({ error, retrying, onRetry }: { readonly error: unknown; readonly retrying: boolean; readonly onRetry: () => void }) {
  const problem = shownProblem(error);
  if (problem.status === 403) {
    return (
      <Notice
        tone="warn"
        title="You can’t read usage in this workspace"
        detail="Usage requires usage:read. Ask a workspace administrator for access."
        code={problem.code}
      />
    );
  }
  return (
    <Notice tone="danger" title="Usage is unavailable" detail={problemGuidance(problem)} code={problem.code}>
      <Button type="button" size="xs" disabled={retrying} onClick={onRetry}>
        {retrying ? 'Retrying…' : 'Retry'}
      </Button>
    </Notice>
  );
}

function Report({
  report,
  month,
  now,
  view,
  onView,
  hidden,
  onToggle,
}: {
  readonly report: UsageReport;
  readonly month: Month;
  readonly now: number;
  readonly view: 'chart' | 'table';
  readonly onView: (view: 'chart' | 'table') => void;
  readonly hidden: ReadonlySet<UsageSource>;
  readonly onToggle: (source: UsageSource) => void;
}) {
  const open = now < month.endMs;
  /** First instant with a value: the accounting start or the retention cutoff, whichever is later. */
  const countedMs = Math.max(Date.parse(report.accounting_start), Date.parse(report.retained_from));
  const counted = countedMs < month.endMs;
  const partial = counted && countedMs > month.startMs;
  const firstMs = partial ? countedMs : month.startMs;
  const lastMs = Math.min(now, month.endMs - 1);
  const span = `${DAY.formatRange(firstMs, Math.max(firstMs, lastMs))}, ${new Date(month.startMs).getUTCFullYear()} · UTC`;

  // A day before counting began or still to come has no value, rather than zero.
  const byDay = new Map(report.buckets.map((bucket) => [`${Date.parse(bucket.start)}|${bucket.source}`, BigInt(bucket.bytes)]));
  const days = Array.from({ length: (month.endMs - month.startMs) / DAY_MS }, (_, day) => month.startMs + day * DAY_MS).filter(
    (startMs) => startMs <= now && startMs + DAY_MS > countedMs,
  );
  const sources = report.totals.map(({ source }) => source);
  const bytesOf = (startMs: number, source: UsageSource) => byDay.get(`${startMs}|${source}`) ?? 0n;
  const dayTotal = (startMs: number, of = sources) => of.reduce((sum, source) => sum + bytesOf(startMs, source), 0n);
  const isToday = (startMs: number) => startMs + DAY_MS > now;

  const shown = sources.filter((source) => !hidden.has(source));
  const largest = Math.max(0, ...days.map((startMs) => Number(dayTotal(startMs, shown))));
  const [scale, unit] = SCALES.find(([size]) => largest >= size) ?? SCALES[SCALES.length - 1];
  const plot: TimePlot = {
    from: new Date(month.startMs).toISOString(),
    to: new Date(month.endMs).toISOString(),
    intervalMs: DAY_MS,
    mark: 'bar',
    stacked: true,
    series: shown.map((source) => ({
      id: source,
      label: SOURCES[source].label,
      quantity: { kind: 'metric', unit },
      points: days.map((startMs) => ({ at: new Date(startMs).toISOString(), value: Number(bytesOf(startMs, source)) / scale })),
    })),
  };

  const { storage, storage_period: accrued, freshness } = report;
  const measured = accrued.standalone_byte_microseconds !== '0';
  return (
    <div className="grid grid-cols-1 gap-4">
      <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
        <p className={NOTE}>{counted ? span : `${month.name} ${new Date(month.startMs).getUTCFullYear()} · UTC`}</p>
        <p className={NOTE}>
          {open ? 'Recording in progress' : 'Closed period'}
          {report.provisional && ' · Totals may change'}
          {freshness.oldest_pending_at && ` · Data accepted since ${fmtInstant(Date.parse(freshness.oldest_pending_at))} is still being counted`}
        </p>
      </div>
      {!counted && <Notice tone="warn" title={`${month.name} was not recorded`} detail={`Usage is recorded from ${DATE.format(countedMs)}. Earlier usage is unknown.`} />}
      {partial && <Notice tone="warn" title={`Usage is recorded from ${DATE.format(countedMs)}`} detail="Earlier usage this month is unknown, so its ingress cannot be charged completely." />}

      <div className="grid grid-cols-1 items-start gap-4 @min-[1040px]:grid-cols-[minmax(0,1fr)_270px]">
        <div className="grid min-w-0 grid-cols-1 gap-4">
          <Section
            title={view === 'chart' ? `Daily ingress · ${unit}` : 'Daily ingress'}
            aria-label="Daily ingress"
            padded={false}
            className="[&>header]:bg-[var(--surface-2)]"
            actions={
              <Segmented
                label="Show as"
                options={[
                  { value: 'chart', label: 'Chart' },
                  { value: 'table', label: 'Table' },
                ]}
                value={view}
                onChange={onView}
              />
            }
          >
            {view === 'chart' ? (
              <div className="grid grid-cols-1 gap-3 p-4">
                <TimelineChart
                  plot={plot}
                  colors={shown.map((source) => SOURCES[source].color)}
                  partial={hidden.size > 0}
                  height={190}
                  ariaLabel={`Accepted ingress per day, ${month.name}`}
                  timeZone="utc"
                  legend={false}
                />
                <div role="group" aria-label="Sources shown" className="flex flex-wrap gap-x-3.5 gap-y-1.5">
                  {sources.map((source) => (
                    <button
                      key={source}
                      type="button"
                      aria-pressed={!hidden.has(source)}
                      onClick={() => onToggle(source)}
                      className={cn(
                        'inline-flex cursor-pointer items-center gap-1.5 rounded-sm border-0 bg-transparent p-0 text-[12.5px] text-[var(--text)]',
                        hidden.has(source) && 'text-[var(--muted)] line-through',
                        FOCUS,
                      )}
                    >
                      <Swatch source={source} />
                      {SOURCES[source].label}
                    </button>
                  ))}
                </div>
              </div>
            ) : (
              <div className="max-h-[320px] overflow-auto">
                <Table aria-label="Accepted ingress per day" className="text-[13px]">
                  <TableHead>
                    <tr>
                      <TableHeaderCell>Day (UTC)</TableHeaderCell>
                      {sources.map((source) => (
                        <TableHeaderCell key={source} className="text-right">
                          {SOURCES[source].label}
                        </TableHeaderCell>
                      ))}
                      <TableHeaderCell className="text-right">Total</TableHeaderCell>
                    </tr>
                  </TableHead>
                  <tbody>
                    {days.map((startMs) => (
                      <TableRow key={startMs}>
                        <TableCell className="text-[13px] whitespace-nowrap">
                          {DAY.format(startMs)}
                          {isToday(startMs) && ' *'}
                        </TableCell>
                        {sources.map((source) => (
                          <Bytes key={source} bytes={bytesOf(startMs, source)} />
                        ))}
                        <Bytes bytes={dayTotal(startMs)} />
                      </TableRow>
                    ))}
                  </tbody>
                </Table>
              </div>
            )}
            {open && <p className={cn(NOTE, 'px-4 pb-3', view === 'table' && 'pt-3')}>{view === 'table' && '* '}Today is still being counted.</p>}
          </Section>

          <Section title="Accepted by source" aria-label="Accepted by source" padded={false} className="[&>header]:bg-[var(--surface-2)]">
            <Table className="text-[13px]">
              <TableHead>
                <tr>
                  <TableHeaderCell>Source</TableHeaderCell>
                  <TableHeaderCell className="hidden @min-[690px]:table-cell">What counts</TableHeaderCell>
                  <TableHeaderCell className="text-right">Accepted</TableHeaderCell>
                  <TableHeaderCell className="hidden text-right @min-[690px]:table-cell">Bytes</TableHeaderCell>
                  <TableHeaderCell className="text-right">Share</TableHeaderCell>
                </tr>
              </TableHead>
              <tbody>
                {report.totals.map(({ source, bytes }) => (
                  <TableRow key={source}>
                    <TableCell className="text-[13px]">
                      <span className="flex items-center gap-2">
                        <Swatch source={source} />
                        {SOURCES[source].label}
                      </span>
                    </TableCell>
                    <TableCell className="hidden text-[13px] text-[var(--muted)] @min-[690px]:table-cell">{SOURCES[source].counts}</TableCell>
                    <TableCell className={cn('text-[13px] font-semibold', NUMERIC)}>{counted ? fmtBytes(bytes) : '—'}</TableCell>
                    <TableCell className={cn('hidden text-[13px] @min-[690px]:table-cell', NUMERIC)}>{counted ? fmtNumber(bytes) : '—'}</TableCell>
                    <TableCell className={cn('text-[13px]', NUMERIC)}>
                      {counted && report.total_bytes > 0 ? `${((Number(bytes) / Number(report.total_bytes)) * 100).toFixed(1)}%` : '—'}
                    </TableCell>
                  </TableRow>
                ))}
              </tbody>
            </Table>
            <p className={cn(NOTE, 'px-4 py-3')}>Retries, compaction and reads do not add to accepted bytes.</p>
          </Section>
        </div>

        <div className="grid gap-4 @min-[560px]:grid-cols-2 @min-[1040px]:grid-cols-1">
          <Figure title="Accepted ingress" provisional={report.provisional}>
            <p className={FIGURE} title={counted ? `${fmtNumber(report.total_bytes)} bytes` : undefined}>
              {counted ? fmtBytes(report.total_bytes) : 'Unknown'}
            </p>
            <p className={NOTE}>
              {counted ? span : `Not recorded in ${month.name}.`}
              <br />
              Counted once when accepted.
            </p>
          </Figure>
          <Figure title="Storage now">
            {storage ? (
              <>
                <p className={FIGURE} title={`${fmtNumber(storage.stored_bytes)} bytes`}>
                  {fmtBytes(storage.stored_bytes)}
                </p>
                <p className={NOTE}>
                  All stored objects across all periods, including {fmtBytes(storage.standalone_bytes)} of standalone objects.
                </p>
                <p className={NOTE}>
                  {fmtInstant(Date.parse(storage.measured_at))}
                  {storage.provisional && ' · May change'}
                </p>
              </>
            ) : (
              <p className={NOTE}>Not measured yet. Storage is measured hourly.</p>
            )}
            <ManageStorage measuredAt={storage?.measured_at} />
          </Figure>
          <Figure title="Standalone storage time" provisional={accrued.provisional}>
            {accrued.complete ? (
              <>
                <p className={FIGURE}>{gibMonths(accrued.standalone_byte_microseconds, month)}</p>
                <p className={NOTE}>Object size × time stored during {month.name}.</p>
              </>
            ) : (
              <>
                <p className={FIGURE}>Unknown</p>
                <p className={NOTE}>
                  {measured && `At least ${gibMonths(accrued.standalone_byte_microseconds, month)}. `}
                  Some of {month.name} is not measured.
                </p>
              </>
            )}
          </Figure>
          <Charges estimate={report.estimate} month={month} />
        </div>
      </div>
    </div>
  );
}

function Swatch({ source }: { readonly source: UsageSource }) {
  return <span aria-hidden="true" className="inline-block h-[9px] w-[9px] shrink-0 rounded-[2px]" style={{ backgroundColor: SOURCES[source].color }} />;
}

function Bytes({ bytes }: { readonly bytes: bigint }) {
  return (
    <TableCell className={cn('text-[13px]', NUMERIC)} title={`${fmtNumber(bytes)} bytes`}>
      {fmtBytes(bytes)}
    </TableCell>
  );
}
