import { expect, test } from 'vitest';
import type { DashboardExecution } from 'wyrd-ai';
import { addPanel, dashboardLoader, dashboardView, panelInput, ranWith, readSelections, repin, updates, urlRange, type Dashboard, type Execute, type PanelRun } from './dashboards-host';

const range = { from: '2026-11-25T10:00:00Z', to: '2026-11-25T11:00:00Z' };
const later = { from: '2026-11-25T11:00:00Z', to: '2026-11-25T12:00:00Z' };
const result = { columns: [{ name: 't', data_type: 'Timestamp(Microsecond, Some("UTC"))' }, { name: 'n', data_type: 'Int64' }], rows: [['2026-11-25T10:00:00Z', 1]], terminal: {} };

function panel(id: string, outcome: PanelRun['outcome'] = { state: 'populated', result }): PanelRun {
  return {
    id,
    title: id,
    chart: { visualization: { type: 'timeseries', x: 't', y: ['n'] }, query: { saved: { id: 'q', revision: 1 } } },
    executed: { sql: `SELECT ${id}`, params: [] },
    outcome
  };
}

function execution(at: typeof range, panels: PanelRun[]): DashboardExecution {
  return { dashboard: { id: 'd', revision: 1 }, range: at, bucket: '1 minute', panels } as unknown as DashboardExecution;
}

/** An `execute` that counts its requests and their aborts and answers when told. */
function counting(panels: PanelRun[]) {
  const calls: { range: typeof range; signal: AbortSignal; answer: () => void }[] = [];
  const execute: Execute = (at, signal) =>
    new Promise((resolve, reject) => {
      signal.addEventListener('abort', () => reject(signal.reason));
      calls.push({ range: at, signal, answer: () => resolve(execution(at, panels)) });
    });
  return { calls, execute };
}

const inputs = (panels: PanelRun[]) => panels.map(panelInput);

test('every panel of one range shares one execute request', async () => {
  const panels = ['a', 'b', 'c', 'd', 'e'].map((id) => panel(id));
  const { calls, execute } = counting(panels);
  const load = dashboardLoader(execute);
  const loads = inputs(panels).map((input) => load('Chart', input, { range, signal: new AbortController().signal }));
  expect(calls).toHaveLength(1);
  calls[0].answer();
  const loaded = await Promise.all(loads);
  expect(loaded.map((each) => ('result' in each ? each.result.state : each.code))).toEqual(['populated', 'populated', 'populated', 'populated', 'populated']);
  // A redraw of the same range, as after a layout edit, reads nothing again.
  await load('Chart', inputs(panels)[0], { range, signal: new AbortController().signal });
  expect(calls).toHaveLength(1);
});

test('the page load execution serves its range without any request', async () => {
  const panels = [panel('a')];
  const { calls, execute } = counting(panels);
  const load = dashboardLoader(execute, execution(range, panels));
  await load('Chart', inputs(panels)[0], { range, signal: new AbortController().signal });
  expect(calls).toHaveLength(0);
});

test('a range change aborts the running request once every panel waiting on it leaves, and reads once for the new range', async () => {
  const panels = [panel('a'), panel('b')];
  const { calls, execute } = counting(panels);
  const load = dashboardLoader(execute);
  const first = [new AbortController(), new AbortController()];
  const pending = inputs(panels).map((input, index) => load('Chart', input, { range, signal: first[index].signal }).catch(() => 'aborted'));
  first[0].abort();
  await Promise.resolve();
  expect(calls[0].signal.aborted).toBe(false);
  first[1].abort();
  await Promise.resolve();
  expect(calls[0].signal.aborted).toBe(true);
  await Promise.all(pending);
  const next = inputs(panels).map((input) => load('Chart', input, { range: later, signal: new AbortController().signal }));
  expect(calls).toHaveLength(2);
  expect(calls[1].range).toEqual(later);
  calls[1].answer();
  await Promise.all(next);
});

test('each panel keeps its own outcome: a denied or failed panel never hides a working one', async () => {
  const problem = { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 };
  const panels = [panel('ok'), panel('denied', { state: 'denied', problem } as PanelRun['outcome']), panel('drift', { state: 'schema_mismatch', problems: ['y column "n" is not in the result'] })];
  const load = dashboardLoader(async (at) => execution(at, panels));
  const loaded = await Promise.all(inputs(panels).map((input) => load('Chart', input, { range, signal: new AbortController().signal })));
  expect(loaded.map((each) => ('result' in each ? each.result.state : each.code))).toEqual(['populated', 'denied', 'error']);
});

test('a newly placed panel shows a placeholder until the dashboard is saved, and pins update only when asked', () => {
  const dashboard: Dashboard = { default_range: { last: '1h' }, panels: [] };
  const placed = addPanel(addPanel(dashboard.panels, { id: 'c1', revision: 2 }), { id: 'c2', revision: 1 });
  expect(placed.map((each) => [each.id, each.layout.y])).toEqual([['panel-1', 0], ['panel-2', 6]]);
  const view = dashboardView(range, placed, []);
  expect(view?.panels.map((each) => (each.input as { title: string }).title)).toEqual(['panel-1 (unsaved)', 'panel-2 (unsaved)']);
  const newer = updates(placed, [{ id: 'c1', revision: 3 }, { id: 'c2', revision: 1 }] as never);
  expect([...newer]).toEqual([['panel-1', 3]]);
  expect(repin(placed, 'panel-1', 3)[0].chart).toEqual({ saved: { id: 'c1', revision: 3 } });
  expect(dashboardView(range, [], [])).toBeUndefined();
});

test('selections read typed variables from the URL and drop values that do not parse', () => {
  const dashboard: Dashboard = {
    default_range: { last: '1h' },
    panels: [],
    variables: [
      { name: 'n', value_type: 'integer' },
      { name: 'flag', value_type: 'boolean' }
    ]
  } as Dashboard;
  expect(readSelections(new URLSearchParams('env=prod&var.n=42&var.flag=maybe'), dashboard)).toEqual({ environment: 'prod', variables: { n: 42 } });
});

test('a URL names its execution by range and selections alone, whatever else it opens or in which order', () => {
  const ran = ranWith(new URLSearchParams('last=6h&env=prod&var.n=4'));
  expect(ranWith(new URLSearchParams('edit=1&var.n=4&drawer=share&env=prod&last=6h'))).toBe(ran);
  expect(ranWith(new URLSearchParams('last=15m&env=prod&var.n=4'))).not.toBe(ran);
  expect(urlRange(new URLSearchParams('from=a&to=b&last=6h'))).toEqual({ from: 'a', to: 'b' });
  expect(urlRange(new URLSearchParams('edit=1'))).toBeUndefined();
});

test('a redraw while the range is still reading keeps that one request', async () => {
  const panels = [panel('a'), panel('b')];
  const { calls, execute } = counting(panels);
  const load = dashboardLoader(execute);
  const first = inputs(panels).map(() => new AbortController());
  inputs(panels).forEach((input, index) => void load('Chart', input, { range, signal: first[index].signal }).catch(() => 'aborted'));
  // The view aborts every panel and asks again in the same turn, as after a layout edit.
  for (const controller of first) controller.abort();
  const again = inputs(panels).map((input) => load('Chart', input, { range, signal: new AbortController().signal }));
  await Promise.resolve();
  expect(calls).toHaveLength(1);
  expect(calls[0].signal.aborted).toBe(false);
  calls[0].answer();
  expect((await Promise.all(again)).map((each) => ('result' in each ? each.result.state : each.code))).toEqual(['populated', 'populated']);
});
