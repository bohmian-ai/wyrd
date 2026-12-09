// @vitest-environment jsdom
/**
 * The Experiment workspace against a recording executor: Run selection and
 * comparison controls, the recorded-point chart, artifact isolation and
 * native table output, lazy tabs with Run reuse, stale-response protection,
 * hardware absence and Model-version-scoped judgments.
 */
import { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeAll, expect, test } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { nextExperimentState, readExperimentState, writeExperimentState, type ExperimentReadResult, type ExperimentUrlState } from '~/lib/experiment-host';
import { ExperimentWorkspace } from './ExperimentWorkspace';
import { LineChart, type ChartSeries } from './LineChart';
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
const model = (version: string, uid: string): CardTypes.CardRef => ({ kind: 'Model', name: 'churn-model', version, uid });

function point(name: string, step: number, value: number): CardTypes.MetricPoint {
  return { name, step, value, timestamp: at(step), recorded_at: at(step) };
}

function record(id: string, over: Partial<CardTypes.RunRecord>): CardTypes.RunRecord {
  return {
    run_id: id,
    run_name: `trial-${id}`,
    experiment_ref: EXP,
    status: 'finished',
    started_at: T0,
    ended_at: at(10),
    labels: {},
    parameters: { learning_rate: { type: 'float', value: 0.1 }, depth: { type: 'int', value: 3 } },
    metrics: [point('loss', 3, 0.2)],
    source: { commit: `commit-${id}-0123456789`, dirty: false },
    cards: [],
    hardware: { enabled: false },
    ...over,
  };
}

const RUNS: Record<string, CardTypes.RunRecord> = {
  r1: record('r1', {
    cards: [{ card: model('1', 'm1') }, { card: { kind: 'Data', name: 'churn-train', version: '3', uid: 'd3' } }],
    hardware: { enabled: true, limitations: [{ measurement: 'cpu.cpu_percent_utilization', reason: 'no baseline for the first interval', observed_at: at(1) }] },
  }),
  r2: record('r2', { parameters: { learning_rate: { type: 'float', value: 0.2 }, depth: { type: 'int', value: 3 } }, cards: [{ card: model('2', 'm2') }] }),
  r3: record('r3', { status: 'running', ended_at: undefined }),
};
/** A listing summary carries no registered Cards or hardware state. */
const summary = ({ cards: _cards, hardware: _hardware, ...rest }: CardTypes.RunRecord): CardTypes.RunSummary => rest;

const FILES: CardTypes.RunFile[] = [
  ['reports/report.html', 'text/html'],
  ['model/weights.bin', 'application/octet-stream'],
  ['plots/roc.png', 'image/png'],
].map(([path, content_type]) => ({ path, content_type, output_path: path.split('/')[0], artifact: { kind: 'Artifact', name: 'outputs', version: '1', uid: 'a1' }, relative_path: path, size_bytes: 1200, sha256: 'f'.repeat(64), recorded_at: at(5) }));

const columns = (...names: string[]) => names.map((name) => ({ name, data_type: 'Utf8', nullable: true }));
const result = (names: string[], rows: unknown[][]) => ({ columns: columns(...names), rows, terminal: { outcome: 'complete' } });

