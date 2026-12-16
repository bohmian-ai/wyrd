// @vitest-environment jsdom
/**
 * The Experiment workspace against a recording executor: the Run table
 * (opening a Run, selecting for comparison, paging, filters, order and
 * page-local search), a Run's own page and its overview curves, the
 * comparison page, the recorded-point chart, artifact isolation and native
 * table output, lazy tabs with Run reuse, stale-response protection,
 * hardware absence and Model-version-scoped judgments.
 */
import { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
import { nextExperimentState, readExperimentState, writeExperimentState, type ExperimentReadResult, type ExperimentUrlState } from '~/lib/experiment-host';
import { ExperimentWorkspace, type ExperimentWorkspaceProps } from './ExperimentWorkspace';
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
  r2: record('r2', { parameters: { learning_rate: { type: 'float', value: 0.2 }, depth: { type: 'int', value: 3 } }, metrics: [point('loss', 3, 0.3), point('acc', 3, 0.8)], cards: [{ card: model('2', 'm2') }] }),
  r3: record('r3', { status: 'running', ended_at: undefined }),
  /** Listed only on the second table page. */
  r4: record('r4', { status: 'failed' }),
};
/** The first table page; `r4` follows on the next. */
const FIRST_PAGE = ['r1', 'r2', 'r3'];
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
    case 'runs': {
      const statuses = read.query.statuses as string[] | undefined;
      const ids = read.query.cursor === 'p2' ? ['r4'] : FIRST_PAGE;
      const items = ids.map((id) => summary(RUNS[id])).filter((run) => !statuses || statuses.includes(run.status));
      return ok(read.query.cursor ? { items } : { items, next_cursor: 'p2' });
    }
    case 'run':
      return RUNS[read.run_id] ? ok(RUNS[read.run_id]) : { ok: false, problem: { code: 'WYRD_SPEC_404_NOT_FOUND', title: 'Run not found', remediation: 'Check the Run id.' } };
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
  reject: (cause: unknown) => void;
}

/** A recording executor: answers at once unless `hold` claims a batch, which then waits for the test. */
function recorder(hold: (reads: readonly ExperimentRead[]) => boolean = () => false) {
  const calls: Call[] = [];
  const executor = (reads: readonly ExperimentRead[], signal?: AbortSignal) =>
    new Promise<ExperimentReadResult[]>((resolve, reject) => {
      const call: Call = { reads, signal, resolve, reject };
      calls.push(call);
      if (!hold(reads)) resolve(reads.map(answer));
    });
  const sent = (kind: ExperimentRead['read']) => calls.flatMap((call) => call.reads.filter((read) => read.read === kind));
  return { calls, executor, sent };
}

