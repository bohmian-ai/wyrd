import { useEffect, useMemo, useState } from 'react';
import type { EChartsOption } from 'echarts';
import type { ChartProps, QueryParam, QueryResult } from 'wyrd-ai-ui/loaders';
import { fmtNumber } from 'wyrd-ai-ui/format';
import { MAX_SERIES, barRows, columnIndex, numeric, timeSeries } from 'wyrd-ai-ui/plot';
import type { ChartSettings, ExampleChart } from '$lib/query-host';
import { WyrdChart } from '~/components/CompactChart';
import { EChart } from '~/components/EChart';
import { LiveRecordTable } from '~/components/RecordTable';
import { Button, EmptyState, Field, Input, Section, Select, cn } from '~/components/ui/primitives';
import { SERIES_CSS_VARS, getChartPalette, resolveColorToken, useThemeMode } from '~/lib/chartTheme';
import { EYEBROW, HINT } from './parts';

const TYPES = [
  ['timeseries', 'Time series'],
  ['bar', 'Bar'],
  ['stat', 'Stat'],
  ['table', 'Table'],
] as const;
const NUMERIC = /^(U?Int|Float|Decimal)/;
const TIME = /^(Timestamp|Date)/;
const PLOT_HEIGHT = 320;

const FIELDSET = 'm-0 flex min-w-0 flex-col gap-1.5 border-0 p-0';
const LEGEND = 'mb-1.5 p-0 text-[12.5px] font-medium text-[var(--text)]';
const SERIES_CELL = 'h-[26px] border-t border-[var(--border-soft)] px-1.5 text-right font-normal whitespace-nowrap';
const SERIES_HEAD = 'h-[26px] px-1.5 text-right text-[11px] font-normal uppercase tracking-[0.06em] whitespace-nowrap text-[var(--muted)]';

/** The rows as bars: one category per `x` value and one series per `y` column, plotted as returned. */
export function BarPlot({ result, x, y, unit, height = PLOT_HEIGHT }: { result: QueryResult; x: string; y: readonly string[]; unit: string; height?: number }) {
  const themeMode = useThemeMode();
  const option = useMemo<EChartsOption>(() => {
    const palette = getChartPalette(themeMode);
    const rows = barRows(result, x, y);
    const axisLabel = { color: palette.muted, fontSize: 10, fontFamily: 'JetBrains Mono, monospace' };
    return {
      animationDuration: 150,
      grid: { top: 14, right: 10, bottom: 28, left: 56 },
      tooltip: {
        trigger: 'axis',
        confine: true,
        axisPointer: { type: 'shadow' },
        backgroundColor: palette.tooltipBg,
        borderColor: palette.tooltipBorder,
        textStyle: { color: palette.text, fontSize: 11, fontFamily: 'JetBrains Mono, monospace' },
        valueFormatter: (value) => `${typeof value === 'number' ? fmtNumber(value) : '—'}${unit ? ` ${unit}` : ''}`,
      },
      xAxis: { type: 'category', data: rows.map((row) => row.label), axisLine: { lineStyle: { color: palette.grid } }, axisTick: { show: false }, axisLabel },
      yAxis: { type: 'value', splitLine: { lineStyle: { color: palette.grid } }, axisLabel },
      series: y.map((name, at) => ({
        name,
        type: 'bar' as const,
        barMaxWidth: 28,
        itemStyle: { color: resolveColorToken(SERIES_CSS_VARS[at % SERIES_CSS_VARS.length], palette) },
        data: rows.map((row) => row.values[at]),
      })),
    };
  }, [result, x, y, unit, themeMode]);
  return <EChart option={option} height={height} themeMode={themeMode} />;
}

/**
 * A time series over its series summary: each series with the latest, largest
 * and mean of the values it plotted, all from the rows as returned. Unticking
 * a series hides its line; past twenty series only the first twenty start shown.
 */
