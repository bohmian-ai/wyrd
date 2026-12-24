import { expect, test } from 'vitest';
import type { DashboardDefinition, DashboardPanel } from '@spa/generated/contracts';
import { place, readingOrder } from '@spa/lib/layout';
import { queryKeys } from '@spa/lib/queries';
import { STARTER_CHART, addPanel, previewRequest, readKey, removePanel, settled, sized, updatePanel, type Panels } from './panels';

const panel = (id: string, x: number, y: number, w = 6, h = 4): DashboardPanel => ({
  id,
  title: id,
  layout: { x, y, w, h },
  chart: { inline: { query: { inline: { sql: `SELECT '${id}'` } }, visualization: { type: 'table' } } },
});
const board: Panels = [panel('a', 0, 0), panel('b', 6, 0, 6, 6)];

const runKey = (panels: Panels) =>
  JSON.stringify(
    queryKeys.dashboardExec('acme', 'ada', {
      dashboardId: 'board',
      panels,
      variables: [],
      selections: {},
      variableText: {},
    }),
  );

test('an added panel lands below the others under an id of its own', () => {
  const added = addPanel([...board, panel('panel-3', 0, 4)], 'Spans', { inline: STARTER_CHART });
  expect(added.map(({ id }) => id)).toEqual(['a', 'b', 'panel-3', 'panel-4']);
  expect(added.at(-1)).toMatchObject({ title: 'Spans', layout: { x: 0, y: 8, w: 6, h: 5 } });
});

test('removing or changing one panel leaves the others as they were', () => {
  expect(removePanel(board, 'a')).toEqual([board[1]]);
  expect(updatePanel(board, 'b', { title: 'Renamed' })).toEqual([board[0], { ...board[1], title: 'Renamed' }]);
});

test('a widened panel stays inside the grid', () => {
  expect(sized({ x: 6, y: 2, w: 6, h: 4 }, 9, 5)).toEqual({ x: 3, y: 2, w: 9, h: 5 });
});

test('panels are saved where the grid shows them', () => {
  const overlapping = [panel('a', 0, 0), panel('b', 3, 0)];
  expect(settled(overlapping).map(({ layout }) => layout)).toEqual([
    { x: 0, y: 0, w: 6, h: 4 },
    { x: 3, y: 4, w: 6, h: 4 },
  ]);
});

test('moving, resizing, renaming or reordering panels asks for no new run; changing what one reads does', () => {
  const moved = updatePanel(board, 'a', { layout: { x: 2, y: 9, w: 8, h: 7 }, title: 'Renamed' });
  expect(runKey([...moved].reverse())).toBe(runKey(board));
  expect(runKey(updatePanel(board, 'a', { chart: { inline: STARTER_CHART } }))).not.toBe(runKey(board));
  expect(runKey(removePanel(board, 'a'))).not.toBe(runKey(board));
});

test('a preview is decided by its query and selections, not by how it is drawn or placed', () => {
  const definition: DashboardDefinition = { default_range: { last: '6h' }, variables: [], panels: [] };
  const drawn = (type: 'table' | 'stat', layout = board[0].layout): DashboardPanel => ({
    ...board[0],
    layout,
    chart: { inline: { ...STARTER_CHART, visualization: { type } } },
  });
  const range = { from: '2030-01-01T00:00:00Z', to: '2030-01-01T06:00:00Z' };
  const first = previewRequest(definition, drawn('table'), { range });
  expect(previewRequest(definition, drawn('stat', { x: 1, y: 1, w: 2, h: 2 }), { range })).toEqual(first);
  expect(first.selections).toEqual({ range });

  expect(readKey(drawn('stat').chart)).toBe(readKey(drawn('table').chart));
  expect(readKey({ saved: { id: 'c', revision: 1 } })).not.toBe(readKey({ saved: { id: 'c', revision: 2 } }));
});

test('a narrow grid stacks panels top to bottom, then left to right, whatever order they were added in', () => {
  const added = [panel('low', 0, 9), panel('right', 6, 0), panel('left', 0, 0)];
  const order = readingOrder(place(added.map(({ layout }) => layout)));
  expect(order.map((index) => added[index].id)).toEqual(['left', 'right', 'low']);
});
