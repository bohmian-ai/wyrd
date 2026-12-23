import React, {
  createContext, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore,
} from 'react';
import { Check, ChevronLeft, ChevronRight, Copy, ExternalLink, Search, X } from 'lucide-react';
import data from './data.json';

// Timestamps carry microseconds; trim to milliseconds so every engine parses them.
export const toMs = (iso) => Date.parse(String(iso).replace(/(\.\d{3})\d+/, '$1'));

export const TENANT = data.tenant;
export const LIVE = `http://127.0.0.1:3000/t/${encodeURIComponent(data.tenant)}`;
export const experiment = data.experiment;

// Runs in start order; `slot` is the Run's stable series style everywhere.
export const runs = data.runs
  .map((run) => ({ ...run, start: toMs(run.startedAt), end: run.endedAt ? toMs(run.endedAt) : null }))
  .sort((a, b) => a.start - b.start)
  .map((run, slot) => ({ ...run, slot }));
export const runById = new Map(runs.map((run) => [run.id, run]));

const keysOf = (pick) => [...new Set(runs.flatMap((run) => Object.keys(pick(run) ?? {})))].sort();
export const metricNames = keysOf((run) => run.metrics);
export const paramNames = keysOf((run) => run.parameters);
export const cardKinds = [...new Set(runs.flatMap((run) => run.cards.map((card) => card.kind)))].sort(
  (a, b) => (a === 'Model' ? -1 : b === 'Model' ? 1 : a.localeCompare(b)),
);

export const experimentPath = `/experiments/${encodeURIComponent(experiment.name)}`;
export const runPath = (id, tab) =>
  `${experimentPath}/runs/${encodeURIComponent(id)}${tab && tab !== 'overview' ? `/${tab}` : ''}`;

export function cardUrl({ kind, name, version, uid }) {
  return `${LIVE}/cards/detail?${new URLSearchParams({ kind, name, version, uid })}`;
}

/** Logged outputs of a Run, under the paths the export reads them from. */
export function artifactsOf(run) {
  const items = [];
  if (run.predictions) items.push({ path: 'predictions', kind: 'table', rows: run.predictions });
  if (run.plot) items.push({ path: 'plots/learning_curve.png', kind: 'image', src: run.plot });
  return items;
}

/** One metric's history as chart points on a step or elapsed-seconds axis. */
export function curve(run, name, x) {
  return (run.history[name] ?? []).map((p) => [x === 'elapsed' ? (toMs(p.timestamp) - run.start) / 1000 : p.step, p.value]);
}

// ---------- formatting (presentation only) ----------

const fixed4 = new Intl.NumberFormat(undefined, { minimumSignificantDigits: 4, maximumSignificantDigits: 4 });
const axis3 = new Intl.NumberFormat(undefined, { maximumSignificantDigits: 3 });

export function formatNumber(value, full) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return value == null ? '—' : String(value);
  if (full) return String(value);
  if (Number.isInteger(value)) return value.toLocaleString();
  return fixed4.format(value);
}
export const formatAxis = (value) => axis3.format(value);
export const formatParam = (value) =>
  value == null ? '—' : typeof value === 'number' && String(value).length > 12 ? fixed4.format(value) : String(value);
export const formatPercent = (value) => `${value.toFixed(1)}%`;

export function formatBytes(value) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let v = value;
  let i = 0;
  while (Math.abs(v) >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${i ? v.toFixed(1) : v} ${units[i]}`;
}

const longTime = new Intl.DateTimeFormat(undefined, {
  year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false,
});
const shortTime = new Intl.DateTimeFormat(undefined, {
  month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false,
});
const clock = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false });
const clockMs = new Intl.DateTimeFormat(undefined, {
  hour: '2-digit', minute: '2-digit', second: '2-digit', fractionalSecondDigits: 3, hour12: false,
});
export const formatTime = (ms) => longTime.format(ms);
export const formatShortTime = (ms) => shortTime.format(ms);
export const formatClock = (ms, withMs) => (withMs ? clockMs : clock).format(ms);

export function formatDuration(run) {
  if (run.end == null) return '—';
  const ms = run.end - run.start;
  if (ms < 1000) return `${ms} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(2)} s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${m}m ${Math.round(s % 60)}s` : `${Math.floor(m / 60)}h ${m % 60}m`;
}

export const escapeHtml = (s) =>
  String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);

// ---------- hash routing ----------

const subscribe = (cb) => {
  window.addEventListener('hashchange', cb);
  return () => window.removeEventListener('hashchange', cb);
};

export function useHash() {
  const hash = useSyncExternalStore(subscribe, () => window.location.hash);
  return useMemo(() => {
    const raw = hash.replace(/^#/, '');
    const i = raw.indexOf('?');
    return {
      path: (i < 0 ? raw : raw.slice(0, i)) || '/',
      params: new URLSearchParams(i < 0 ? '' : raw.slice(i + 1)),
    };
  }, [hash]);
}

export function href(path, params) {
  const entries = Object.entries(params ?? {}).filter(([, v]) => v !== undefined && v !== null && v !== '');
  const qs = new URLSearchParams(entries).toString();
  return `#${path}${qs ? `?${qs}` : ''}`;
}

export function navigate(path, params, { replace = false } = {}) {
  const next = href(path, params);
  if (replace) {
    window.history.replaceState(window.history.state, '', next);
    window.dispatchEvent(new HashChangeEvent('hashchange'));
  } else {
    window.location.hash = next;
  }
}