function Harness({
  initial,
  executor,
  experiment = EXP,
  viewer = 'principal-1',
  onRunOpened,
}: {
  initial: string;
  executor: ReturnType<typeof recorder>['executor'];
  experiment?: ExperimentCard;
  viewer?: string;
  onRunOpened?: ExperimentWorkspaceProps['onRunOpened'];
}) {
  const [state, setState] = useState<ExperimentUrlState>(readExperimentState(new URLSearchParams(initial)));
  return (
    <ExperimentWorkspace
      experiment={experiment}
      viewer={viewer}
      state={state}
      executor={executor}
      href={(patch) => writeExperimentState(nextExperimentState(state, patch)) || '?'}
      go={(patch) => setState((current) => nextExperimentState(current, patch))}
      artifactHref={(uid, path, inline) => `/artifact?uid=${uid}&path=${encodeURIComponent(path)}${inline ? '&inline=1' : ''}`}
      onRunOpened={onRunOpened}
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
const tab = (container: ParentNode) => q(container, '.tab[aria-current="page"]').dataset.tab;
/** Which workspace page is shown, and the Run a Run page shows. */
const shownPage = (container: ParentNode) => q(container, '[data-testid="experiment-workspace"]').dataset.page;
const openRun = (container: ParentNode) => q(container, '[data-testid="run-page"]').dataset.run;
const runIds = (reads: readonly ExperimentRead[]) => reads.map((read) => read.read === 'run' && read.run_id);
const tableRows = (container: ParentNode) => [...container.querySelectorAll<HTMLElement>('[data-testid="runs"] tbody tr[data-run]')].map((row) => row.dataset.run);
const back = (container: ParentNode) => click(q(container, '[data-testid="back-to-runs"]'));
const check = (container: ParentNode, id: string) => click(q(container, `tr[data-run="${id}"] input[type="checkbox"]`));

test('the Run table is full width with no Run preselected; a row opens its own Run page by pointer, Enter and Space, and no Run is read per row', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="" executor={server.executor} />);
  expect(shownPage(view)).toBe('table');
  expect(tableRows(view)).toEqual(FIRST_PAGE);
  // Nothing is selected or previewed beside the table: no Run page, no checked row, and no Run read.
  expect(view.querySelector('[data-testid="run-page"]')).toBeNull();
  expect(view.querySelector('tr[aria-selected="true"]')).toBeNull();
  expect(server.sent('runs')).toHaveLength(1);
  expect(server.sent('run')).toHaveLength(0);
  expect(server.sent('metric')).toHaveLength(0);
  // Latest metric values and the server's continuation show with no per-row read.
  expect(q(view, 'tr[data-run="r2"]').textContent).toContain('0.8');
  expect(q(view, '[data-testid="runs-next"]')).toBeTruthy();

  // A click anywhere on the row outside its controls opens that Run, on its overview.
  await click(q(view, 'tr[data-run="r3"] .st'));
  await settle();
  expect(shownPage(view)).toBe('run');
  expect(openRun(view)).toBe('r3');
  expect(tab(view)).toBe('overview');
  expect(q(view, 'h1').textContent).toContain('trial-r3');
  // Its Refresh appears because r3 is still running.
  expect(q(view, '[data-testid="refresh-run"]')).toBeTruthy();

  // Back returns to the table with the listing reused, then Enter and Space open a focused row.
  await back(view);
  await settle();
  expect(shownPage(view)).toBe('table');
  expect(server.sent('runs')).toHaveLength(1);
  const row2 = q(view, 'tr[data-run="r2"]');
  row2.focus();
  await key(row2, 'Enter');
  await settle();
  expect(openRun(view)).toBe('r2');
  await back(view);
  await settle();
  await key(q(view, 'tr[data-run="r1"]'), ' ');
  await settle();
  expect(openRun(view)).toBe('r1');

  // The Run name is a real link to that Run's address.
  await back(view);
  await settle();
  expect(q<HTMLAnchorElement>(view, 'tr[data-run="r2"] a.row-title').getAttribute('href')).toBe('?run=r2');
  // Only opened Runs were read, each once; the listing was read once.
  expect(runIds(server.sent('run'))).toEqual(['r3', 'r2', 'r1']);
  expect(server.sent('runs')).toHaveLength(1);
});