function TimeSeriesPlot({ chart, result, x, y, series }: { chart: ChartProps; result: QueryResult; x: string; y: readonly string[]; series?: string }) {
  const themeMode = useThemeMode();
  const lines = useMemo(() => timeSeries(result, x, y, series), [result, x, y, series]);
  // One pass per series, only when the plotted rows change; ticking a series reads these as they are.
  const stats = useMemo(
    () =>
      lines.map((line) => {
        // Every series has at least one plotted point.
        let latest = NaN;
        let max = -Infinity;
        let sum = 0;
        for (const point of line.points) {
          latest = point.y;
          max = Math.max(max, point.y);
          sum += point.y;
        }
        return { latest, max, mean: sum / line.points.length };
      }),
    [lines]
  );
  const [chosen, setChosen] = useState<ReadonlySet<string>>();
  const shown = useMemo(() => chosen ?? new Set(lines.slice(0, MAX_SERIES).map((line) => line.key)), [chosen, lines]);
  const drawn = lines.filter((line) => shown.has(line.key)).length;
  const toggle = (key: string) => {
    const next = new Set(shown);
    if (!next.delete(key)) next.add(key);
    setChosen(next);
  };
  return (
    <>
      <WyrdChart chart={chart} full height={PLOT_HEIGHT} themeMode={themeMode} shown={shown} />
      {lines.length > 0 && (
        <div className="mt-2 max-h-[220px] overflow-auto font-mono text-[12px] tabular-nums">
          <p className="m-0 mb-1 flex items-center justify-between gap-2">
            {lines.length} series{drawn < lines.length ? ` · ${drawn} shown` : ''}
            {drawn < lines.length && (
              <Button size="xs" type="button" onClick={() => setChosen(new Set(lines.map((line) => line.key)))}>
                Show all
              </Button>
            )}
          </p>
          <table className="w-full border-collapse">
            <thead>
              <tr>
                <th scope="col" className={SERIES_HEAD}>
                  <span className="sr-only">Shown</span>
                </th>
                <th scope="col" className={cn(SERIES_HEAD, 'w-full text-left')}>
                  {series || 'series'}
                </th>
                <th scope="col" className={SERIES_HEAD}>
                  Latest
                </th>
                <th scope="col" className={SERIES_HEAD}>
                  Max
                </th>
                <th scope="col" className={SERIES_HEAD}>
                  Mean
                </th>
              </tr>
            </thead>
            <tbody>
              {lines.map((line, at) => {
                const { latest, max, mean } = stats[at];
                return (
                  <tr key={line.key} className={cn(!shown.has(line.key) && 'text-[var(--muted)]')}>
                    <td className={SERIES_CELL}>
                      <input
                        type="checkbox"
                        className="m-0 h-3.5 w-3.5 cursor-pointer align-middle accent-[var(--declare)]"
                        checked={shown.has(line.key)}
                        aria-label={`Show ${line.label}`}
                        onChange={() => toggle(line.key)}
                      />
                    </td>
                    <th scope="row" className={cn(SERIES_CELL, 'text-left')}>
                      <i aria-hidden="true" className="mr-1.5 inline-block h-0.5 w-2.5 align-middle" style={{ background: SERIES_CSS_VARS[at % SERIES_CSS_VARS.length] }} />
                      {line.label}
                    </th>
                    <td className={SERIES_CELL}>{fmtNumber(latest)}</td>
                    <td className={SERIES_CELL}>{fmtNumber(max)}</td>
                    <td className={SERIES_CELL}>{fmtNumber(mean)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}

/**
 * The Chart view: the rows a run returned plotted beside a builder that edits
 * only chart-definition fields. Nothing is re-queried or re-aggregated: the
 * chart plots the rows as returned. The host keeps `chart` while this view is
 * closed; unset, the settings start from `start`.
 */
export function ChartBuilder({
  sql,
  params,
  result,
  start,
  title,
  chart,
  onChart,
}: {
  sql: string;
  params: readonly QueryParam[];
  result: QueryResult;
  start?: ExampleChart;
  title?: string;
  chart?: ChartSettings;
  onChart: (chart: ChartSettings) => void;
}) {
  const names = result.columns.map((c) => c.name);
  const numericCols = result.columns.filter((c) => NUMERIC.test(c.data_type)).map((c) => c.name);
  const timeCols = result.columns.filter((c) => TIME.test(c.data_type)).map((c) => c.name);
  const textCols = result.columns.filter((c) => !NUMERIC.test(c.data_type) && !TIME.test(c.data_type)).map((c) => c.name);

  /** The example's chart when its columns came back, else a bar of the first text and number columns. */
  const initial = (): ChartSettings => {
    if (start && (!start.x || names.includes(start.x)) && (start.y ?? []).every((y) => names.includes(y)))
      return { type: start.type, x: start.x, y: [...(start.y ?? [])], series: start.series, unit: start.unit ?? '', title: title ?? '' };
    if (!numericCols.length) return { type: 'table', y: [], unit: '', title: title ?? '' };
    return { type: 'bar', x: textCols[0] ?? names[0], y: numericCols.slice(0, 1), unit: '', title: title ?? '' };
  };
  const settings = chart ?? initial();
  // The settings start once, from the result first shown, so Save chart has them before any edit.
  useEffect(() => {
    if (!chart) onChart(settings);
  }, [chart]);

  const setType = (type: ExampleChart['type']) => {
    const x = type === 'timeseries' ? timeCols[0] : (textCols[0] ?? names[0]);
    onChart({ ...settings, type, x, y: settings.y.length ? (type === 'stat' ? settings.y.slice(0, 1) : settings.y) : numericCols.slice(0, 1) });
  };
  const toggleY = (name: string) => {
    const y = settings.y.includes(name) ? settings.y.filter((n) => n !== name) : [...settings.y, name];
    if (y.length) onChart({ ...settings, y: settings.type === 'stat' ? [name] : y });
  };

  const common = { sql, ...(settings.title ? { title: settings.title } : {}), ...(settings.unit ? { unit: settings.unit } : {}) };
  // A SQL NULL or a missing cell is no value, never zero.
  const cell = settings.y[0] ? result.rows[0]?.[columnIndex(result, settings.y[0])] : undefined;
  const stat = cell === null || cell === undefined ? NaN : numeric(cell);

  return (
    // The Table type's column menu opens past the panel's edge, so this panel does not clip.
    <Section padded={false} className="overflow-visible" aria-label="Chart">
      <div className="grid grid-cols-[minmax(0,1fr)_260px] max-[900px]:grid-cols-1">
        <div className="min-w-0 p-4">
          {settings.title && settings.type !== 'timeseries' && <h3 className={cn(EYEBROW, 'mb-2')}>{settings.title}</h3>}
          {!result.rows.length ? (
            <EmptyState title="The SQL returned no rows." />
          ) : settings.type === 'timeseries' ? (
            <TimeSeriesPlot
              // A changed definition draws other series, so the reader's choice of shown series starts again.
              key={`${settings.x}|${settings.y.join()}|${settings.series}`}
              chart={{ input: { type: 'timeseries', ...common, x: settings.x ?? '', y: settings.y, ...(settings.series ? { series: settings.series } : {}) }, executed: { sql, params }, result: { state: 'populated', data: result } }}
              result={result}
              x={settings.x ?? ''}
              y={settings.y}
              series={settings.series}
            />
          ) : settings.type === 'bar' ? (
            <BarPlot result={result} x={settings.x ?? ''} y={settings.y} unit={settings.unit} />
          ) : settings.type === 'stat' ? (
            <p className="my-6 text-center font-mono text-[40px] font-semibold tabular-nums text-[var(--text)]">
              {Number.isFinite(stat) ? fmtNumber(stat) : '—'}
              {settings.unit && <span className="text-[11px] font-normal text-[var(--muted)]"> {settings.unit}</span>}
            </p>
          ) : (
            <LiveRecordTable dense table={{ input: { sql }, result: { state: 'populated', data: { rows: result } } }} />
          )}
        </div>
        <form
          className="flex flex-col gap-3.5 border-l border-[var(--border)] px-4 py-3.5 max-[900px]:border-t max-[900px]:border-l-0"
          aria-label="Chart settings"
          onSubmit={(event) => event.preventDefault()}
        >
          <fieldset className={FIELDSET}>
            <legend className={LEGEND}>Type</legend>
            <div className="grid grid-cols-2 gap-1">
              {TYPES.map(([type, label]) => {
                const lacks = type === 'timeseries' && !timeCols.length ? 'Needs a Timestamp column' : type !== 'table' && !numericCols.length ? 'Needs a numeric column' : undefined;
                const on = settings.type === type;
                return (
                  <Button
                    key={type}
                    type="button"
                    size="xs"
                    className={cn(on && 'border-[var(--selected-border)] bg-[var(--declare-soft)] text-[var(--declare)] hover:bg-[var(--declare-soft)]')}
                    aria-pressed={on}
                    disabled={!!lacks}
                    title={lacks}
                    onClick={() => setType(type)}
                  >
                    {label}
                  </Button>
                );
              })}
            </div>
          </fieldset>
          {(settings.type === 'timeseries' || settings.type === 'bar') && (
            <Field label="X axis">
              <Select value={settings.x ?? ''} onChange={(event) => onChart({ ...settings, x: event.target.value })}>
                {(settings.type === 'timeseries' ? timeCols : names).map((c) => (
                  <option key={c}>{c}</option>
                ))}
              </Select>
            </Field>
          )}
          {settings.type !== 'table' && (
            <fieldset className={FIELDSET}>
              <legend className={LEGEND}>{settings.type === 'stat' ? 'Value' : 'Y axis'}</legend>
              {numericCols.map((c) => (
                <label className="inline-flex items-center gap-2 font-mono text-[12px] text-[var(--text)]" key={c}>
                  <input
                    type={settings.type === 'stat' ? 'radio' : 'checkbox'}
                    name="y"
                    className="m-0 h-3.5 w-3.5 cursor-pointer accent-[var(--declare)]"
                    checked={settings.y.includes(c)}
                    onChange={() => toggleY(c)}
                  />
                  {c}
                </label>
              ))}
            </fieldset>
          )}
          {settings.type === 'timeseries' && (
            <Field label="Series">
              <Select value={settings.series ?? ''} onChange={(event) => onChart({ ...settings, series: event.target.value || undefined })}>
                <option value="">None</option>
                {textCols.map((c) => (
                  <option key={c}>{c}</option>
                ))}
              </Select>
            </Field>
          )}
          <Field label="Unit">
            <Input className="font-mono" value={settings.unit} placeholder="ms, tokens…" onChange={(event) => onChart({ ...settings, unit: event.target.value })} />
          </Field>
          <Field label="Title">
            <Input value={settings.title} onChange={(event) => onChart({ ...settings, title: event.target.value })} />
          </Field>
          <p className={HINT}>Plots the rows above as returned; nothing is re-queried or re-aggregated.</p>
        </form>
      </div>
    </Section>
  );
}
