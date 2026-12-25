/**
 * The charts of one exact Service version, from one request: those the
 * version declares, then its Service's saved dashboard or the starters.
 * Every chart reads the Service across versions; one that fails leaves the
 * others on screen.
 */
import { useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { Button, LINK, ProblemNotice, SelectMenu, cn } from '@spa/components/ui/core';
import type { DashboardExecution } from '@spa/generated/contracts';
import { PanelBody } from '@spa/features/dashboards/PanelGrid';
import type { CardSearch } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { dashboardDefinitionExecutionQueryOptions } from '@spa/lib/queries';
import { TIME_PRESETS, fmtTimestamp, presetRange, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { NOTE, PAD } from './parts';

const DEFAULT_PRESET = '24h';

export function ServiceCharts({
  uid,
  name,
  version,
  search: { from, to },
  apply,
}: {
  readonly uid: string;
  readonly name: string;
  readonly version: string;
  readonly search: CardSearch;
  readonly apply: (change: Partial<CardSearch>) => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const [opened, setOpened] = useState(() => ({
    preset: DEFAULT_PRESET,
    range: presetRange(TIME_PRESETS.find(({ id }) => id === DEFAULT_PRESET)?.durationMs ?? 24 * 60 * 60_000),
  }));
  const linked = from && to ? { from, to } : null;
  const range = linked ?? opened.range;
  const preset = linked && (linked.from !== opened.range.from || linked.to !== opened.range.to) ? '' : opened.preset;
  const query = useQuery(
    dashboardDefinitionExecutionQueryOptions(tenant, principal_id, {
      preset: { service: { service_uid: uid } },
      selections: { range },
    }),
  );
  const timeZone = readTimeZoneMode();
  const brush = (nextFrom: string, nextTo: string) => apply({ from: nextFrom, to: nextTo });
  const base = `/t/${encodeURIComponent(tenant)}`;
  const family = query.data?.family;

  return (
    <div>
      <div className={cn(PAD, 'flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-[var(--border)] py-2.5 text-[13px]')}>
        <SelectMenu
          ariaLabel="Time range"
          value={preset}
          placeholder="Custom range"
          options={TIME_PRESETS.map(({ id, label }) => ({ value: id, label }))}
          onChange={(next) => {
            const chosen = TIME_PRESETS.find(({ id }) => id === next);
            if (!chosen) return;
            const nextRange = presetRange(chosen.durationMs);
            setOpened({ preset: chosen.id, range: nextRange });
            apply(nextRange);
          }}
          triggerClassName="px-2.5 text-[13px]"
        />
        <span className="text-[var(--muted)]">
          {fmtTimestamp(range.from, timeZone)} – {fmtTimestamp(range.to, timeZone)}
        </span>
        <Link
          to={`${base}/verify` as never}
          search={{ ...range, service: [name] } as never}
          className={cn(LINK, 'ml-auto text-[13px]')}
        >
          View verification
        </Link>
      </div>
      {query.error ? (
        <div className={cn(PAD, 'grid justify-items-start gap-3 py-4')}>
          <ProblemNotice problem={shownProblem(query.error)} title="Charts unavailable" />
          <Button type="button" size="sm" onClick={() => void query.refetch()}>
            Try again
          </Button>
        </div>
      ) : !query.data ? (
        <p className={cn(NOTE, PAD, 'py-4')}>Loading charts…</p>
      ) : (
        <>
          <p className={cn(NOTE, PAD, 'pt-3')}>
            Every chart counts {name} alone. Open in Query runs a chart's SQL over every Service you can read.
          </p>
          {query.data.panels.length > 0 && (
            <ChartGroup base={base} title={`Declared by v${version}`} execution={query.data} timeZone={timeZone} onBrush={brush} />
          )}
          {family && (
            <ChartGroup
              base={base}
              title={family.asset ? family.asset.title : 'Starter charts'}
              note={
                family.asset ? (
                  <>
                    Saved for {name} ·{' '}
                    <Link
                      to={`${base}/dashboards/${encodeURIComponent(family.asset.summary.id)}` as never}
                      search={{ ...range, revision: family.asset.revision } as never}
                      className={cn(LINK, 'text-[13px]')}
                    >
                      Open revision {family.asset.revision}
                    </Link>
                  </>
                ) : (
                  `${name} has no saved dashboard`
                )
              }
              execution={family}
              timeZone={timeZone}
              onBrush={brush}
            />
          )}
        </>
      )}
    </div>
  );
}

function ChartGroup({
  base,
  title,
  note,
  execution,
  timeZone,
  onBrush,
}: {
  /** The workspace's path. */
  readonly base: string;
  readonly title: string;
  readonly note?: ReactNode;
  readonly execution: DashboardExecution;
  readonly timeZone: ReturnType<typeof readTimeZoneMode>;
  readonly onBrush: (from: string, to: string) => void;
}) {
  return (
    <section aria-label={title} className={cn(PAD, 'border-b border-[var(--border)] py-4 last:border-b-0')}>
      <header className="mb-3 flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h2 className="m-0 text-[14px] font-semibold">{title}</h2>
        {note && <span className={NOTE}>{note}</span>}
      </header>
      {execution.panels.length === 0 ? (
        <p className={NOTE}>This dashboard has no charts.</p>
      ) : (
        <div className="grid grid-cols-[minmax(0,1fr)] gap-3 min-[1000px]:grid-cols-2">
          {execution.panels.map((panel) => (
            <article
              key={panel.id}
              aria-label={panel.title ?? panel.id}
              data-panel={panel.id}
              className="min-w-0 rounded-md border border-[var(--border)] bg-[var(--surface)] px-3.5 py-3"
            >
              <header className="mb-2 flex items-baseline gap-3">
                <h3 className="m-0 min-w-0 flex-1 truncate text-[13px] font-semibold">{panel.title ?? panel.id}</h3>
                {panel.executed && (
                  <Link
                    to={`${base}/query` as never}
                    search={{ sql: panel.executed.sql, params: JSON.stringify(panel.executed.params) } as never}
                    aria-label={`Open in Query: ${panel.title ?? panel.id}`}
                    className={cn(LINK, 'shrink-0 text-[12px]')}
                  >
                    Open in Query
                  </Link>
                )}
              </header>
              <PanelBody
                title={panel.title ?? panel.id}
                run={{ state: 'answered', outcome: panel.outcome, chart: panel.chart, range: execution.range }}
                timeZone={timeZone}
                height={170}
                onBrush={onBrush}
              />
            </article>
          ))}
        </div>
      )}
    </section>
  );
}