/** Enter or Space on a focused row opens it; keys from controls inside the row are theirs. */
export const rowKeys = (open) => (event) => {
  if (event.target !== event.currentTarget) return;
  if (event.key === 'Enter' || event.key === ' ') {
    event.preventDefault();
    open();
  }
};

// ---------- shared preferences ----------

export const Prefs = createContext({ mode: 'light', full: false });
export const usePrefs = () => useContext(Prefs);

// ---------- atoms ----------

export function Num({ value }) {
  const { full } = usePrefs();
  const missing = typeof value !== 'number';
  return (
    <span className={missing ? 'num muted' : 'num'} title={missing ? undefined : String(value)}>
      {formatNumber(value, full)}
    </span>
  );
}

const STATUS = {
  finished: ['✓', 'ok', 'Finished'],
  running: ['●', 'declare', 'Running'],
  failed: ['✕', 'danger', 'Failed'],
  killed: ['!', 'warn', 'Killed'],
};
export const statusLabel = (status) => STATUS[status]?.[2] ?? status;

export function StatusPill({ status }) {
  const [glyph, tone, label] = STATUS[status] ?? ['●', 'muted', status];
  return (
    <span className={`status status-${tone}`}>
      <span className="status-glyph" aria-hidden="true">{glyph}</span>
      {label}
    </span>
  );
}

export function CardLink({ card, compact, label }) {
  return (
    <a
      className={label ? 'btn' : 'card-link'}
      href={cardUrl(card)}
      target="_blank"
      rel="noreferrer"
      onClick={(e) => e.stopPropagation()}
      title={`Open ${card.kind} Card ${card.name} ${card.version} in Wyrd`}
    >
      {label ?? (
        <>
          {!compact && <span className="kind">{card.kind}</span>}
          <span className="card-name">{card.name}</span>
          <span className="mono muted">{card.version}</span>
        </>
      )}
      <ExternalLink size={13} aria-hidden="true" className="ext" />
    </a>
  );
}

export function CopyButton({ value, label }) {
  const [done, setDone] = useState(false);
  useEffect(() => {
    if (!done) return undefined;
    const t = setTimeout(() => setDone(false), 1500);
    return () => clearTimeout(t);
  }, [done]);
  if (!navigator.clipboard) return null;
  return (
    <button
      type="button"
      className="icon-btn small"
      onClick={(e) => {
        e.stopPropagation();
        navigator.clipboard.writeText(value).then(() => setDone(true));
      }}
      aria-label={done ? 'Copied' : `Copy ${label}`}
      title={done ? 'Copied' : `Copy ${label}`}
    >
      {done ? <Check size={14} className="copied" /> : <Copy size={14} />}
    </button>
  );
}

export function SearchBox({ value, onChange, label }) {
  return (
    <label className="search">
      <Search size={15} aria-hidden="true" />
      <input className="input" type="search" value={value} onChange={(e) => onChange(e.target.value)} placeholder={label} aria-label={label} />
    </label>
  );
}

export function Segmented({ value, options, onChange, label }) {
  return (
    <div className="seg" role="group" aria-label={label}>
      {options.map(([v, text]) => (
        <button key={v} type="button" aria-pressed={value === v} onClick={() => onChange(v)}>
          {text}
        </button>
      ))}
    </div>
  );
}

export function Pager({ page, size, total, sizes, onPage, onSize, label }) {
  const pages = Math.max(1, Math.ceil(total / size));
  const first = total ? page * size + 1 : 0;
  const last = Math.min(total, (page + 1) * size);
  return (
    <div className="pager" role="navigation" aria-label={`${label} pages`}>
      <span>
        {first}–{last} of {total.toLocaleString()}
      </span>
      <label className="pager-size">
        Rows
        <select className="input small" value={size} onChange={(e) => onSize(Number(e.target.value))}>
          {sizes.map((s) => (
            <option key={s} value={s}>{s}</option>
          ))}
        </select>
      </label>
      <div className="pager-steps">
        <button type="button" className="icon-btn" disabled={page === 0} onClick={() => onPage(page - 1)} aria-label="Previous page">
          <ChevronLeft size={16} />
        </button>
        <span className="num">
          {page + 1} / {pages}
        </span>
        <button type="button" className="icon-btn" disabled={page >= pages - 1} onClick={() => onPage(page + 1)} aria-label="Next page">
          <ChevronRight size={16} />
        </button>
      </div>
    </div>
  );
}

export function Dialog({ title, open, onClose, children }) {
  const ref = useRef(null);
  // Layout effect: the dialog is shown before child charts measure themselves.
  useLayoutEffect(() => {
    const dialog = ref.current;
    if (open && !dialog.open) dialog.showModal();
    else if (!open && dialog.open) dialog.close();
  }, [open]);
  return (
    <dialog
      ref={ref}
      className="dialog"
      aria-label={title}
      onClose={onClose}
      onClick={(e) => {
        if (e.target === ref.current) onClose();
      }}
    >
      {open && (
        <div className="dialog-body">
          <header className="dialog-head">
            <h2>{title}</h2>
            <button type="button" className="icon-btn" onClick={onClose} aria-label="Close">
              <X size={16} />
            </button>
          </header>
          {children}
        </div>
      )}
    </dialog>
  );
}

export function Empty({ title, children }) {
  return (
    <div className="empty">
      <p className="empty-title">{title}</p>
      {children && <div className="muted">{children}</div>}
    </div>
  );
}
