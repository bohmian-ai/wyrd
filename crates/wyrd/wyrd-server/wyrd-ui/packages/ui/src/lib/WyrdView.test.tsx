// @vitest-environment jsdom
/**
 * `WyrdView` lifecycle with held replies: only the current document's loads
 * may write, a layout-only change reads nothing, and a host action that
 * outlives its document never reaches the next one.
 */
import { act, type ReactElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import type { ActionState, Executor, QueryResult, WireRequest, WireResult } from './contract.js';
import type { PanelLoader } from './view.js';
import WyrdView from './WyrdView.js';

const RANGE = { from: '2026-10-20T00:00:00Z', to: '2026-10-20T12:00:00Z' };
const timeseries = { type: 'timeseries', title: 'Latency', sql: 'SELECT at, model, p95 FROM t WHERE at >= $1::timestamptz AND at < $2::timestamptz', unit: 'ms', x: 'at', y: ['p95'], series: 'model' };
const series: QueryResult = {
  columns: [
    { name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false },
    { name: 'model', data_type: 'Utf8', nullable: false },
    { name: 'p95', data_type: 'Float64', nullable: true }
  ],
  rows: [
    ['2026-10-20T10:00:00', 'a', 120],
    ['2026-10-20T10:00:00', 'b', 80],
    ['2026-10-20T11:00:00', 'a', 140]
  ],
  terminal: { outcome: 'success', query_class: 'interactive', row_count: 3, warnings: [], source_completion: [] }
} as unknown as QueryResult;
const denied = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // jsdom does no layout; the view measures its width and panel heights through observers.
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as never;
});

/** An executor recording each read and its signal, answering each with `answer`. */
function recording(answer: (request: WireRequest) => WireResult | Promise<WireResult>) {
  const calls: { request: WireRequest; signal?: AbortSignal }[] = [];
  function run(requests: readonly WireRequest[], signal?: AbortSignal): Promise<WireResult[]> {
    const replies = requests.map((request) => {
      calls.push({ request, signal });
      return answer(request);
    });
    return Promise.all(replies);
  }
  // Answers are positional with the requests, which is what `Executor`'s tuple type spells out.
  const executor = { run } as Executor;
  return { executor, calls };
}

/** An executor whose replies wait until the test releases them, in call order. */
function held() {
  const pending: ((result: WireResult) => void)[] = [];
  return { ...recording(() => new Promise<WireResult>((resolve) => pending.push(resolve))), pending };
}

const mounted: { root: Root; host: HTMLElement }[] = [];
afterEach(() => {
  for (const { root, host } of mounted.splice(0)) {
    act(() => root.unmount());
    host.remove();
  }
});

/** Render `element` into a fresh container; `rerender` replaces its props. */
function render(element: ReactElement) {
  const host = document.body.appendChild(document.createElement('div'));
  const root = createRoot(host);
  act(() => root.render(element));
  mounted.push({ root, host });
  return {
    host,
    rerender: (next: ReactElement) => act(() => root.render(next)),
    unmount: () => act(() => root.unmount()),
    panel: (id: string) => host.querySelector<HTMLElement>(`[data-panel="${id}"]`)
  };
}

/** Let settled promises reach React. */
const flush = () => act(async () => {});

const doc = (panels: object[], range: object = RANGE) => ({ version: 'wyrd.view/v1', catalogId: 'wyrd.ui/v1', range, panels });
const chart = (id: string, extra: object = {}) => ({ id, component: 'Chart', input: { ...timeseries, title: id }, ...extra });
const params = (call: { request: WireRequest }) => (call.request as Extract<WireRequest, { op: 'bifrost.query' }>).params;

test('a replaced document aborts its loads and a superseded reply never wins', async () => {
  const reads = held();
  // A relative range resolves once per load; every panel binds the same bounds.
  const view = render(<WyrdView doc={doc([chart('a'), chart('b')], { last: '6h' })} executor={reads.executor} />);
  expect(reads.calls).toHaveLength(2);
  const [first, second] = reads.calls.map(params) as string[][];
  expect(first).toEqual(second);
  expect(Date.parse(first[1]) - Date.parse(first[0])).toBe(6 * 3_600_000);

  view.rerender(<WyrdView doc={doc([chart('a', { input: { ...timeseries, title: 'Replaced' } })])} executor={reads.executor} />);
  expect(reads.calls).toHaveLength(3);
  expect(reads.calls[0].signal?.aborted).toBe(true);
  expect(reads.calls[1].signal?.aborted).toBe(true);
  expect(reads.calls[2].signal?.aborted).toBe(false);
  expect(params(reads.calls[2])).toEqual([RANGE.from, RANGE.to]);
  expect(view.panel('b')).toBeNull();

  // The old document's reply arrives first and is dropped.
  reads.pending[0]({ ok: true, value: series });
  reads.pending[1]({ ok: true, value: series });
  await flush();
  expect(view.panel('a')?.textContent).toContain('Running query');
  reads.pending[2]({ ok: true, value: { ...series, rows: [] } });
  await flush();
  expect(view.panel('a')?.textContent).not.toContain('Running query');
  expect(view.panel('a')?.textContent).toContain('No data');
  expect(view.panel('a')?.textContent).toContain('Replaced');
});

