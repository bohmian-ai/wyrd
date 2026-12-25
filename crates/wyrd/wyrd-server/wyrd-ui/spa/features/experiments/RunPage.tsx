/**
 * One recorded Run: which Run it is, a switcher among the listed ones, and one
 * view of what it recorded. A view reads only what it shows, and a failed read
 * leaves the switcher, the selection and the other views usable.
 */
import type { ReactNode } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Check, ChevronDown, ChevronLeft } from 'lucide-react';
import { KIND_ICONS, CardLink } from '@spa/components/CardLink';
import { CELL } from '@spa/components/library';
import { Button, Dropdown, KeyValueList, MENU_ROW, MENU_ROW_ACTIVE, ProblemNotice, TableRow, Tabs, cn } from '@spa/components/ui/core';
import type { RunRecord, RunSummary } from '@spa/generated/contracts';
import { Band, CopyIcon, NOTE, PAD } from '@spa/features/cards/parts';
import { fmtMetric, lastStep, metricNames, parameterText, parameterType, runDuration, runListQuery } from '@spa/lib/experiment';
import { fmtCode, fmtShortId } from '@spa/lib/format';
import { RUN_VIEWS } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { runListQueryOptions, runQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { TopBarActions, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { useCurves } from './curves';
import { Hardware } from './Hardware';
import { Lineage } from './Lineage';
import { Metrics } from './Metrics';
import { Artifacts } from './Outputs';
import { Parameters } from './Parameters';
import { ALL_RUNS, MetricChart, Provisional, RefreshRuns, RunMark, RunStatusBadge, RunsLink, switchRun, type RunsProps } from './parts';
import { Plots } from './Plots';
import { useRunNames } from './Runs';

const VIEWS = ['overview', ...RUN_VIEWS] as const;
/** Views that show linked Cards or hardware state, which only a Run's own read holds. */
const NEEDS_RECORD = new Set<string>(['overview', 'hardware', 'lineage']);

export interface RunViewProps extends RunsProps {
  readonly run: RunSummary;
}

export function RunPage({ runId, ...props }: RunsProps & { readonly runId: string }) {
  const { experiment, search, apply } = props;
  const { tenant, principal_id } = useTenantSession();
  const view = search.view && search.view !== 'compare' ? search.view : 'overview';
  const list = useQuery(runListQueryOptions(tenant, principal_id, runListQuery(experiment, search)));
  const listed = list.data?.items.find((each) => each.run_id === runId);
  const read = useQuery({
    ...runQueryOptions(tenant, principal_id, runId),
    // The listing already holds everything the other views need of a Run it lists.
    enabled: NEEDS_RECORD.has(view) || (!list.isPending && !listed),
  });
  // Whichever was read last says more recently how the Run stands; only its own read has its Cards and hardware.
  const full: RunRecord | undefined =
    read.data && listed && list.dataUpdatedAt > read.dataUpdatedAt ? { ...read.data, ...listed } : read.data;
  const run = full ?? listed;
  // A Run of another Experiment version is not one of this page's.
  const elsewhere = run && run.experiment_ref.uid !== undefined && run.experiment_ref.uid !== experiment.uid;

  let body: ReactNode;
  if (read.error && !run) {
    body = (
      <div className={cn(PAD, 'grid justify-items-start gap-3 py-4')}>
        <ProblemNotice problem={shownProblem(read.error)} title="Run unavailable" />
        <Button type="button" size="sm" onClick={() => void read.refetch()}>
          Try again
        </Button>
      </div>
    );
  } else if (!run) {
    body = <p role="status" className={cn(NOTE, PAD, 'py-4')}>Loading Run…</p>;
  } else if (elsewhere) {
    body = (
      <div className={cn(PAD, 'grid gap-3 py-4 text-[13px]')}>
        <p className="m-0">This Run belongs to another Experiment version.</p>
        <CardLink card={run.experiment_ref} />
      </div>
    );
  } else {
    const shared = { ...props, run };
    const problem = read.error ? shownProblem(read.error) : null;
    body = (
      <>
        {view === 'overview' && <Overview {...shared} record={full} />}
        {view === 'metrics' && <Metrics key={runId} {...shared} />}
        {view === 'parameters' && <Parameters key={runId} run={run} />}
        {view === 'artifacts' && <Artifacts key={runId} {...shared} />}
        {view === 'plots' && <Plots key={runId} {...shared} />}
        {(view === 'hardware' || view === 'lineage') &&
          !full &&
          (problem ? (
            <div className={cn(PAD, 'py-4')}>
              <ProblemNotice problem={problem} title={`${fmtCode(view)} unavailable`} />
            </div>
          ) : (
            <p role="status" className={cn(NOTE, PAD, 'py-4')}>Loading {view}…</p>
          ))}
        {view === 'hardware' && full && <Hardware key={runId} run={full} />}
        {view === 'lineage' && full && <Lineage key={runId} {...props} run={full} readAt={read.dataUpdatedAt} />}
      </>
    );
  }

  return (
    <section aria-label="Run" data-run-id={runId} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <TopBarActions>
        <CopyIcon text={runId} label="Copy Run ID" />
      </TopBarActions>
      <header className={cn(PAD, 'flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-[var(--border)] py-2.5 text-[13px]')}>
        <RunsLink search={search} change={search.runs && search.runs.length > 1 ? { ...ALL_RUNS, view: 'compare' } : ALL_RUNS} className="inline-flex items-center gap-1">
          <ChevronLeft size={14} aria-hidden="true" />
          {search.runs && search.runs.length > 1 ? 'Comparison' : 'All Runs'}
        </RunsLink>
        <RunSwitcher runId={runId} listed={list.data?.items ?? []} selected={search.runs ?? []} onOpen={(next) => apply(switchRun(next))} />
        {run && (
          <>
            <RunStatusBadge status={run.status} />
            <Provisional run={run} />
            <span title={runId} className="font-mono text-[12px] text-[var(--muted)]">
              {fmtShortId(runId)}
            </span>
            <span className="text-[var(--muted)]">Started {fmtTimestamp(run.started_at, readTimeZoneMode())}</span>
            <span className="text-[var(--muted)]">
              {run.ended_at ? 'Took' : 'Running for'} {runDuration(run)}
            </span>
          </>
        )}
        <span className="ml-auto">
          <RefreshRuns />
        </span>
      </header>
      <div className={cn(PAD, 'border-b border-[var(--border)]')}>
        <Tabs
          aria-label="Run views"
          className="border-b-0"
          value={view}
          onChange={(next) => apply({ view: next === 'overview' ? undefined : next, page: undefined })}
          tabs={VIEWS.map((id) => ({ id, label: fmtCode(id) }))}
        />
      </div>
      {body}
    </section>
  );
}

/** Moves to another Run on the same view: the selected ones first, then the rest of the listed page. */
function RunSwitcher({
  runId,
  listed,
  selected,
  onOpen,
}: {
  readonly runId: string;
  readonly listed: readonly RunSummary[];
  readonly selected: readonly string[];
  readonly onOpen: (runId: string) => void;
}) {
  const nameOf = useRunNames();
  const others = listed.map((each) => each.run_id).filter((id) => !selected.includes(id));
  const choice = (id: string, close: () => void, place?: number) => (
    <button
      key={id}
      type="button"
      aria-current={id === runId ? 'true' : undefined}
      onClick={() => {
        close();
        if (id !== runId) onOpen(id);
      }}
      className={cn(MENU_ROW, id === runId && MENU_ROW_ACTIVE)}
    >
      {place !== undefined && <RunMark place={place} />}
      <span className="min-w-0 flex-1 truncate">{nameOf(id)}</span>
      {id === runId && <Check size={14} aria-hidden="true" />}
    </button>
  );
  return (
    <Dropdown
      panelLabel="Runs"
      triggerLabel={`Run ${nameOf(runId)}`}
      triggerClassName="max-w-[320px] px-2.5"
      className="max-h-[360px] max-w-[360px]"
      trigger={
        <>
          <span className="truncate font-semibold">{nameOf(runId)}</span>
          <ChevronDown size={14} aria-hidden="true" className="shrink-0" />
        </>
      }
    >
      {(close) => (
        <>
          {selected.length > 0 && <p className={cn(NOTE, 'px-2.5 py-1.5 text-[12px]')}>Selected</p>}
          {selected.map((id, place) => choice(id, close, place))}
          {others.length > 0 && <p className={cn(NOTE, 'px-2.5 py-1.5 text-[12px]')}>On this page</p>}
          {others.map((id) => choice(id, close))}
        </>
      )}
    </Dropdown>
  );
}

/* ── Overview ──────────────────────────────────────────────────────────── */

/** Metrics an Overview charts, and parameters it lists before the full view. */
const OVERVIEW_METRICS = 4;
const OVERVIEW_PARAMETERS = 6;

function Overview({ run, record, search }: RunViewProps & { readonly record?: RunRecord }) {
  const metrics = metricNames([run]);
  const names = metrics.slice(0, OVERVIEW_METRICS);
  const { curves } = useCurves(names.map((name) => ({ runId: run.run_id, name })));
  const parameters = Object.entries(run.parameters).sort(([a], [b]) => (a < b ? -1 : 1));
  const timeZone = readTimeZoneMode();
  const { source } = run;
  return (
    <>
      {run.description && <p className={cn(PAD, 'm-0 border-b border-[var(--border)] py-3 text-[14px]')}>{run.description}</p>}
      <Band
        title="Metric history by step"
        actions={
          metrics.length > 0 && (
            <RunsLink search={search} change={{ view: 'metrics', metric: undefined }} className="text-[13px]">
              View all metrics ({metrics.length})
            </RunsLink>
          )
        }
      >
        {metrics.length === 0 ? (
          <p className={cn(NOTE, PAD, 'pb-4')}>This Run recorded no metric{run.status === 'running' ? ' yet' : ''}.</p>
        ) : (
          <div className={cn(PAD, 'grid gap-x-8 gap-y-5 pb-5 min-[900px]:grid-cols-2')}>
            {names.map((name, index) => {
              const point = run.metrics.find((each) => each.name === name);
              return (
                <figure key={name} aria-label={name} className="m-0 grid min-w-0 content-start gap-2">
                  <figcaption className="flex items-baseline gap-3 text-[13px]">
                    <RunsLink search={search} change={{ view: 'metrics', metric: name }} className="font-mono text-[12px]">
                      {name}
                    </RunsLink>
                    {point && (
                      <span className="ml-auto shrink-0">
                        <b className="font-mono font-semibold" title={String(point.value)}>
                          {fmtMetric(point.value)}
                        </b>{' '}
                        <span className="text-[12px] text-[var(--muted)]">at step {String(point.step)}</span>
                      </span>
                    )}
                  </figcaption>
                  <MetricChart name={name} axis="step" lines={[{ run, place: 0, curve: curves[index] }]} height={130} />
                </figure>
              );
            })}
          </div>
        )}
      </Band>
      <div className="grid min-[1100px]:grid-cols-3">
        <Band
          title="Parameters"
          count={parameters.length}
          className="min-[1100px]:border-r"
          actions={
            parameters.length > 0 && (
              <RunsLink search={search} change={{ view: 'parameters' }} className="text-[13px]">
                View all
              </RunsLink>
            )
          }
        >
          {parameters.length === 0 ? (
            <p className={cn(NOTE, PAD, 'pb-4')}>None recorded.</p>
          ) : (
            <table aria-label="First parameters" className="w-full table-fixed border-collapse text-left">
              <tbody>
                {parameters.slice(0, OVERVIEW_PARAMETERS).map(([name, value]) => (
                  <TableRow key={name} className="h-9 border-[var(--border-soft)] last:border-b-0">
                    <th scope="row" title={name} className={cn(CELL, 'font-mono text-[12px] font-normal')}>
                      {name}
                    </th>
                    <td title={parameterText(value)} className={cn(CELL, 'font-mono text-[12px]')}>
                      {parameterText(value)}
                    </td>
                    <td className={cn(CELL, 'w-[70px] text-[12px] text-[var(--muted)]')}>{parameterType(value)}</td>
                  </TableRow>
                ))}
              </tbody>
            </table>
          )}
        </Band>
        <Band
          title="Linked Cards"
          count={record?.cards.length}
          className="min-[1100px]:border-r"
          actions={
            <RunsLink search={search} change={{ view: 'lineage' }} className="text-[13px]">
              Lineage
            </RunsLink>
          }
        >
          {!record ? (
            <p className={cn(NOTE, PAD, 'pb-4')}>Loading linked Cards…</p>
          ) : record.cards.length === 0 ? (
            <p className={cn(NOTE, PAD, 'pb-4')}>None linked.</p>
          ) : (
            <ul className={cn(PAD, 'm-0 grid list-none gap-2 pb-4 text-[13px]')}>
              {record.cards.map(({ card }) => {
                const Icon = KIND_ICONS[card.kind];
                return (
                  <li key={`${card.kind}/${card.name}@${card.version}`} className="flex min-w-0 items-center gap-2">
                    <Icon size={14} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
                    <span className="w-[76px] shrink-0 text-[var(--muted)]">{card.kind}</span>
                    <CardLink card={card} />
                  </li>
                );
              })}
            </ul>
          )}
        </Band>
        <Band title="Run details">
          <div className={cn(PAD, 'pb-4')}>
            <KeyValueList
              className="text-[13px]"
              items={[
                { label: 'Source', value: source?.uri ?? 'Not recorded', mono: Boolean(source?.uri) },
                { label: 'Commit', value: source?.commit ?? 'Not recorded', mono: Boolean(source?.commit) },
                { label: 'Last step', value: lastStep(run)?.toString() ?? 'None' },
                { label: 'Ended', value: run.ended_at ? fmtTimestamp(run.ended_at, timeZone) : 'Still running' },
                { label: 'Hardware', value: !record ? 'Loading…' : record.hardware.enabled ? 'Recorded' : 'Recording was off' },
                ...Object.entries(run.labels).map(([label, value]) => ({ label, value: String(value) })),
              ]}
            />
          </div>
        </Band>
      </div>
    </>
  );
}
