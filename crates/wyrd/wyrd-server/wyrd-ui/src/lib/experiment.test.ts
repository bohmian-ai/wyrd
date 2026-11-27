import { fireEvent, render, waitFor } from '@testing-library/svelte';
import { flushSync } from 'svelte';
import { expect, test, vi } from 'vitest';
import { FilePreview, LineChart } from 'wyrd-ai-ui';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import type { CardTypes } from 'wyrd-ai';
import { ExperimentData, MAX_COMPARED, metricRead, patchState, readState, writeState } from './experiment-host.svelte';
import Runs from './experiment/Runs.svelte';
import type { Workspace } from './experiment/workspace.svelte';

const experiment = { kind: 'Experiment', name: 'retention', version: '1.0.0', uid: 'exp-uid' } as const;
const runsQuery: ExperimentRead = { read: 'runs', query: { limit: 50 } };

/** A fetcher answering each read with `answer`, after `gate` releases when given. */
function host(answer: (read: ExperimentRead) => unknown, gate?: Promise<void>) {
  const bodies: ExperimentRead[][] = [];
  const fetcher = vi.fn(async (_: RequestInfo | URL, init?: RequestInit) => {
    const { reads } = JSON.parse(String(init?.body)) as { reads: ExperimentRead[] };
    bodies.push(reads);
    await gate;
    if (init?.signal?.aborted) throw new DOMException('aborted', 'AbortError');
    return Response.json({ results: reads.map((read) => ({ ok: true, value: answer(read) })) });
  });
  return { fetcher, bodies };
}

test('the URL state round-trips, omits defaults, keeps the Card fields and drops continuations a change invalidates', () => {
  const current = new URLSearchParams({ kind: 'Experiment', name: 'retention', version: '1.0.0', view: 'metrics', foreign: 'x' });
  const state = readState(new URLSearchParams('view=artifacts&run=r1&cmp=r2,r1,r3,r4&status=failed,bogus&dir=asc&path=a/b.png&p=3&pc=t:9&ha=%5B%22x%22%5D&live=1'));
  expect(state).toMatchObject({ view: 'artifacts', run: 'r1', cmp: ['r2', 'r3'], status: ['failed'], desc: false, path: 'a/b.png', p: 3, pc: 't:9', ha: undefined, live: true });
  const written = new URLSearchParams(writeState(current, state));
  expect(Object.fromEntries(written)).toEqual({
    kind: 'Experiment',
    name: 'retention',
    version: '1.0.0',
    view: 'artifacts',
    run: 'r1',
    cmp: 'r2,r3',
    status: 'failed',
    dir: 'asc',
    path: 'a/b.png',
    p: '3',
    pc: 't:9',
    live: '1'
  });
  expect(readState(written)).toEqual(state);
  expect(writeState(current, readState(new URLSearchParams()))).toBe('?kind=Experiment&name=retention&version=1.0.0');

  const paged = { ...state, rc: 'c1', mc: 'm1', fc: 'f1', plc: 'p1', ha: ['t', '1', '2'] as const, jc: ['t', 'e'] as const };
  expect(patchState(paged, { sort: 'ended_at' })).toMatchObject({ rc: undefined, mc: 'm1' });
  expect(patchState(paged, { run: 'r2' })).toMatchObject({ run: 'r2', cmp: ['r3'], mc: undefined, path: undefined, fc: undefined, p: 1, pc: undefined, plc: undefined, ha: undefined, jc: undefined });
  expect(patchState(paged, { path: 'c.txt' })).toMatchObject({ p: 1, pc: undefined, fc: 'f1' });
  expect(patchState(paged, { q: 'loss' })).toMatchObject({ fc: undefined });
  expect(patchState(paged, { view: 'plots' })).toEqual({ ...paged, view: 'plots' });
});

