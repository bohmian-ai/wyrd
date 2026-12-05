import { useMemo, useState } from 'react';
import { Link, useLoaderData, useNavigate } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import {
  NO_VERDICT,
  RangeSchema,
  columnLabel,
  inputProblem,
  loadPanel,
  resolveRange,
  validatePanel,
  type ChartProps,
  type FacetRailInput,
  type FacetRailProps,
  type LoadContext,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { verifySupport } from '$lib/server/support';
import { PRESETS, appliedRange, moved, readState, writeState, zoomed, type ObserveState } from '$lib/observe-host';
import { VERIFY_FACETS, VERIFY_GROUPS, VERIFY_OPEN, verifyInputs } from '$lib/verify-host';
import { requireTenantSession } from '~/server/session';
import { WyrdChart } from '~/components/CompactChart';
import { LiveRecordTable } from '~/components/RecordTable';
import { LiveFacetRail } from '~/components/FacetRail';
import { TimePicker } from '~/components/TimePicker';
import { Filter } from 'lucide-react';
import { cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';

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

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const state = readState(url.searchParams);
  const applied = RangeSchema.safeParse(appliedRange(state));
  if (!applied.success) {
    return {
      tenantKey,
      state,
      range: undefined,
      problem: inputProblem('Verify', applied.error.issues[0]),
      list: undefined,
      support: undefined,
    };
  }
  const range = resolveRange(applied.data);
  const context: LoadContext = {
    executor: nodeExecutor(session.client(), (path) => session.api('GET', path)),
    range,
    signal: request.signal,
  };
  const extraFacets = url.searchParams.get('facets')?.split(',').filter(Boolean) ?? [];
  const openFacets = [...new Set([...VERIFY_OPEN, ...extraFacets])];
  const inputs = verifyInputs(state, openFacets);
  const rails: FacetRailInput[] = [];
  for (const facet of inputs.facets) {
    const rail = validatePanel('FacetRail', facet);
    if ('code' in rail) return { tenantKey, state, range, problem: rail, list: undefined, support: undefined, openFacets };
    rails.push(rail.input as FacetRailInput);
  }
  const listed = validatePanel('RecordTable', inputs.list);
  if ('code' in listed) return { tenantKey, state, range, problem: listed, list: undefined, support: undefined, openFacets };

  const [list, support] = await Promise.all([
    loadPanel('RecordTable', listed.input, context) as Promise<RecordTableProps>,
    verifySupport(state.where, rails, context),
  ]);

  return { tenantKey, state, range, problem: undefined, list, support, openFacets };
}

export default function TenantVerify() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const themeMode = useThemeMode();
  const [filtersOpen, setFiltersOpen] = useState(true);

  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const current = data.state;

  const openFacets = data.openFacets ?? [...VERIFY_OPEN];
  const extraVerifyFacets = VERIFY_FACETS.filter((f) => !(VERIFY_OPEN as readonly string[]).includes(f));

  const href = (next: ObserveState, facetsList = openFacets) => {
    const search = writeState(moved(current, next));
    const extras = facetsList.filter((f) => !(VERIFY_OPEN as readonly string[]).includes(f));
    if (extras.length) search.set('facets', extras.join(','));
    return `${base}/verify${search.size ? `?${search}` : ''}`;
  };
  const go = (next: ObserveState) => navigate(href(next));
  const toggleExtraFacet = (col: string) => {
    const next = openFacets.includes(col) ? openFacets.filter((c) => c !== col) : [...openFacets, col];
    navigate(href(current, next));
  };

  const zoom = (factor: number) => {
    if (!data.range) return;
    const [from, to] = [Date.parse(data.range.from), Date.parse(data.range.to)];
    const [centre, half] = [(from + to) / 2, ((to - from) * factor) / 2];
    go(zoomed(current, centre - half, centre + half));
  };

  const toggleWhere = (column: string, value: string | number | boolean | null) => {
    const exists = current.where.some((w) => w.column === column && w.value === value && !w.not);
    const nextWhere = exists
      ? current.where.filter((w) => !(w.column === column && w.value === value && !w.not))
      : [...current.where, { column, value }];
    go({ ...current, where: nextWhere });
  };

  const combinedRail = useMemo<FacetRailProps | undefined>(() => {
    if (!data.support) return undefined;
    const read = VERIFY_OPEN.map((col) => data.support!.facets[col]).filter(
      (f): f is FacetRailProps => f?.result.state === 'populated' || f?.result.state === 'empty'
    );
    if (!read.length) return undefined;
    const facets = read.flatMap((f) => ('data' in f.result ? f.result.data.facets : []));
    const input = { ...read[0].input, facets: facets.map((f) => f.column) };
    return { input, result: { state: 'populated', data: { facets } } };
  }, [data.support]);

  const totalExecutions = useMemo(() => {
    const statuses = data.support?.facets.status?.result;
    if (!statuses || !('data' in statuses)) return undefined;
    return statuses.data.facets[0]?.values.rows.reduce((sum, row) => sum + Number(row[1]), 0);
  }, [data.support]);

  const verifierColors = useMemo(() => {
    const order = data.support?.charts.verifierSeries ?? [];
    return Object.fromEntries(order.map((name, i) => [name, SERIES[i % SERIES.length]]));
  }, [data.support]);

  return (
    <div>
      <header className="flex min-h-[58px] items-center border-b border-[var(--border)] px-6">
        <h1 className="sr-only">Verify</h1>
        <p className="m-0 text-[13px] text-[var(--muted)]">
          <span>{data.tenantKey}</span> / <strong className="font-semibold text-[var(--text)]">Verify</strong>
        </p>
      </header>

      <div className="flex flex-col gap-4 px-6 py-4 pb-6">
        {/* Toolbar — 1:1 with Svelte verify/+page.svelte */}
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex min-h-[34px] flex-1 basis-[360px] flex-wrap items-center gap-2 rounded-[2px] border border-dashed border-[var(--border)] bg-[var(--surface-2)] px-2.5 py-1 text-[12px] text-[var(--muted)]">
            <span className="text-[11px] font-semibold uppercase tracking-[0.06em]">Filters</span>
            {current.where.length === 0 ? (
              <span className="font-mono text-[12px] text-[var(--muted)]">select facet values to filter</span>
            ) : (
              <>
                <span className="flex flex-1 flex-wrap gap-1.5">
                  {current.where.map((f, idx) => (
                    <Link
                      key={`${f.column}-${idx}`}
                      to={href({ ...current, where: current.where.filter((_, i) => i !== idx) })}
                      className="inline-flex items-center gap-1 rounded-[2px] border border-[var(--selected-border)] bg-[var(--declare-soft)] px-2 py-0.5 font-mono text-[12px] text-[var(--text)] no-underline hover:border-[var(--declare)]"
                    >
                      {f.column} = {String(f.value)} ×
                    </Link>
                  ))}
                </span>
                <Link to={href({ ...current, where: [] })} className="text-[12px] text-[var(--muted)] no-underline hover:text-[var(--text)]">
                  Clear
                </Link>
              </>
            )}
          </div>

          <span className="inline-flex">
            <button
              type="button"
              aria-label="Zoom out"
              disabled={!data.range}
              onClick={() => zoom(2)}
              className="inline-flex h-[34px] min-w-[34px] items-center justify-center rounded-l-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[13px] text-[var(--text)] cursor-pointer disabled:opacity-50"
            >
              −
            </button>
            <button
              type="button"
              aria-label="Zoom in"
              disabled={!data.range}
              onClick={() => zoom(0.5)}
              className="-ml-px inline-flex h-[34px] min-w-[34px] items-center justify-center rounded-r-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[13px] text-[var(--text)] cursor-pointer disabled:opacity-50"
            >
              +
            </button>
          </span>

          <TimePicker
            range={appliedRange(current)}
            zone={current.tz}
            presets={PRESETS}
            onApply={(range, tz) =>
              go({ ...current, tz, ...('last' in range ? { last: range.last, from: undefined, to: undefined } : range) })
            }
          />

          <button
            type="button"
            aria-pressed={current.live}
            onClick={() => go({ ...current, live: !current.live })}
            className="inline-flex h-[34px] items-center gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[13px] text-[var(--text)] cursor-pointer"
          >
            <span
              className={cn(
                'h-2 w-2 rounded-full border',
                current.live ? 'border-[var(--ok)] bg-[var(--ok)]' : 'border-[var(--muted)]'
              )}
            />
            {current.live ? 'Live' : 'Paused'}
          </button>
        </div>

        {data.problem ? (
          <div className="rounded-[2px] border border-[var(--danger)]/40 bg-[var(--danger-soft)] p-4 font-mono text-[12px] text-[var(--danger)]">
            {data.problem.title}: {data.problem.detail}
          </div>
        ) : (
          <>
            {/* 2 Compact Stacked Bar Charts — 1:1 with Svelte */}
            {data.support && (
              <section className="grid gap-2" aria-label="Timelines">
                <p className="m-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">
                  Drag across either chart to zoom both
                </p>
                <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                  <WyrdChart
                    chart={data.support.charts.verdicts}
                    bars
                    colors={VERDICTS}
                    headline={counted(data.support.charts.verdicts)}
                    themeMode={themeMode}
                  />
                  <WyrdChart
                    chart={data.support.charts.verifiers}
                    bars
                    colors={verifierColors}
                    headline={counted(data.support.charts.verifiers)}
                    themeMode={themeMode}
                  />
                </div>
              </section>
            )}

            {/* Listbar — 1:1 with Svelte */}
            <div className="flex flex-wrap items-center gap-3 font-mono text-[12px]">
              <span role="group" aria-label="Group by" className="inline-flex flex-wrap items-center gap-1.5 text-[var(--muted)]">
                <span>Group by</span>
                {([undefined, ...VERIFY_GROUPS] as const).map((col) => (
                  <button
                    key={col ?? 'none'}
                    type="button"
                    aria-pressed={current.group === col}
                    onClick={() => go({ ...current, group: col })}
                    className={cn(
                      '-ml-px h-7 min-w-[34px] rounded-[2px] border px-2.5 font-mono text-[12px] text-[var(--text)] cursor-pointer',
                      current.group === col
                        ? 'border-[var(--selected-border)] bg-[var(--selected)]'
                        : 'border-[var(--border)] bg-[var(--surface)]'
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
                className={cn(
                  'inline-flex h-7 items-center gap-1.5 rounded-[2px] border px-2.5 text-[12px] text-[var(--text)] cursor-pointer',
                  filtersOpen ? 'border-[var(--selected-border)] bg-[var(--selected)]' : 'border-[var(--border)] bg-[var(--surface)]'
                )}
              >
                <Filter className="h-3 w-3" />
                Filters{current.where.length ? ` · ${current.where.length}` : ''}
              </button>
              {totalExecutions !== undefined && (
                <span className="ml-auto text-[var(--muted)]">{totalExecutions.toLocaleString('en-US')} executions</span>
              )}
            </div>

            {/* Split: 1:1 FacetRail + 1:1 RecordTable with working row click */}
            <div className={cn('grid grid-cols-1 items-start gap-4', filtersOpen && 'min-[721px]:grid-cols-[minmax(180px,220px)_minmax(0,1fr)]')}>
              <div className="space-y-3" hidden={!filtersOpen}>
                {combinedRail && (
                  <LiveFacetRail
                    rail={combinedRail}
                    labels={data.support?.labels}
                    onFilter={toggleWhere}
                  />
                )}
                <ul className="m-0 flex flex-col gap-0.5 list-none p-0" aria-label="More facets">
                  {extraVerifyFacets.map((col) => {
                    const isOpen = openFacets.includes(col);
                    return (
                      <li key={col}>
                        <button
                          type="button"
                          aria-expanded={isOpen}
                          onClick={() => toggleExtraFacet(col)}
                          className="border-0 bg-transparent py-1 text-left font-mono text-[11px] uppercase tracking-[0.06em] whitespace-nowrap text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
                        >
                          {isOpen ? '−' : '+'} {columnLabel(col)}
                        </button>
                      </li>
                    );
                  })}
                </ul>
              </div>

              {data.list && (
                <LiveRecordTable
                  table={data.list}
                  labels={data.support?.labels}
                  onSort={(sort) => go({ ...current, sort })}
                  onOpen={({ execution_id }) => {
                    if (execution_id) navigate(`${base}/verify/executions/${encodeURIComponent(execution_id)}`);
                  }}
                />
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}
