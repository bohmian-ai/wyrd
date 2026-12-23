// Illustrative fixture data and pure helpers. Nothing here comes from a Wyrd server.
// Metric and hardware series are deterministic formulas so charts, tables and legends agree exactly.

/** dist/index.html reads the parent-owned fixtures in place. */
const F = '../fixtures/';

export const ref = (kind, name, version) => ({ kind, name, version });
export const refText = (r) => `${r.name}@${r.version}`;

export const EXP = {
  ref: ref('Experiment', 'churn-training', '1.4.0'),
  description:
    'Gradient-boosted churn classifier for the retention team. Runs vary tree depth and learning rate against the same holdout so their step metrics are directly comparable.',
  owner: 'retention',
  declared: '2026-10-02',
};
export const DATA = {
  training: ref('Data', 'retention-training', '3.1.0'),
  evaluation: ref('Data', 'retention-holdout', '2.1.0'),
};
export const REPO = ref('Repository', 'retention-models', '1.0.0');
export const MODEL = 'churn-classifier';

const params = (o) => ({
  max_depth: 8, learning_rate: 0.05, n_estimators: 400, subsample: 0.8, seed: 42,
  class_weight: 'balanced', early_stopping: true, feature_groups: ['tenure', 'billing', 'support'], ...o,
});

/** Newest start first: the proposed default server order. `q` shapes the fixture curves only. */
export const RUNS = [
  { id: 'run_7f3a2c', name: 'depth-8 / seed-42', status: 'running', recording: 'pending', started: '2026-11-20 14:02:11', sps: 18, steps: 62, total: 100, hw: true, commit: '8f3a9d2', dirty: false, model: null, k: 1, q: { auc: 0.957, ft: 0.118, fv: 0.176, over: 0 }, params: params({}), description: 'Candidate: deeper trees at the conservative learning rate.' },
  { id: 'run_5d91be', name: 'depth-6 / seed-42', status: 'finished', recording: 'complete', started: '2026-11-20 11:20:40', sps: 16, steps: 100, total: 100, hw: false, commit: '8f3a9d2', dirty: false, model: '4.2.0', k: 2, q: { auc: 0.948, ft: 0.142, fv: 0.189, over: 0 }, params: params({ max_depth: 6 }), description: 'Current baseline configuration.' },
  { id: 'run_3c08aa', name: 'depth-8 / lr-0.10', status: 'finished', recording: 'complete', started: '2026-11-19 16:44:03', sps: 18, steps: 100, total: 100, hw: true, commit: '41be7c0', dirty: false, model: '4.1.0', k: 3, q: { auc: 0.951, ft: 0.096, fv: 0.184, over: 1 }, params: params({ learning_rate: 0.1, early_stopping: false }), description: 'Faster learning rate; validation loss turns upward after step 45.' },
  { id: 'run_2b77e4', name: 'depth-10 / seed-42', status: 'failed', recording: 'complete', started: '2026-11-19 13:05:27', sps: 24, steps: 38, total: 100, hw: true, commit: '41be7c0', dirty: false, model: null, k: 4, q: { auc: 0.953, ft: 0.09, fv: 0.181, over: 0 }, params: params({ max_depth: 10, n_estimators: 600 }), description: 'Ended failed: the producer raised MemoryError at step 38.' },
  { id: 'run_19f0d3', name: 'depth-6 / lr-0.10', status: 'finished', recording: 'complete', started: '2026-11-18 09:31:52', sps: 16, steps: 100, total: 100, hw: true, commit: '2c6e1d9', dirty: true, model: '4.0.0', k: 5, q: { auc: 0.944, ft: 0.131, fv: 0.195, over: 1 }, params: params({ max_depth: 6, learning_rate: 0.1, feature_groups: ['tenure', 'billing'] }), description: 'Started from an uncommitted working tree.' },
  { id: 'run_0a44c1', name: 'depth-4 / lr-0.10', status: 'killed', recording: 'complete', started: '2026-11-18 08:50:10', sps: 14, steps: 21, total: 100, hw: false, commit: '2c6e1d9', dirty: false, model: null, k: 6, q: { auc: 0.93, ft: 0.17, fv: 0.21, over: 0 }, params: params({ max_depth: 4, learning_rate: 0.1 }), description: 'Killed by its author before any artifact was logged.' },
];

