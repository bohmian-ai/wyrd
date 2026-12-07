import { expect, test } from 'vitest';
import { bindsOf, declaredDefinitions, editedBindings, nextMinor, startersDefinition, without } from './service-charts';

test('service charts bind the page values and the Service name, keep typed bindings, batch every declared chart and register the next minor version', () => {
  expect(bindsOf('SELECT 1').map((bind) => bind.binding)).toEqual([]);
  expect(bindsOf('WHERE t >= $1 AND t < $2').map((bind) => bind.binding)).toEqual(['range_start', 'range_end']);
  expect(bindsOf('date_bin($3::interval, t) WHERE service_name = $4').map((bind) => bind.binding)).toEqual(['range_start', 'range_end', 'bucket', 'service']);

  // Each of the four starters is one statement binding the range, its bucket and the recorded Service name.
  const starters = startersDefinition().panels;
  expect(starters.map((panel) => panel.id)).toEqual(['operations', 'errors', 'duration', 'verification']);
  for (const panel of starters) {
    const query = 'inline' in panel.chart && 'inline' in panel.chart.inline.query ? panel.chart.inline.query.inline : undefined;
    expect(query?.parameters?.map((bind) => bind.binding)).toEqual(['range_start', 'range_end', 'bucket', 'service']);
  }
  // Removing a starter keeps every other chart where it was.
  expect(without(startersDefinition(), 'errors').panels.map((panel) => [panel.id, panel.layout])).toEqual(starters.filter((panel) => panel.id !== 'errors').map((panel) => [panel.id, panel.layout]));

  const declaring = (count: number) =>
    declaredDefinitions({ charts: Array.from({ length: count }, (_, index) => ({ name: `c${index}`, title: `C${index}`, chart: { visualization: { type: 'table' }, query: { inline: { sql: 'SELECT 1' } } } })) } as never);
  // A version declaring nothing still runs one empty definition, which looks up the family's saved layout.
  expect(declaring(0).map((definition) => definition.panels.length)).toEqual([0]);
  expect(declaring(24).map((definition) => definition.panels.length)).toEqual([24]);
  const batched = declaring(25);
  expect(batched.map((definition) => definition.panels.length)).toEqual([24, 1]);
  expect(batched[1].panels[0]).toMatchObject({ id: 'declared-24', layout: { x: 0, y: 0 } });

  const typed = { visualization: { type: 'stat' }, query: { inline: { sql: 'SELECT $1 AS n', parameters: [{ binding: 'variable', name: 'n', value_type: 'integer', default: 10 }] } } } as never;
  expect(editedBindings(typed, 'SELECT $1 AS n')).toEqual([{ binding: 'variable', name: 'n', value_type: 'integer', default: 10 }]);
  expect(editedBindings(typed, 'SELECT $1 + 1 AS n')).toBeUndefined();
  const paged = { visualization: { type: 'table' }, query: { inline: { sql: 'SELECT 1', parameters: [{ binding: 'range_start' }] } } } as never;
  expect(editedBindings(paged, 'WHERE t >= $1 AND t < $2')?.map((bind) => bind.binding)).toEqual(['range_start', 'range_end']);
  expect(editedBindings(undefined, 'SELECT 1')).toEqual([]);

  expect(nextMinor('2.3.1')).toBe('2.4.0');
  expect(nextMinor('2.3.0-rc.1')).toBeUndefined();
});
