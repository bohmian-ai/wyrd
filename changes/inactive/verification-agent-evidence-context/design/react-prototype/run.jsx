import React, { useMemo, useState } from 'react';
import { ChevronRight, ExternalLink, ImageIcon, Maximize2, Table2 } from 'lucide-react';
import {
  CardLink, CopyButton, Dialog, Empty, Num, Pager, SearchBox, Segmented, StatusPill, artifactsOf, cardUrl, curve, experiment,
  experimentPath, formatBytes, formatClock, formatDuration, formatNumber, formatPercent, formatTime, href,
  navigate, runPath, runs, toMs, usePrefs,
} from './lib.jsx';
import { Chart, Legend, MetricChart, Swatch, lineOption } from './chart.jsx';

const TABS = [
  ['overview', 'Overview'],
  ['metrics', 'Metrics'],
  ['parameters', 'Parameters'],
  ['artifacts', 'Artifacts'],
  ['plots', 'Plots'],
  ['hardware', 'Hardware'],
  ['lineage', 'Lineage'],
];
export const RUN_TABS = TABS.map(([id]) => id);

const metricsOf = (run) => [...new Set([...Object.keys(run.metrics), ...Object.keys(run.history)])].sort();
const artifactHref = (run, path) => href(runPath(run.id, 'artifacts'), { file: path });

export function RunPage({ run, tab, params }) {
  const View = VIEWS[tab];
  return (
    <div className="page">
      <header className="page-head">
        <div>
          <h1>
            {run.name}
            <StatusPill status={run.status} />
          </h1>
          <p className="page-meta">
            <span>
              Run in <a href={`#${experimentPath}`}>{experiment.name}</a>
            </span>
            <span className="mono" title={run.startedAt}>{formatTime(run.start)}</span>
            <span className="mono">{formatDuration(run)}</span>
          </p>
        </div>
      </header>
      <nav className="tabs" aria-label="Run sections">
        {TABS.map(([id, label]) => (
          <a key={id} className="tab" href={`#${runPath(run.id, id)}`} aria-current={id === tab ? 'page' : undefined}>
            {label}
          </a>
        ))}
      </nav>
      <View run={run} params={params} />
    </div>
  );
}

// ---------- overview ----------

function ValueTable({ label, rows, value }) {
  return (
    <div className="panel">
      <table className="data compact">
        <thead>
          <tr>
            <th>{label}</th>
            <th className="r">Value</th>
          </tr>
        </thead>
        <tbody>
          {rows.map(([name, v]) => (
            <tr key={name}>
              <td className="mono">{name}</td>
              <td className="r">{value(v)}</td>
            </tr>
          ))}
          {!rows.length && (
            <tr>
              <td colSpan={2} className="empty-cell">None recorded.</td>
            </tr>
          )}
        </tbody>
      </table>
    </div>
  );
}

function ResultCurve({ run, name }) {
  const points = run.history[name] ?? [];
  const series = useMemo(() => [{ name: run.name, slot: 0, data: curve(run, name, 'step') }], [run, name]);
  return (
    <article className="chart-card result">
      <header className="chart-head">
        <div>
          <h3 className="metric-name">{name}</h3>
          <div className="result-value">
            <Num value={run.metrics[name]} />
          </div>
        </div>
        <span className="chart-sub muted">
          {points.length ? `Latest · ${points.length} ${points.length === 1 ? 'step' : 'steps'}` : 'Latest'}
        </span>
      </header>
      {points.length ? (
        <MetricChart series={series} height={168} label={`${name} by step`} />
      ) : (
        <p className="muted">No history recorded.</p>
      )}
    </article>
  );
}

function KeyValues({ rows, label, mono = true }) {
  return (
    <dl className="kv panel" aria-label={label}>
      {rows.map(([name, value]) => (
        <div key={name}>
          <dt className={mono ? 'mono' : undefined}>{name}</dt>
          <dd>{value}</dd>
        </div>
      ))}
      {!rows.length && <p className="muted kv-empty">None recorded.</p>}
    </dl>
  );
}

