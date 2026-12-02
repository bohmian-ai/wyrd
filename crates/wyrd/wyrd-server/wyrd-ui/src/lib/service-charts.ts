/**
 * The Service Charts tab: four removable starter charts, the charts the
 * family's saved dashboard holds in their place once anyone customizes them,
 * and the charts the exact version declares in `ServiceSpec.charts`, all one
 * chart definition drawn by the shared Chart. Every chart runs in the
 * Service family's population: the server keeps only rows whose recorded
 * `service_name` is this Service's, across every version, at every scan.
 * The browser never reads Bifrost chart by chart. Browser-safe: wire types only.
 */
import type { CardTypes, DashboardExecution } from 'wyrd-ai';
import { executionsCompleted } from 'wyrd-ai-ui/loaders';
import type { ChartDefinition, Dashboard, Panel, PanelRun } from '$lib/dashboards-host';

/** The range a Service Charts tab reads when the URL names none. */
export const CHARTS_RANGE = '24h';

/** One query binding as the wire spells it. */
export type Binding = ChartDefinition extends { query: infer Q } ? (Q extends { inline: { parameters?: readonly (infer B)[] } } ? B : never) : never;

/** The binds every Service chart may use: `$1` range start, `$2` range end, `$3` bucket, `$4` the recorded Service name. */
const BINDS: readonly Binding[] = [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }, { binding: 'service' }] as Binding[];

/** What each page-supplied bind means. */
export const BIND_LABELS: Readonly<Record<string, string>> = { range_start: 'range start', range_end: 'range end', bucket: 'bucket for the range', service: 'recorded Service name' };

/** The page binds `sql` uses: `$1` through its highest placeholder, at most `$4`. */
export function bindsOf(sql: string): Binding[] {
  const highest = Math.max(0, ...[...sql.matchAll(/\$(\d+)/g)].map((match) => Number(match[1])));
  return BINDS.slice(0, Math.min(highest, BINDS.length));
}

/** One timeseries chart over inline `sql` using the page binds. */
const timeseries = (sql: string, y: string[], extra: { series?: string; mark?: 'bar'; unit?: string } = {}): ChartDefinition => {
  const { unit, ...shape } = extra;
  return { visualization: { type: 'timeseries', x: 'at', y, ...shape }, ...(unit ? { unit } : {}), query: { inline: { sql, parameters: bindsOf(sql) } } } as ChartDefinition;
};

/** Each bucket of the range, anchored at its start, so no partial epoch-aligned bucket opens the chart. */
const BIN = 'date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at';
/** The Service's operations in range: its server and consumer spans, and its roots, of every version. */
const OPERATIONS =
  'FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz ' +
  'AND service_name = $4 AND (kind IN (2, 5) OR parent_span_id IS NULL) GROUP BY 1 ORDER BY at';

/** One starter chart: its panel and the caption naming its source. */
export interface Starter {
  readonly id: string;
  readonly title: string;
  readonly source: string;
  readonly chart: ChartDefinition;
  /** Colour per series caption, when the series are fixed values. */
  readonly colors?: Readonly<Record<string, string>>;
}

/**
 * The four charts a Service starts with until its family saves its own
 * layout: operation rate, error share and duration over one operation
 * population, and completed verification outcomes through the shared
 * execution source. Each binds the Service name as `$4`.
 */
export const STARTERS: readonly Starter[] = [
  {
    id: 'operations',
    title: 'Operations · per second',
    source: 'traces.spans · server, consumer and root spans',
    chart: timeseries(`SELECT ${BIN}, count(*) / EXTRACT(EPOCH FROM $3::interval) AS operations_per_second ${OPERATIONS}`, ['operations_per_second'], { unit: 'ops/s' })
  },
  {
    id: 'errors',
    title: 'Errors · % of operations',
    source: 'traces.spans · recorded ERROR status',
    chart: timeseries(`SELECT ${BIN}, 100.0 * count(*) FILTER (WHERE status_code = 2) / NULLIF(count(*), 0) AS error_rate_percent ${OPERATIONS}`, ['error_rate_percent'], { unit: '%' })
  },
  {
    id: 'duration',
    title: 'Duration · p50, p95, p99',
    source: 'traces.spans · approximate percentiles',
    chart: timeseries(
      `SELECT ${BIN}, ${[50, 95, 99].map((q) => `approx_percentile_cont(duration_nano, 0.${q}) / 1e6 AS p${q}_ms`).join(', ')} ${OPERATIONS}`,
      ['p50_ms', 'p95_ms', 'p99_ms'],
      { unit: 'ms' }
    )
  },
  {
    id: 'verification',
    title: 'Verification outcomes · by completion',
    source: 'verification executions · selected results',
    chart: timeseries(
      `SELECT date_bin($3::interval, ended_at, $1::timestamptz) AS at, verdict, count(*) AS executions FROM ${executionsCompleted(' AND i.service_name = $4')} ` +
        'WHERE result_id IS NOT NULL GROUP BY 1, 2 ORDER BY at, verdict',
      ['executions'],
      { series: 'verdict', mark: 'bar' }
    ),
    colors: { passed: 'var(--ok)', failed: 'var(--danger)', inconclusive: 'var(--muted)' }
  }
];

