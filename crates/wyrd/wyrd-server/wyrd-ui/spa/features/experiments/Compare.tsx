/**
 * Two or three selected Runs side by side. One read brings every Run and one
 * more its curves; a Run that cannot be read leaves the others on screen. The
 * first selected Run is the reference. Nothing here picks a winner, because
 * no Run records which direction of a metric is better.
 */
import { useState, type ReactNode } from 'react';
import { useQuery } from '@tanstack/react-query';
import { ChevronLeft } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { ReadState } from '@spa/components/FacetRail';
import { CELL, Segmented } from '@spa/components/library';
import { Button, Chip, ProblemNotice, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { ComparedRun, RunRecord } from '@spa/generated/contracts';
import { Band, NOTE, PAD } from '@spa/features/cards/parts';
import {
  fmtDelta,
  fmtMetric,
  lastStep,
  latestMetric,
  metricNames,
  parameterRows,
  parameterText,
  parameterType,
  runDuration,
  toggleRun,
} from '@spa/lib/experiment';
import { MIN_COMPARED } from '@spa/lib/investigation';
import { runComparisonQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { MAX_CURVES, useCurves } from './curves';
import { ALL_RUNS, AXES, MetricChart, MorePoints, Provisional, RefreshRuns, RunMark, RunStatusBadge, RunsLink, openRun, type RunsProps } from './parts';
import { useRunNames } from './Runs';

const NOT_RECORDED = <span className="text-[var(--muted)]">Not recorded</span>;
const ROW_HEAD = 'w-[220px] max-w-[220px] max-[740px]:w-[120px] max-[740px]:max-w-[120px]';

export function Compare({ experiment, search, apply }: RunsProps) {
  const { tenant, principal_id } = useTenantSession();
  const ids = search.runs ?? [];
  const read = useQuery(runComparisonQueryOptions(tenant, principal_id, experiment.uid, ids));
  return (
    <section aria-label="Compare Runs" className="min-w-0">
      <header className={cn(PAD, 'flex flex-wrap items-center gap-3 border-b border-[var(--border)] py-2.5 text-[13px]')}>
        <RunsLink search={search} change={ALL_RUNS} className="inline-flex items-center gap-1">
          <ChevronLeft size={14} aria-hidden="true" />
          All Runs
        </RunsLink>
        <h2 className="m-0 text-[14px] font-semibold">Compare Runs</h2>
        <span className="text-[var(--muted)]">{ids.length} selected</span>
        <span className="ml-auto">
          <RefreshRuns />
        </span>
      </header>
      <ReadState query={read} loading="Loading the selected Runs…">
        {({ runs }) => <Compared ids={ids} outcomes={runs} search={search} apply={apply} />}
      </ReadState>
    </section>
  );
}

interface Side {
  readonly id: string;
  readonly place: number;
  /** Absent when this Run could not be read. */
  readonly run?: RunRecord;
}

function Compared({
  ids,
  outcomes,
  search,
  apply,
}: Omit<RunsProps, 'experiment'> & { readonly ids: readonly string[]; readonly outcomes: readonly ComparedRun[] }) {
  const nameOf = useRunNames();
  const sides = ids.map((id, place): Side => {
    const outcome = outcomes[place];
    return { id, place, ...('run' in outcome && { run: outcome.run }) };
  });
  const runs = sides.flatMap(({ run }) => (run ? [run] : []));
  const parameters = parameterRows(runs);
  const differing = parameters.filter(({ differs }) => differs);
  const [everyParameter, setEveryParameter] = useState(false);
  const metrics = metricNames(runs);
  const reference = sides[0].run;

  const table = (label: string, heading: string, rows: ReactNode) => (
    <div className="overflow-x-auto">
      <table aria-label={label} className="w-full table-fixed border-collapse text-left max-[740px]:min-w-[560px]">
        <TableHead className="static">
          <tr>
            <th scope="col" className={cn(CELL, ROW_HEAD, 'h-9')}>
              {heading}
            </th>
            {sides.map(({ id, place }) => (
              <th key={id} scope="col" className={CELL}>
                <span className="inline-flex max-w-full items-center gap-2">
                  <RunMark place={place} />
                  <span className="truncate">{nameOf(id)}</span>
                </span>
              </th>
            ))}
          </tr>
        </TableHead>
        <tbody>{rows}</tbody>
      </table>
    </div>
  );
  const row = (name: string, cell: (run: RunRecord, side: Side) => ReactNode, mono = true) => (
    <TableRow key={name} className="border-[var(--border-soft)]">
      <th scope="row" title={name} className={cn(CELL, 'py-2 font-normal', mono && 'font-mono text-[12px]')}>
        {name}
      </th>
      {sides.map((side) => (
        <td key={side.id} className={cn(CELL, 'py-2 align-top whitespace-normal [overflow-wrap:anywhere]')}>
          {side.run ? cell(side.run, side) : <span className="text-[var(--muted)]">Unavailable</span>}
        </td>
      ))}
    </TableRow>
  );

  return (
    <>
      <ul
        aria-label="Compared Runs"
        className={cn(
          'sticky top-0 z-[2] m-0 grid list-none border-b border-[var(--border)] bg-[var(--bg)] p-0',
          sides.length === 2 ? 'grid-cols-2' : 'grid-cols-3',
        )}
      >
        {sides.map(({ id, place, run }) => (
          <li key={id} data-run-id={id} className={cn(PAD, 'grid min-w-0 gap-1 border-l border-[var(--border)] py-3 text-[13px] first:border-l-0')}>
            <span className="flex min-w-0 items-center gap-2">
              <RunMark place={place} />
              <RunsLink search={search} change={openRun(id)} className="font-semibold">
                {nameOf(id)}
              </RunsLink>
              {place === 0 && <span className="shrink-0 text-[12px] text-[var(--muted)]">Reference</span>}
            </span>
            {run ? (
              <span className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[var(--muted)]">
                <RunStatusBadge status={run.status} />
                <Provisional run={run} />
                <span>{runDuration(run)}</span>
                <span>{lastStep(run) === undefined ? 'No step' : `Step ${lastStep(run)}`}</span>
              </span>
            ) : (
              <span className="text-[var(--danger-text)]">Unavailable</span>
            )}
            {ids.length > MIN_COMPARED && (
              <Button
                type="button"
                size="xs"
                variant="ghost"
                aria-label={`Remove ${nameOf(id)}`}
                className="justify-self-start px-0"
                onClick={() => apply({ runs: toggleRun(ids, id) }, true)}
              >
                Remove
              </Button>
            )}
          </li>
        ))}
      </ul>
      {sides.map(({ id, place }) => {
        const outcome = outcomes[place];
        return 'problem' in outcome ? (
          <div key={id} className={cn(PAD, 'pt-3')}>
            <ProblemNotice problem={outcome.problem} title={`${nameOf(id)} unavailable`} />
          </div>
        ) : null;
      })}
      {runs.length > 0 && (
        <>
          <section
            aria-label="Differences"
            className={cn(PAD, 'flex flex-wrap items-center gap-2 border-b border-[var(--border)] py-3 text-[13px]')}
          >
            <h3 className="m-0 text-[14px] font-semibold">Differences</h3>
            {differing.slice(0, 8).map(({ name }) => (
              <Chip key={name} className="font-mono text-[12px]">
                {name}
              </Chip>
            ))}
            {differing.length > 8 && <span className={NOTE}>and {differing.length - 8} more</span>}
            <span className={NOTE}>
              {parameters.length === 0
                ? 'No parameters were recorded.'
                : `${parameters.length - differing.length} of ${parameters.length} parameters shared`}
            </span>
          </section>
          <Curves sides={sides} metrics={metrics} search={search} apply={apply} />
          <Band title="Latest metric values" count={metrics.length}>
            {metrics.length === 0 ? (
              <p className={cn(NOTE, PAD, 'pb-4')}>No Run recorded a metric.</p>
            ) : (
              table(
                'Latest metric values',
                'Metric',
                metrics.map((name) =>
                  row(name, (run, { place }) => {
                    const point = latestMetric(run, name);
                    if (!point) return NOT_RECORDED;
                    const base = place > 0 && reference ? latestMetric(reference, name) : undefined;
                    return (
                      <span title={String(point.value)} className="font-mono text-[13px]">
                        {fmtMetric(point.value)}{' '}
                        {base && (
                          <span className="ml-2 text-[12px] text-[var(--muted)]" title="Change from the reference">
                            Δ {fmtDelta(point.value, base.value)}
                          </span>
                        )}{' '}
                        <span className="ml-2 font-sans text-[12px] text-[var(--muted)]">step {String(point.step)}</span>
                      </span>
                    );
                  }),
                ),
              )
            )}
          </Band>
          <Band
            title="Parameters"
            count={everyParameter ? parameters.length : differing.length}
            actions={
              <Segmented
                label="Parameters shown"
                value={everyParameter ? 'all' : 'differences'}
                options={[
                  { value: 'differences', label: 'Differences only' },
                  { value: 'all', label: 'All parameters' },
                ]}
                onChange={(shown) => setEveryParameter(shown === 'all')}
              />
            }
          >
            {(everyParameter ? parameters : differing).length === 0 ? (
              <p className={cn(NOTE, PAD, 'pb-4')}>
                {parameters.length === 0 ? 'No parameters were recorded.' : 'Every parameter has the same value.'}
              </p>
            ) : (
              table(
                'Parameters',
                'Parameter',
                (everyParameter ? parameters : differing).map(({ name }) =>
                  row(name, (run) => {
                    const value = Object.hasOwn(run.parameters, name) ? run.parameters[name] : undefined;
                    return value ? (
                      <span className="font-mono text-[12px]">
                        {parameterText(value)} <span className="font-sans text-[var(--muted)]">{parameterType(value)}</span>
                      </span>
                    ) : (
                      NOT_RECORDED
                    );
                  }),
                ),
              )
            )}
          </Band>
          <Band title="Linked Cards and source" className="border-b-0">
            {table(
              'Linked Cards and source',
              'Record',
              <>
                {row(
                  'Cards',
                  (run) =>
                    run.cards.length === 0 ? (
                      <span className="text-[var(--muted)]">None linked</span>
                    ) : (
                      <span className="grid gap-1">
                        {run.cards.map(({ card }) => (
                          <span key={`${card.kind}/${card.name}@${card.version}`} className="flex min-w-0 items-center gap-2 text-[13px]">
                            <span className="shrink-0 text-[var(--muted)]">{card.kind}</span>
                            <CardLink card={card} />
                          </span>
                        ))}
                      </span>
                    ),
                  false,
                )}
                {row(
                  'Commit',
                  ({ source }) => (source?.commit ? <span className="font-mono text-[12px]">{source.commit}</span> : NOT_RECORDED),
                  false,
                )}
                {row(
                  'Source',
                  ({ source }) => (source?.uri ? <span className="font-mono text-[12px]">{source.uri}</span> : NOT_RECORDED),
                  false,
                )}
              </>,
            )}
          </Band>
        </>
      )}
    </>
  );
}

/** As many metrics at once as one request can read for every compared Run. */
function Curves({
  sides,
  metrics,
  search,
  apply,
}: Omit<RunsProps, 'experiment'> & { readonly sides: readonly Side[]; readonly metrics: readonly string[] }) {
  const perPage = Math.min(4, Math.floor(MAX_CURVES / sides.length));
  const [first, setFirst] = useState(0);
  const names = metrics.slice(first, first + perPage);
  const lines = names.flatMap((name) =>
    sides.flatMap(({ run, place }) => (run && latestMetric(run, name) ? [{ name, run, place }] : [])),
  );
  const { curves, partial, loadMore, more } = useCurves(lines.map(({ name, run }) => ({ runId: run.run_id, name })));
  const axis = search.axis ?? 'step';
  if (metrics.length === 0) return null;
  return (
    <Band
      title="Metric history"
      actions={
        <>
          {metrics.length > perPage && (
            <span className="flex items-center gap-2 text-[13px] text-[var(--muted)]">
              {first + 1}–{first + names.length} of {metrics.length}
              <Button type="button" size="xs" disabled={first === 0} onClick={() => setFirst(first - perPage)}>
                Previous
              </Button>
              <Button type="button" size="xs" disabled={first + perPage >= metrics.length} onClick={() => setFirst(first + perPage)}>
                Next
              </Button>
            </span>
          )}
          <Segmented
            label="Horizontal axis"
            value={axis}
            options={AXES}
            onChange={(next) => apply({ axis: next === 'elapsed' ? next : undefined }, true)}
          />
        </>
      }
    >
      <div className={cn(PAD, 'grid gap-3 pb-4')}>
        <div className="grid gap-x-6 gap-y-5 min-[740px]:grid-cols-2 min-[1200px]:grid-cols-4">
          {names.map((name) => {
            const drawn = lines.flatMap((line, index) => (line.name === name ? [{ ...line, curve: curves[index] }] : []));
            return (
              <figure key={name} aria-label={name} className="m-0 grid min-w-0 content-start gap-2">
                <figcaption className="flex items-baseline justify-between gap-2 text-[13px]">
                  <span title={name} className="truncate font-mono text-[12px] font-medium">
                    {name}
                  </span>
                  <span className="shrink-0 text-[12px] text-[var(--muted)]">
                    {drawn.length}/{sides.length} Runs
                  </span>
                </figcaption>
                <MetricChart name={name} axis={axis} lines={drawn} height={150} />
              </figure>
            );
          })}
        </div>
        <MorePoints partial={partial} more={more} loadMore={loadMore} />
      </div>
    </Band>
  );
}