/** Verifier judgments recorded against exact Model versions. Keyed by version, never inherited. */
export const JUDGMENTS = {
  '4.2.0': { verdict: 'pass', verifier: ref('Verifier', 'churn-quality-gate', '2.0.0'), at: '2026-11-20 12:14' },
  '4.1.0': { verdict: 'fail', verifier: ref('Verifier', 'churn-quality-gate', '2.0.0'), at: '2026-11-19 17:40' },
  '4.0.0': { verdict: 'pass', verifier: ref('Verifier', 'churn-quality-gate', '1.3.0'), at: '2026-11-18 10:22' },
};

export const METRICS = {
  val_auc: { data: 'evaluation', note: 'Area under ROC on the evaluation Data. Higher is better only under the viewer’s lens; the Card declares no objective.' },
  val_pr_auc: { data: 'evaluation', note: 'Area under precision–recall on the evaluation Data.' },
  val_loss: { data: 'evaluation', note: 'Log loss on the evaluation Data.' },
  train_loss: { data: 'training', note: 'Log loss on the training Data.' },
};

/** One fixture metric observation for `run` at `step`. */
export function mval(run, name, step) {
  const { auc, ft, fv, over } = run.q;
  const lr = run.params.learning_rate;
  const rate = Math.exp(-step * lr * 0.9);
  if (name === 'val_auc') return auc - (auc - 0.61) * rate;
  if (name === 'val_pr_auc') return auc - 0.06 - (auc - 0.44) * rate;
  if (name === 'train_loss') return ft + (0.69 - ft) * Math.exp(-step * lr * 0.6);
  return fv + (0.69 - fv) * Math.exp(-step * lr * 0.55) + over * Math.max(0, step - 45) * 0.0007;
}
export const stepsOf = (run) => Array.from({ length: run.steps }, (_, i) => i + 1);
/** Chart series for runs, aligned by recorded step or by minutes since each run's own start. */
export const metricSeries = (set, name, x) =>
  set.map((r) => ({ label: r.name, pts: stepsOf(r).map((s) => [x === 'time' ? +((s * r.sps) / 60).toFixed(3) : s, mval(r, name, s)]) }));
export const metricSummary = (set, name, x) =>
  `${name} by ${x === 'time' ? 'elapsed minutes' : 'step'}. ` +
  set.map((r) => `${r.name}: ${r.steps} points, latest ${mval(r, name, r.steps).toFixed(4)} at step ${r.steps}`).join('; ');
export const elapsed =(run) => run.steps * run.sps;
export const dur = (s) => `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, '0')}s`;
/** UTC clock time of a run's step, derived from its start; the mock never reads the real clock. */
export const clock = (run, step) =>
  new Date(Date.parse(run.started.replace(' ', 'T') + 'Z') + step * run.sps * 1000).toISOString().slice(11, 19);

/** Producer hardware samples every 10 s. The first sample has no baseline, so its deltas are absent, not zero. */
export function hwSamples(run) {
  const rnd = (i, k) => { const x = Math.sin(i * 12.9898 + k * 78.233 + run.k) * 43758.5453; return x - Math.floor(x); };
  return Array.from({ length: Math.floor(elapsed(run) / 10) }, (_, i) => {
    const burst = i % 36 === 35;
    return {
      t: (i * 10) / 60,
      cpu: i ? 78 + 10 * Math.sin(i / 9) + 8 * (rnd(i, 1) - 0.5) : null,
      mem: 21.5 + 4.2 * (1 - Math.exp(-i / 25)) + 0.4 * rnd(i, 2),
      rss: 5.8 + 3.6 * (1 - Math.exp(-i / 30)) + 0.15 * rnd(i, 3),
      rx: i ? 0.6 + 0.5 * rnd(i, 4) : null,
      tx: i ? 0.3 + 0.2 * rnd(i, 5) + (burst ? 20 + 22 * rnd(i, 6) : 0) : null,
      dr: i ? (i < 9 ? 180 - 18 * i + 20 * rnd(i, 7) : 2 + 3 * rnd(i, 8)) : null,
      dw: i ? 0.8 + rnd(i, 9) + (burst ? 64 : 0) : null,
    };
  });
}

/** Axis domain and ticks rounded to 1/2/2.5/5 steps. */
export function nice(lo, hi, n = 5) {
  if (lo === hi) { lo -= 1; hi += 1; }
  const raw = (hi - lo) / n;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * mag).find((s) => s >= raw * 0.999);
  lo = Math.floor(lo / step + 1e-9) * step;
  hi = Math.ceil(hi / step - 1e-9) * step;
  const ticks = [];
  for (let v = lo; v <= hi + step / 2; v += step) ticks.push(+v.toFixed(10));
  return { lo, hi, ticks };
}

