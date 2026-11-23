import { RUNS, METRICS } from './data.js';

/** Sample runs: the mock's stand-in for server state. The running run's step advances on a timer. */
export const runs = $state(structuredClone(RUNS));

export const VIEWS = ['overview', 'metrics', 'parameters', 'artifacts', 'plots', 'hardware', 'lineage'];

/** Page state. The URL hash mirrors everything a link or reload must reproduce. */
export const ui = $state({
  view: 'overview', run: RUNS[0].id, cmp: [], path: '', p: 1, metric: 'val_auc', x: 'step', mv: 'chart',
  paused: false, // live fixture stream
  files: true, // narrow layout: is the directory pane open
  open: { plots: true }, // expanded directories by path
});

export const runOf = (id) => runs.find((r) => r.id === id) ?? runs[0];
export const selected = () => runOf(ui.run);
/** The selected run first, then up to two compared runs. */
export const compared = () => [selected(), ...ui.cmp.map(runOf)];

export function fromHash() {
  const [route, query = ''] = location.hash.replace(/^#\/?/, '').split('?');
  const q = new URLSearchParams(query);
  ui.view = VIEWS.includes(route) ? route : 'overview';
  ui.run = runOf(q.get('run')).id;
  ui.cmp = (q.get('cmp') ?? '').split(',').filter((id) => id !== ui.run && runs.some((r) => r.id === id)).slice(0, 2);
  ui.path = q.get('path') ?? '';
  ui.p = Math.max(1, parseInt(q.get('p'), 10) || 1);
  ui.metric = METRICS[q.get('metric')] ? q.get('metric') : 'val_auc';
  ui.x = q.get('x') === 'time' ? 'time' : 'step';
  ui.mv = q.get('mv') === 'table' ? 'table' : 'chart';
  ui.files = !ui.path;
  const parts = ui.path.split('/').slice(0, -1);
  parts.forEach((_, i) => { ui.open[parts.slice(0, i + 1).join('/')] = true; });
}

/** The hash for the current state with `patch` applied. Defaults are omitted so links stay short. */
export function href(patch = {}) {
  const n = { view: ui.view, run: ui.run, cmp: ui.cmp, path: ui.path, p: ui.p, metric: ui.metric, x: ui.x, mv: ui.mv, ...patch };
  const q = [];
  if (n.run !== runs[0].id) q.push(`run=${n.run}`);
  if (n.cmp.length) q.push(`cmp=${n.cmp.join(',')}`);
  if (n.path) q.push(`path=${encodeURI(n.path)}`);
  if (n.path && n.p > 1) q.push(`p=${n.p}`);
  if (n.metric !== 'val_auc') q.push(`metric=${n.metric}`);
  if (n.x !== 'step') q.push(`x=${n.x}`);
  if (n.mv !== 'chart') q.push(`mv=${n.mv}`);
  return `#/${n.view}${q.length ? `?${q.join('&')}` : ''}`;
}
export const go = (patch) => { location.hash = href(patch); };
/** Selecting a run drops it from the comparison set, since it becomes the baseline. */
export const pickRun = (id) => ({ run: id, cmp: ui.cmp.filter((c) => c !== id) });

/** One fixture step for the running run; called by the App timer. */
export function advance() {
  const live = runs[0];
  if (!ui.paused && live.steps < live.total) live.steps += 1;
}
