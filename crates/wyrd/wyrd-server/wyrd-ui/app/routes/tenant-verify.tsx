import { useMemo, useState } from 'react';
import { Link, useLoaderData, useNavigate, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import {
  NO_VERDICT,
  RangeSchema,
  columnLabel,
  inputProblem,
  loadPanel,
  shownColumns,
  validatePanel,
  type ChartProps,
  type FacetRailProps,
  type LoadContext,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import type { VerifyCharts, VerifyFacets } from '$lib/server/support';
import { PRESETS, appliedRange, moved, population, readState, stateRange, writeState, zoomed, type ObserveState } from '$lib/observe-host';
import { pullHref } from '$lib/repositories-host';
import { VERIFY_FACETS, VERIFY_GROUPS, VERIFY_OPEN, verifyInputs } from '$lib/verify-host';
import { boardRevalidation } from '~/lib/revalidate';
import { mergedRail, useBoard } from '~/lib/board';
import { requireTenantSession } from '~/server/session';
import { WyrdChart } from '~/components/CompactChart';
import { LiveRecordTable } from '~/components/RecordTable';
import { LiveFacetRail } from '~/components/FacetRail';
import { TimePicker } from '~/components/TimePicker';
import { Filter, RotateCcw, Waypoints, X } from 'lucide-react';
import { cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';
import { OWN_FRAME, ShellFrame } from '~/components/Shell';

/** This page supplies its own breadcrumb, time control and status line. */
export const handle = OWN_FRAME;

const VERDICTS = {
  passed: 'var(--declare)',
  failed: 'var(--danger)',
  inconclusive: 'var(--muted)',
  [NO_VERDICT]: 'transparent',
} as const;
const SERIES = ['var(--declare)', 'var(--observe)', 'var(--warn)', 'var(--muted)'] as const;
const GROUP_NAMES: Record<string, string> = {
  run_id: 'run',
  subject_name: 'Card',
  service_name: 'Service',
  group_id: 'session',
  pull_request: 'pull request',
};

function counted(chart: ChartProps) {
  if (chart.result.state !== 'populated') return undefined;
  const at = chart.result.data.columns.findIndex((c) => c.name === 'executions');
  if (at < 0) return undefined;
  return { value: chart.result.data.rows.reduce((sum, row) => sum + Number(row[at] ?? 0), 0).toLocaleString('en-US') };
}

/** Opening or closing a facet changes only `facets`, which the board reads on its own; the list is not read again. */
export const shouldRevalidate = boardRevalidation('facets');

/**
 * The Verify list as this tenant's browser session: one page of executions
 * under the URL's range, WHERE, grouping, order and cursor. Its inputs pass
 * their catalog schemas first; a malformed range or refused input issues no
 * read. The charts, facet counts and Verifier names count the population, so
 * the page reads them from `verify/support` only when the population changes
 * or Live refreshes: paging, sorting and grouping read this list alone.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const asked = readState(url.searchParams);
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) return { tenantKey, state: asked, range: undefined, problem: inputProblem('Verify', applied.error.issues[0]), list: undefined };
  const range = stateRange(asked, applied.data);
  // The state names the window its relative range resolved to, which paging and sorting keep.
  const state = { ...asked, at: asked.from === undefined ? range.to : undefined };
  const listed = validatePanel('RecordTable', verifyInputs(state).list);
  if ('code' in listed) return { tenantKey, state, range, problem: listed, list: undefined };
  const context: LoadContext = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range, signal: request.signal };
  return { tenantKey, state, range, problem: undefined, list: (await loadPanel('RecordTable', listed.input, context)) as RecordTableProps };
}

export default function TenantVerify() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const themeMode = useThemeMode();
  const [filtersOpen, setFiltersOpen] = useState(true);

  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const current = data.state;

  const extraVerifyFacets = VERIFY_FACETS.filter((f) => !(VERIFY_OPEN as readonly string[]).includes(f));
  // Opened facets live in the URL, which a toggle changes without rerunning the loader.
  const [search] = useSearchParams();
  const openedExtras = extraVerifyFacets.filter((facet) => (search.get('facets')?.split(',') ?? []).includes(facet));
  const openFacets: readonly string[] = [...VERIFY_OPEN, ...openedExtras];

  const href = (next: ObserveState, facetsList: readonly string[] = openFacets) => {
    const search = writeState(moved(current, next));
    const extras = facetsList.filter((f) => !(VERIFY_OPEN as readonly string[]).includes(f));
    if (extras.length) search.set('facets', extras.join(','));
    return `${base}/verify${search.size ? `?${search}` : ''}`;
  };
  const go = (next: ObserveState) => navigate(href(next));

  // The population's support over the list's own tenant and window: read when they change, never for a page, sort or group.
  const counts = data.range && writeState({ ...population(current), from: data.range.from, to: data.range.to });
  const supportHref = (facets?: string) => {
    const search = new URLSearchParams(counts || undefined);
    if (facets) {
      search.set('facets', facets);
      search.set('charts', '0');
    }
    return `${base}/verify/support?${search}`;
  };
  const board = useBoard<VerifyFacets & { charts: VerifyCharts }, VerifyFacets>({
    scope: counts && !data.problem ? `${data.tenantKey}\n${counts}` : undefined,
    support: () => supportHref(),
    facet: (column) => supportHref(column),
    facets: openedExtras,
    live: current.live,
    data,
    at: current.at,
  });
  const support = { value: board.support?.value, problem: board.support?.problem, pending: board.pending };
  const extras = { reads: board.facets };

  const toggleExtraFacet = (col: string) => {
    const open = openFacets.includes(col);
    navigate(href(current, open ? openFacets.filter((c) => c !== col) : [...openFacets, col]), { replace: true, preventScrollReset: true });
  };

  const zoom = (factor: number) => {
    if (!data.range) return;
    const [from, to] = [Date.parse(data.range.from), Date.parse(data.range.to)];
    const [centre, half] = [(from + to) / 2, ((to - from) * factor) / 2];
    go(zoomed(current, centre - half, centre + half));
  };
  const brushed = ({ from, to }: { from: string; to: string }) => go(zoomed(current, Date.parse(from), Date.parse(to)));

  const toggleWhere = (column: string, value: string | number | boolean | null) => {
    const exists = current.where.some((w) => w.column === column && w.value === value && !w.not);
    const nextWhere = exists
      ? current.where.filter((w) => !(w.column === column && w.value === value && !w.not))
      : [...current.where, { column, value }];
    go({ ...current, where: nextWhere });
  };

  const facetsRead = useMemo(() => {
    const all: Record<string, FacetRailProps> = { ...support.value?.facets };
    for (const read of Object.values(extras.reads)) if (read.value) Object.assign(all, read.value.facets);
    return all;
  }, [support.value, extras.reads]);
  const labels = useMemo(
    () => Object.assign({}, support.value?.labels, ...Object.values(extras.reads).map((read) => read.value?.labels)) as Record<string, string>,
    [support.value, extras.reads],
  );

  const combinedRail = useMemo(() => mergedRail(openFacets, facetsRead), [facetsRead, openFacets.join(',')]);

  const totalExecutions = useMemo(() => {
    const statuses = support.value?.facets.status?.result;
    if (!statuses || !('data' in statuses)) return undefined;
    return statuses.data.facets[0]?.values.rows.reduce((sum, row) => sum + Number(row[1]), 0);
  }, [support.value]);

  const verifierColors = useMemo(() => {
    const order = support.value?.charts.verifierSeries ?? [];
    return Object.fromEntries(order.map((name, i) => [name, SERIES[i % SERIES.length]]));
  }, [support.value]);
  const charts = support.value?.charts;
  const facetProblems = [support.problem, ...Object.values(extras.reads).map((read) => read.problem)].filter((p) => p !== undefined);

  /** A Service the list is scoped to, as a Service's Verify link applies it: one plain equality filter. */
  const scope = current.where.find((w) => w.column === 'service_name' && !w.not && typeof w.value === 'string');
  const unscoped = scope && href({ ...current, where: current.where.filter((w) => w !== scope) });
  // Scoped to one Service, every row names it, so only that column is hidden; the reader's own column choices stay with the table.
  const scoped = Boolean(scope);
  const table = useMemo(() => {
    const list = data.list;
    if (!list || !scoped || !('signal' in list.input)) return list;
    return { ...list, input: { ...list.input, columns: shownColumns(list.input).filter((c) => c !== 'service_name') } };
  }, [data.list, scoped]);

  const loaded = data.list?.result.state === 'populated' ? data.list.result.data.rows.rows.length : undefined;
  const tool = 'inline-flex h-[26px] items-center rounded-[2px] border-0 bg-[var(--surface-2)] px-2 text-[12.5px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer disabled:opacity-50';

  return (
    <ShellFrame
      crumbs={[{ label: 'Verify', to: `${base}/verify` }, { label: 'Executions' }]}
      status={
        loaded === undefined
          ? undefined
          : `${loaded.toLocaleString('en-US')} executions loaded${totalExecutions === undefined ? '' : ` · ${totalExecutions.toLocaleString('en-US')} in range`}`
      }
      tools={
        <>
          {scope && unscoped && (
            <span className="inline-flex h-6 items-center gap-1.5 rounded-[2px] bg-[var(--declare-soft)] px-1.5 text-[12px] text-[var(--declare)]" data-scope="service">
              <Waypoints className="h-3 w-3" aria-hidden="true" />
              service <b className="font-medium text-[var(--text)]">{String(scope.value)}</b>
              <Link to={unscoped} aria-label={`Remove Service scope ${String(scope.value)}`} className="inline-flex text-[var(--muted)] no-underline hover:text-[var(--text)]">
                <X className="h-3 w-3" aria-hidden="true" />
              </Link>
            </span>
          )}
          <span className="inline-flex gap-px">
            <button type="button" aria-label="Zoom out" disabled={!data.range} onClick={() => zoom(2)} className={cn(tool, 'w-[26px] justify-center')}>
              −
            </button>
            <button type="button" aria-label="Zoom in" disabled={!data.range} onClick={() => zoom(0.5)} className={cn(tool, 'w-[26px] justify-center')}>
              +
            </button>
          </span>
          <button
            type="button"
            aria-label="Reset zoom"
            title="Drag across either chart to zoom both"
            disabled={!current.from}
            onClick={() => go({ ...current, from: undefined, to: undefined })}
            className={cn(tool, 'w-[26px] justify-center')}
          >
            <RotateCcw className="h-3.5 w-3.5" />
          </button>
          <TimePicker
            range={appliedRange(current)}
            zone={current.tz}
            presets={PRESETS}
            onApply={(range, tz) => go({ ...current, tz, ...('last' in range ? { last: range.last, from: undefined, to: undefined } : range) })}
          />
          <button type="button" aria-pressed={current.live} onClick={() => go({ ...current, live: !current.live })} className={cn(tool, 'gap-1.5')}>
            <span className={cn('h-2 w-2 rounded-full border', current.live ? 'border-[var(--ok)] bg-[var(--ok)]' : 'border-[var(--muted)]')} />
            {current.live ? 'Live' : 'Paused'}
          </button>
        </>
      }
    >
      <h1 className="sr-only">Executions</h1>
      {/* One toolbar: the applied filters, each removable, and Clear. */}
      <div className="flex min-h-[36px] items-center gap-2 border-b border-[var(--border-soft)] bg-[var(--surface-2)] px-4 py-1 text-[12px] text-[var(--muted)]">
        <Filter className="h-3 w-3 flex-none" aria-hidden="true" />
        <span className="text-[12px]">Filters</span>
        {current.where.length === 0 ? (
          <span className="font-mono text-[12px] text-[var(--muted)]">select facet values to filter</span>
        ) : (
          <>
            <span className="flex flex-1 flex-wrap gap-1.5">
              {current.where.map((f, idx) => (
                <Link
                  key={`${f.column}-${idx}`}
                  to={href({ ...current, where: current.where.filter((_, i) => i !== idx) })}
                  aria-label={`Remove ${columnLabel(f.column)} filter ${String(f.value)}`}
                  className="inline-flex h-5 items-center gap-1 rounded-[2px] bg-[var(--surface-hover)] px-1.5 font-mono text-[11.5px] text-[var(--text)] no-underline hover:text-[var(--declare)]"
                >
                  {columnLabel(f.column)} {f.not ? '≠' : '='} {String(f.value)} ×
                </Link>
              ))}
            </span>
            <Link to={href({ ...current, where: [] })} className="ml-auto text-[12px] text-[var(--declare)] no-underline hover:underline">
              Clear
            </Link>
          </>
        )}
      </div>

      {data.problem ? (
        <div className="m-4 font-mono text-[12px] text-[var(--danger-text)]">
          {data.problem.title}: {data.problem.detail}
        </div>
      ) : (
        <>
          {charts && (
            <section className="border-b border-[var(--border-soft)]" aria-label="Timelines" aria-busy={support.pending}>
              <div className="grid grid-cols-2 divide-x divide-[var(--border-soft)]">
                <WyrdChart flat chart={charts.verdicts} bars colors={VERDICTS} headline={counted(charts.verdicts)} themeMode={themeMode} onRangeSelect={brushed} />
                <WyrdChart flat chart={charts.verifiers} bars colors={verifierColors} headline={counted(charts.verifiers)} themeMode={themeMode} onRangeSelect={brushed} />
              </div>
            </section>
          )}
          {!charts && !support.problem && counts && (
            <p role="status" className="m-0 border-b border-[var(--border-soft)] px-4 py-2 font-mono text-[12px] text-[var(--muted)]">
              Reading timelines…
            </p>
          )}
          {facetProblems.map((issue, i) => (
            <p key={i} role="alert" className="m-0 border-b border-[var(--border-soft)] bg-[var(--danger-soft)] px-4 py-2 font-mono text-[12px] text-[var(--danger-text)]">
              {issue.title}: {issue.detail}
            </p>
          ))}

          <div className={cn('grid items-stretch', filtersOpen ? 'grid-cols-[196px_minmax(0,1fr)]' : 'grid-cols-1')}>
            <div className="min-w-0 border-r border-[var(--border-soft)] px-3 py-3" hidden={!filtersOpen}>
              {combinedRail && <LiveFacetRail rail={combinedRail} labels={labels} onFilter={toggleWhere} />}
              <ul className="m-0 mt-3 flex list-none flex-col gap-0.5 p-0" aria-label="More facets">
                {extraVerifyFacets.map((col) => {
                  const isOpen = openFacets.includes(col);
                  return (
                    <li key={col}>
                      <button
                        type="button"
                        aria-expanded={isOpen}
                        onClick={() => toggleExtraFacet(col)}
                        className="h-6 border-0 bg-transparent text-left text-[12px] whitespace-nowrap text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
                      >
                        {isOpen ? '−' : '+'} {columnLabel(col)}
                      </button>
                    </li>
                  );
                })}
              </ul>
            </div>

            <div className="min-w-0">
              <div className="flex h-9 items-center gap-3 border-b border-[var(--border-soft)] px-4 text-[12.5px]">
                <span role="group" aria-label="Group by" className="inline-flex items-center gap-1 text-[var(--muted)]">
                  <span className="mr-1">Group by</span>
                  {([undefined, ...VERIFY_GROUPS] as const).map((col) => (
                    <button
                      key={col ?? 'none'}
                      type="button"
                      aria-pressed={current.group === col}
                      onClick={() => go({ ...current, group: col })}
                      className={cn(
                        'relative h-9 border-0 bg-transparent px-2 text-[12.5px] cursor-pointer',
                        current.group === col
                          ? 'font-medium text-[var(--text)] after:absolute after:right-2 after:bottom-0 after:left-2 after:h-[1.5px] after:bg-[var(--text)] after:content-[""]'
                          : 'text-[var(--muted)] hover:text-[var(--text)]'
                      )}
                    >
                      {col ? GROUP_NAMES[col] : 'none'}
                    </button>
                  ))}
                </span>
                <button
                  type="button"
                  aria-expanded={filtersOpen}
                  onClick={() => setFiltersOpen((o) => !o)}
                  className={cn(tool, 'ml-auto gap-1.5', filtersOpen && 'bg-[var(--surface-hover)]')}
                >
                  <Filter className="h-3 w-3" />
                  Filters{current.where.length ? ` · ${current.where.length}` : ''}
                </button>
              </div>

              {table && (
                <LiveRecordTable
                  table={table}
                  labels={labels}
                  dense
                  flush
                  onSort={(sort) => go({ ...current, sort })}
                  onPage={(page) => go({ ...current, page: 'after' in page ? { after: [...page.after] } : { before: [...page.before] } })}
                  onOpenPullRequest={(ref) => navigate(pullHref(base, ref))}
                  onOpen={({ execution_id }) => {
                    if (execution_id) navigate(`${base}/verify/executions/${encodeURIComponent(execution_id)}`);
                  }}
                />
              )}
            </div>
          </div>
        </>
      )}
    </ShellFrame>
  );
}