test('an unmounted view aborts its loads and a late reply writes nothing', async () => {
  const reads = held();
  const errors = vi.spyOn(console, 'error');
  const view = render(<WyrdView doc={doc([chart('a')])} executor={reads.executor} />);
  view.unmount();
  expect(reads.calls[0].signal?.aborted).toBe(true);
  reads.pending[0]({ ok: true, value: series });
  await flush();
  expect(errors).not.toHaveBeenCalled();
  errors.mockRestore();
});

test('a live refresh supersedes the load before it', async () => {
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
  try {
    const replies: ((state: object) => void)[] = [];
    const signals: AbortSignal[] = [];
    const load: PanelLoader = (_component, input, { signal }) => {
      signals.push(signal);
      return new Promise((resolve) => replies.push((result) => resolve({ input, result } as never)));
    };
    const view = render(<WyrdView doc={doc([{ id: 'rows', component: 'RecordTable', input: { sql: 'SELECT 1', live: true } }])} load={load} />);
    expect(signals).toHaveLength(1);
    act(() => vi.advanceTimersByTime(5_000));
    expect(signals).toHaveLength(2);
    expect(signals[0].aborted).toBe(true);
    // The initial load's late reply is dropped; the refresh's is shown.
    replies[0]({ state: 'empty', reason: 'Initial rows', data: { rows: { columns: [], rows: [] } } });
    await flush();
    expect(view.panel('rows')?.textContent).not.toContain('Initial rows');
    replies[1]({ state: 'empty', reason: 'Refreshed rows', data: { rows: { columns: [], rows: [] } } });
    await flush();
    expect(view.panel('rows')?.textContent).toContain('Refreshed rows');
  } finally {
    vi.useRealTimers();
  }
});

test('a layout-only change reads nothing', async () => {
  const reads = recording(() => ({ ok: true, value: series }));
  const onlayout = vi.fn();
  const authored = doc([chart('a', { layout: { x: 0, y: 0, w: 8, h: 6 } }), chart('b', { layout: { x: 8, y: 0, w: 4, h: 6 } })]);
  const view = render(<WyrdView doc={authored} executor={reads.executor} onlayout={onlayout} />);
  await flush();
  expect(reads.calls).toHaveLength(2);

  // A keyboard move and resize completes one edit and loads nothing.
  const handle = view.host.querySelector<HTMLButtonElement>('[aria-label="Move or resize a"]')!;
  act(() => handle.focus());
  act(() => {
    handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
  });
  act(() => {
    handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', shiftKey: true, bubbles: true }));
  });
  act(() => {
    handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  });
  expect(onlayout).toHaveBeenCalledOnce();
  const edited = onlayout.mock.calls[0][0];
  expect(edited.panels.map((each: { layout: object }) => each.layout)).toEqual([
    { x: 1, y: 0, w: 8, h: 7 },
    { x: 8, y: 0, w: 4, h: 6 }
  ]);
  await flush();
  expect(reads.calls).toHaveLength(2);

  // The host passing the moved document back, or an equal copy, reads nothing either.
  view.rerender(<WyrdView doc={edited} executor={reads.executor} onlayout={onlayout} />);
  view.rerender(<WyrdView doc={structuredClone(edited)} executor={reads.executor} onlayout={onlayout} />);
  await flush();
  expect(reads.calls).toHaveLength(2);
  expect(view.panel('a')?.textContent).not.toContain('Running query');

  // Changed content does read again.
  view.rerender(<WyrdView doc={{ ...edited, range: { from: RANGE.from, to: '2026-10-20T06:00:00Z' } }} executor={reads.executor} onlayout={onlayout} />);
  await flush();
  expect(reads.calls).toHaveLength(4);
  expect(params(reads.calls[3])).toEqual([RANGE.from, '2026-10-20T06:00:00Z']);
});

test('a host action completing after its document is replaced reaches only the old document', async () => {
  const reads = recording(() => ({ ok: true, value: series }));
  let answer: (state: ActionState) => void = () => {};
  const onaction = vi.fn(() => new Promise<ActionState>((resolve) => (answer = resolve)));
  const view = render(<WyrdView doc={doc([chart('a')])} executor={reads.executor} onaction={onaction} />);
  await flush();
  const open = () => [...view.host.querySelectorAll('button')].find((button) => button.textContent?.startsWith('Open in Query'))!;

  // Pending blocks a duplicate, and the current document shows the refusal.
  act(() => open().click());
  act(() => open().click());
  expect(onaction).toHaveBeenCalledOnce();
  expect(onaction).toHaveBeenCalledWith({ name: 'chart.open_in_query', input: { sql: timeseries.sql, params: [RANGE.from, RANGE.to] } }, 'a');
  expect(open().disabled).toBe(true);
  answer({ state: 'denied', problem: denied });
  await flush();
  expect(view.host.querySelector('[role="alert"]')?.textContent).toBe('Forbidden (WYRD_AUTH_403_FORBIDDEN)');

  // A second intent outlives its document: the replacement, with the same panel id, never shows it.
  act(() => open().click());
  expect(onaction).toHaveBeenCalledTimes(2);
  expect(open().textContent).toContain('Open in Query…');
  view.rerender(<WyrdView doc={doc([chart('a', { input: { ...timeseries, title: 'Next' } })])} executor={reads.executor} onaction={onaction} />);
  await flush();
  expect(view.panel('a')?.textContent).toContain('Next');
  answer({ state: 'denied', problem: denied });
  await flush();
  expect(view.host.querySelector('[role="alert"]')).toBeNull();
  expect(open().disabled).toBe(false);
  expect(open().textContent).not.toContain('…');
});