/** The answer the fake server gives one read. */
function answer(read: ExperimentRead): ExperimentReadResult {
  const ok = (data: unknown): ExperimentReadResult => ({ ok: true, data });
  switch (read.read) {
    case 'runs':
      return ok({ items: Object.values(RUNS).map(summary) });
    case 'run':
      return ok(RUNS[read.run_id]);
    case 'metric':
      return ok({ items: [1, 2, 3].map((step) => point(read.name, step, Number(`${read.run_id === 'r1' ? 1 : 2}.${step}`))) });
    case 'files':
      return ok({ items: read.query.prefix === undefined ? FILES : FILES.filter((file) => file.path.startsWith(String(read.query.prefix))).slice(0, 1) });
    case 'tables': {
      // The first page lists two tables; `tables/later` is recorded on a later page and is found only by its path.
      const listed = [['tables/predictions', 't1', 'bifrost.outputs.predictions', at(6)], ['tables/empty', 't2', 'bifrost.outputs.empty', at(6)]];
      const rows = read.path === undefined ? listed : [...listed, ['tables/later', 't3', 'bifrost.outputs.later', at(7)]].filter(([path]) => path === read.path);
      return ok(result(['path', 'table_uid', 'table_name', 'recorded_at'], rows));
    }
    case 'preview':
      if (read.relative_path.endsWith('.html'))
        return ok({ format: 'html', limitations: [], content: { text: { units: [{ locator: { lines: { start: 1 } }, text: '<p>report</p><script>parent.stolen = 1</script>' }] } } });
      return ok({ format: null, content: null, limitations: ['This format has no inline preview; download the original.'] });
    case 'output':
      return ok(read.table_name.endsWith('empty') ? result(['run_id', 'label'], []) : result(['run_id', 'label'], [[read.run_id, 'churned'], [read.run_id, 'stayed']]));
    case 'hardware':
      return ok(result(['name', 'value', 'observed_at', 'run_sequence', 'record_ordinal'], [['cpu.cpu_percent_utilization', 40, at(0), 1, 1], ['cpu.cpu_percent_utilization', 55, at(2), 1, 2]]));
    case 'judgments':
      return ok(
        result(
          ['subject_name', 'subject_version', 'subject_card_uid', 'execution_id', 'recorded_at', 'verifier_card_uid', 'verdict', 'status', 'ended_at'],
          // The server answers only the requested versions; an extra row for another version must still never show.
          [['churn-model', '1', 'm1', 'e1', at(20), 'v1', 'passed', 'completed', at(20)]],
        ),
      );
  }
}

interface Call {
  readonly reads: readonly ExperimentRead[];
  readonly signal?: AbortSignal;
  resolve: (results: ExperimentReadResult[]) => void;
}

/** A recording executor: answers at once unless `hold` claims a batch, which then waits for the test. */
function recorder(hold: (reads: readonly ExperimentRead[]) => boolean = () => false) {
  const calls: Call[] = [];
  const executor = (reads: readonly ExperimentRead[], signal?: AbortSignal) =>
    new Promise<ExperimentReadResult[]>((resolve) => {
      const call: Call = { reads, signal, resolve };
      calls.push(call);
      if (!hold(reads)) resolve(reads.map(answer));
    });
  const sent = (kind: ExperimentRead['read']) => calls.flatMap((call) => call.reads.filter((read) => read.read === kind));
  return { calls, executor, sent };
}

function Harness({ initial, executor }: { initial: string; executor: ReturnType<typeof recorder>['executor'] }) {
  const [state, setState] = useState<ExperimentUrlState>(readExperimentState(new URLSearchParams(initial)));
  return (
    <ExperimentWorkspace
      experiment={EXP}
      state={state}
      executor={executor}
      href={(patch) => writeExperimentState(nextExperimentState(state, patch)) || '?'}
      go={(patch) => setState((current) => nextExperimentState(current, patch))}
      artifactHref={(uid, path, inline) => `/artifact?uid=${uid}&path=${encodeURIComponent(path)}${inline ? '&inline=1' : ''}`}
    />
  );
}

/** Let every resolved read and the renders it causes settle. */
const settle = () => act(async () => {
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
});

async function mount(element: React.ReactNode) {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(element));
  await settle();
  return container;
}

const q = <E extends Element = HTMLElement>(container: ParentNode, selector: string) => {
  const found = container.querySelector<E>(selector);
  if (!found) throw new Error(`missing ${selector}`);
  return found;
};
const click = (element: Element) => act(async () => element.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 })));
const key = (element: Element, name: string) => act(async () => element.dispatchEvent(new KeyboardEvent('keydown', { key: name, bubbles: true, cancelable: true })));
const selectedRow = (container: ParentNode) => q(container, 'tr[aria-selected="true"]').dataset.run;
const tab = (container: ParentNode) => q(container, '.tab[aria-current="page"]').dataset.tab;