test('selection is independent of opening a Run, holds two or three Runs across pages, and Compare opens one shareable comparison', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="" executor={server.executor} />);
  const compare = () => q<HTMLButtonElement>(view, '[data-testid="compare"]');
  expect(compare().disabled).toBe(true);

  // A checkbox selects without opening the Run or reading it.
  await check(view, 'r1');
  await settle();
  expect(shownPage(view)).toBe('table');
  expect(q(view, 'tr[data-run="r1"]').getAttribute('aria-selected')).toBe('true');
  expect(compare().disabled).toBe(true);
  await check(view, 'r2');
  expect(compare().disabled).toBe(false);
  expect(compare().textContent).toBe('Compare 2 Runs');

  // The selection survives paging: r4 on the next page is the third, and nothing further can be selected.
  await click(q(view, '[data-testid="runs-next"]'));
  await settle();
  expect(server.sent('runs')[1]).toMatchObject({ query: { cursor: 'p2' } });
  expect(tableRows(view)).toEqual(['r4']);
  await check(view, 'r4');
  expect(q(view, '[data-testid="selected-count"]').textContent).toBe('3 of 3 selected');
  await click(q(view, '[data-testid="runs-first"]'));
  await settle();
  expect(q<HTMLInputElement>(view, 'tr[data-run="r3"] input[type="checkbox"]').disabled).toBe(true);
  expect(server.sent('run')).toHaveLength(0);

  // Unchecking frees a slot; Compare opens the comparison of exactly the selected Runs.
  await click(q(view, '[data-testid="runs-next"]'));
  await settle();
  await check(view, 'r4');
  expect(q(view, '[data-testid="selected-count"]').textContent).toBe('2 of 3 selected');
  await click(compare());
  await settle();
  expect(shownPage(view)).toBe('compare');
  expect([...view.querySelectorAll<HTMLElement>('[data-testid="compared"] [data-cmp]')].map((chip) => chip.dataset.cmp)).toEqual(['r1', 'r2']);
  // One batch reads the two records, and one bounded batch reads each charted metric's first page per Run.
  expect(runIds(server.sent('run'))).toEqual(['r1', 'r2']);
  const curves = server.calls.find((call) => call.reads.some((read) => read.read === 'metric'));
  expect(curves?.reads.map((read) => read.read === 'metric' && `${read.run_id}:${read.name}`)).toEqual(['r1:acc', 'r2:acc', 'r1:loss', 'r2:loss']);
  expect([...view.querySelectorAll<HTMLElement>('[data-testid="compare-curves"] [data-metric]')].map((card) => card.dataset.metric)).toEqual(['acc', 'loss']);
  expect(q(view, '[data-testid="cmp-params"]').textContent).toContain('learning_rate');
  expect(q(view, '[data-testid="cmp-params"]').textContent).not.toContain('depth');
  await click(q(view, '[data-testid="params-all"]'));
  expect(q(view, '[data-testid="cmp-params"]').textContent).toContain('depth');
  expect(q(view, '[data-testid="differs"]').textContent).toContain('Model churn-model');
  expect(q(view, '[data-testid="cmp-identity"]').textContent).toContain('≠ differs');
  // Δ is each later Run's difference from the first.
  expect(q(view, '[data-testid="cmp-metrics"]').textContent).toContain('Δ +0.1');

  // The elapsed-time axis reuses every loaded page.
  const metricReads = server.sent('metric').length;
  await click(q(view, '.segs a[href*="x=time"]'));
  await settle();
  expect(server.sent('metric')).toHaveLength(metricReads);

  // A chip opens that Run's own page; Back returns to the table with the selection kept.
  await click(q(view, '[data-cmp="r2"] a'));
  await settle();
  expect(openRun(view)).toBe('r2');
  await back(view);
  await settle();
  expect(shownPage(view)).toBe('table');
  expect(q(view, '[data-testid="selected-count"]').textContent).toBe('2 of 3 selected');
});

test('a comparison link reads only its Runs; one Run is no comparison, and a refused Run shows its problem', async () => {
  const server = recorder();
  const shared = await mount(<Harness initial="cmp=r1&cmp=r3" executor={server.executor} />);
  expect(shownPage(shared)).toBe('compare');
  // A comparison reads no table page.
  expect(server.sent('runs')).toHaveLength(0);
  expect(runIds(server.sent('run'))).toEqual(['r1', 'r3']);
  expect(q(shared, '[data-testid="refresh-compare"]')).toBeTruthy();

  const lone = await mount(<Harness initial="cmp=r1" executor={recorder().executor} />);
  expect(q(lone, '[data-state="compare-invalid"]').textContent).toContain('Choose two or three Runs');

  const missing = await mount(<Harness initial="cmp=r1&cmp=gone" executor={recorder().executor} />);
  expect(q(missing, '[data-state="error"]').dataset.code).toBe('WYRD_SPEC_404_NOT_FOUND');
});

test('the workspace reports its loaded Run and withdraws it when it leaves', async () => {
  const reported = vi.fn();
  await mount(<Harness initial="run=r1" executor={recorder().executor} onRunOpened={reported} />);
  expect(reported).toHaveBeenLastCalledWith(expect.objectContaining({ run: 'r1' }));
  act(() => mounted.pop()!.unmount());
  expect(reported).toHaveBeenLastCalledWith(null);
});