test('held reads are reused, a newer request always wins, and an aborted selection writes nothing', async () => {
  let release = () => {};
  const slow = new Promise<void>((resolve) => (release = resolve));
  const old = host((read) => ({ items: [{ read: 'old', of: read.read }] }), slow);
  const data = new ExperimentData('/t/acme/cards/experiment', old.fetcher);
  const first = new AbortController();
  const pending = data.load([runsQuery], first.signal);
  expect(data.get(runsQuery)).toEqual({ state: 'loading' });
  // The selection changes before the answer arrives: its work is cancelled and leaves nothing behind.
  first.abort();
  release();
  await pending;
  expect(data.get(runsQuery)).toEqual({ state: 'loading' });
  expect(data.value(runsQuery)).toBeUndefined();

  const fresh = host(() => ({ items: ['fresh'] }));
  const reused = new ExperimentData('/t/acme/cards/experiment', fresh.fetcher);
  const held = new AbortController();
  await reused.load([runsQuery, runsQuery], held.signal);
  expect(reused.value(runsQuery)).toEqual({ items: ['fresh'] });
  // Another page holding the same read sends nothing.
  await reused.load([runsQuery], new AbortController().signal);
  expect(fresh.fetcher).toHaveBeenCalledTimes(1);
  expect(fresh.bodies[0]).toEqual([runsQuery]);
  expect(reused.sent).toBe(1);
});

test('an older answer never replaces a newer one, and a refresh keeps the shown answer until its own arrives', async () => {
  const gates: (() => void)[] = [];
  let answer = 'first';
  const data = new ExperimentData('/t/acme/cards/experiment', async (_, init) => {
    const value = answer;
    await new Promise<void>((resolve) => gates.push(resolve));
    const { reads } = JSON.parse(String(init?.body)) as { reads: ExperimentRead[] };
    return Response.json({ results: reads.map(() => ({ ok: true, value })) });
  });
  const watching = new AbortController();
  const loaded = data.load([runsQuery], watching.signal);
  gates.shift()?.();
  await loaded;
  expect(data.value(runsQuery)).toBe('first');
  answer = 'older';
  const older = data.refresh(watching.signal);
  answer = 'newer';
  const newer = data.refresh(watching.signal);
  expect(data.value(runsQuery)).toBe('first');
  const [releaseOlder, releaseNewer] = gates.splice(0);
  releaseNewer();
  await newer;
  expect(data.value(runsQuery)).toBe('newer');
  releaseOlder();
  await older;
  expect(data.value(runsQuery)).toBe('newer');
});

test('a refresh rereads only watched reads that can change, in bounded batches, and stops when the page lets go', async () => {
  const preview: ExperimentRead = { read: 'preview', card_uid: 'card', relative_path: 'a.txt', selection: 'auto' };
  const metrics = Array.from({ length: 13 }, (_, index) => metricRead('r1', `m${index}`));
  const seen = host(() => ({ items: [] }));
  const data = new ExperimentData('/t/acme/cards/experiment', seen.fetcher);
  const page = new AbortController();
  await data.load([preview, ...metrics], page.signal);
  expect(seen.bodies.map((body) => body.length)).toEqual([12, 2]);
  seen.bodies.length = 0;
  await data.refresh(new AbortController().signal);
  expect(seen.bodies.flat()).toEqual(metrics);
  expect(seen.bodies.map((body) => body.length)).toEqual([12, 1]);
  seen.bodies.length = 0;
  page.abort();
  await data.refresh(new AbortController().signal);
  expect(seen.bodies).toEqual([]);
});

function summary(run_id: string, run_name: string, value: number): CardTypes.RunSummary {
  return {
    run_id,
    run_name,
    status: 'finished',
    recording: 'complete',
    started_at: '2026-11-01T10:00:00Z',
    ended_at: '2026-11-01T10:05:00Z',
    parameters: { lr: { type: 'float', value } },
    metrics: [{ name: 'loss', step: 3, value, timestamp: '2026-11-01T10:04:00Z', recorded_at: '2026-11-01T10:04:01Z' }],
    labels: {},
    experiment_ref: experiment
  } as unknown as CardTypes.RunSummary;
}