test('a run row selects by pointer, Enter and Space; comparison and links keep their own actions; no Run is read per row', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="" executor={server.executor} />);
  expect(selectedRow(view)).toBe('r1');
  expect(server.sent('runs')).toHaveLength(1);
  expect(server.sent('run').map((read) => read.read === 'run' && read.run_id)).toEqual(['r1']);

  // A click anywhere on the row outside its controls selects it.
  await click(q(view, 'tr[data-run="r3"] .st'));
  await settle();
  expect(selectedRow(view)).toBe('r3');

  const row2 = q(view, 'tr[data-run="r2"]');
  row2.focus();
  await key(row2, 'Enter');
  await settle();
  expect(selectedRow(view)).toBe('r2');
  const row1 = q(view, 'tr[data-run="r1"]');
  await key(row1, ' ');
  await settle();
  expect(selectedRow(view)).toBe('r1');

  // The comparison checkbox compares without changing the selection.
  await click(q(view, 'tr[data-run="r2"] input[type="checkbox"]'));
  await settle();
  expect(selectedRow(view)).toBe('r1');
  expect(q(view, '[data-testid="comparison"]').textContent).toContain('trial-r2');
  expect(q(view, '[data-cmp="r2"]').textContent).toContain('trial-r2');
  expect(q(view, '[data-testid="cmp-params"]').textContent).toContain('learning_rate');
  // Runs are read only as they are selected or compared; listing rows never cause a `run` read.
  expect(server.sent('run').map((read) => read.read === 'run' && read.run_id)).toEqual(['r1', 'r3', 'r2']);
  expect(server.sent('runs')).toHaveLength(1);

  // The chip removes the comparison.
  await click(q(view, '[data-cmp="r2"] a'));
  await settle();
  expect(view.querySelector('[data-testid="comparison"]')).toBeNull();

  // The source link keeps its action: it opens Lineage for that run.
  await click(q(view, 'tr[data-run="r2"] td:last-child a'));
  await settle();
  expect(tab(view)).toBe('lineage');
  expect(q<HTMLSelectElement>(view, '[data-testid="run-pick"]').value).toBe('r2');
});

const SERIES: ChartSeries[] = [
  { label: 'a', points: [[1, 1], [2, 2], [3, null], [4, 4], [5, 5]] },
  { label: 'b', points: [[1, 10], [3, 30], [5, 50]] },
];

test('the chart draws straight segments between recorded points, leaves gaps, and walks samples by pointer and keyboard', async () => {
  const view = await mount(
    <div className="wx">
      <LineChart series={SERIES} xLabel="Step" yLabel="loss" label="loss by step" />
    </div>,
  );
  const lineA = view.querySelectorAll('[data-line="a"] polyline');
  // The null at x=3 splits a into two straight two-point segments; nothing is interpolated across it.
  expect([...lineA].map((line) => line.getAttribute('points')!.split(' ').length)).toEqual([2, 2]);
  expect(view.querySelectorAll('[data-line="b"] polyline')[0].getAttribute('points')!.split(' ')).toHaveLength(3);
  expect(view.querySelectorAll('[data-line="a"] .marker')).toHaveLength(4);

  const plot = q(view, '[data-testid="chart-plot"]');
  await act(async () => plot.dispatchEvent(new FocusEvent('focusin', { bubbles: true })));
  const tip = () => q(view, '[data-testid="chart-tooltip"]');
  const value = (series: string) => q(tip(), `[data-series="${series}"]`);
  expect(plot.dataset.hoverX).toBe('5');
  await key(plot, 'ArrowLeft');
  expect(tip().dataset.x).toBe('4');
  expect(value('b').textContent).toBe('b: —');
  expect(value('b').dataset.value).toBeUndefined();
  await key(plot, 'ArrowLeft');
  expect(value('a').textContent).toBe('a: —');
  expect(value('b').dataset.value).toBe('30');
  await key(plot, 'Home');
  expect(tip().dataset.x).toBe('1');
  await key(plot, 'End');
  expect(tip().dataset.x).toBe('5');

  await act(async () => plot.dispatchEvent(new MouseEvent('pointerleave', { bubbles: false })));
  await act(async () => plot.dispatchEvent(new FocusEvent('focusout', { bubbles: true })));
  expect(view.querySelector('[data-testid="chart-tooltip"]')).toBeNull();
  // The pointer selects the nearest recorded x (a zero-size box reads as its left edge).
  await act(async () => plot.dispatchEvent(new MouseEvent('pointermove', { bubbles: true, clientX: 0 })));
  expect(plot.dataset.hoverX).toBe('1');
});

