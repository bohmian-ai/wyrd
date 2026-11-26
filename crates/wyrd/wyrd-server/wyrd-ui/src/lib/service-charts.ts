/**
 * The Service Charts tab: the built-in charts every Service has, the charts
 * its exact version declares in `ServiceSpec.charts`, and the charts saved to
 * its family, all one chart definition drawn by the shared Chart. Built-in and
 * declared charts run as one unsaved dashboard definition and the family's
 * saved dashboard as one saved execution, each scoped to the selected exact
 * Service so the server restricts every scan to its population. The browser
 * never reads Bifrost chart by chart. Browser-safe: wire types only.
 */
import type { CardTypes, DashboardExecution } from 'wyrd-ai';
import { shapeChart, type ChartProps, type QueryResult } from 'wyrd-ai-ui/loaders';
import { panelInput, panelProps, type ChartDefinition, type Dashboard, type Panel, type PanelRun } from '$lib/dashboards-host';

/** The range a Service Charts tab reads when the URL names none. */
export const CHARTS_RANGE = '24h';

/** One query binding as the wire spells it. */
export type Binding = ChartDefinition extends { query: infer Q } ? (Q extends { inline: { parameters?: readonly (infer B)[] } } ? B : never) : never;

/** The binds every Service chart may use: `$1` range start, `$2` range end, `$3` bucket. */
const BINDS: readonly Binding[] = [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }] as Binding[];

/** What each page-supplied bind means. */
export const BIND_LABELS: Readonly<Record<string, string>> = { range_start: 'range start', range_end: 'range end', bucket: 'bucket for the range' };

/** The page binds `sql` uses: `$1` through its highest placeholder, at most `$3`. */
export function bindsOf(sql: string): Binding[] {
  const highest = Math.max(0, ...[...sql.matchAll(/\$(\d+)/g)].map((match) => Number(match[1])));
  return BINDS.slice(0, Math.min(highest, BINDS.length));
}

/** One timeseries chart over inline `sql` using the page binds. */
const timeseries = (sql: string, y: string, extra: { series?: string; mark?: 'bar' } = {}): ChartDefinition => ({
  visualization: { type: 'timeseries', x: 'at', y: [y], ...extra },
  query: { inline: { sql, parameters: bindsOf(sql) } }
});

const WINDOW = (time: string) => `${time} >= $1::timestamptz AND ${time} < $2::timestamptz`;

/** One built-in chart: its panel and the caption naming its source. */
export interface BuiltIn {
  readonly id: string;
  readonly title: string;
  readonly source: string;
  readonly chart: ChartDefinition;
  /** Colour per series caption, when the series are fixed values. */
  readonly colors?: Readonly<Record<string, string>>;
}

/**
 * The charts every Service has. Each names no Service: the execution's scope
 * restricts every scan to the selected release's population.
 */
export const BUILT_INS: readonly BuiltIn[] = [
  {
    id: 'verification',
    title: 'Verification executions · by verdict',
    source: 'verification.results',
    chart: timeseries(
      `SELECT date_bin($3::interval, ended_at) AS at, verdict, count(*) AS results FROM bifrost.verification.results WHERE ${WINDOW('ended_at')} GROUP BY 1, 2 ORDER BY 1`,
      'results',
      { series: 'verdict', mark: 'bar' }
    ),
    colors: { passed: 'var(--ok)', failed: 'var(--danger)', inconclusive: 'var(--muted)' }
  },
  {
    id: 'usage',
    title: 'Model usage · tokens',
    source: 'gateway.calls',
    // Each call's usage list is summed back to one row per call, so its cost is counted once; `array_append(usage, NULL)` keeps a call without usage.
    chart: timeseries(
      'SELECT at, currency, sum(tokens) AS tokens, sum(cost) AS cost FROM (SELECT call_id, date_bin($3::interval, started_at) AS at, currency, CAST(cost AS DOUBLE) AS cost, ' +
        "sum(CASE WHEN u['unit'] = 'tokens' THEN CAST(u['quantity'] AS DOUBLE) END) AS tokens " +
        `FROM (SELECT call_id, started_at, currency, cost, unnest(array_append(usage, NULL)) AS u FROM bifrost.gateway.calls WHERE ${WINDOW('started_at')}) AS used ` +
        'GROUP BY call_id, started_at, currency, cost) AS per_call GROUP BY 1, 2 ORDER BY 1',
      'tokens',
      { mark: 'bar' }
    )
  },
  {
    id: 'signals',
    title: 'Signals · records per bucket',
    source: 'traces.spans · logs.records',
    chart: timeseries(
      `SELECT date_bin($3::interval, start_time_unix_nano) AS at, 'spans' AS signal, count(*) AS records FROM bifrost.traces.spans WHERE ${WINDOW('start_time_unix_nano')} GROUP BY 1 ` +
        `UNION ALL SELECT date_bin($3::interval, time_unix_nano) AS at, 'logs' AS signal, count(*) AS records FROM bifrost.logs.records WHERE ${WINDOW('time_unix_nano')} GROUP BY 1 ORDER BY 1`,
      'records',
      { series: 'signal' }
    ),
    colors: { spans: 'var(--declare)', logs: 'var(--series-4)' }
  }
];