test('another Experiment version starts clean: its selection, Runs and reads are its own, and a late refusal for the previous one is discarded', async () => {
  let holding = false;
  const server = recorder(() => holding);
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  const show = (experiment: ExperimentCard) => act(async () => root.render(<Harness initial="" executor={server.executor} experiment={experiment} />));
  await show(EXP);
  await settle();
  await check(container, 'r1');
  await check(container, 'r2');
  expect(q(container, '[data-testid="selected-count"]').textContent).toBe('2 of 3 selected');

  // A refresh of version 1.0.0 is still pending when the reader moves to 2.0.0.
  holding = true;
  await click(q(container, '[data-testid="refresh-runs"]'));
  await settle();
  const late = server.calls[server.calls.length - 1];
  holding = false;
  const next: ExperimentCard = { ...EXP, version: '2.0.0', uid: 'exp2' };
  await show(next);
  await settle();
  expect(late.signal?.aborted).toBe(true);
  expect(server.sent('runs').at(-1)).toMatchObject({ query: { experiment: next } });
  expect(container.querySelector('tr[aria-selected="true"]')).toBeNull();
  expect(container.querySelector('[data-testid="selected-count"]')).toBeNull();
  expect(tableRows(container)).toEqual(FIRST_PAGE);

  await act(async () => late.reject(new Error('offline')));
  await settle();
  expect(container.querySelector('[data-state="error"]')).toBeNull();
  expect(tableRows(container)).toEqual(FIRST_PAGE);
  // Opening a Run reads it for this version; nothing learned for 1.0.0 stands in.
  await click(q(container, 'tr[data-run="r2"] .st'));
  await settle();
  expect(runIds(server.sent('run'))).toEqual(['r2']);
});

test("another viewer starts clean: the previous viewer's listing is gone in the first render as them", async () => {
  let holding = false;
  const server = recorder(() => holding);
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  const show = (viewer: string) => act(async () => root.render(<Harness initial="" executor={server.executor} viewer={viewer} />));
  await show('principal-1');
  await settle();
  expect(tableRows(container)).toEqual(FIRST_PAGE);

  // The host names a new viewer; their own read has not answered yet.
  holding = true;
  await show('principal-2');
  expect(tableRows(container)).toEqual([]);
  // The listing is read again, as them.
  expect(server.sent('runs')).toHaveLength(2);
});

test('status, order and pages are server reads; the search box narrows only the Runs on this page', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="" executor={server.executor} />);
  const search = q<HTMLInputElement>(view, '[data-testid="run-search"]');
  expect(search.placeholder).toBe('Search this page');
  await act(async () => {
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
    setValue.call(search, 'r2');
    search.dispatchEvent(new Event('input', { bubbles: true }));
  });
  expect(tableRows(view)).toEqual(['r2']);
  expect(q(view, '[data-testid="runs-count"]').textContent).toBe('1 of 3 Runs on this page');
  expect(server.sent('runs')).toHaveLength(1);

  await act(async () => {
    const select = q<HTMLSelectElement>(view, '[data-testid="status-filter"]');
    select.value = 'running';
    select.dispatchEvent(new Event('change', { bubbles: true }));
  });
  await settle();
  expect(server.sent('runs')[1]).toMatchObject({ query: { statuses: ['running'] } });

  // A metric header asks the server for that order, highest first; again flips it.
  await click(q(view, 'a[data-sort="desc:metric:loss"]'));
  await settle();
  expect(server.sent('runs')[2]).toMatchObject({ query: { statuses: ['running'], sort: { by: 'metric', name: 'loss', direction: 'desc' } } });
  expect(q(view, 'th[aria-sort="descending"]').textContent).toContain('loss');
  await click(q(view, 'a[data-sort="desc:metric:loss"]'));
  await settle();
  expect(server.sent('runs')[3]).toMatchObject({ query: { sort: { by: 'metric', name: 'loss', direction: 'asc' } } });
});

test('the Run table keeps metrics in view: Ended waits behind Columns unless the order needs it, and cells show compact values with full tooltips', async () => {
  const view = await mount(<Harness initial="" executor={recorder().executor} />);
  // Ended is an optional column, off by default; its sortable header returns from the Columns menu.
  expect(view.querySelector('a[data-sort="desc:ended_at"]')).toBeNull();
  const started = q(view, 'tr[data-run="r1"] td.mono');
  expect(started.textContent).toBe('12-01 10:00:00');
  expect(started.title).toBe('2026-12-01 10:00:00 UTC');
  expect(q(view, 'tr[data-run="r1"] .sub.mono').title).toBe('r1');
  expect(view.querySelector('.runs-page > p.note')).toBeNull();
  const ended = [...view.querySelectorAll<HTMLLabelElement>('.popover label.check')].find((label) => label.textContent === 'Ended (UTC)');
  await click(q(ended!, 'input'));
  expect(q(view, 'a[data-sort="desc:ended_at"]')).toBeTruthy();
  expect(q(view, 'tr[data-run="r1"]').textContent).toContain('12-01 10:10:00');

  // An address ordered by end time shows its sorted Ended header without opening the menu.
  const byEnd = await mount(<Harness initial="sort=asc:ended_at" executor={recorder().executor} />);
  expect(q(byEnd, 'th[aria-sort="ascending"]').textContent).toContain('Ended');
});