test('artifacts read nothing until selected; HTML renders isolated with a source toggle; unsupported files and native tables show their own states', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="tab=artifacts&run=r1" executor={server.executor} />);
  expect(server.sent('files')).toHaveLength(1);
  expect(server.sent('tables')).toHaveLength(1);
  expect(server.sent('preview')).toHaveLength(0);
  expect(server.sent('output')).toHaveLength(0);
  expect(q(view, '[data-state="none-selected"]')).toBeTruthy();

  await act(async () => {
    const details = q<HTMLDetailsElement>(view, 'details[data-dir="reports"]');
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
  });
  await click(q(view, 'a[data-path="reports/report.html"]'));
  await settle();
  expect(server.sent('preview')).toEqual([{ read: 'preview', card_uid: 'a1', relative_path: 'reports/report.html', selection: 'auto' }]);
  const frame = q<HTMLIFrameElement>(view, '[data-testid="html-frame"]');
  expect(frame.getAttribute('sandbox')).toBe('');
  expect(frame.getAttribute('srcdoc')).toMatch(/^<!doctype html><base target="_blank"><meta http-equiv="Content-Security-Policy" content="default-src 'none';/);
  expect(view.querySelector('script')).toBeNull();
  expect(q<HTMLButtonElement>(view, '[data-testid="open"]').disabled).toBe(true);
  expect(q<HTMLAnchorElement>(view, '[data-testid="download"]').getAttribute('href')).toBe('/artifact?uid=a1&path=reports%2Freport.html');
  await click(q(view, 'button[data-view="source"]'));
  expect(view.querySelector('[data-testid="html-frame"]')).toBeNull();
  expect(q(view, '.fp-body').textContent).toContain('<script>parent.stolen = 1</script>');

  await act(async () => {
    const details = q<HTMLDetailsElement>(view, 'details[data-dir="model"]');
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
  });
  await click(q(view, 'a[data-path="model/weights.bin"]'));
  await settle();
  expect(q(view, '[data-testid="limitation"]').textContent).toContain('no inline preview');
  expect(q(view, '[data-state="unsupported"]')).toBeTruthy();
  expect(q<HTMLAnchorElement>(view, '[data-testid="open"]').tagName).toBe('A');

  await click(q(view, 'a[data-path="tables/predictions"]'));
  await settle();
  expect(server.sent('output')).toEqual([{ read: 'output', table_name: 'bifrost.outputs.predictions', run_id: 'r1' }]);
  expect([...view.querySelectorAll('[data-testid="output-rows"] tbody tr')].map((row) => row.textContent)).toEqual(['r1churned', 'r1stayed']);
  expect(view.querySelector('[data-testid="download"]')).toBeNull();
  await click(q(view, 'a[data-path="tables/empty"]'));
  await settle();
  expect(q(view, '[data-testid="output-empty"]').textContent).toContain('no rows');
  expect(server.sent('preview')).toHaveLength(2);
});

test('a direct link to a native table beyond the first table page resolves by its path and shows its rows', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="tab=artifacts&run=r1&path=tables%2Flater" executor={server.executor} />);
  // One fallback batch reads the path as a file and as a native table.
  const lookup = server.calls.find((call) => call.reads.some((read) => read.read === 'tables' && read.path !== undefined));
  expect(lookup?.reads).toEqual([
    { read: 'files', run_id: 'r1', query: { prefix: 'tables/later', limit: 1 } },
    { read: 'tables', experiment_uid: 'exp1', run_id: 'r1', path: 'tables/later' },
  ]);
  expect(view.querySelector('[data-state="not-found"]')).toBeNull();
  expect(q(view, '[data-testid="table-name"]').textContent).toBe('bifrost.outputs.later');
  expect(server.sent('output')).toEqual([{ read: 'output', table_name: 'bifrost.outputs.later', run_id: 'r1' }]);
  expect([...view.querySelectorAll('[data-testid="output-rows"] tbody tr')].map((row) => row.textContent)).toEqual(['r1churned', 'r1stayed']);
});

