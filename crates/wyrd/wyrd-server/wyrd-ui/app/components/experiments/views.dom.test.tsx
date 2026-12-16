// @vitest-environment jsdom
/**
 * The Hardware and Metrics views alone against a fake executor: a many-core
 * host's per-core series stay behind a disclosure until the reader asks, and
 * long metric values read at display precision with the recorded value kept.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeAll, expect, test } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { readExperimentState, type ExperimentReadResult } from '~/lib/experiment-host';
import { HardwareView } from './HardwareView';
import { MetricCache } from './metrics';
import { MetricsView } from './MetricsView';
import type { ExperimentCard } from './types';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
});

const EXP: ExperimentCard = { kind: 'Experiment', name: 'churn', version: '1.0.0', uid: 'exp1' };
const T0 = '2026-12-01T10:00:00Z';
const at = (minutes: number) => new Date(Date.parse(T0) + minutes * 60_000).toISOString();
const point = (step: number, value: number): CardTypes.MetricPoint => ({ name: 'loss', step, value, timestamp: at(step), recorded_at: at(step) });

const RUN: CardTypes.RunRecord = {
  run_id: 'r1',
  run_name: 'trial-r1',
  experiment_ref: EXP,
  status: 'finished',
  started_at: T0,
  ended_at: at(10),
  labels: {},
  parameters: {},
  metrics: [point(3, 0.123456789)],
  source: { commit: 'c1', dirty: false },
  cards: [],
  hardware: { enabled: true },
};

/** 32 cores at two samples each, plus the host aggregate. */
const CORES = Array.from({ length: 32 }, (_, core) => core);
const HARDWARE = [
  ['cpu.cpu_percent_utilization', 40, at(0)],
  ['cpu.cpu_percent_utilization', 55, at(1)],
  ...CORES.flatMap((core) => [
    [`cpu.cpu_percent_per_core.cpu${core}`, core, at(0)],
    [`cpu.cpu_percent_per_core.cpu${core}`, core === 7 ? 98 : core + 1, at(1)],
  ]),
];

function answer(read: ExperimentRead): ExperimentReadResult {
  if (read.read === 'hardware') return { ok: true, data: { columns: ['name', 'value', 'observed_at'].map((name) => ({ name, data_type: 'Utf8', nullable: true })), rows: HARDWARE, terminal: { outcome: 'complete' } } };
  if (read.read === 'metric') return { ok: true, data: { items: [point(1, 1.3), point(2, 2.718281828459), point(3, 0.123456789)] } };
  throw new Error(`unexpected read ${read.read}`);
}
const executor = async (reads: readonly ExperimentRead[]) => reads.map(answer);
const nav = (initial: string) => ({ experiment: EXP, state: readExperimentState(new URLSearchParams(initial)), executor, refresh: 0, href: () => '?', go: () => {} });

async function mount(element: React.ReactNode) {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(element));
  await act(async () => {
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
  });
  return container;
}

const q = <T extends Element = HTMLElement>(root: ParentNode, selector: string) => {
  const found = root.querySelector<T>(selector);
  if (!found) throw new Error(`missing ${selector}`);
  return found;
};
const click = (element: HTMLElement) => act(async () => element.click());

test('a 32-core host keeps per-core series behind a labeled disclosure and charts only the cores the reader picks', async () => {
  const view = await mount(<HardwareView {...nav('tab=hardware')} context={{ run: RUN, set: [RUN] }} />);
  const charts = q(view, '[data-testid="hw-charts"]');
  expect(charts.querySelector('[data-line="cpu.cpu_percent_utilization"]')).not.toBeNull();
  expect(charts.querySelector('[data-line^="cpu.cpu_percent_per_core"]')).toBeNull();

  const toggle = q<HTMLButtonElement>(view, '[data-testid="hw-cores-toggle"]');
  expect(toggle.textContent).toContain('Per-core CPU utilization');
  expect(toggle.textContent).toContain('32 cores');
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(q(view, '[data-testid="hw-cores"]').textContent).toContain('Busiest at latest sample cpu7 98.00%');
  expect(view.querySelector('[role="group"][aria-label="CPU cores"]')).toBeNull();

  await click(toggle);
  expect(toggle.getAttribute('aria-expanded')).toBe('true');
  const tiles = [...q(view, '[role="group"][aria-label="CPU cores"]').querySelectorAll('button')];
  expect(tiles.map((tile) => tile.title)).toEqual(CORES.map((core) => `cpu.cpu_percent_per_core.cpu${core}`));
  expect(tiles[2].textContent).toBe('cpu23.00%');

  await click(tiles[10]);
  expect(tiles[10].getAttribute('aria-pressed')).toBe('true');
  const cores = q(view, '[data-testid="hw-cores"]');
  expect(cores.querySelectorAll('[data-line]')).toHaveLength(1);
  expect(cores.querySelector('[data-line="cpu.cpu_percent_per_core.cpu10"]')).not.toBeNull();
});

test('metric values read at display precision while the recorded value stays available, inside bounded scroll regions', async () => {
  const view = await mount(<MetricsView {...nav('tab=metrics&mv=table')} context={{ run: RUN, set: [RUN] }} metrics={new MetricCache()} onRefresh={() => {}} />);
  const list = q(view, '[role="region"][aria-label="Latest metric values"] [data-testid="metric-list"]');
  const latest = q(list, '[title="0.123456789"]');
  expect(q(latest, '[aria-hidden="true"]').textContent).toBe('0.1235');
  expect(q(latest, '.sr-only').textContent).toBe('0.123456789');

  const table = q(view, '[role="region"] [data-testid="metric-table"]');
  expect(q(table, '[title="2.718281828459"] [aria-hidden="true"]').textContent).toBe('2.7183');
  // A value already short is shown exactly once, as recorded.
  expect(table.textContent).toContain('1.3');
  expect(table.querySelector('[title="1.3"]')).toBeNull();
});
