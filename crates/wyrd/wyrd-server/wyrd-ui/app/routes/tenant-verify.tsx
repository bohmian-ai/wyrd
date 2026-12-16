import { useEffect, useMemo, useState } from 'react';
import { Link, useLoaderData, useLocation, useNavigate, useNavigationType, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import {
  NO_VERDICT,
  RangeSchema,
  columnLabel,
  executionWhereProblem,
  inputProblem,
  loadPanel,
  shownColumns,
  validatePanel,
  wyrdProblem,
  type ChartProps,
  type FacetRailProps,
  type AbsoluteRange,
  type LoadContext,
  type Problem,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { verifySupport, type VerifyCharts, type VerifyFacets } from '$lib/server/support';
import { PRESETS, appliedRange, clauseLabel, isClause, moved, population, readState, serviceScope, stateRange, writeState, zoomed, type ObserveState } from '$lib/observe-host';
import { pullHref } from '$lib/repositories-host';
import { VERIFY_FACETS, VERIFY_GROUPS, VERIFY_OPEN, verifyInputs, verifyRails, verifySearchProblem } from '$lib/verify-host';
import { boardRevalidation } from '~/lib/revalidate';
import { failedRails, mergedRail, useBoard, useLiveHold, type Settled } from '~/lib/board';
import { requireTenantSession } from '~/server/session';
import { WyrdChart } from '~/components/CompactChart';
import { LiveRecordTable, loadedRows } from '~/components/RecordTable';
import { LiveFacetRail } from '~/components/FacetRail';
import { TimePicker } from '~/components/TimePicker';
import { Filter, RotateCcw } from 'lucide-react';
import { cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';
import { OWN_FRAME, ScopeChip, ShellFrame } from '~/components/Shell';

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
 * under the URL's range, WHERE, expression, grouping, order and cursor. The
 * expression, range and inputs are checked first; a refused one issues no
 * read. The charts, facet counts and Verifier names count the population, so
 * the page reads them from `verify/support` only when the population changes
 * or Live refreshes: paging, sorting and grouping read this list alone. An
 * initial document starts that support beside the list, over the same
 * resolved window, and streams it as `support` without waiting for it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const viewer = session.principalId;
  const asked = readState(url.searchParams);
  const refused = (problem: Problem, range?: AbsoluteRange, state: ObserveState = asked) => ({ tenantKey, viewer, state, range, problem, list: undefined, support: undefined });
  const unparsed = verifySearchProblem(url.searchParams);
  if (unparsed) return refused(unparsed);
  const applied = RangeSchema.safeParse(appliedRange(asked));
  if (!applied.success) return refused(inputProblem('Verify', applied.error.issues[0]));
  const range = stateRange(asked, applied.data);
  // The state names the window its relative range resolved to, which paging and sorting keep.
  const state = { ...asked, at: asked.from === undefined ? range.to : undefined };
  const inputs = verifyInputs(state);
  const listed = validatePanel('RecordTable', inputs.list);
  if ('code' in listed) return refused(listed, range, state);
  const rails = verifyRails(state);
  if ('code' in rails) return refused(rails, range, state);
  const context: LoadContext = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), range, signal: request.signal };
  // A browser document asks for HTML; the router's own data requests do not, and read support from the board.
  const document = request.headers.get('Accept')?.includes('text/html') ?? false;
  const support: Promise<Settled<VerifyFacets & { charts: VerifyCharts }>> | undefined = document
    ? verifySupport(inputs.filter, rails, context).then(
        (value) => ({ value }),
        () => ({ problem: wyrdProblem('upstream', 'The section could not be read.') }),
      )
    : undefined;
  return { tenantKey, viewer, state, range, problem: undefined, list: (await loadPanel('RecordTable', listed.input, context)) as RecordTableProps, support };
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
    scope: counts && !data.problem ? `${data.tenantKey}\n${data.viewer}\n${counts}` : undefined,
    support: () => supportHref(),
    facet: (column) => supportHref(column),
    facets: openedExtras,
    live: current.live && !data.problem,
    data,
    at: current.at,
    seed: data.support,
  });
  const support = { value: board.support?.value, problem: board.support?.problem, pending: board.pending };
  const extras = { reads: board.facets };

  // A toggle edits `facets` alone on the URL as it stands, so the list's params keep their order and no loader reruns.
  const toggleExtraFacet = (col: string) => {
    const extras: readonly string[] = openedExtras;
    const opened = extras.includes(col) ? extras.filter((c) => c !== col) : [...extras, col];
    const next = new URLSearchParams(search);
    if (opened.length) next.set('facets', opened.join(','));
    else next.delete('facets');
    navigate({ search: next.size ? `?${next}` : '' }, { replace: true, preventScrollReset: true });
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
  const refs = useMemo(
    () => Object.assign({}, support.value?.refs, ...Object.values(extras.reads).map((read) => read.value?.refs)) as VerifyFacets['refs'],
    [support.value, extras.reads],
  );

  const combinedRail = useMemo(() => mergedRail(openFacets, facetsRead), [facetsRead, openFacets.join(',')]);
  const railFailures = failedRails(openFacets, facetsRead);
  // The Verifiers the opened Verifier facet counts, each linking to its exact record when the lookup named it.
  const verifierFacet = facetsRead.verifier_card_uid?.result;
  const shownVerifiers = verifierFacet && 'data' in verifierFacet ? (verifierFacet.data.facets[0]?.values.rows.map((row) => String(row[0])) ?? []) : [];

  // Live holds the list while its reader works with it, keyed by execution; another tenant, population or list choice shows its own.
  const hold = useLiveHold(data.list, {
    live: current.live && !data.problem,
    scope: `${data.tenantKey}\n${data.viewer}\n${writeState({ ...current, at: undefined, live: false })}`,
    opened: false,
    keys: (list) => {
      if (list?.result.state !== 'populated') return [];
      const rows = list.result.data.rows;
      const at = rows.columns.findIndex((column) => column.name === 'execution_id');
      return rows.rows.map((row) => String(row[at]));
    },
  });

  // The WHERE draft: applied on submit when it parses, else refused inline with the URL and last results kept.
  // Back and Forward restore the entry's applied SQL, even when it equals the last one; Live's in-place refreshes keep the edit.
  const [draft, setDraft] = useState(current.where_sql);
  const [draftProblem, setDraftProblem] = useState<string>();
  // Counts history restores: a POP onto a new entry bumps it, an in-place replace only records the entry.
  const { key: entry } = useLocation();
  const popped = useNavigationType() === 'POP';
  const [seen, setSeen] = useState({ entry, restored: 0 });
  if (seen.entry !== entry) setSeen({ entry, restored: seen.restored + (popped ? 1 : 0) });
  const restored = seen.restored;
  useEffect(() => {
    setDraft(current.where_sql);
    setDraftProblem(undefined);
  }, [current.where_sql, data.tenantKey, restored]);
  const applyDraft = () => {
    const problem = executionWhereProblem(draft);
    if (problem) return setDraftProblem(problem);
    // Applying, even the SQL already applied, clears the last refusal and returns to the first page.
    setDraftProblem(undefined);
    go({ ...current, where_sql: draft.trim(), page: undefined });
  };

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
  const facetProblems = [
    support.problem,
    ...Object.values(extras.reads).map((read) => read.problem),
    ...railFailures.map(({ column, problem }) => ({ ...problem, title: `${columnLabel(column)}: ${problem.title}` })),
  ].filter((p) => p !== undefined);

  /** A Service the list is scoped to, as a Service's Verify link applies it: one plain equality filter. */
  const scope = serviceScope(current.where);
  const unscoped = scope && href({ ...current, where: current.where.filter((w) => w !== scope) });
  // Scoped to one Service, every row names it, so only that column is hidden; the reader's own column choices stay with the table.
  const scoped = Boolean(scope);
  const table = useMemo(() => {
    const list = hold.shown;
    if (!list || !scoped || !('signal' in list.input)) return list;
    return { ...list, input: { ...list.input, columns: shownColumns(list.input).filter((c) => c !== 'service_name') } };
  }, [hold.shown, scoped]);

  const loaded = loadedRows(data.list);
  /** The reader's own filters: the Service scope is removed by its chip alone, so the toolbar and Clear leave it. */
  const filters = current.where.filter((w) => w !== scope);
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
          {scope && unscoped && <ScopeChip service={String(scope.value)} remove={unscoped} />}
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
      {/* One toolbar: the WHERE editor, the applied filters, each removable, and Clear. */}
      <div className="flex min-h-[36px] flex-wrap items-center gap-2 border-b border-[var(--border-soft)] bg-[var(--surface-2)] px-4 py-1 text-[12px] text-[var(--muted)]">
        <form
          role="search"
          aria-label="Search executions"
          onSubmit={(event) => {
            event.preventDefault();
            applyDraft();
          }}
          className="flex min-w-[320px] flex-1 flex-wrap items-center gap-2 font-mono text-[12px]"
        >
          <label htmlFor="verify-where" className="select-none text-[11px] uppercase tracking-[0.04em]">
            WHERE
          </label>
          <input
            id="verify-where"
            name="where_sql"
            value={draft}
            onChange={(event) => setDraft(event.target.value)}
            aria-invalid={draftProblem !== undefined || undefined}
            aria-describedby={draftProblem ? 'verify-where-error' : undefined}
            placeholder="verdict = 'failed' AND subject_name LIKE 'support%'"
            className="h-[26px] min-w-0 flex-1 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2 font-mono text-[12px] text-[var(--text)] placeholder:text-[var(--muted)]"
          />
          <button type="submit" className={tool}>
            Apply
          </button>
          <button
            type="button"
            disabled={!current.where_sql && !draft}
            onClick={() => {
              setDraft('');
              setDraftProblem(undefined);
              if (current.where_sql) go({ ...current, where_sql: '' });
            }}
            className={tool}
          >
            Clear SQL
          </button>
          {draftProblem && (
            <p id="verify-where-error" role="alert" className="m-0 basis-full text-[var(--danger-text)]">
              {draftProblem}
            </p>
          )}
        </form>
        <Filter className="h-3 w-3 flex-none" aria-hidden="true" />
        <span className="text-[12px]">Filters</span>
        {filters.length === 0 ? (
          <span className="font-mono text-[12px] text-[var(--muted)]">select facet values to filter</span>
        ) : (
          <>
            <span className="flex flex-1 flex-wrap gap-1.5">
              {filters.map((f, idx) => (
                <Link
                  key={idx}
                  to={href({ ...current, where: current.where.filter((w) => w !== f) })}
                  aria-label={isClause(f) ? `Remove ${columnLabel(f.column)} filter ${String(f.value)}` : undefined}
                  className="inline-flex h-5 items-center gap-1 rounded-[2px] bg-[var(--surface-hover)] px-1.5 font-mono text-[11.5px] text-[var(--text)] no-underline hover:text-[var(--declare)]"
                >
                  {clauseLabel(f)} ×
                </Link>
              ))}
            </span>
            <Link to={href({ ...current, where: scope ? [scope] : [] })} className="ml-auto text-[12px] text-[var(--declare)] no-underline hover:underline">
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
              {shownVerifiers.length > 0 && (
                <ul className="m-0 mt-3 flex list-none flex-col gap-0.5 p-0 font-mono text-[11.5px]" aria-label="Verifier records">
                  {shownVerifiers.map((uid) => {
                    const ref = refs[uid];
                    return (
                      <li key={uid} className="truncate">
                        {ref ? (
                          <Link
                            to={`${base}/cards/detail?${new URLSearchParams({ kind: 'Verifier', name: ref.name, version: ref.version, uid: ref.uid })}`}
                            title={uid}
                            className="text-[var(--declare)] no-underline hover:underline"
                          >
                            {labels[uid] ?? uid}
                          </Link>
                        ) : (
                          <span className="text-[var(--muted)]">{uid}</span>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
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
                  hold={hold}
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
