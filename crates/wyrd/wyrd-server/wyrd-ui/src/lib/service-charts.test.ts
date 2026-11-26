import { expect, test } from 'vitest';
import type { PanelRun } from './dashboards-host';
import { bindsOf, chartsDefinitions, costTotal, editedBindings, metricCharts, nextMinor } from './service-charts';

const at = { name: 'at', data_type: 'Timestamp(Microsecond, Some("UTC"))' };

function run(id: string, columns: { name: string; data_type: string }[], rows: unknown[][]): PanelRun {
  return {
    id,
    chart: { visualization: { type: 'timeseries', x: 'at', y: ['value'], series: 'metric_name' }, query: { inline: { sql: 'SELECT 1' } } },
    executed: { sql: 'SELECT 1', params: [] },
    outcome: { state: 'populated', result: { columns, rows, terminal: { outcome: 'success', row_count: rows.length } } }
  } as unknown as PanelRun;
}

test('service charts bind the page values, keep typed bindings, batch every declared chart, split metrics, total one currency and register the next minor version', () => {
  expect(bindsOf('SELECT 1').map((bind) => bind.binding)).toEqual([]);
  expect(bindsOf('WHERE t >= $1 AND t < $2').map((bind) => bind.binding)).toEqual(['range_start', 'range_end']);
  expect(bindsOf('date_bin($3::interval, t)').map((bind) => bind.binding)).toEqual(['range_start', 'range_end', 'bucket']);

  const declaring = (count: number) =>
    chartsDefinitions({ charts: Array.from({ length: count }, (_, index) => ({ name: `c${index}`, title: `C${index}`, chart: { visualization: { type: 'table' }, query: { inline: { sql: 'SELECT 1' } } } })) } as never);
  expect(declaring(1).map((definition) => definition.panels.map((panel) => panel.id))).toEqual([['verification', 'usage', 'signals', 'metrics', 'declared-0']]);
  // Twenty declared charts fill the first execution beside the four built-ins; the twenty-first runs in a second.
  expect(declaring(20).map((definition) => definition.panels.length)).toEqual([24]);
  const batched = declaring(21);
  expect(batched.map((definition) => definition.panels.length)).toEqual([24, 1]);
  expect(batched[1].panels[0]).toMatchObject({ id: 'declared-20', layout: { x: 0, y: 0 } });

  const typed = { visualization: { type: 'stat' }, query: { inline: { sql: 'SELECT $1 AS n', parameters: [{ binding: 'variable', name: 'n', value_type: 'integer', default: 10 }] } } } as never;
  expect(editedBindings(typed, 'SELECT $1 AS n')).toEqual([{ binding: 'variable', name: 'n', value_type: 'integer', default: 10 }]);
  expect(editedBindings(typed, 'SELECT $1 + 1 AS n')).toBeUndefined();
  const paged = { visualization: { type: 'table' }, query: { inline: { sql: 'SELECT 1', parameters: [{ binding: 'range_start' }] } } } as never;
  expect(editedBindings(paged, 'WHERE t >= $1 AND t < $2')?.map((bind) => bind.binding)).toEqual(['range_start', 'range_end']);
  expect(editedBindings(undefined, 'SELECT 1')).toEqual([]);

  const metrics = metricCharts(run('metrics', [at, { name: 'metric_name', data_type: 'Utf8' }, { name: 'value', data_type: 'Float64' }], [['2026-11-25T10:00:00Z', 'queue', 2], ['2026-11-25T10:00:00Z', 'lag', 5], ['2026-11-25T11:00:00Z', 'queue', 3]]));
  expect(metrics.map((chart) => [chart.input.title, chart.result.state === 'populated' ? chart.result.data.rows.length : 0])).toEqual([['queue', 2], ['lag', 1]]);

  const usage = (rows: unknown[][]) => run('usage', [at, { name: 'currency', data_type: 'Utf8' }, { name: 'tokens', data_type: 'Float64' }, { name: 'cost', data_type: 'Float64' }], rows);
  expect(costTotal(usage([['t', 'USD', 10, 1.25], ['t', 'USD', 4, 17.15], ['t', null, 3, null]]))).toBe('$18.40 total');
  expect(costTotal(usage([['t', 'USD', 10, 1], ['t', 'EUR', 4, 2]]))).toBeUndefined();

  expect(nextMinor('2.3.1')).toBe('2.4.0');
  expect(nextMinor('2.3.0-rc.1')).toBeUndefined();
});