/** RFC 4180 subset: quoted cells, doubled quotes, CRLF. */
export function parseCsv(text) {
  const rows = [];
  let row = [], cell = '', quoted = false;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (quoted) {
      if (c !== '"') cell += c;
      else if (text[i + 1] === '"') { cell += '"'; i++; } else quoted = false;
    } else if (c === '"') quoted = true;
    else if (c === ',') { row.push(cell); cell = ''; }
    else if (c === '\n' || c === '\r') {
      if (c === '\r' && text[i + 1] === '\n') i++;
      row.push(cell); rows.push(row); row = []; cell = '';
    } else cell += c;
  }
  if (cell || row.length) { row.push(cell); rows.push(row); }
  return rows;
}
console.assert(JSON.stringify(parseCsv('a,"b,""c"""\r\n1,2\n')) === '[["a","b,\\"c\\""],["1","2"]]', 'parseCsv self-check');
console.assert(nice(0.61, 0.957).ticks.length >= 4 && nice(1, 62, 8).lo === 0, 'nice self-check');

export function bytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1048576) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / 1048576).toFixed(1)} MiB`;
}
export const num = (n) => n.toLocaleString('en-US');
export const ptype = (v) => typeof v === 'boolean' ? 'boolean' : typeof v === 'number' ? (Number.isInteger(v) ? 'integer' : 'float') : typeof v === 'string' ? 'string' : 'json';
export const pfmt = (v) => (typeof v === 'object' ? JSON.stringify(v) : String(v));

/** One simulated server page of the huge table: rows are a pure function of their index. */
export function bigRows(page, per) {
  return Array.from({ length: per }, (_, j) => {
    const i = (page - 1) * per + j;
    const x = Math.sin(i * 12.9898) * 43758.5453, p = x - Math.floor(x);
    const y = Math.sin(i * 4.1414) * 9631.77, a = y - Math.floor(y);
    return [`C-${String(10420 + i).padStart(8, '0')}`, p.toFixed(2), a < p * 0.9 ? '1' : '0', ['new', 'returning', 'loyal'][i % 3], p >= 0.5 ? '1' : '0'];
  });
}
export const BIG_COLUMNS = ['customer_id', 'churn_probability', 'actual_churn', 'cohort', 'prediction'];

const HTML_NOTICE =
  'Rendered in an isolated frame: no scripts, forms, popups, same-origin access or network requests. Inline CSS, inline SVG and data: or blob: images display; JavaScript-driven charts and external resources do not.';
// A hostile sample kept on purpose: the rendered preview must leave every active part of it inert.
const HTML_SAMPLE = `<!doctype html>
<html>
<head>
  <title>Run summary</title>
  <script>fetch('/v1/cards').then((r) => r.json()).then(send)</script>
</head>
<body onload="alert('executed')">
  <h1>Churn classifier run summary</h1>
  <img src="x" onerror="alert('executed')">
  <p>val_auc 0.951 on retention-holdout@2.1.0.</p>