test('a Run overview charts its metrics from one bounded batch, lists its parameters and linked Cards, and its Run switcher keeps the tab', async () => {
  const server = recorder();
  const view = await mount(<Harness initial="run=r2" executor={server.executor} />);
  expect(server.calls[0].reads.map((read) => read.read)).toEqual(['runs', 'run']);
  const curves = server.calls.filter((call) => call.reads.some((read) => read.read === 'metric'));
  expect(curves).toHaveLength(1);
  expect(curves[0].reads.map((read) => read.read === 'metric' && read.name)).toEqual(['acc', 'loss']);
  expect([...view.querySelectorAll<HTMLElement>('[data-testid="overview-curves"] [data-metric]')].map((card) => card.dataset.metric)).toEqual(['acc', 'loss']);
  expect(view.querySelectorAll('[data-testid="overview-curves"] [data-line="trial-r2"]')).toHaveLength(2);
  expect(q(view, '[data-testid="overview-params"]').textContent).toContain('learning_rate');
  expect(q(view, '[data-testid="overview-cards"]').textContent).toContain('churn-model@2');
  expect(q(view, '[data-testid="overview-run"]').textContent).toContain('commit-r2-');

  // Switching Run keeps the tab; Metrics reuses the overview's pages with no read.
  await click(q(view, '[data-tab="metrics"]'));
  await settle();
  expect(server.sent('metric')).toHaveLength(2);
  await act(async () => {
    const pick = q<HTMLSelectElement>(view, '[data-testid="run-pick"]');
    pick.value = 'r1';
    pick.dispatchEvent(new Event('change', { bubbles: true }));
  });
  await settle();
  expect(openRun(view)).toBe('r1');
  expect(tab(view)).toBe('metrics');

  // A deep link to a Run on another table page still offers it in the switcher.
  const deep = await mount(<Harness initial="run=r4&tab=parameters" executor={recorder().executor} />);
  expect(q<HTMLSelectElement>(deep, '[data-testid="run-pick"]').value).toBe('r4');
  expect(q(deep, '[data-testid="params"]').textContent).toContain('learning_rate');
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
  const view = await mount(<Harness initial="run=r1" executor={server.executor} />);
  const before = server.calls.length;
  for (const kind of ['files', 'tables', 'hardware', 'judgments', 'preview', 'output'] as const) expect(server.sent(kind)).toHaveLength(0);
  const metricRuns = () => server.sent('metric').map((read) => read.read === 'metric' && read.run_id);

  // Parameters needs only the Run already known: no read at all.
  await click(q(view, '[data-tab="parameters"]'));
  await settle();
  expect(server.calls.length).toBe(before);
  expect(q(view, '[data-testid="params"]').textContent).toContain('learning_rate');

  // The overview read r1's loss history for its curve; Metrics reuses those samples with no read.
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

  // Back to the overview: the listing and the r2 history Metrics loaded are reused; only r2's full record and its other curve are new.
  const runsBefore = server.sent('runs').length;
  await click(q(view, '[data-tab="overview"]'));
  await settle();
  expect(server.sent('runs')).toHaveLength(runsBefore);
  expect(server.sent('metric').slice(4).map((read) => read.read === 'metric' && `${read.run_id}:${read.name}`)).toEqual(['r2:loss']);
  expect(runIds(server.sent('run'))).toEqual(['r1', 'r2']);
  await click(q(view, '[data-tab="parameters"]'));
  await settle();
  expect(server.sent('run')).toHaveLength(2);

  // The table and a reopened Run reuse everything already read.
  const calls = server.calls.length;
  await back(view);
  await settle();
  await click(q(view, 'tr[data-run="r1"] .st'));
  await settle();
  expect(server.calls.length).toBe(calls);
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

  // The overview charts the same Run and metric from the loaded pages.
  await click(q(view, '[data-tab="overview"]'));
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
