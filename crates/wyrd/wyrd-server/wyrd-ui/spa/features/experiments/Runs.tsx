/**
 * The Runs recorded for one exact Experiment version. One read lists a page of
 * them with their latest metrics; the selection for comparison lives in the
 * link, so it outlasts paging, a refresh and a listing that cannot be read.
 */
import { useState, type ReactNode } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowDown, ArrowUp, ArrowUpDown, Columns3 } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { CELL, SearchInput } from '@spa/components/library';
import { Button, Checkbox, Chip, Dropdown, EmptyState, FOCUS, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { RunSummary, RunSummaryPage } from '@spa/generated/contracts';
import { NOTE, PAD } from '@spa/features/cards/parts';
import {
  fmtMetric,
  lastStep,
  latestMetric,
  metricNames,
  parameterText,
  runDuration,
  runLabel,
  runListQuery,
  runOrder,
  toggleRun,
} from '@spa/lib/experiment';
import { fmtCode, fmtShortId } from '@spa/lib/format';
import { MAX_COMPARED, MIN_COMPARED, RUN_STATUSES } from '@spa/lib/investigation';
import { queryKeys, runListQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { ALL_RUNS, Provisional, RefreshRuns, RunMark, RunStatusBadge, RunsLink, openRun, type RunsProps } from './parts';

/** Metric columns a listing shows until the reader chooses others. */
const FIRST_METRICS = 3;
const STATUS_OPTIONS = [
  { value: 'all', label: 'All statuses' },
  ...RUN_STATUSES.map((status) => ({ value: status, label: fmtCode(status) })),
] as const;

/** What every listing and Run already read calls each Run, so naming one costs no read. */
export function useRunNames(): (runId: string) => string {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const listed = client
    .getQueriesData<RunSummaryPage>({ queryKey: [...queryKeys.runs(tenant, principal_id), 'list'] })
    .flatMap(([, page]) => page?.items ?? []);
  return (runId) => {
    const run = listed.find((each) => each.run_id === runId) ?? client.getQueryData<RunSummary>(queryKeys.run(tenant, principal_id, runId));
    return run ? runLabel(run) : fmtShortId(runId);
  };
}

export function Runs({ experiment, search, apply }: RunsProps) {
  const { tenant, principal_id } = useTenantSession();
  const [find, setFind] = useState('');
  const [columns, setColumns] = useState<readonly string[] | null>(null);
  const list = useQuery(runListQueryOptions(tenant, principal_id, runListQuery(experiment, search)));
  const selected = search.runs ?? [];
  const nameOf = useRunNames();
  const select = (runs: readonly string[]) => apply({ runs: runs.length ? runs : undefined }, true);

  const items = list.data?.items ?? [];
  const metrics = metricNames(items).sort();
  const parameters = [...new Set(items.flatMap((run) => Object.keys(run.parameters)))].sort();
  // A metric orders the rows by a value the reader can then see.
  const order = runOrder(search.sort);
  const chosen = columns ?? metrics.slice(0, FIRST_METRICS).map((name) => `metric:${name}`);
  const shown = order.by === 'metric' && !chosen.includes(`metric:${order.name}`) ? [...chosen, `metric:${order.name}`] : chosen;

  return (
    <section aria-label="Runs" className="min-w-0">
      <div className={cn(PAD, 'flex flex-wrap items-center gap-2 border-b border-[var(--border)] py-2.5')}>
        <SearchInput
          label="Search this page"
          placeholder="Search this page by Run name or ID…"
          value={find}
          onChange={setFind}
          className="max-w-[360px] min-w-[200px] flex-1"
        />
        <SelectMenu
          ariaLabel="Status"
          value={search.status ?? 'all'}
          options={STATUS_OPTIONS}
          onChange={(status) => apply({ status: status === 'all' ? undefined : status, after: undefined })}
          triggerClassName="px-2.5 text-[13px]"
        />
        <ColumnMenu metrics={metrics} parameters={parameters} shown={shown} onChange={setColumns} />
        <span className="ml-auto">
          <RefreshRuns />
        </span>
      </div>
      {selected.length > 0 && (
        <section
          aria-label="Selected Runs"
          className={cn(PAD, 'flex flex-wrap items-center gap-2 border-b border-[var(--border)] bg-[var(--surface-2)] py-2 text-[13px]')}
        >
          <span className="text-[var(--muted)]">
            {selected.length} of {MAX_COMPARED} selected
          </span>
          {selected.map((run, place) => (
            <Chip key={run} removeLabel={`Remove ${nameOf(run)}`} onRemove={() => select(toggleRun(selected, run))}>
              <span className="inline-flex items-center gap-1.5">
                <RunMark place={place} />
                {nameOf(run)}
              </span>
            </Chip>
          ))}
          <Button type="button" size="xs" variant="ghost" onClick={() => select([])}>
            Clear
          </Button>
          <span className="ml-auto flex items-center gap-3">
            {selected.length < MIN_COMPARED && <span className="text-[var(--muted)]">Select another Run to compare.</span>}
            <Button
              type="button"
              size="xs"
              variant="primary"
              disabled={selected.length < MIN_COMPARED}
              onClick={() => apply({ ...ALL_RUNS, view: 'compare' })}
            >
              Compare
            </Button>
          </span>
        </section>
      )}
      <ReadState query={list} loading="Loading Runs…">
        {(page) => {
          const wanted = find.trim().toLowerCase();
          const rows = page.items.filter((run) => `${run.run_name ?? ''} ${run.run_id}`.toLowerCase().includes(wanted));
          return (
            <>
              {page.items.length === 0 ? (
                <EmptyState
                  title={search.status || search.after ? 'No matching Runs' : 'No Runs yet'}
                  description={
                    search.status || search.after
                      ? 'No Run matches this status on this page.'
                      : 'Start a Run for this Experiment from the SDK, and it is listed here.'
                  }
                />
              ) : rows.length === 0 ? (
                <EmptyState title="No matching Runs on this page" description="Search covers only the Runs on this page." />
              ) : (
                <RunTable experiment={experiment} search={search} apply={apply} rows={rows} columns={shown} onSelect={select} />
              )}
              <div className={cn(PAD, 'flex flex-wrap items-center gap-3 py-3')}>
                <span className={NOTE}>{page.items.length} on this page</span>
                {search.after && (
                  <Button type="button" size="xs" onClick={() => apply({ after: undefined })}>
                    First page
                  </Button>
                )}
                {page.next_cursor && (
                  <Button type="button" size="xs" onClick={() => apply({ after: page.next_cursor ?? undefined })}>
                    Next page
                  </Button>
                )}
              </div>
            </>
          );
        }}
      </ReadState>
    </section>
  );
}

/** Chooses which recorded metrics and parameters the listing shows. */
function ColumnMenu({
  metrics,
  parameters,
  shown,
  onChange,
}: {
  readonly metrics: readonly string[];
  readonly parameters: readonly string[];
  readonly shown: readonly string[];
  readonly onChange: (columns: readonly string[]) => void;
}) {
  const group = (title: string, prefix: string, names: readonly string[]) =>
    names.length > 0 && (
      <fieldset className="m-0 grid gap-1.5 border-0 p-2">
        <legend className="p-0 pb-1.5 text-[12px] font-medium text-[var(--muted)]">{title}</legend>
        {names.map((name) => {
          const id = `${prefix}:${name}`;
          return (
            <Checkbox
              key={id}
              label={<span className="font-mono text-[12px] [overflow-wrap:anywhere]">{name}</span>}
              checked={shown.includes(id)}
              onChange={() => onChange(shown.includes(id) ? shown.filter((each) => each !== id) : [...shown, id])}
            />
          );
        })}
      </fieldset>
    );
  return (
    <Dropdown
      panelLabel="Columns"
      disabled={metrics.length + parameters.length === 0}
      triggerClassName="px-2.5 text-[13px]"
      className="max-h-[360px]"
      trigger={
        <>
          <Columns3 size={14} aria-hidden="true" />
          Columns
        </>
      }
    >
      {() => (
        <>
          {group('Metrics', 'metric', metrics)}
          {group('Parameters', 'parameter', parameters)}
        </>
      )}
    </Dropdown>
  );
}

/** A heading that orders the listing on the server; pressing it again turns the order around. */
function SortHeading({ by, search, apply, children }: Pick<RunsProps, 'search' | 'apply'> & { readonly by: string; readonly children: ReactNode }) {
  const [direction, ...rest] = (search.sort ?? 'desc:started_at').split(':');
  const active = rest.join(':') === by;
  const Icon = !active ? ArrowUpDown : direction === 'asc' ? ArrowUp : ArrowDown;
  return (
    <th scope="col" aria-sort={!active ? 'none' : direction === 'asc' ? 'ascending' : 'descending'} className={cn(CELL, 'h-9 max-w-[220px]')}>
      <button
        type="button"
        onClick={() => apply({ sort: `${active && direction === 'desc' ? 'asc' : 'desc'}:${by}`, after: undefined })}
        className={cn(
          'inline-flex max-w-full cursor-pointer items-center gap-1 rounded-sm border-0 bg-transparent p-0 font-[inherit] text-inherit hover:text-[var(--declare)]',
          FOCUS,
        )}
      >
        <span className="truncate">{children}</span>
        <Icon size={12} aria-hidden="true" className={cn('shrink-0', !active && 'opacity-50')} />
      </button>
    </th>
  );
}

function RunTable({
  search,
  apply,
  rows,
  columns,
  onSelect,
}: RunsProps & {
  readonly rows: readonly RunSummary[];
  readonly columns: readonly string[];
  readonly onSelect: (runs: readonly string[]) => void;
}) {
  const timeZone = readTimeZoneMode();
  const selected = search.runs ?? [];
  const missing = <span className="text-[var(--muted)]" title="Not recorded">—</span>;
  return (
    <div className="overflow-x-auto">
      <table aria-label="Recorded Runs" className="w-full border-collapse text-left whitespace-nowrap">
        <TableHead className="static">
          <tr>
            <th scope="col" className={cn(CELL, 'h-9 w-10')}>
              <span className="sr-only">Select</span>
            </th>
            <th scope="col" className={CELL}>Run</th>
            <th scope="col" className={CELL}>Status</th>
            <SortHeading by="started_at" search={search} apply={apply}>
              Started
            </SortHeading>
            <th scope="col" className={CELL}>Duration</th>
            <th scope="col" className={CELL}>Step</th>
            {columns.map((id) => {
              const name = id.slice(id.indexOf(':') + 1);
              return id.startsWith('metric:') ? (
                <SortHeading key={id} by={id} search={search} apply={apply}>
                  {name}
                </SortHeading>
              ) : (
                <th key={id} scope="col" title={`Parameter ${name}`} className={cn(CELL, 'max-w-[220px]')}>
                  {name}
                </th>
              );
            })}
          </tr>
        </TableHead>
        <tbody>
          {rows.map((run) => {
            const chosen = selected.includes(run.run_id);
            const name = runLabel(run);
            return (
              <TableRow key={run.run_id} data-run-id={run.run_id} selected={chosen} className="h-10 border-[var(--border-soft)]">
                <td className={CELL}>
                  <input
                    type="checkbox"
                    aria-label={`Select ${name}`}
                    checked={chosen}
                    disabled={!chosen && selected.length >= MAX_COMPARED}
                    onChange={() => onSelect(toggleRun(selected, run.run_id))}
                    className={cn('h-4 w-4 cursor-pointer align-middle accent-[var(--declare)] disabled:cursor-not-allowed', FOCUS)}
                  />
                </td>
                <td className={cn(CELL, 'max-w-[320px]')}>
                  <RunsLink search={search} change={openRun(run.run_id)} className="font-medium">
                    {name}
                  </RunsLink>{' '}
                  {run.run_name && (
                    <span title={run.run_id} className="ml-2 font-mono text-[12px] text-[var(--muted)]">
                      {fmtShortId(run.run_id)}
                    </span>
                  )}
                </td>
                <td className={CELL}>
                  <span className="inline-flex items-center gap-2">
                    <RunStatusBadge status={run.status} />
                    <Provisional run={run} />
                  </span>
                </td>
                <td className={cn(CELL, 'text-[var(--muted)]')}>{fmtTimestamp(run.started_at, timeZone)}</td>
                <td className={cn(CELL, 'tabular-nums')}>{runDuration(run)}</td>
                <td className={cn(CELL, 'tabular-nums')}>{lastStep(run)?.toString() ?? missing}</td>
                {columns.map((id) => {
                  const column = id.slice(id.indexOf(':') + 1);
                  if (id.startsWith('metric:')) {
                    const point = latestMetric(run, column);
                    return (
                      <td key={id} title={point && `${point.value} at step ${point.step}`} className={cn(CELL, 'font-mono text-[12px]')}>
                        {point ? fmtMetric(point.value) : missing}
                      </td>
                    );
                  }
                  const recorded = Object.hasOwn(run.parameters, column);
                  const text = parameterText(run.parameters[column]);
                  return (
                    <td key={id} title={recorded ? text : undefined} className={cn(CELL, 'max-w-[220px] font-mono text-[12px]')}>
                      {recorded ? text : missing}
                    </td>
                  );
                })}
              </TableRow>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