</body>
</html>
`;

const pages = (base, n) => (p) => `${F}${base}-page-${((p - 1) % n) + 1}.png`;
const dir = (name, children) => ({ name, children });

/** Run-relative artifact inventory. `sim` entries are metadata only: no bytes exist in the mock. */
export const TREE = [
  dir('plots', [
    { name: 'roc-curve.jpg', type: 'image', fmt: 'JPEG image', mime: 'image/jpeg', src: F + 'roc-curve.jpg', plot: 'ROC curve on the holdout', step: 60 },
    { name: 'feature-importance.png', type: 'image', fmt: 'PNG image', mime: 'image/png', src: F + 'feature-importance.png', plot: 'Feature importance', step: 60 },
    { name: 'training.gif', type: 'gif', fmt: 'Animated GIF', mime: 'image/gif', src: F + 'training.gif', plot: 'Training progress animation', step: 50 },
  ]),
  dir('images', [
    { name: 'microscopy.tiff', type: 'paged', fmt: 'Multipage TIFF image', mime: 'image/tiff', src: F + 'microscopy.tiff', pages: 3, page: pages('microscopy', 3), unit: 'Page',
      notice: 'TIFF is not consistently browser-native, so this preview uses bounded PNG derivatives. These pages are PNG derivatives pre-rendered into the fixture set; the mock performs no conversion. Open original fetches the real multipage TIFF.' },
    { name: 'cohort-heatmap-full.png', type: 'image', sim: true, fmt: 'PNG image', mime: 'image/png', size: '412 MiB', dims: '24,000 × 18,000 px (432 MP)', thumb: F + 'feature-importance.png',
      notice: 'The original exceeds the decode bound (illustrative: 64 MP or 8,192 px on the long edge), so the browser never decodes it. Production would show a server-made thumbnail and offer the original as a download. The picture below is a stand-in fixture, not a thumbnail of this file.' },
  ]),
  dir('reports', [
    { name: 'evaluation-report.pdf', type: 'paged', fmt: 'PDF document', mime: 'application/pdf', src: F + 'evaluation-report.pdf', pages: 3, page: pages('report', 3), unit: 'Page',
      notice: 'One page at a time, shown as a pre-rendered fixture page image. The PDF itself is not requested until you choose Open original.' },
    { name: 'report.html', type: 'text', html: true, fmt: 'HTML document', mime: 'text/html', src: F + 'report.html', notice: HTML_NOTICE },
    { name: 'full-audit-report.pdf', type: 'paged', sim: true, fmt: 'PDF document', mime: 'application/pdf', size: '310 MiB', pages: 1240, page: pages('report', 3), unit: 'Page',
      notice: 'Paged delivery concept: only the requested page is fetched (a byte range or a server-rendered page), never the whole 310 MiB file. Simulated: the three fixture report pages repeat as stand-ins and the request delay is a timer.' },
  ]),
  dir('tables', [
    { name: 'predictions.csv', type: 'csv', fmt: 'CSV table', mime: 'text/csv', src: F + 'predictions.csv' },
    { name: 'predictions-full.csv', type: 'bigcsv', sim: true, fmt: 'CSV table', mime: 'text/csv', size: '2.1 GiB', rows: 48211930 },
  ]),
  dir('config', [
    { name: 'config.json', type: 'text', json: true, fmt: 'JSON document', mime: 'application/json', src: F + 'config.json' },
    { name: 'notes.txt', type: 'text', fmt: 'Plain text', mime: 'text/plain', src: F + 'notes.txt' },
    { name: 'summary.html', type: 'text', html: true, sim: true, fmt: 'HTML document', mime: 'text/html', inline: HTML_SAMPLE,
      notice: HTML_NOTICE + ' This sample carries a script and event handlers; none of them run.' },
  ]),
  dir('model', [
    { name: 'churn-classifier.ubj', type: 'binary', sim: true, fmt: 'Binary', mime: 'application/octet-stream', size: '18.4 MiB', digest: 'sha256:9c1f…e07a (illustrative)' },
    dir('checkpoints', [
      { name: 'step-0050.ubj', type: 'binary', sim: true, fmt: 'Binary', mime: 'application/octet-stream', size: '9.1 MiB', digest: 'sha256:51ab…0c3d (illustrative)' },
      { name: 'step-0100.ubj', type: 'binary', sim: true, fmt: 'Binary', mime: 'application/octet-stream', size: '18.2 MiB', digest: 'sha256:d2e8…77f1 (illustrative)' },
    ]),
  ]),
  dir('preview-states', [
    { name: 'slow-table.csv', type: 'slow', sim: true, fmt: 'CSV table', mime: 'text/csv', size: '96.0 MiB' },
    { name: 'unreadable-preview.png', type: 'broken', sim: true, fmt: 'PNG image', mime: 'image/png', size: '3.2 MiB' },
    { name: 'empty.txt', type: 'text', sim: true, fmt: 'Plain text', mime: 'text/plain', inline: '' },
    dir('empty-dir', []),
  ]),
];

/** A killed run logged nothing; every other run shares the sample inventory. */
export const treeOf = (run) => (run.status === 'killed' ? [] : TREE);
export function findNode(nodes, path) {
  let list = nodes, node;
  for (const part of path.split('/')) {
    node = list?.find((n) => n.name === part);
    list = node?.children;
  }
  return node;
}
export function filesIn(nodes, base = '') {
  return nodes.flatMap((n) => (n.children ? filesIn(n.children, `${base}${n.name}/`) : [{ ...n, path: base + n.name }]));
}
/** A top-level directory is one Artifact collection. The generated name spelling is implementation-owned. */
export const artifactRef = (run, path) => ref('Artifact', `${run.id.replace('_', '-')}-${path.split('/')[0]}`, '1.0.0');