/** The panel id of the declared chart at `index`. */
export const declaredId = (index: number) => `declared-${index}`;

/** The most panels one dashboard execution runs. */
export const EXECUTION_PANELS = 24;

/** Panel `index` of a two-column grid of half-width charts. */
const place = (index: number): Panel['layout'] => ({ x: (index % 2) * 6, y: Math.floor(index / 2) * 6, w: 6, h: 6 });

/** `panels` as one dashboard on the Service Charts range, laid out in reading order. */
export const layout = (panels: readonly Omit<Panel, 'layout'>[]): Dashboard => ({ default_range: { last: CHARTS_RANGE }, panels: panels.map((panel, index) => ({ ...panel, layout: place(index) }) as Panel) });

/** The starter charts as one unsaved dashboard. */
export const startersDefinition = (): Dashboard => layout(STARTERS.map((each) => ({ id: each.id, title: each.title, chart: { inline: each.chart } })));

/**
 * The unsaved definitions that run every chart `spec` declares, in order, at
 * most 24 panels per definition, so no declared chart is left out; one empty
 * definition when it declares none, which still looks up the family's saved
 * dashboard.
 */
export function declaredDefinitions(spec: CardTypes.ServiceSpec): Dashboard[] {
  const panels = (spec.charts ?? []).map((declared, index) => ({ id: declaredId(index), title: declared.title, chart: { inline: declared.chart as ChartDefinition } }));
  const definitions: Dashboard[] = [];
  for (let start = 0; start < panels.length || definitions.length === 0; start += EXECUTION_PANELS) definitions.push(layout(panels.slice(start, start + EXECUTION_PANELS)));
  return definitions;
}

/** The selections of one family execution: the range and the recorded Service name every scan keeps. */
export const familySelections = (last: string, service: string) => ({ range: { last }, service });

/** `dashboard` without panel `id`; every other panel keeps its place. */
export const without = (dashboard: Dashboard, id: string): Dashboard => ({ ...dashboard, panels: dashboard.panels.filter((panel) => panel.id !== id) });

/** The run of panel `id`, if the execution has it. */
export const runOf = (execution: DashboardExecution | undefined, id: string): PanelRun | undefined => execution?.panels.find((run) => run.id === id);

/** The next minor version of `version`, the version an edited declaration registers. */
export function nextMinor(version: string): string | undefined {
  const match = /^(\d+)\.(\d+)\.\d+$/.exec(version);
  return match ? `${match[1]}.${Number(match[2]) + 1}.0` : undefined;
}

/** The page-supplied bindings. */
const PAGE_BINDINGS = new Set(BINDS.map((bind) => bind.binding));

/**
 * The bindings an edit of `original` carries for `sql`: the chart's own
 * typed bindings while its SQL is unchanged, else the page binds `sql` uses.
 * Undefined when new SQL would silently drop a typed binding the page does
 * not supply, which this editor cannot declare.
 */
export function editedBindings(original: ChartDefinition | undefined, sql: string): Binding[] | undefined {
  const query = original && 'inline' in original.query ? original.query.inline : undefined;
  const kept = [...((query?.parameters ?? []) as Binding[])];
  if (query && query.sql === sql) return kept;
  return kept.every((bind) => PAGE_BINDINGS.has(bind.binding)) ? bindsOf(sql) : undefined;
}

/**
 * A chart definition from the editor's fields: SQL and its bindings, the
 * shape and the unit. `parameters` defaults to the page binds the SQL uses.
 */
export function editedChart(
  fields: { sql: string; type: string; x: string; y: string; series: string; mark: string; unit: string },
  parameters: readonly Binding[] = bindsOf(fields.sql)
): ChartDefinition {
  const y = fields.y
    .split(',')
    .map((each) => each.trim())
    .filter(Boolean);
  const visualization =
    fields.type === 'stat'
      ? { type: 'stat' as const, ...(y[0] ? { y: y[0] } : {}) }
      : fields.type === 'table'
        ? { type: 'table' as const }
        : fields.type === 'bar'
          ? { type: 'bar' as const, x: fields.x, y }
          : { type: 'timeseries' as const, x: fields.x, y, ...(fields.series ? { series: fields.series } : {}), ...(fields.mark === 'bar' ? { mark: 'bar' as const } : {}) };
  return { visualization, ...(fields.unit ? { unit: fields.unit } : {}), query: { inline: { sql: fields.sql, parameters } } } as ChartDefinition;
}
