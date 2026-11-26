/**
 * The Observe Dashboards host: shapes a server dashboard execution into the
 * view document and Chart props `WyrdView` renders, and loads every panel of
 * one range through one shared execute request. The server resolves pinned
 * revisions and the range once, runs at most four reads at a time and merges
 * identical reads, so the browser never reads Bifrost panel by panel.
 * Browser-safe: wire types only, no credential.
 */
import type { AnalyticsAsset, AnalyticsAssetSummary, AnalyticsDefinition, DashboardExecution } from 'wyrd-ai';
import {
  CATALOG_ID,
  VIEW_VERSION,
  failed,
  shapeChart,
  wyrdProblem,
  type AbsoluteRange,
  type ChartInput,
  type ChartProps,
  type Problem,
  type QueryParam,
  type QueryResult,
  type ViewDocument
} from 'wyrd-ai-ui/loaders';
import type { PanelLoader } from 'wyrd-ai-ui/view';

/** One dashboard definition. */
export type Dashboard = Extract<AnalyticsDefinition, { kind: 'dashboard' }>['spec'];
/** One placed panel. */
export type Panel = Dashboard['panels'][number];
/** One executed panel. */
export type PanelRun = DashboardExecution['panels'][number];
/** One chart definition. */
export type ChartDefinition = Extract<AnalyticsDefinition, { kind: 'chart' }>['spec'];
/** What the viewer selected; never stored in the dashboard. */
export interface Selections {
  readonly environment?: string;
  readonly service?: string;
  readonly variables?: Readonly<Record<string, QueryParam>>;
}

/** Relative ranges the dashboard toolbar offers. */
export const RANGES = ['15m', '1h', '6h', '24h', '7d'] as const;
/** The grid placement a newly added panel takes before the reader moves it. */
export const NEW_PANEL = { w: 6, h: 6 } as const;

/** What a placeholder panel says before its dashboard is saved. */
const UNSAVED = 'Save the dashboard to run this panel.';
/** The rows a placeholder panel draws: none, as no query ran for it. */
const NOTHING_RAN: QueryResult = { columns: [], rows: [], terminal: { outcome: 'success', query_class: 'interactive', row_count: 0, source_completion: [], warnings: [] } };

/** The Chart input one executed panel draws, falling back to a table when its chart is unreadable. */
export function panelInput(run: Pick<PanelRun, 'id' | 'title' | 'chart' | 'executed'>): ChartInput {
  const title = run.title ?? run.id;
  const sql = run.executed?.sql ?? (run.chart && 'inline' in run.chart.query ? run.chart.query.inline.sql : `-- panel ${run.id}`);
  const unit = run.chart?.unit ?? undefined;
  const shown = run.chart?.visualization ?? { type: 'table' as const };
  switch (shown.type) {
    case 'timeseries':
      return { type: 'timeseries', title, sql, unit, x: shown.x, y: [...shown.y], ...(shown.series ? { series: shown.series } : {}), ...(shown.mark ? { mark: shown.mark } : {}) };
    case 'bar':
      return { type: 'bar', title, sql, unit, x: shown.x, y: [...shown.y] };
    case 'stat':
      return { type: 'stat', title, sql, unit, ...(shown.y ? { y: [shown.y] } : {}) };
    default:
      return { type: 'table', title, sql, unit };
  }
}

/** The Chart props of one executed panel: its outcome as the shared `Loaded` states. */
export function panelProps(run: PanelRun): ChartProps {
  const input = panelInput(run);
  const executed = run.executed ? { sql: run.executed.sql, params: [...run.executed.params] } : undefined;
  const outcome = run.outcome;
  switch (outcome.state) {
    case 'populated':
      return { input, executed, result: shapeChart(input, outcome.result as unknown as QueryResult) };
    case 'schema_mismatch':
      return { input, executed, result: { state: 'error', problem: wyrdProblem('validation', outcome.problems.join('; ')) } };
    case 'denied':
      return { input, executed, result: { state: 'denied', problem: outcome.problem as Problem } };
    default:
      return { input, executed, result: failed(outcome.problem as Problem) };
  }
}

/**
 * The view document of one dashboard: each panel of `panels` at its layout,
 * drawn as its last execution, or as a placeholder table until a newly added
 * panel is saved. Undefined for a dashboard with no panels, which shows its
 * own empty state. Untitled: the page header already names the dashboard.
 */
export function dashboardView(range: AbsoluteRange, panels: readonly Panel[], runs: readonly PanelRun[]): ViewDocument | undefined {
  if (panels.length === 0) return undefined;
  const byId = new Map(runs.map((run) => [run.id, run]));
  return {
    version: VIEW_VERSION,
    catalogId: CATALOG_ID,
    range,
    panels: panels.map((panel) => {
      const run = byId.get(panel.id);
      const input = run ? panelInput(run) : panelInput({ id: panel.id, title: panel.title ?? `${panel.id} (unsaved)` });
      return { id: panel.id, component: 'Chart', input, layout: panel.layout };
    })
  };
}

/** The range key one execution is shared under. */
const rangeKey = (range: AbsoluteRange) => `${range.from}|${range.to}`;

/** Fetches one dashboard execution for a range; `signal` aborts it. */
export type Execute = (range: AbsoluteRange, signal: AbortSignal) => Promise<DashboardExecution | Problem>;

/**
 * A `WyrdView` loader for one dashboard and one set of selections: every
 * panel of the same range waits on one shared `execute` request. A request
 * still running is aborted once every panel waiting on it has been aborted
 * and none asks for it again in the same turn, as when the range changes; a
 * redraw that aborts and re-asks keeps it. A settled one is kept, so a layout
 * edit or an added panel redraws from it without reading again. `seed` is an execution
 * already read for its range, such as the page load's.
 */
