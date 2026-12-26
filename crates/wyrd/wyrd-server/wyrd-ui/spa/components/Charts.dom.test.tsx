// @vitest-environment jsdom
import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { ChartDefinition } from '@spa/generated/contracts';
import { Modal } from '@spa/components/ui/core';
import { MultiSeriesChart, OutcomeView, Sparkline, TimelineChart, type TimePlot } from './Charts';

/** The option a chart last drew. jsdom has no canvas, so the engine only records it. */
const engine = vi.hoisted(() => ({
  option: undefined as { tooltip: { formatter: (params: unknown) => string } } | undefined,
  actions: [] as string[],
}));
vi.mock('echarts/core', async (importOriginal) => ({
  ...(await importOriginal<typeof import('echarts/core')>()),
  init: () => ({
    getOption: () => engine.option,
    setOption: (option: typeof engine.option) => {
      engine.option = option;
    },
    convertToPixel: () => 0,
    dispatchAction: ({ type }: { type: string }) => engine.actions.push(type),
    resize() {},
    dispose() {},
  }),
}));

const LABEL = 'Latency "p95" <ms>';
const FROM = '2025-01-01T00:00:00.000Z';
const RANGE = { from: FROM, to: '2025-01-01T01:00:00.000Z' };
const PLOT: TimePlot = {
  ...RANGE,
  intervalMs: null,
  mark: 'line',
  series: [{ id: 'p95', label: 'p95', quantity: { kind: 'count' }, points: [{ at: FROM, value: 1 }] }],
};
const BAR: ChartDefinition = {
  query: { inline: {} } as ChartDefinition['query'],
  visualization: { type: 'bar', x: 'route', y: ['count'] },
};
const BAR_RESULT = { columns: [{ name: 'route' }, { name: 'count' }], rows: [['/home', 1]] };

let container: HTMLElement;
let root: Root;
const render = (node: ReactNode) => act(() => root.render(node));

/** Presses a key on the chart and returns whether it was consumed. */
function press(key: string): boolean {
  const event = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true });
  act(() => {
    document.querySelector('[role="group"]')?.dispatchEvent(event);
  });
  return event.defaultPrevented;
}

beforeEach(() => {
  engine.option = undefined;
  engine.actions = [];
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({} as never);
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
    },
  );
  container = document.body.appendChild(document.createElement('div'));
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const timeSample = [{ value: [Date.parse(FROM), 1] }];
test.each([
  ['time plot', <MultiSeriesChart plot={PLOT} ariaLabel={LABEL} timeZone="utc" />, timeSample],
  ['sparkline', <Sparkline plot={PLOT} ariaLabel={LABEL} />, timeSample],
  [
    'category bars',
    <OutcomeView title={LABEL} outcome={{ state: 'populated', result: BAR_RESULT }} chart={BAR} range={RANGE} timeZone="utc" />,
    { seriesIndex: 0, dataIndex: 0 },
  ],
])('the tooltip of a %s names its chart', (_, chart, params) => {
  render(chart);
  const tip = document.createElement('div');
  tip.innerHTML = engine.option?.tooltip.formatter(params) ?? '';
  expect(tip.querySelector('[data-plot-readout]')?.getAttribute('data-plot-label')).toBe(LABEL);
});

test('a chart consumes Escape only while it has an inspection to clear', () => {
  render(<MultiSeriesChart plot={PLOT} ariaLabel={LABEL} timeZone="utc" />);
  expect(press('Escape')).toBe(false);
  press('ArrowRight');
  expect(press('Escape')).toBe(true);
  expect(press('Escape')).toBe(false);
});

test('Escape clears an inspected chart before it closes the modal around it', () => {
  const onOpenChange = vi.fn();
  render(
    <Modal open onOpenChange={onOpenChange} title="Panel">
      <TimelineChart plot={PLOT} ariaLabel={LABEL} timeZone="utc" />
    </Modal>,
  );
  const chart = document.querySelector<HTMLElement>('[role="group"]');
  act(() => chart?.focus());
  expect(document.activeElement).toBe(chart);
  press('ArrowRight');
  expect(engine.actions.at(-1)).toBe('updateAxisPointer');

  press('Escape');
  expect(engine.actions.at(-1)).toBe('hideTip');
  expect(onOpenChange).not.toHaveBeenCalled();

  press('Escape');
  expect(onOpenChange).toHaveBeenCalledExactlyOnceWith(false);
});
