import React, { useEffect, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom/client';
import '@fontsource/inter/400.css';
import '@fontsource/inter/500.css';
import '@fontsource/inter/600.css';
import '@fontsource/inter/700.css';
import '@fontsource/jetbrains-mono/400.css';
import '@fontsource/jetbrains-mono/500.css';
import 'wyrd-theme.css';
import './styles.css';
import {
  Activity, ArrowDown, ArrowUp, Columns3, Cpu, Database, FlaskConical, GitBranch, House, Layers, Moon, Settings,
  ShieldCheck, Sun,
} from 'lucide-react';
import {
  CardLink, Empty, LIVE, Num, Pager, Prefs, SearchBox, StatusPill, TENANT, cardKinds, curve, experiment, experimentPath,
  formatDuration, formatNumber, formatParam, formatShortTime, formatTime, metricNames, navigate, paramNames, rowKeys,
  runById, runPath, runs, statusLabel, useHash,
} from './lib.jsx';
import { RUN_TABS, RunPage } from './run.jsx';
import { ComparePage } from './compare.jsx';
import { Legend, MetricChart, Sparkline, Swatch } from './chart.jsx';

const MODE_KEY = 'wyrd-prototype-mode';
const COLUMNS_KEY = 'wyrd-prototype-hidden-columns';
const initialMode = localStorage.getItem(MODE_KEY) === 'dark' ? 'dark' : 'light';
document.documentElement.dataset.mode = initialMode;
if (!window.location.hash || window.location.hash === '#/') {
  window.history.replaceState(null, '', `#${experimentPath}`);
}

// ---------- shell ----------

function Mark() {
  return (
    <svg viewBox="0 0 100 100" width="24" height="24" aria-hidden="true" className="mark">
      <path d="M42 92 L30 92 L6 8 L22 8 Z" className="mark-wing" />
      <path d="M58 92 L70 92 L94 8 L78 8 Z" className="mark-wing" />
      <path d="M44 8 h12 v84 h-12 z" className="mark-spine" />
    </svg>
  );
}

const NAV = [
  [
    { label: 'Home', href: LIVE, icon: House },
    { label: 'Cards', href: `${LIVE}/cards`, icon: Layers },
    { label: 'Experiments', href: '#/experiments', icon: FlaskConical, local: true },
    { label: 'Repositories', href: `${LIVE}/repositories`, icon: GitBranch },
    { label: 'LLM Gateway', href: `${LIVE}/settings/gateway`, icon: Cpu },
  ],
  [
    { label: 'Observe', href: `${LIVE}/observe`, icon: Activity },
    { label: 'Verify', href: `${LIVE}/verify`, icon: ShieldCheck },
    { label: 'Query', href: `${LIVE}/query`, icon: Database },
  ],
];

function Sidebar() {
  return (
    <aside className="sidebar" aria-label="Primary">
      <a className="brand" href={LIVE} title="Wyrd">
        <Mark />
        <span className="label brand-word">Wyrd</span>
      </a>
      {NAV.map((group, i) => (
        <nav className="nav" key={i} aria-label={i ? 'Operate' : 'Destinations'}>
          {group.map(({ label, href, icon: Icon, local }) => (
            <a key={label} className="nav-item" href={href} title={label} aria-current={local ? 'page' : undefined}>
              <Icon size={17} aria-hidden="true" />
              <span className="label">{label}</span>
            </a>
          ))}
        </nav>
      ))}
      <div className="sidebar-foot">
        <a className="nav-item" href={`${LIVE}/settings`} title="Settings">
          <Settings size={17} aria-hidden="true" />
          <span className="label">Settings</span>
        </a>
        <div className="tenant label">
          <span className="muted">Tenant</span>
          <span className="mono">{TENANT}</span>
        </div>
      </div>
    </aside>
  );
}

function Topbar({ crumbs, mode, setMode, full, setFull }) {
  return (
    <header className="topbar">
      <nav className="crumbs" aria-label="Breadcrumb">
        <ol>
          {crumbs.map((c, i) => (
            <li key={i}>
              {c.href && i < crumbs.length - 1 ? <a href={c.href}>{c.label}</a> : <span aria-current="page">{c.label}</span>}
            </li>
          ))}
        </ol>
      </nav>
      <div className="topbar-actions">
        <button
          type="button"
          className="btn quiet"
          aria-pressed={full}
          onClick={() => setFull(!full)}
          title="Show every number at its full stored precision"
        >
          Full precision
        </button>
        <button
          type="button"
          className="icon-btn"
          onClick={() => setMode(mode === 'dark' ? 'light' : 'dark')}
          aria-label={`Switch to ${mode === 'dark' ? 'light' : 'dark'} mode`}
          title={`Switch to ${mode === 'dark' ? 'light' : 'dark'} mode`}
        >
          {mode === 'dark' ? <Sun size={17} /> : <Moon size={17} />}
        </button>
      </div>
    </header>
  );
}

// ---------- experiments inventory ----------

function countsByStatus(list) {
  const counts = new Map();
  for (const run of list) counts.set(run.status, (counts.get(run.status) ?? 0) + 1);
  return [...counts].map(([status, n]) => `${n} ${statusLabel(status).toLowerCase()}`).join(' · ');
}

function InventoryPage({ params }) {
  const q = params.get('q') ?? '';
  const entries = [{ ...experiment, runs, last: runs.at(-1) }];
  const rows = entries.filter((e) => e.name.toLowerCase().includes(q.trim().toLowerCase()));
  const open = () => navigate(experimentPath);
  return (
    <div className="page">
      <header className="page-head">
        <div>
          <h1>Experiments</h1>
          <p className="page-meta">
            <span>
              {entries.length} {entries.length === 1 ? 'Experiment' : 'Experiments'}
            </span>
          </p>
        </div>
      </header>
      <div className="toolbar">
        <SearchBox value={q} label="Search experiments" onChange={(v) => navigate('/experiments', { q: v }, { replace: true })} />
      </div>
      <div className="panel">
        <div className="table-scroll" role="region" aria-label="Experiments" tabIndex={0}>
          <table className="data">
            <thead>
              <tr>
                <th>Experiment</th>
                <th>Version</th>
                <th className="r">Runs</th>
                <th>Status</th>
                <th>Last Run started</th>
                <th>
                  <span className="sr-only">Card</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map((e) => (
                <tr key={e.uid} className="clickable" tabIndex={0} onClick={open} onKeyDown={rowKeys(open)}>
                  <td>
                    <span className="row-title">{e.name}</span>
                  </td>
                  <td className="mono">{e.version}</td>
                  <td className="r num">{e.runs.length}</td>
                  <td className="muted">{countsByStatus(e.runs)}</td>
                  <td className="mono" title={e.last?.startedAt}>
                    {e.last ? formatTime(e.last.start) : '—'}
                  </td>
                  <td className="r">
                    <CardLink card={e} label="View Card" />
                  </td>
                </tr>
              ))}
              {!rows.length && (
                <tr>
                  <td colSpan={6} className="empty-cell">
                    No experiments match “{q}”.
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}

// ---------- runs table ----------

// One step and value range per logged history, shared by every Run so a
// column of sparklines compares length and level row to row.
const HISTORY_DOMAINS = new Map();
for (const name of [...new Set(runs.flatMap((r) => Object.keys(r.history)))].sort()) {
  const points = runs.flatMap((r) => curve(r, name, 'step'));
  if (!points.length) continue;
  const xs = points.map((p) => p[0]);
  const ys = points.map((p) => p[1]);
  HISTORY_DOMAINS.set(name, [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)]);
}

function MetricCell({ run, name }) {
  const domain = HISTORY_DOMAINS.get(name);
  const points = domain ? curve(run, name, 'step') : [];
  return (
    <span className="metric-cell">
      <Num value={run.metrics[name]} />
      {points.length > 0 && (
        <Sparkline
          points={points}
          slot={run.slot}
          domain={domain}
          label={`${name} over ${points.length} steps, ${formatNumber(points[0][1])} to ${formatNumber(points.at(-1)[1])}`}
        />
      )}
    </span>
  );
}

const GROUPS = { run: 'Run', metrics: 'Metrics', params: 'Parameters', cards: 'Linked Cards' };
const COLUMNS = [
  {
    id: 'name', label: 'Run', group: 'run', always: true, value: (r) => r.name,
    cell: (r) => (
      <span className="run-name">
        <Swatch slot={r.slot} />
        <span className="row-title">{r.name}</span>
      </span>
    ),
  },
  { id: 'status', label: 'Status', group: 'run', value: (r) => r.status, cell: (r) => <StatusPill status={r.status} /> },
  {
    id: 'started', label: 'Started', group: 'run', value: (r) => r.start,
    cell: (r) => <span className="mono" title={r.startedAt}>{formatShortTime(r.start)}</span>,
  },
  {
    id: 'duration', label: 'Duration', group: 'run', numeric: true, value: (r) => (r.end == null ? undefined : r.end - r.start),
    cell: (r) => <span className="num">{formatDuration(r)}</span>,
  },
  { id: 'source', label: 'Source', group: 'run', value: (r) => r.source, cell: (r) => <span className="mono">{r.source}</span> },
  ...metricNames.map((m) => ({
    id: `metric.${m}`, label: m, mono: true, group: 'metrics', numeric: true, value: (r) => r.metrics[m],
    cell: (r) => <MetricCell run={r} name={m} />,
  })),
  ...paramNames.map((p) => ({
    id: `param.${p}`, label: p, mono: true, group: 'params', numeric: true, value: (r) => r.parameters[p],
    cell: (r) => <span className="num">{formatParam(r.parameters[p])}</span>,
  })),
  ...cardKinds.map((kind) => ({
    id: `card.${kind}`, label: kind, group: 'cards',
    value: (r) => r.cards.filter((c) => c.kind === kind).map((c) => `${c.name}@${c.version}`).join(','),
    cell: (r) => {
      const linked = r.cards.filter((c) => c.kind === kind);
      return linked.length ? (
        <span className="card-cell">{linked.map((c) => <CardLink key={c.uid} card={c} compact />)}</span>
      ) : (
        <span className="muted">—</span>
      );
    },
  })),
];
const DEFAULT_HIDDEN = COLUMNS
  .filter((c) => c.id === 'source' || c.group === 'cards' || c.group === 'params')
  .map((c) => c.id);
const RUN_SIZES = [2, 10, 25, 50];
const DEFAULTS = { q: '', status: '', sort: 'started', dir: 'desc', page: '1', size: '25' };

function compare(a, b) {
  if (a === b) return 0;
  if (a === undefined || a === '') return 1;
  if (b === undefined || b === '') return -1;
  return typeof a === 'number' && typeof b === 'number' ? a - b : String(a).localeCompare(String(b));
}

function ColumnPicker({ hidden, setHidden }) {
  const ref = useRef(null);
  useEffect(() => {
    const close = (e) => {
      if (ref.current?.open && !ref.current.contains(e.target)) ref.current.open = false;
    };
    document.addEventListener('pointerdown', close);
    return () => document.removeEventListener('pointerdown', close);
  }, []);
  const toggle = (id) => setHidden((h) => (h.includes(id) ? h.filter((x) => x !== id) : [...h, id]));
  const shown = COLUMNS.filter((c) => !c.always && !hidden.includes(c.id)).length;
  return (
    <details
      className="popover"
      ref={ref}
      onKeyDown={(e) => {
        if (e.key === 'Escape' && ref.current.open) {
          ref.current.open = false;
          ref.current.querySelector('summary').focus();
        }
      }}
    >
      <summary className="btn">
        <Columns3 size={16} aria-hidden="true" />
        Columns
        <span className="muted num">{shown}</span>
      </summary>
      <div className="popover-panel">
        {Object.entries(GROUPS).map(([group, title]) => (
          <fieldset key={group}>
            <legend>{title}</legend>
            {COLUMNS.filter((c) => c.group === group && !c.always).map((c) => (
              <label className="check" key={c.id}>
                <input type="checkbox" checked={!hidden.includes(c.id)} onChange={() => toggle(c.id)} />
                <span className={c.mono ? 'mono' : undefined}>{c.label}</span>
              </label>
            ))}
          </fieldset>
        ))}
        <button type="button" className="btn small" onClick={() => setHidden(DEFAULT_HIDDEN)}>
          Reset columns
        </button>
      </div>
    </details>
  );
}

function CurveCard({ name, rows, focus, xMax }) {
  const series = useMemo(
    () => rows.map((r) => ({ name: r.name, slot: r.slot, dim: focus != null && focus !== r.id, data: curve(r, name, 'step') })),
    [rows, name, focus],
  );
  return (
    <article className="chart-card">
      <header className="chart-head">
        <h3 className="metric-name">{name}</h3>
        <span className="chart-sub muted">by step</span>
      </header>
      <MetricChart
        series={series}
        xMax={xMax}
        height={155}
        group="runs"
        endLabels={rows.length <= 5}
        label={`${name} by step for ${rows.map((r) => r.name).join(', ')}`}
      />
    </article>
  );
}

/** The listed Runs' histories on one step axis; the focused row's Run stays in front. */
function RunCurves({ rows, focus }) {
  const names = [...HISTORY_DOMAINS.keys()].filter((m) => rows.some((r) => r.history[m]?.length));
  if (!names.length) return null;
  const xMax = Math.max(...rows.flatMap((r) => names.map((m) => r.history[m]?.at(-1)?.step ?? 0)));
  return (
    <section className="section" aria-label="Training curves">
      <div className="section-head">
        <h2>Training curves</h2>
        {rows.length > 5 ? (
          <Legend items={rows.map((r) => ({ key: r.id, label: r.name, slot: r.slot }))} />
        ) : (
          <span className="muted section-note">Hover or focus a row to bring its Run forward</span>
        )}
      </div>
      <div className="chart-grid trio">
        {names.map((m) => (
          <CurveCard key={m} name={m} rows={rows} focus={focus} xMax={xMax} />
        ))}
      </div>
    </section>
  );
}

function RunsPage({ params, selected, setSelected }) {
  const [focus, setFocus] = useState(null);
  const [hidden, setHidden] = useState(() => {
    try {
      const stored = JSON.parse(localStorage.getItem(COLUMNS_KEY));
      return Array.isArray(stored) ? stored : DEFAULT_HIDDEN;
    } catch {
      return DEFAULT_HIDDEN;
    }
  });
  useEffect(() => localStorage.setItem(COLUMNS_KEY, JSON.stringify(hidden)), [hidden]);

  const q = params.get('q') ?? '';
  const status = params.get('status') ?? '';
  const sortColumn = COLUMNS.find((c) => c.id === params.get('sort')) ?? COLUMNS.find((c) => c.id === 'started');
  const dir = params.get('dir') === 'asc' ? 'asc' : 'desc';
  const size = RUN_SIZES.includes(Number(params.get('size'))) ? Number(params.get('size')) : 25;
  const state = { q, status, sort: sortColumn.id, dir, page: params.get('page') ?? '1', size: String(size) };
  const update = (patch) => {
    const next = { ...state, page: '1', ...patch };
    for (const key of Object.keys(next)) if (String(next[key]) === DEFAULTS[key]) delete next[key];
    navigate(experimentPath, next, { replace: true });
  };

  const statuses = [...new Set(runs.map((r) => r.status))];
  const sorted = useMemo(() => {
    const needle = q.trim().toLowerCase();
    const rows = runs.filter(
      (r) => (!needle || r.name.toLowerCase().includes(needle) || r.id.startsWith(needle)) && (!status || r.status === status),
    );
    const sign = dir === 'asc' ? 1 : -1;
    return rows.sort((a, b) => compare(sortColumn.value(a), sortColumn.value(b)) * sign);
  }, [q, status, sortColumn, dir]);
  const pages = Math.max(1, Math.ceil(sorted.length / size));
  const page = Math.min(pages - 1, Math.max(0, Number(state.page) - 1 || 0));
  const visibleRows = useMemo(() => sorted.slice(page * size, page * size + size), [sorted, page, size]);

  const visible = COLUMNS.filter((c) => c.always || !hidden.includes(c.id));
  const groups = [];
  const groupStarts = new Set();
  for (const c of visible) {
    const last = groups.at(-1);
    if (last?.group === c.group) last.span += 1;
    else {
      if (groups.length) groupStarts.add(c.id);
      groups.push({ group: c.group, span: 1 });
    }
  }
  const cellClass = (c) => [c.numeric && 'r', groupStarts.has(c.id) && 'gs'].filter(Boolean).join(' ') || undefined;

  const sortBy = (c) =>
    update(c.id === sortColumn.id ? { dir: dir === 'asc' ? 'desc' : 'asc' } : { sort: c.id, dir: c.numeric || c.id === 'started' ? 'desc' : 'asc' });
  const toggle = (id) =>
    setSelected((sel) => (sel.includes(id) ? sel.filter((x) => x !== id) : sel.length >= 3 ? sel : [...sel, id]));
  const compareSelected = () => {
    const ids = selected.map((id) => runById.get(id)).filter(Boolean).sort((a, b) => a.slot - b.slot).map((r) => r.id);
    navigate(`${experimentPath}/compare`, { runs: ids.join(',') });
  };

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <h1>{experiment.name}</h1>
          <p className="page-meta">
            <span>Experiment</span>
            <span className="mono">{experiment.version}</span>
            <span>
              {runs.length} {runs.length === 1 ? 'Run' : 'Runs'}
            </span>
          </p>
        </div>
        <CardLink card={experiment} label="View Card" />
      </header>

      <div className="toolbar">
        <SearchBox value={q} label="Search Runs by name or ID" onChange={(v) => update({ q: v })} />
        <select className="input" value={status} onChange={(e) => update({ status: e.target.value })} aria-label="Filter by status">
          <option value="">All statuses</option>
          {statuses.map((s) => (
            <option key={s} value={s}>{statusLabel(s)}</option>
          ))}
        </select>
        <div className="spacer" />
        {selected.length > 0 && (
          <>
            <span className="muted">{selected.length} of 3 selected</span>
            <button type="button" className="btn quiet" onClick={() => setSelected([])}>
              Clear
            </button>
          </>
        )}
        <button
          type="button"
          className="btn primary"
          disabled={selected.length < 2}
          onClick={compareSelected}
          title={selected.length < 2 ? 'Select two or three Runs to compare' : undefined}
        >
          {selected.length >= 2 ? `Compare ${selected.length} Runs` : 'Compare'}
        </button>
        <ColumnPicker hidden={hidden} setHidden={setHidden} />
      </div>

      <div className="panel">
        <div className="table-scroll" role="region" aria-label="Runs" tabIndex={0}>
          <table className="data runs">
            <thead>
              <tr className="group-row">
                <th rowSpan={2} className="select-col">
                  <span className="sr-only">Compare</span>
                </th>
                {groups.map((g, i) => (
                  <th key={g.group} colSpan={g.span} className={i ? 'gs' : undefined}>
                    {i ? GROUPS[g.group] : ''}
                  </th>
                ))}
              </tr>
              <tr>
                {visible.map((c) => {
                  const active = c.id === sortColumn.id;
                  return (
                    <th key={c.id} className={cellClass(c)} aria-sort={active ? (dir === 'asc' ? 'ascending' : 'descending') : undefined}>
                      <button type="button" className={`sort-btn${c.mono ? ' mono' : ''}${active ? ' active' : ''}`} onClick={() => sortBy(c)}>
                        {c.label}
                        {active && (dir === 'asc' ? <ArrowUp size={13} aria-hidden="true" /> : <ArrowDown size={13} aria-hidden="true" />)}
                      </button>
                    </th>
                  );
                })}
              </tr>
            </thead>
            <tbody>
              {visibleRows.map((r) => {
                const isSelected = selected.includes(r.id);
                const open = () => navigate(runPath(r.id));
                return (
                  <tr
                    key={r.id}
                    className={`clickable${isSelected ? ' selected' : ''}`}
                    tabIndex={0}
                    onClick={open}
                    onKeyDown={rowKeys(open)}
                    onMouseEnter={() => setFocus(r.id)}
                    onMouseLeave={() => setFocus(null)}
                    onFocus={() => setFocus(r.id)}
                    onBlur={() => setFocus(null)}
                  >
                    <td className="select-col" onClick={(e) => e.stopPropagation()}>
                      <label className="hit" title={!isSelected && selected.length >= 3 ? 'Compare up to three Runs' : undefined}>
                        <input
                          type="checkbox"
                          checked={isSelected}
                          disabled={!isSelected && selected.length >= 3}
                          onChange={() => toggle(r.id)}
                          aria-label={`Select ${r.name} to compare`}
                        />
                      </label>
                    </td>
                    {visible.map((c) => (
                      <td key={c.id} className={cellClass(c)}>
                        {c.cell(r)}
                      </td>
                    ))}
                  </tr>
                );
              })}
              {!visibleRows.length && (
                <tr>
                  <td colSpan={visible.length + 1} className="empty-cell">
                    No Runs match these filters.
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
        <Pager
          label="Runs"
          page={page}
          size={size}
          total={sorted.length}
          sizes={RUN_SIZES}
          onPage={(p) => update({ page: String(p + 1) })}
          onSize={(s) => update({ size: String(s) })}
        />
      </div>

      {visibleRows.length > 0 && <RunCurves rows={visibleRows} focus={visibleRows.some((r) => r.id === focus) ? focus : null} />}
    </div>
  );
}

// ---------- routing ----------

function NotFound() {
  return (
    <div className="page">
      <Empty title="Nothing at this address">
        <a href="#/experiments">Go to Experiments</a>
      </Empty>
    </div>
  );
}

function resolve({ path, params }, selected, setSelected) {
  const seg = path.split('/').filter(Boolean).map(decodeURIComponent);
  if (!seg.length) seg.push('experiments', experiment.name);
  const inventory = { label: 'Experiments', href: '#/experiments' };
  const exp = { label: experiment.name, href: `#${experimentPath}` };
  if (seg[0] !== 'experiments') return { crumbs: [inventory], body: <NotFound /> };
  if (seg.length === 1) return { crumbs: [inventory], body: <InventoryPage params={params} /> };
  if (seg[1] !== experiment.name) return { crumbs: [inventory], body: <NotFound /> };
  if (seg.length === 2) {
    return { crumbs: [inventory, exp], body: <RunsPage params={params} selected={selected} setSelected={setSelected} /> };
  }
  if (seg[2] === 'compare' && seg.length === 3) {
    return { crumbs: [inventory, exp, { label: 'Compare' }], body: <ComparePage params={params} setSelected={setSelected} /> };
  }
  const run = seg[2] === 'runs' ? runById.get(seg[3]) : undefined;
  const tab = seg[4] ?? 'overview';
  if (!run || seg.length > 5 || !RUN_TABS.includes(tab)) return { crumbs: [inventory, exp], body: <NotFound /> };
  return {
    crumbs: [inventory, exp, { label: run.name }],
    body: <RunPage key={run.id} run={run} tab={tab} params={params} />,
  };
}

function App() {
  const [mode, setModeState] = useState(initialMode);
  const [full, setFull] = useState(false);
  const [selected, setSelected] = useState([]);
  const route = useHash();
  const main = useRef(null);
  const setMode = (next) => {
    document.documentElement.dataset.mode = next;
    localStorage.setItem(MODE_KEY, next);
    setModeState(next);
  };
  const view = resolve(route, selected, setSelected);
  const title = view.crumbs.at(-1).label;
  useEffect(() => {
    main.current?.scrollTo(0, 0);
  }, [route.path]);
  useEffect(() => {
    document.title = `${title} · Wyrd`;
  }, [title]);
  const prefs = useMemo(() => ({ mode, full }), [mode, full]);
  return (
    <Prefs.Provider value={prefs}>
      <div className="shell">
        <Sidebar />
        <div className="workspace" data-precision={full ? "full" : "compact"}>
          <Topbar crumbs={view.crumbs} mode={mode} setMode={setMode} full={full} setFull={setFull} />
          <main ref={main}>{view.body}</main>
        </div>
      </div>
    </Prefs.Provider>
  );
}

ReactDOM.createRoot(document.getElementById('root')).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