export function dashboardLoader(execute: Execute, seed?: DashboardExecution): PanelLoader {
  type Entry = { result: Promise<DashboardExecution | Problem>; waiting: number; settled: boolean; controller: AbortController };
  const shared = new Map<string, Entry>();
  if (seed) shared.set(rangeKey(seed.range), { result: Promise.resolve(seed), waiting: 0, settled: true, controller: new AbortController() });
  return async (_component, input, { range, signal }) => {
    const key = rangeKey(range);
    let entry = shared.get(key);
    if (!entry || (!entry.settled && entry.controller.signal.aborted)) {
      const controller = new AbortController();
      const created: Entry = { result: execute(range, controller.signal), waiting: 0, settled: false, controller };
      created.result.then(
        () => (created.settled = !controller.signal.aborted),
        () => shared.get(key) === created && shared.delete(key)
      );
      entry = created;
      shared.set(key, entry);
    }
    const current = entry;
    current.waiting += 1;
    // A redraw aborts every panel and asks again at once; only a request still unwanted after that is aborted.
    const leave = () => {
      current.waiting -= 1;
      queueMicrotask(() => current.waiting === 0 && !current.settled && current.controller.abort());
    };
    signal.addEventListener('abort', leave, { once: true });
    try {
      const execution = await current.result;
      if ('code' in execution) return execution;
      const wanted = JSON.stringify(input);
      const run = execution.panels.find((each) => JSON.stringify(panelInput(each)) === wanted);
      return run ? panelProps(run) : { input: input as ChartInput, result: { state: 'empty', data: NOTHING_RAN, reason: UNSAVED } };
    } finally {
      if (!signal.aborted) {
        signal.removeEventListener('abort', leave);
        current.waiting -= 1;
      }
    }
  };
}

/** The next free panel id: `panel-<n>` above every existing one. */
export function nextPanelId(panels: readonly Panel[]): string {
  const taken = new Set(panels.map((panel) => panel.id));
  let n = panels.length + 1;
  while (taken.has(`panel-${n}`)) n += 1;
  return `panel-${n}`;
}

/** Place a new panel pinning `chart` below every existing panel. */
export function addPanel(panels: readonly Panel[], chart: { readonly id: string; readonly revision: number }): Panel[] {
  const bottom = Math.max(0, ...panels.map((panel) => panel.layout.y + panel.layout.h));
  return [...panels, { id: nextPanelId(panels), layout: { x: 0, y: bottom, ...NEW_PANEL }, chart: { saved: { id: chart.id, revision: chart.revision } } }];
}

/** The newer revision of each saved chart a panel pins, by panel id. */
export function updates(panels: readonly Panel[], charts: readonly AnalyticsAssetSummary[]): Map<string, number> {
  const current = new Map(charts.map((chart) => [chart.id, chart.revision]));
  const newer = new Map<string, number>();
  for (const panel of panels) {
    if (!('saved' in panel.chart)) continue;
    const latest = current.get(panel.chart.saved.id);
    if (latest !== undefined && latest > panel.chart.saved.revision) newer.set(panel.id, latest);
  }
  return newer;
}

/** Re-pin one panel to `revision` of the chart it places. */
export function repin(panels: readonly Panel[], id: string, revision: number): Panel[] {
  return panels.map((panel) => (panel.id === id && 'saved' in panel.chart ? { ...panel, chart: { saved: { ...panel.chart.saved, revision } } } : panel));
}

/** The dashboard definition of `asset`, or undefined when it is another kind. */
export const dashboardOf = (asset: AnalyticsAsset): Dashboard | undefined => (asset.definition.kind === 'dashboard' ? asset.definition.spec : undefined);

/** Read the viewer's selections from the URL: `env`, `service` and `var.<name>` typed by declaration. */
export function readSelections(search: URLSearchParams, dashboard: Dashboard): Selections {
  const variables: Record<string, QueryParam> = {};
  for (const variable of dashboard.variables ?? []) {
    const raw = search.get(`var.${variable.name}`);
    if (raw === null) continue;
    const value = typed(variable.value_type, raw);
    if (value !== undefined) variables[variable.name] = value;
  }
  return {
    ...(search.get('env') ? { environment: search.get('env')! } : {}),
    ...(search.get('service') ? { service: search.get('service')! } : {}),
    ...(Object.keys(variables).length ? { variables } : {})
  };
}

/** One typed variable value, or undefined when `raw` does not parse as `type`. */
export function typed(type: string, raw: string): QueryParam | undefined {
  if (type === 'string') return raw;
  if (type === 'boolean') return raw === 'true' ? true : raw === 'false' ? false : undefined;
  const number = Number(raw);
  if (raw.trim() === '' || !Number.isFinite(number)) return undefined;
  return type === 'integer' ? (Number.isSafeInteger(number) ? number : undefined) : number;
}

/** The range the URL selects: `last`, or `from` and `to`; absent, the dashboard's default. */
export function urlRange(search: URLSearchParams): { from: string; to: string } | { last: string } | undefined {
  const [from, to, last] = [search.get('from'), search.get('to'), search.get('last')];
  if (from && to) return { from, to };
  return last ? { last } : undefined;
}

/** The body of one dashboard execution of `range` under `selections`; no range runs the dashboard's default. */
export const executeBody = (range: ReturnType<typeof urlRange>, selections: Selections) => ({ selections: { ...selections, ...(range ? { range } : {}) } });

/** The range and selection parameters of `search`, in one canonical order: which execution a URL asks for. */
export const ranWith = (search: URLSearchParams) =>
  [...search]
    .filter(([name]) => ['last', 'from', 'to', 'env', 'service'].includes(name) || name.startsWith('var.'))
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([name, value]) => `${name}=${value}`)
    .join('&');