function Overview({ run }) {
  const outputs = artifactsOf(run);
  const curves = metricsOf(run).filter((name) => run.history[name]?.length);
  const scalars = Object.entries(run.metrics)
    .filter(([name]) => !curves.includes(name))
    .sort(([a], [b]) => a.localeCompare(b));
  const parameters = Object.entries(run.parameters).sort(([a], [b]) => a.localeCompare(b));
  return (
    <>
      <section className="section">
        <div className="section-head">
          <h2>Results</h2>
          <a href={`#${runPath(run.id, 'metrics')}`}>Metric history</a>
        </div>
        {curves.length > 0 && (
          <div className="chart-grid trio">
            {curves.map((name) => (
              <ResultCurve key={name} run={run} name={name} />
            ))}
          </div>
        )}
        {scalars.length > 0 && (
          <dl className="scalars panel" aria-label="Metrics without history">
            {scalars.map(([name, v]) => (
              <div key={name}>
                <dt className="mono">{name}</dt>
                <dd><Num value={v} /></dd>
              </div>
            ))}
          </dl>
        )}
        {!curves.length && !scalars.length && <Empty title="No metrics were logged for this Run." />}
      </section>

      <div className="overview-grid">
        <section className="section">
          <div className="section-head">
            <h2>Parameters <span className="muted num">{parameters.length}</span></h2>
            <a href={`#${runPath(run.id, 'parameters')}`}>Search</a>
          </div>
          <KeyValues
            label="Parameters"
            rows={parameters.map(([name, v]) => [name, <span className="num break">{String(v)}</span>])}
          />
        </section>

        <section className="section">
          <div className="section-head">
            <h2>Linked Cards</h2>
            <a href={`#${runPath(run.id, 'lineage')}`}>Lineage</a>
          </div>
          <ul className="link-list panel">
            {run.cards.map((card) => (
              <li key={card.uid} className="stacked">
                <CardLink card={card} />
              </li>
            ))}
            {!run.cards.length && <li className="muted">No Cards linked.</li>}
          </ul>
          <h2 className="subhead">Outputs</h2>
          <ul className="link-list panel">
            {outputs.map((a) => (
              <li key={a.path}>
                <a className="output-link" href={artifactHref(run, a.path)}>
                  {a.kind === 'table' ? <Table2 size={15} aria-hidden="true" /> : <ImageIcon size={15} aria-hidden="true" />}
                  <span className="mono">{a.path}</span>
                </a>
                <span className="muted">{a.kind === 'table' ? `${a.rows.length.toLocaleString()} rows` : 'Image'}</span>
              </li>
            ))}
            {!outputs.length && <li className="muted">No outputs logged.</li>}
          </ul>
        </section>

        <section className="section">
          <h2>Run</h2>
          <KeyValues
            label="Run details"
            mono={false}
            rows={[
              ['Run ID', (
                <span className="id-value">
                  <span className="mono break">{run.id}</span>
                  <CopyButton value={run.id} label="Run ID" />
                </span>
              )],
              ['Ended', <span className="mono" title={run.endedAt ?? undefined}>{run.end == null ? '—' : formatTime(run.end)}</span>],
              ['Source', <span className="mono break">{run.source}</span>],
              ['Experiment version', <span className="mono">{experiment.version}</span>],
            ]}
          />
        </section>
      </div>
    </>
  );
}

// ---------- metrics ----------

