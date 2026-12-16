// @vitest-environment jsdom
/**
 * The Metrics explorer's own reads: every one ends when the explorer
 * unmounts, a calculation change keeps the same workspace's names, and the
 * chart opens its executed plan in Query.
 */
import { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import type { MetricProps } from 'wyrd-ai-ui/loaders';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import { readState, writeState, type ObserveState } from '$lib/observe-host';
import { MetricsExplorer } from './MetricsExplorer';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let reads: { url: URL; signal?: AbortSignal; reply: (body: unknown) => void }[] = [];
beforeEach(() => {
  reads = [];
  vi.stubGlobal('fetch', (url: string, init: { signal?: AbortSignal } = {}) => {
    return new Promise<Response>((resolve, reject) => {
      init.signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      reads.push({ url: new URL(url, 'http://ui'), signal: init.signal, reply: (body) => resolve(Response.json(body)) });
    });
  });
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

const RANGE = { from: '2026-12-16T08:00:00.000Z', to: '2026-12-16T09:01:00.000Z' };
const SELECTED: ObserveState = {
  ...readState(new URLSearchParams('signal=metrics')),
  where: [
    { column: 'metric_name', value: 'alpha.audit' },
    { column: 'metric_type', value: 'gauge' },
    { column: 'unit', value: '1' },
  ],
};
const SERIES = {
  input: { metric: 'alpha.audit', type: 'gauge', unit: '1', where: SELECTED.where },
  chart: {
    input: { type: 'timeseries', x: 'at', y: ['value'], title: 'alpha.audit · avg' },
    executed: { sql: 'SELECT avg(double_value) FROM bifrost.metrics.points WHERE time_unix_nano >= $1', params: [RANGE.from, RANGE.to] },
    result: { state: 'empty', data: { columns: [], rows: [] }, reason: 'none in range' },
  },
  identity: [],
} as unknown as MetricProps;

let setState: (state: ObserveState) => void = () => undefined;
async function render(initial: ObserveState, queryHref?: (sql: string, params: readonly unknown[]) => string) {
  function Host() {
    const [state, set] = useState(initial);
    setState = set;
    return <MetricsExplorer base="/t/a" state={state} range={RANGE} series={SERIES} href={(next) => `/t/a/observe?${writeState(next)}`} go={set} queryHref={queryHref} />;
  }
  const router = createMemoryRouter([{ path: '*', Component: Host }], { initialEntries: ['/t/a/observe?signal=metrics'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
  return { container, root };
}

const namesReads = () => reads.filter((read) => !['facet', 'keys', 'cadence', 'chart'].some((mode) => read.url.searchParams.has(mode)));

test('unmounting ends the pending names, choice and group-key reads', async () => {
  const { container, root } = await render(SELECTED);
  await act(async () => container.querySelector<HTMLSelectElement>('select')!.focus());
  await act(async () => container.querySelector<HTMLInputElement>('input[aria-label="Add a group key"]')!.focus());
  const pending = ['names', 'facet', 'keys'].map((mode) => (mode === 'names' ? namesReads()[0] : reads.find((read) => read.url.searchParams.has(mode))));
  expect(pending.map((read) => read?.url.pathname)).toEqual(['/t/a/observe/metrics', '/t/a/observe/metrics', '/t/a/observe/metrics']);
  act(() => root.unmount());
  mounted.splice(mounted.indexOf(root), 1);
  expect(pending.map((read) => read?.signal?.aborted)).toEqual([true, true, true]);
});

test('a calculation change keeps the names list without reading it again', async () => {
  const { container } = await render(SELECTED);
  await act(async () => namesReads()[0].reply({ state: 'populated', data: { columns: [], rows: [['alpha.audit', 'gauge', '1', null, null]] } }));
  expect(container.querySelector('ul[aria-label="Metric names"]')?.textContent).toContain('alpha.audit');
  await act(async () => setState({ ...SELECTED, agg: 'max' }));
  await act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
  expect(namesReads()).toHaveLength(1);
  expect(container.querySelector('ul[aria-label="Metric names"]')?.textContent).toContain('alpha.audit');
});

test('the chart opens its executed plan in Query', async () => {
  const queryHref = vi.fn((sql: string, params: readonly unknown[]) => `/t/a/query?${new URLSearchParams({ sql, params: JSON.stringify(params), back: '/t/a/observe?signal=metrics' })}`);
  const { container } = await render(SELECTED, queryHref);
  const link = [...container.querySelectorAll('a')].find((a) => a.textContent?.startsWith('Open in Query'))!;
  const url = new URL(link.getAttribute('href')!, 'http://ui');
  expect(url.searchParams.get('sql')).toBe(SERIES.chart.executed!.sql);
  expect(JSON.parse(url.searchParams.get('params')!)).toEqual([RANGE.from, RANGE.to]);
  expect(url.searchParams.get('back')).toBe('/t/a/observe?signal=metrics');
});
