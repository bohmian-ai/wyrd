/** Pure edits to a dashboard's panels, and what decides whether a panel must run again. */
import type {
  ChartDefinition,
  DashboardDefinition,
  DashboardPanel,
  ExecuteDashboardDefinitionRequest,
  ExecutionSelections,
  PanelChart,
} from '@spa/generated/contracts';
import { COLUMNS, place, type Layout } from '@spa/lib/layout';

/** Most panels the server saves on one dashboard. */
export const MAX_PANELS = 24;

export type Panels = readonly DashboardPanel[];

/** Spans over the dashboard's range: a query that runs in every workspace and shows how a range is bound. */
export const STARTER_CHART: ChartDefinition = {
  query: {
    inline: {
      sql: `SELECT
  date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at,
  count(*) AS spans
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
GROUP BY 1
ORDER BY at`,
      parameters: [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }],
    },
  },
  visualization: { type: 'timeseries', x: 'at', y: ['spans'] },
  unit: null,
};

/** `panels` with one more at the bottom left, under an id no other panel has. */
export function addPanel(panels: Panels, title: string, chart: PanelChart): Panels {
  const ids = new Set(panels.map(({ id }) => id));
  let number = panels.length + 1;
  while (ids.has(`panel-${number}`)) number += 1;
  const bottom = Math.max(0, ...place(panels.map(({ layout }) => layout)).map(({ y, h }) => y + h));
  return [...panels, { id: `panel-${number}`, title, chart, layout: { x: 0, y: bottom, w: 6, h: 5 } }];
}

export const removePanel = (panels: Panels, id: string): Panels => panels.filter((panel) => panel.id !== id);

export function updatePanel(panels: Panels, id: string, change: Partial<Omit<DashboardPanel, 'id'>>): Panels {
  return panels.map((panel) => (panel.id === id ? { ...panel, ...change } : panel));
}

/** `layout` at a chosen size, moved left when it would pass the last column. */
export function sized(layout: Layout, w: number, h: number): Layout {
  return { x: Math.min(layout.x, COLUMNS - w), y: layout.y, w, h };
}

/** `panels` as they are saved: each where the grid shows it. */
export function settled(panels: Panels): Panels {
  const placed = place(panels.map(({ layout }) => layout));
  return panels.map((panel, index) => {
    const { x, y, w, h } = placed[index];
    return { ...panel, layout: { x, y, w, h } };
  });
}

/** What a panel reads. Two charts with one key return the same rows, however each draws them. */
export const readKey = (chart: PanelChart): string => JSON.stringify('inline' in chart ? chart.inline.query : chart.saved);

/**
 * One unsaved panel run on its own, as the dashboard would run it. An inline
 * chart asks for its rows as a table, so a drawing still missing its columns
 * runs, and drawing them another way needs no second run.
 */
export function previewRequest(
  definition: DashboardDefinition,
  panel: DashboardPanel,
  selections: ExecutionSelections,
): ExecuteDashboardDefinitionRequest {
  const chart: PanelChart =
    'inline' in panel.chart
      ? { inline: { query: panel.chart.inline.query, visualization: { type: 'table' } } }
      : panel.chart;
  return {
    definition: {
      default_range: definition.default_range,
      variables: definition.variables,
      panels: [{ id: panel.id, chart, layout: { x: 0, y: 0, w: 12, h: 4 } }],
    },
    selections,
  };
}