test('pointer anywhere on a Run row or Enter/Space selects it, while its comparison checkbox and link keep their own actions', async () => {
  const rows = [summary('r1', 'baseline', 0.1), summary('r2', 'wider', 0.2), summary('r3', 'deeper', 0.3)];
  const { fetcher } = host((read) => (read.read === 'run' ? { ...rows[0], cards: [], hardware: { enabled: false }, table_outputs: [] } : { items: [], recording: 'complete' }));
  const go = vi.fn(async () => {});
  const state = readState(new URLSearchParams('run=r1'));
  const ws: Workspace = {
    data: new ExperimentData('/t/acme/cards/experiment', fetcher),
    experiment,
    base: '/t/acme',
    state,
    listed: { state: 'populated', data: { items: rows, recording: 'complete' } },
    selected: rows[0],
    compared: [],
    href: (patch) => `?${new URLSearchParams(patch as Record<string, string>)}`,
    go
  };
  const view = render(Runs, { ws });
  const row = (id: string) => view.container.querySelector(`tr[data-run="${id}"]`) as HTMLElement;
  expect(row('r1').getAttribute('aria-selected')).toBe('true');
  expect(row('r2').textContent).toContain('0.2');

  await fireEvent.click(row('r2').querySelector('td:nth-child(4)') as HTMLElement);
  expect(go).toHaveBeenLastCalledWith({ run: 'r2' });
  await fireEvent.keyDown(row('r3'), { key: 'Enter' });
  expect(go).toHaveBeenLastCalledWith({ run: 'r3' });
  await fireEvent.keyDown(row('r2'), { key: ' ' });
  expect(go).toHaveBeenLastCalledWith({ run: 'r2' });
  await fireEvent.keyDown(row('r2'), { key: 'a' });
  expect(go).toHaveBeenCalledTimes(3);

  const checkbox = row('r3').querySelector('input[type=checkbox]') as HTMLInputElement;
  await fireEvent.click(checkbox);
  expect(go).toHaveBeenLastCalledWith({ cmp: ['r3'] });
  await fireEvent.click(row('r2').querySelector('a') as HTMLElement);
  expect(go).toHaveBeenCalledTimes(4);
  expect(MAX_COMPARED).toBe(2);
});

test('a recorded series shows the nearest recorded point by keyboard and keeps a missing value as an unbridged gap', async () => {
  const view = render(LineChart, {
    series: [
      { label: 'loss', points: [[1, 0.5], [2, 0.4], [3, null], [4, 0.3], [5, 0.25]] },
      { label: 'compared', points: [[5, 0.2]] }
    ],
    xLabel: 'Step',
    yLabel: 'loss',
    label: 'loss by step',
    xText: (x: number) => `Step ${x}`
  });
  const plot = view.getByTestId('chart-plot');
  const tip = () => view.getByTestId('chart-tooltip');
  await fireEvent.focus(plot);
  expect(tip().dataset.x).toBe('5');
  expect(tip().querySelector('[data-series="loss"]')?.getAttribute('data-value')).toBe('0.25');
  expect(tip().querySelector('[data-series="compared"]')?.getAttribute('data-value')).toBe('0.2');
  await fireEvent.keyDown(plot, { key: 'ArrowLeft' });
  expect(tip().dataset.x).toBe('4');
  // Step 3 recorded no value, so the cursor moves from step 4 to step 2, the previous recorded sample.
  await fireEvent.keyDown(plot, { key: 'ArrowLeft' });
  expect(tip().dataset.x).toBe('2');
  expect(tip().textContent).toContain('Step 2');
  expect(tip().querySelector('[data-series="compared"]')?.textContent).toContain('—');
  // Each unbroken run of recorded points is its own line; the gap is never bridged.
  expect([...view.container.querySelectorAll('polyline')].map((line) => line.getAttribute('points')?.split(' ').length)).toEqual([2, 2]);
});

test('an HTML file renders in an inert sandboxed frame with a Source view, never in the host page', async () => {
  const html = '<p>report</p><script>parent.document.title = "escaped"</script><img src="https://example.invalid/x.png">';
  const view = render(FilePreview, {
    file: { path: 'reports/report.html', size_bytes: html.length, content_type: 'text/html', sha256: 'a'.repeat(64), recorded_at: '2026-11-01T10:00:00Z', artifact: { kind: 'Artifact', name: 'reports', version: '1' } },
    preview: {
      state: 'populated',
      data: {
        content: { text: { units: [{ locator: { line: 1 }, text: html }] } },
        format: 'html',
        limitations: [],
        sha256: 'a'.repeat(64),
        size_bytes: html.length
      }
    } as never
  });
  const frame = view.getByTestId('html-frame') as HTMLIFrameElement;
  expect(frame.getAttribute('sandbox')).toBe('');
  expect(frame.getAttribute('srcdoc')).toMatch(/^<!doctype html><base target="_blank"><meta http-equiv="Content-Security-Policy" content="default-src 'none';/);
  expect(view.container.querySelector('script')).toBeNull();
  expect(document.title).not.toBe('escaped');
  await fireEvent.click(view.getByTestId('html-source'));
  flushSync();
  await waitFor(() => expect(view.getByTestId('text').textContent).toContain('<script>'));
  expect(view.queryByTestId('html-frame')).toBeNull();
});