function HistoryTable({ run, points, tall }) {
  return (
    <div className={`table-scroll history${tall ? ' tall' : ''}`} role="region" aria-label="Metric history" tabIndex={0}>
      <table className="data compact sticky">
        <thead>
          <tr>
            <th className="r">Step</th>
            <th className="r">Value</th>
            <th>Timestamp</th>
            <th className="r">Elapsed</th>
          </tr>
        </thead>
        <tbody>
          {points.map((p, i) => {
            const at = toMs(p.timestamp);
            return (
              <tr key={i}>
                <td className="r num">{p.step}</td>
                <td className="r"><Num value={p.value} /></td>
                <td className="mono" title={p.timestamp}>{formatClock(at, true)}</td>
                <td className="r num">{((at - run.start) / 1000).toFixed(3)} s</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

const X_OPTIONS = [
  ['step', 'Step'],
  ['elapsed', 'Elapsed time'],
];

function MetricCard({ run, name, x, onExpand }) {
  const [view, setView] = useState('chart');
  const points = run.history[name] ?? [];
  const series = useMemo(() => [{ name: run.name, slot: 0, data: curve(run, name, x) }], [run, name, x]);
  return (
    <article className="chart-card">
      <header className="chart-head">
        <div>
          <h3 className="metric-name">{name}</h3>
          <div className="chart-sub">
            <span className="muted">Latest</span> <Num value={run.metrics[name]} />
            <span className="muted"> · {points.length} {points.length === 1 ? 'step' : 'steps'}</span>
          </div>
        </div>
        <div className="chart-actions">
          <Segmented value={view} options={[['chart', 'Chart'], ['table', 'Table']]} onChange={setView} label={`${name} view`} />
          <button type="button" className="icon-btn" onClick={onExpand} aria-label={`Expand ${name}`} title="Expand">
            <Maximize2 size={15} />
          </button>
        </div>
      </header>
      {!points.length ? (
        <p className="muted">No history recorded.</p>
      ) : view === 'chart' ? (
        <MetricChart series={series} x={x} height={240} label={`${name} by ${x}`} />
      ) : (
        <HistoryTable run={run} points={points} />
      )}
    </article>
  );
}

function ExpandedMetric({ run, name, x }) {
  const series = useMemo(() => [{ name: run.name, slot: 0, data: curve(run, name, x) }], [run, name, x]);
  return (
    <>
      <MetricChart series={series} x={x} height={420} label={`${name} by ${x}`} />
      <HistoryTable run={run} points={run.history[name] ?? []} tall />
    </>
  );
}

function MetricsTab({ run, params }) {
  const x = params.get('x') === 'elapsed' ? 'elapsed' : 'step';
  const [open, setOpen] = useState(null);
  const names = metricsOf(run);
  if (!names.length) return <Empty title="No metrics were logged for this Run." />;
  return (
    <>
      <div className="toolbar">
        <span className="muted">X axis</span>
        <Segmented
          value={x}
          options={X_OPTIONS}
          label="X axis"
          onChange={(v) => navigate(runPath(run.id, 'metrics'), v === 'step' ? {} : { x: v }, { replace: true })}
        />
      </div>
      <div className="chart-grid wide">
        {names.map((name) => (
          <MetricCard key={name} run={run} name={name} x={x} onExpand={() => setOpen(name)} />
        ))}
      </div>
      <Dialog title={open ?? ''} open={open != null} onClose={() => setOpen(null)}>
        {open != null && <ExpandedMetric run={run} name={open} x={x} />}
      </Dialog>
    </>
  );
}

// ---------- parameters ----------

function ParametersTab({ run }) {
  const [q, setQ] = useState('');
  const rows = Object.entries(run.parameters)
    .sort(([a], [b]) => a.localeCompare(b))
    .filter(([name]) => name.toLowerCase().includes(q.trim().toLowerCase()));
  return (
    <>
      <div className="toolbar">
        <SearchBox value={q} onChange={setQ} label="Search parameters" />
      </div>
      <div className="narrow">
        <ValueTable label="Parameter" rows={rows} value={(v) => <span className="num">{String(v)}</span>} />
      </div>
    </>
  );
}

// ---------- artifacts ----------

const PREVIEW_SIZES = [25, 50, 100];

function cellValue(v) {
  if (typeof v === 'boolean') return <span className="mono">{String(v)}</span>;
  if (typeof v === 'number') return Number.isInteger(v) ? <span className="num">{v}</span> : <Num value={v} />;
  return <span className="mono">{v == null ? '—' : String(v)}</span>;
}

function TablePreview({ item }) {
  const [page, setPage] = useState(0);
  const [size, setSize] = useState(50);
  const { rows } = item;
  const columns = rows.length ? Object.keys(rows[0]) : [];
  const numeric = new Set(columns.filter((c) => typeof rows[0][c] === 'number'));
  const slice = rows.slice(page * size, page * size + size);
  return (
    <div className="preview">
      <div className="preview-head">
        <h2 className="mono">{item.path}</h2>
        <span className="muted">
          Table · {rows.length.toLocaleString()} rows · {columns.length} columns
        </span>
      </div>
      <div className="panel">
        <div className="table-scroll" role="region" aria-label={`${item.path} rows`} tabIndex={0}>
          <table className="data compact">
            <thead>
              <tr>
                <th className="r muted">#</th>
                {columns.map((c) => (
                  <th key={c} className={numeric.has(c) ? 'r mono' : 'mono'}>{c}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {slice.map((row, i) => (
                <tr key={page * size + i}>
                  <td className="r num muted">{page * size + i + 1}</td>
                  {columns.map((c) => (
                    <td key={c} className={numeric.has(c) ? 'r' : undefined}>{cellValue(row[c])}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <Pager
          label={item.path}
          page={page}
          size={size}
          total={rows.length}
          sizes={PREVIEW_SIZES}
          onPage={setPage}
          onSize={(s) => {
            setSize(s);
            setPage(0);
          }}
        />
      </div>
    </div>
  );
}

function ImagePreview({ item }) {
  const [dims, setDims] = useState(null);
  const mime = item.src.slice(5, item.src.indexOf(';'));
  return (
    <div className="preview">
      <div className="preview-head">
        <h2 className="mono">{item.path}</h2>
        <span className="muted">
          {mime}
          {dims && ` · ${dims[0]} × ${dims[1]} px`}
        </span>
      </div>
      <figure className="figure panel">
        <img src={item.src} alt={item.path} onLoad={(e) => setDims([e.currentTarget.naturalWidth, e.currentTarget.naturalHeight])} />
      </figure>
    </div>
  );
}

function ArtifactsTab({ run, params }) {
  const items = artifactsOf(run);
  if (!items.length) return <Empty title="No artifacts were logged for this Run." />;
  const current = items.find((a) => a.path === params.get('file')) ?? items[0];
  return (
    <div className="artifacts">
      <nav className="file-list panel" aria-label="Artifacts">
        {items.map((a) => (
          <a
            key={a.path}
            className="file"
            href={artifactHref(run, a.path)}
            aria-current={a === current ? 'true' : undefined}
            onClick={(e) => {
              e.preventDefault();
              navigate(runPath(run.id, 'artifacts'), { file: a.path }, { replace: true });
            }}
          >
            {a.kind === 'table' ? <Table2 size={16} aria-hidden="true" /> : <ImageIcon size={16} aria-hidden="true" />}
            <span className="file-name">
              <span className="mono">{a.path}</span>
              <span className="muted">{a.kind === 'table' ? `${a.rows.length.toLocaleString()} rows` : 'Image'}</span>
            </span>
          </a>
        ))}
      </nav>
      {current.kind === 'table' ? <TablePreview key={`${run.id}:${current.path}`} item={current} /> : <ImagePreview key={current.path} item={current} />}
    </div>
  );
}

// ---------- plots ----------

function PlotsTab({ run }) {
  const [open, setOpen] = useState(null);
  const plots = artifactsOf(run).filter((a) => a.kind === 'image');
  if (!plots.length) return <Empty title="No plots were logged for this Run." />;
  return (
    <>
      <div className="plot-grid">
        {plots.map((p) => (
          <figure key={p.path} className="plot panel">
            <button type="button" className="plot-open" onClick={() => setOpen(p)} aria-label={`Expand ${p.path}`}>
              <img src={p.src} alt={p.path} />
            </button>
            <figcaption>
              <span className="mono">{p.path}</span>
              <button type="button" className="icon-btn" onClick={() => setOpen(p)} aria-label={`Expand ${p.path}`} title="Expand">
                <Maximize2 size={15} />
              </button>
            </figcaption>
          </figure>
        ))}
      </div>
      <Dialog title={open?.path ?? ''} open={open != null} onClose={() => setOpen(null)}>
        {open && (
          <figure className="figure">
            <img src={open.src} alt={open.path} />
          </figure>
        )}
      </Dialog>
    </>
  );
}

// ---------- hardware ----------

const HW = {
  'cpu.cpu_percent_utilization': ['CPU utilization', 'percent'],
  'memory.used_percent_memory': ['Memory utilization', 'percent'],
  'memory.used_memory': ['Memory used', 'bytes'],
  'memory.available_memory': ['Memory available', 'bytes'],
  'process.resident_memory': ['Process resident memory', 'bytes'],
  'process.disk_read_bytes': ['Process disk read', 'bytes'],
  'process.disk_written_bytes': ['Process disk written', 'bytes'],
  'network.bytes_recv': ['Network received', 'bytes'],
  'network.bytes_sent': ['Network sent', 'bytes'],
  'memory.free_memory': ['Memory free', 'bytes'],
  'memory.total_memory': ['Memory total', 'bytes'],
};
const HW_ORDER = Object.keys(HW);
const MEMORY_SERIES = ['memory.used_memory', 'memory.available_memory', 'process.resident_memory'];
const unitOf = (name) => HW[name]?.[1] ?? (/percent/.test(name) ? 'percent' : /bytes|memory/.test(name) ? 'bytes' : 'number');

function formatUnit(v, unit, full) {
  if (full) return unit === 'percent' ? `${v}%` : unit === 'bytes' ? `${v.toLocaleString()} B` : String(v);
  return unit === 'percent' ? formatPercent(v) : unit === 'bytes' ? formatBytes(v) : formatNumber(v);
}

function hardwareModel(hardware) {
  const points = (samples) => samples.map((s) => [toMs(s.timestamp), s.value]).sort((a, b) => a[0] - b[0]);
  const aggregate = [];
  const cores = [];
  const nets = new Map();
  for (const [name, samples] of Object.entries(hardware ?? {})) {
    const data = points(samples);
    let m = name.match(/^cpu\.cpu_percent_per_core\.cpu(\d+)$/);
    if (m) {
      cores.push({ name, label: `cpu${m[1]}`, index: Number(m[1]), data });
      continue;
    }
    m = name.match(/^network\.(bytes_recv|bytes_sent)\.(.+)$/);
    if (m) {
      const row = nets.get(m[2]) ?? { iface: m[2] };
      row[m[1]] = data;
      nets.set(m[2], row);
      continue;
    }
    aggregate.push({ name, label: HW[name]?.[0] ?? name, unit: unitOf(name), data });
  }
  const rank = (n) => (HW_ORDER.includes(n) ? HW_ORDER.indexOf(n) : HW_ORDER.length);
  aggregate.sort((a, b) => rank(a.name) - rank(b.name) || a.name.localeCompare(b.name));
  cores.sort((a, b) => a.index - b.index);
  const slotted = (list) => list.map((item, slot) => ({ ...item, slot }));
  return {
    aggregate,
    percent: slotted(aggregate.filter((a) => a.unit === 'percent')),
    memory: slotted(aggregate.filter((a) => MEMORY_SERIES.includes(a.name))),
    cores,
    nets: [...nets.values()].sort((a, b) => a.iface.localeCompare(b.iface)),
  };
}

function sampleNote(data) {
  const last = data.at(-1);
  if (!last) return 'No samples';
  return `${data.length === 1 ? '1 sample' : `Latest of ${data.length}`} · ${formatClock(last[0], true)}`;
}

// Below this many samples per series a line would imply a trend the samples
// cannot show, so hardware reads as a table of the samples instead.
const MIN_TRACE_SAMPLES = 3;

/** Every sample of each measurement, one column per sample in time order. */
function SampleTable({ items, label }) {
  const { full } = usePrefs();
  const columns = Math.max(0, ...items.map((it) => it.data.length));
  const heads = Array.from({ length: columns }, (_, i) => items.find((it) => it.data[i])?.data[i][0]);
  return (
    <div className="table-scroll" role="region" aria-label={label} tabIndex={0}>
      <table className="data compact">
        <thead>
          <tr>
            <th>Measurement</th>
            {heads.map((at, i) => (
              <th key={i} className="r">
                Sample {i + 1} <span className="mono th-note">{at == null ? '' : formatClock(at, true)}</span>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {items.map((it) => (
            <tr key={it.name}>
              <td title={it.name}>{it.label}</td>
              {heads.map((_, i) => {
                const s = it.data[i];
                return (
                  <td key={i} className="r num" title={s ? `${s[1]} at ${formatClock(s[0], true)}` : undefined}>
                    {s ? formatUnit(s[1], it.unit, full) : '—'}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function Meter({ value }) {
  return (
    <span className="bar" aria-hidden="true">
      <span style={{ width: `${Math.min(100, Math.max(0, value ?? 0))}%` }} />
    </span>
  );
}

function HwChart({ items, unit, height = 240, label }) {
  const { mode, full } = usePrefs();
  const option = useMemo(
    () =>
      lineOption({
        x: 'time',
        series: items.map((it) => ({ name: it.label, slot: it.slot, data: it.data })),
        format: (v) => formatUnit(v, unit, full),
        axisFormat: (v) => formatUnit(v, unit, false),
        yMin: unit === 'percent' ? 0 : undefined,
        yMax: unit === 'percent' ? 100 : undefined,
      }),
    // `mode` is a dependency so a theme switch re-reads the token colours.
    [items, unit, mode, full],
  );
  return <Chart option={option} height={height} label={label} />;
}

function Tile({ item }) {
  const { full } = usePrefs();
  const last = item.data.at(-1);
  return (
    <div className="tile panel">
      <div className="tile-label">{item.label}</div>
      <div className="tile-value num" title={last ? String(last[1]) : undefined}>
        {last ? formatUnit(last[1], item.unit, full) : '—'}
      </div>
      {item.unit === 'percent' && <Meter value={last?.[1]} />}
      <div className="tile-foot">{sampleNote(item.data)}</div>
    </div>
  );
}

function Cores({ cores, trace }) {
  const { full } = usePrefs();
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState('');
  const [picked, setPicked] = useState([]);
  const toggle = (name) => setPicked((p) => (p.includes(name) ? p.filter((n) => n !== name) : [...p, name]));
  const chosen = useMemo(
    () => picked.map((name, slot) => ({ ...cores.find((c) => c.name === name), unit: 'percent', slot })),
    [picked, cores],
  );
  const busiest = cores.reduce((top, c) => {
    const v = c.data.at(-1)?.[1];
    return v != null && (top == null || v > top.v) ? { label: c.label, v } : top;
  }, null);
  return (
    <section className="section">
      <button type="button" className="disclosure" aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronRight size={16} className="chev" aria-hidden="true" />
        <h2>CPU cores</h2>
        <span className="muted num">{cores.length}</span>
        {busiest && (
          <span className="muted disclosure-note">
            Busiest at latest sample <span className="mono">{busiest.label}</span>{' '}
            <span className="num">{formatUnit(busiest.v, 'percent', full)}</span>
          </span>
        )}
      </button>
      {open && (
        <div className="panel cores-panel">
          <div className="toolbar">
            <SearchBox value={filter} label="Filter CPU cores" onChange={setFilter} />
            <span className="muted">
              {picked.length ? `${picked.length} selected` : `Select cores to ${trace ? 'plot them' : 'list their samples'}`}
            </span>
            <div className="spacer" />
            <button type="button" className="btn small" onClick={() => setPicked(cores.map((c) => c.name))} disabled={picked.length === cores.length}>
              Select all
            </button>
            <button type="button" className="btn small" onClick={() => setPicked([])} disabled={!picked.length}>
              Clear
            </button>
          </div>
          {chosen.length > 0 &&
            (trace ? (
              <HwChart items={chosen} unit="percent" label="Selected CPU core utilization" />
            ) : (
              <div className="panel">
                <SampleTable items={chosen} label="Selected CPU core samples" />
              </div>
            ))}
          <div className="core-grid">
            {cores.filter((c) => c.label.includes(filter.toLowerCase().trim())).map((c) => {
              const v = c.data.at(-1)?.[1];
              const slot = picked.indexOf(c.name);
              return (
                <button key={c.name} type="button" className="core" aria-pressed={slot >= 0} onClick={() => toggle(c.name)} title={`${c.name} · ${sampleNote(c.data)}`}>
                  <span className="core-top">
                    <span className="mono muted">{c.label}</span>
                    {slot >= 0 && <Swatch slot={slot} />}
                  </span>
                  <span className="num core-value">{v == null ? '—' : formatUnit(v, 'percent', full)}</span>
                  <Meter value={v} />
                </button>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}

function HardwareTab({ run }) {
  const { full } = usePrefs();
  const hw = useMemo(() => hardwareModel(run.hardware), [run]);
  if (!hw.aggregate.length && !hw.cores.length) return <Empty title="No hardware samples were recorded for this Run." />;
  const samples = Math.max(0, ...[...hw.aggregate, ...hw.cores].map((s) => s.data.length));
  const trace = samples >= MIN_TRACE_SAMPLES;
  const lastAt = Math.max(...[...hw.aggregate, ...hw.cores].flatMap((s) => s.data.map((p) => p[0])));
  return (
    <>
      <section className="section">
        <div className="section-head">
          <h2>System</h2>
          <span className="muted section-note">
            {samples === 1 ? '1 sample' : `Up to ${samples} samples per measurement`}
            {Number.isFinite(lastAt) && (
              <>
                {' '}· last at <span className="mono">{formatClock(lastAt, true)}</span>
              </>
            )}
          </span>
        </div>
        <div className="tiles">
          {hw.aggregate.slice(0, 4).map((item) => (
            <Tile key={item.name} item={item} />
          ))}
        </div>
      </section>
      {hw.cores.length > 0 && <Cores cores={hw.cores} trace={trace} />}
      {!trace && hw.aggregate.length > 0 && (
        <section className="section">
          <h2>Samples</h2>
          <div className="panel">
            <SampleTable items={hw.aggregate} label="Hardware samples" />
          </div>
        </section>
      )}
      {trace && (
        <div className="cols">
          {hw.percent.length > 0 && (
            <section className="section">
              <div className="section-head">
                <h2>Utilization</h2>
                <Legend items={hw.percent} />
              </div>
              <div className="panel chart-panel">
                <HwChart items={hw.percent} unit="percent" label="CPU and memory utilization over time" />
              </div>
            </section>
          )}
          {hw.memory.length > 0 && (
            <section className="section">
              <div className="section-head">
                <h2>Memory</h2>
                <Legend items={hw.memory} />
              </div>
              <div className="panel chart-panel">
                <HwChart items={hw.memory} unit="bytes" label="Memory over time" />
              </div>
            </section>
          )}
        </div>
      )}
      {trace && hw.aggregate.length > 4 && (
        <details className="more-samples">
          <summary>Additional measurements ({hw.aggregate.length - 4})</summary>
          <div className="tiles">
            {hw.aggregate.slice(4).map((item) => <Tile key={item.name} item={item} />)}
          </div>
        </details>
      )}
      {hw.nets.length > 0 && (
        <section className="section">
          <h2>Network interfaces</h2>
          <div className="panel narrow">
            <table className="data">
              <thead>
                <tr>
                  <th>Interface</th>
                  <th className="r">Received</th>
                  <th className="r">Sent</th>
                </tr>
              </thead>
              <tbody>
                {hw.nets.map((n) => (
                  <tr key={n.iface}>
                    <td className="mono">{n.iface}</td>
                    {['bytes_recv', 'bytes_sent'].map((k) => {
                      const last = n[k]?.at(-1);
                      return (
                        <td key={k} className="r num" title={last ? String(last[1]) : undefined}>
                          {last ? formatUnit(last[1], 'bytes', full) : '—'}
                        </td>
                      );
                    })}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
    </>
  );
}

// ---------- lineage ----------

function Node({ kind, title, sub, link, external, current, side }) {
  const body = (
    <>
      <span className="node-kind">{kind}</span>
      <span className="node-title">
        <span className="node-name">{title}</span>
        {sub && <span className="mono muted">{sub}</span>}
      </span>
      {external && <ExternalLink size={13} className="node-ext" aria-hidden="true" />}
    </>
  );
  const cls = `node ${side}${current ? ' current' : ''}`;
  return link ? (
    <a className={cls} href={link} target={external ? '_blank' : undefined} rel={external ? 'noreferrer' : undefined}>
      {body}
    </a>
  ) : (
    <div className={cls} aria-current="true">{body}</div>
  );
}

function LineageTab({ run }) {
  const right = [
    ...run.cards.map((c) => ({ key: c.uid, kind: `${c.kind} Card`, title: c.name, sub: c.version, link: cardUrl(c), external: true })),
    ...artifactsOf(run).map((a) => ({
      key: a.path,
      kind: a.kind === 'table' ? 'Output table' : 'Output file',
      title: a.path,
      sub: a.kind === 'table' ? `${a.rows.length.toLocaleString()} rows` : undefined,
      link: artifactHref(run, a.path),
    })),
  ];
  const shared = run.cards.map((card) => ({
    card,
    others: runs.filter((r) => r.id !== run.id && r.cards.some((c) => c.uid === card.uid)),
  }));
  return (
    <>
      <div className="panel lineage-panel">
        <div className="lineage">
          <div className="lin-head">Experiment</div>
          <div className="lin-head">Run</div>
          <div className="lin-head">Linked Cards and outputs</div>
          <div className="lin-col">
            <Node side="out" kind="Experiment Card" title={experiment.name} sub={experiment.version} link={cardUrl(experiment)} external />
          </div>
          <div className="lin-col">
            <Node side={right.length ? 'in out' : 'in'} kind="Run" title={run.name} current />
          </div>
          <div className={`lin-col${right.length > 1 ? ' fan' : ''}`}>
            {right.map(({ key, ...n }) => (
              <Node key={key} side="in" {...n} />
            ))}
            {!right.length && <span className="muted">Nothing linked.</span>}
          </div>
        </div>
      </div>
      {shared.length > 0 && (
        <section className="section">
          <h2>Shared Cards</h2>
          <ul className="link-list panel">
            {shared.map(({ card, others }) => (
              <li key={card.uid}>
                <CardLink card={card} />
                {others.length ? (
                  <span className="muted">
                    also linked to{' '}
                    {others.map((o, i) => (
                      <React.Fragment key={o.id}>
                        {i > 0 && ', '}
                        <a href={`#${runPath(o.id, 'lineage')}`}>{o.name}</a>
                      </React.Fragment>
                    ))}
                  </span>
                ) : (
                  <span className="muted">linked only to this Run</span>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}
    </>
  );
}

const VIEWS = {
  overview: Overview,
  metrics: MetricsTab,
  parameters: ParametersTab,
  artifacts: ArtifactsTab,
  plots: PlotsTab,
  hardware: HardwareTab,
  lineage: LineageTab,
};