test('hidden tabs read nothing, loaded Runs and metric samples are reused across tabs, and a late answer for an earlier Run never replaces the current one', async () => {
  let holding = false;
  const server = recorder((reads) => holding && reads.some((read) => read.read === 'metric' && read.run_id === 'r2'));
  const view = await mount(<Harness initial="" executor={server.executor} />);
  const before = server.calls.length;
  for (const kind of ['files', 'tables', 'hardware', 'judgments', 'preview', 'output'] as const) expect(server.sent(kind)).toHaveLength(0);
  const metricRuns = () => server.sent('metric').map((read) => read.read === 'metric' && read.run_id);

  // Parameters needs only the listed summary of the selected Run: no read at all.
  await click(q(view, '[data-tab="parameters"]'));
  await settle();
  expect(server.calls.length).toBe(before);
  expect(q(view, '[data-testid="params"]').textContent).toContain('learning_rate');

  // The Runs tab read r1's loss history for its summary chart; Metrics reuses those samples with no read.
  expect(metricRuns()).toEqual(['r1']);
  await click(q(view, '[data-tab="metrics"]'));
  await settle();
  expect(metricRuns()).toEqual(['r1']);
  expect(server.calls.length).toBe(before);
  await click(q(view, '.segs a[href*="mv=table"]'));
  await settle();
  expect(q(view, '[data-testid="metric-table"]').textContent).toContain('1.3');

  // Choose r2, whose history is held, then r3 before r2's history answers.
  holding = true;
  const pick = async (id: string) =>
    act(async () => {
      const select = q<HTMLSelectElement>(view, '[data-testid="run-pick"]');
      select.value = id;
      select.dispatchEvent(new Event('change', { bubbles: true }));
    });
  await pick('r2');
  await settle();
  const late = server.calls[server.calls.length - 1];
  expect(late.reads).toMatchObject([{ read: 'metric', run_id: 'r2' }]);
  await pick('r3');
  await settle();
  expect(late.signal?.aborted).toBe(true);
  expect(q(view, '[data-testid="metric-table"]').textContent).toContain('2.3');
  holding = false;
  await act(async () => late.resolve(late.reads.map(() => ({ ok: true, data: { items: [point('loss', 1, 999)] } }))));
  await settle();
  expect(q(view, '[data-testid="metric-table"]').textContent).not.toContain('999');

  // The superseded answer was never kept: r2 reads its history again, and only once.
  await pick('r2');
  await settle();
  expect(metricRuns()).toEqual(['r1', 'r2', 'r3', 'r2']);
  expect(q(view, '[data-testid="metric-table"]').textContent).not.toContain('999');

  // Back to Runs: the listing, every Run already known and r2's loaded samples are reused; only r2's full record is new.
  const runsBefore = server.sent('runs').length;
  await click(q(view, '[data-tab="runs"]'));
  await settle();
  expect(server.sent('runs')).toHaveLength(runsBefore);
  expect(metricRuns()).toEqual(['r1', 'r2', 'r3', 'r2']);
  expect(server.sent('run').map((read) => read.read === 'run' && read.run_id)).toEqual(['r1', 'r2']);
  await click(q(view, '[data-tab="parameters"]'));
  await settle();
  expect(server.sent('run')).toHaveLength(2);
});