/** The custom-metrics read: one mean per bucket and metric name, drawn as one chart per name. */
export const METRICS: BuiltIn = {
  id: 'metrics',
  title: 'Custom metrics',
  source: 'metrics.points · grouped by metric_name',
  chart: timeseries(
    'SELECT date_bin($3::interval, time_unix_nano) AS at, metric_name, avg(COALESCE(double_value, CAST(int_value AS DOUBLE))) AS value ' +
      `FROM bifrost.metrics.points WHERE ${WINDOW('time_unix_nano')} AND metric_type IN ('gauge', 'sum') GROUP BY 1, 2 ORDER BY 1`,
    'value',
    { series: 'metric_name' }
  )
};

/** The panel id of the declared chart at `index`. */
export const declaredId = (index: number) => `declared-${index}`;

/** The most panels one dashboard execution runs. */
const EXECUTION_PANELS = 24;

/**
 * The unsaved definitions that run every built-in chart and every chart
 * `spec` declares: the built-ins first, then the declared charts in order,
 * at most 24 panels per definition, so no declared chart is left out.
 */
export function chartsDefinitions(spec: CardTypes.ServiceSpec): Dashboard[] {
  const place = (index: number): Panel['layout'] => ({ x: (index % 2) * 6, y: Math.floor(index / 2) * 6, w: 6, h: 6 });
  const panels: Omit<Panel, 'layout'>[] = [
    ...[...BUILT_INS, METRICS].map((each) => ({ id: each.id, title: each.title, chart: { inline: each.chart } })),
    ...(spec.charts ?? []).map((declared, index) => ({ id: declaredId(index), title: declared.title, chart: { inline: declared.chart as ChartDefinition } }))
  ];
  const definitions: Dashboard[] = [];
  for (let start = 0; start < panels.length; start += EXECUTION_PANELS) {
    const batch = panels.slice(start, start + EXECUTION_PANELS).map((panel, index) => ({ ...panel, layout: place(index) }) as Panel);
    definitions.push({ default_range: { last: CHARTS_RANGE }, panels: batch });
  }
  return definitions;
}

/** The selections of one scoped execution: the range and the exact Service whose population every scan keeps. */
export const scopedSelections = (last: string, serviceUid: string) => ({ range: { last }, scope: { service_uid: serviceUid } });

/** The run of panel `id`, if the execution has it. */
export const runOf = (execution: DashboardExecution | undefined, id: string): PanelRun | undefined => execution?.panels.find((run) => run.id === id);

/** The result rows of a populated run. */
function rowsOf(run: PanelRun | undefined): QueryResult | undefined {
  return run?.outcome.state === 'populated' ? (run.outcome.result as unknown as QueryResult) : undefined;
}

/**
 * The custom-metrics run as one Chart per metric name, each drawing only its
 * own rows; empty when no metric point carries this Service, and the run's
 * own props when it did not populate.
 */
export function metricCharts(run: PanelRun | undefined): ChartProps[] {
  const result = rowsOf(run);
  if (!run || !result) return run ? [panelProps(run)] : [];
  const at = result.columns.findIndex((column) => column.name === 'metric_name');
  const names = [...new Set(result.rows.map((row) => String(row[at])))];
  const executed = run.executed ? { sql: run.executed.sql, params: [...run.executed.params] } : undefined;
  return names.map((name) => {
    const input = { ...panelInput({ ...run, title: name }), series: undefined };
    const rows = result.rows.filter((row) => String(row[at]) === name);
    return { input, executed, result: shapeChart(input, { ...result, rows, terminal: { ...result.terminal, row_count: rows.length } }) };
  });
}

/** The usage run's summed cost, when every costed row shares one currency; undefined otherwise. */
export function costTotal(run: PanelRun | undefined): string | undefined {
  const result = rowsOf(run);
  if (!result) return undefined;
  const [currency, cost] = ['currency', 'cost'].map((name) => result.columns.findIndex((column) => column.name === name));
  const costed = result.rows.filter((row) => row[cost] !== null && row[currency] !== null);
  const currencies = new Set(costed.map((row) => String(row[currency])));
  if (currencies.size !== 1) return undefined;
  const [code] = currencies;
  const total = costed.reduce((sum, row) => sum + Number(row[cost]), 0);
  try {
    return `${new Intl.NumberFormat('en-US', { style: 'currency', currency: code }).format(total)} total`;
  } catch {
    return `${total.toFixed(2)} ${code} total`;
  }
}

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
