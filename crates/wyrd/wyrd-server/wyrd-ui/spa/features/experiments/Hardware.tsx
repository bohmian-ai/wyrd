/**
 * What the machine and process that ran one Run measured: one row per
 * resource over the same elapsed time. A sample the producer could not take is
 * a gap, and a Run recorded without hardware says so instead of reading zero.
 */
import { useState } from 'react';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ChevronDown } from 'lucide-react';
import { CurveChart, DASHES } from '@spa/components/Charts';
import { NextPageButton, PagedRead } from '@spa/components/library';
import { EmptyState, FOCUS, cn } from '@spa/components/ui/core';
import type { RunRecord } from '@spa/generated/contracts';
import { NOTE, PAD } from '@spa/features/cards/parts';
import { CORES, fmtElapsed, fmtMetric, hardwareGroups, type HardwareGroup, type HardwareUnit } from '@spa/lib/experiment';
import { fmtNumber } from '@spa/lib/format';
import { SERIES_COLORS } from '@spa/lib/plot';
import { runHardwareQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

/** Cores drawn before the reader chooses others. */
const FIRST_CORES = 5;

/** What one step of a chart's axis is worth and how it is written, so a resource's own size picks MiB or GiB. */
function scaleOf(unit: HardwareUnit, largest: number): readonly [size: number, suffix: string] {
  if (unit === null) return [1, ''];
  if (unit === 'percent') return [1, '%'];
  return largest >= 2 ** 30 ? [2 ** 30, ' GiB'] : [2 ** 20, ' MiB'];
}

/** A series without its family, which its chart already names → "bytes_recv", "3". */
const shortName = (name: string) => name.slice(name.indexOf('.') + 1).replace(/^cpu_percent_per_core\./, 'core ');

export function Hardware({ run }: { readonly run: RunRecord }) {
  const { tenant, principal_id } = useTenantSession();
  const { hardware } = run;
  const samples = useInfiniteQuery({
    ...runHardwareQueryOptions(tenant, principal_id, run.run_id),
    enabled: hardware.enabled,
  });
  if (!hardware.enabled) {
    return (
      <EmptyState
        title="Hardware recording was off"
        description="This Run has no hardware samples, which says nothing about how much it used. Turn hardware recording on when you start a Run to see it here."
      />
    );
  }
  const limitations = hardware.limitations ?? [];
  return (
    <>
      <PagedRead query={samples} loading="Loading hardware samples…">
        {(pages) => {
          const recorded = pages.flatMap(({ items }) => items);
          const groups = hardwareGroups(recorded, hardware, run.started_at);
          if (groups.length === 0) return <EmptyState title="No hardware samples yet" description="Recording is on, and no sample has arrived." />;
          const times = groups.flatMap(({ series }) => series.flatMap(({ points }) => points.map(({ x }) => x)));
          const range = [Math.min(0, times.reduce((a, b) => Math.min(a, b))), times.reduce((a, b) => Math.max(a, b))] as const;
          return (
            <>
              <p className={cn(NOTE, PAD, 'flex flex-wrap items-center gap-3 border-b border-[var(--border)] py-2.5')}>
                {fmtNumber(recorded.length)} samples loaded, by time since the Run started
                <NextPageButton query={samples}>Load later samples</NextPageButton>
              </p>
              {groups.map((group) =>
                group.title === CORES ? (
                  <details key={group.title} className="group border-b border-[var(--border)]">
                    <summary className={cn(PAD, 'flex min-h-11 cursor-pointer list-none items-center gap-2 text-[14px] font-semibold', FOCUS)}>
                      <ChevronDown size={14} aria-hidden="true" className="-rotate-90 group-open:rotate-0" />
                      {group.series.length} CPU cores
                    </summary>
                    <Resource group={group} range={range} choose />
                  </details>
                ) : (
                  <Resource key={group.title} group={group} range={range} />
                ),
              )}
            </>
          );
        }}
      </PagedRead>
      {limitations.length > 0 && (
        <section aria-label="Unavailable samples" className={cn(PAD, 'py-4 text-[13px]')}>
          <h2 className="m-0 mb-2 text-[14px] font-semibold">Unavailable samples</h2>
          <ul className="m-0 grid max-h-[30vh] list-none gap-1.5 overflow-y-auto p-0">
            {limitations.map(({ measurement, reason, observed_at }, index) => (
              <li key={index}>
                <span className="font-mono text-[12px]">{measurement}</span>: {reason}{' '}
                <span className="text-[var(--muted)]">at {fmtTimestamp(observed_at, readTimeZoneMode())}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
    </>
  );
}

/** One resource: each series' latest sample beside its chart. `choose` lets the reader pick which are drawn. */
function Resource({
  group: { title, unit, series },
  range,
  choose = false,
}: {
  readonly group: HardwareGroup;
  readonly range: readonly [number, number];
  readonly choose?: boolean;
}) {
  const [chosen, setChosen] = useState<readonly string[]>(() => series.slice(0, FIRST_CORES).map(({ name }) => name));
  const drawn = choose ? series.filter(({ name }) => chosen.includes(name)) : series;
  const [size, suffix] = scaleOf(unit, series.flatMap(({ points }) => points).reduce((most, { y }) => Math.max(most, y ?? 0), 0));
  const fmt = (scaled: number) => `${fmtMetric(scaled)}${suffix}`;
  const place = (name: string) => series.findIndex((each) => each.name === name);
  const color = (name: string) => SERIES_COLORS[place(name) % SERIES_COLORS.length];
  // Colors repeat every few lines; the pattern shifts each time, so no two of a machine's first lines look alike.
  const dash = (name: string) => place(name) + Math.floor(place(name) / SERIES_COLORS.length);
  return (
    <section
      aria-label={title}
      className={cn(PAD, 'grid gap-x-6 gap-y-3 border-b border-[var(--border)] py-4 min-[900px]:grid-cols-[260px_minmax(0,1fr)]')}
    >
      <div className="min-w-0">
        <h2 className="m-0 text-[14px] font-semibold">{title}</h2>
        {unit === 'bytes_per_interval' && <p className={cn(NOTE, 'mt-0.5 text-[12px]')}>In each sampling interval</p>}
        <ul className="m-0 mt-2 grid max-h-[180px] list-none gap-1 overflow-y-auto p-0 text-[12px]">
          {series.map(({ name, points }) => {
            const latest = points.findLast(({ y }) => y !== null)?.y ?? null;
            const label = (
              <>
                <svg aria-hidden="true" viewBox="0 0 18 2" className="h-0.5 w-[18px] shrink-0">
                  <path d="M0 1h18" stroke={color(name)} strokeWidth="2" strokeDasharray={String(DASHES[dash(name) % DASHES.length]).replace('solid', 'none')} />
                </svg>
                <span title={name} className="min-w-0 flex-1 truncate text-left">
                  {shortName(name)}
                </span>
                <span className="shrink-0 font-mono">{latest === null ? 'No sample' : fmt(latest / size)}</span>
              </>
            );
            return (
              <li key={name} data-series={name}>
                {choose ? (
                  <button
                    type="button"
                    aria-pressed={chosen.includes(name)}
                    onClick={() => setChosen(chosen.includes(name) ? chosen.filter((each) => each !== name) : [...chosen, name])}
                    className={cn(
                      'flex w-full cursor-pointer items-center gap-2 rounded-sm border-0 bg-transparent px-1 py-0.5 text-[var(--text)]',
                      !chosen.includes(name) && 'opacity-50',
                      FOCUS,
                      'focus-visible:-outline-offset-2',
                    )}
                  >
                    {label}
                  </button>
                ) : (
                  <span className="flex items-center gap-2 px-1 py-0.5">{label}</span>
                )}
              </li>
            );
          })}
        </ul>
      </div>
      <CurveChart
        curves={drawn.map(({ name, points }) => ({
          id: name,
          label: shortName(name),
          color: color(name),
          dash: dash(name),
          points: points.map(({ x, y }) => ({ x, y: y === null ? null : y / size })),
        }))}
        height={150}
        ariaLabel={title}
        formatX={fmtElapsed}
        formatY={fmt}
        xRange={range}
        fromZero
        syncKey="run-hardware"
      />
    </section>
  );
}