test('loading more points extends the shared samples, and a refresh reads the history fresh', async () => {
  const server = recorder();
  const paged = server.executor;
  const executor = (reads: readonly ExperimentRead[], signal?: AbortSignal) =>
    paged(reads, signal).then((results) =>
      results.map((outcome, index) => {
        const read = reads[index];
        if (read.read !== 'metric' || !outcome.ok) return outcome;
        // r3 is still running: its first page continues; the second holds step 4.
        if (read.run_id !== 'r3') return outcome;
        return read.query.cursor ? { ok: true as const, data: { items: [point('loss', 4, 2.4)] } } : { ok: true as const, data: { ...(outcome.data as object), next_cursor: 'c2' } };
      }),
    );
  const view = await mount(<Harness initial="tab=metrics&run=r3&mv=table" executor={executor} />);
  const metricReads = () => server.sent('metric').filter((read) => read.read === 'metric' && read.run_id === 'r3');
  expect(metricReads()).toHaveLength(1);
  await click(q(view, '[data-testid="metric-more"]'));
  await settle();
  expect(metricReads()).toHaveLength(2);
  expect(metricReads()[1]).toMatchObject({ query: { cursor: 'c2' } });
  expect(view.querySelector('[data-testid="metric-more"]')).toBeNull();

  // The Runs view charts the same Run and metric from the loaded pages.
  await click(q(view, '[data-tab="runs"]'));
  await settle();
  await click(q(view, '[data-tab="metrics"]'));
  await settle();
  expect(metricReads()).toHaveLength(2);
  expect(q(view, '[data-testid="metric-table"]').textContent).toContain('2.4');

  await click(q(view, '[data-testid="refresh"]'));
  await settle();
  expect(metricReads()).toHaveLength(3);
  expect(metricReads()[2]).toMatchObject({ query: { limit: 200 } });
  expect(metricReads()[2]).not.toMatchObject({ query: { cursor: expect.anything() } });
});

test('a metric request that fails whole shows its problem instead of loading forever, and reads once', async () => {
  const server = recorder();
  const executor = (reads: readonly ExperimentRead[], signal?: AbortSignal) =>
    reads.some((read) => read.read === 'metric') ? (server.executor(reads, signal), Promise.reject(new Error('offline'))) : server.executor(reads, signal);
  const view = await mount(<Harness initial="tab=metrics&run=r1" executor={executor} />);
  expect(q(view, '[data-state="error"]').dataset.code).toBe('WYRD_UI_503_UNAVAILABLE');
  expect(server.sent('metric')).toHaveLength(1);
});

test('hardware shows absence when not recorded and limitations when recorded; judgments appear only for the exact Model version', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="tab=hardware&run=r2" executor={server.executor} />);
  expect(q(view, '[data-testid="hw-empty"]').textContent).toContain('absence, not zero');
  expect(view.querySelector('[data-testid="hw-charts"]')).toBeNull();
  expect(server.sent('hardware')).toHaveLength(0);

  await act(async () => {
    const pick = q<HTMLSelectElement>(view, '[data-testid="run-pick"]');
    pick.value = 'r1';
    pick.dispatchEvent(new Event('change', { bubbles: true }));
  });
  await settle();
  expect(server.sent('hardware')).toEqual([{ read: 'hardware', experiment_uid: 'exp1', run_id: 'r1' }]);
  expect(q(view, '[data-testid="hw-limitations"]').textContent).toContain('no baseline for the first interval');
  // The limitation instant is a gap between the two recorded samples, never a zero.
  const cpu = q(view, '[data-testid="hw-charts"] [data-line="cpu.cpu_percent_utilization"]');
  expect(cpu.querySelectorAll('polyline')).toHaveLength(0);
  expect(cpu.querySelectorAll('.marker')).toHaveLength(2);

  await click(q(view, '[data-tab="lineage"]'));
  await settle();
  expect(server.sent('judgments')).toMatchObject([{ read: 'judgments', models: ['m1'], since: T0 }]);
  expect(q(view, '[data-testid="judgments"]').textContent).toContain('churn-model@1');
  expect(q(view, '[data-testid="run-cards"]').textContent).toContain('churn-train@3');
  expect(q(view, '[data-testid="provenance"]').textContent).toContain('commit-r1-0123456789');

  // r2 recorded Model version 2: the server's answer about version 1 must never appear as its evidence.
  await act(async () => {
    const pick = q<HTMLSelectElement>(view, '[data-testid="run-pick"]');
    pick.value = 'r2';
    pick.dispatchEvent(new Event('change', { bubbles: true }));
  });
  await settle();
  expect(server.sent('judgments')[1]).toMatchObject({ models: ['m2'] });
  expect(view.querySelector('[data-testid="judgments"]')).toBeNull();
  expect(q(view, '[data-testid="evidence-note"]').textContent).toContain('No Verifier has judged churn-model@2');
});
