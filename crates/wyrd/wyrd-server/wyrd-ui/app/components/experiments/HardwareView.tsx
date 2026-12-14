/**
 * The selected Run's producer hardware: one bounded page of recorded samples
 * per chart group with each series' scope and unit, and the measurements the
 * producer reported unavailable. A Run without hardware recording shows
 * absence, never zero; an unavailable instant is a gap. Later samples are
 * read only when the reader asks for the next page.
 */
import { ChevronRight } from 'lucide-react';
import { useState } from 'react';
import type { QueryResult } from 'wyrd-ai-ui/contract';
import { hardwareAfter, type HardwareAfter } from 'wyrd-ai-ui/loaders';
import type { CardTypes } from 'wyrd-ai';
import { cn } from '~/components/ui/primitives';
import { hardwareSeries, type HardwareSeries } from '~/lib/experiment-host';
import { LineChart } from './LineChart';
import { runName } from './metrics';
import { duration, Loading, ProblemState, utc } from './parts';
import type { RunContext, ViewProps } from './types';
import { outcome, useReads } from './useReads';

export interface HardwareViewProps extends ViewProps {
  readonly context: RunContext<CardTypes.RunRecord>;
}

const TITLES: Record<HardwareSeries['group'], string> = { cpu: 'CPU utilization', memory: 'Memory', network: 'Network', disk: 'Disk I/O', other: 'Other measurements' };
/** How a recorded unit is drawn: byte quantities in MiB, display scaling only. */
const UNITS: Record<HardwareSeries['unit'], { readonly text: string; readonly scale: number }> = {
  percent: { text: '%', scale: 1 },
  bytes: { text: 'MiB', scale: 2 ** -20 },
  'bytes per interval': { text: 'MiB per sample interval', scale: 2 ** -20 },
  '': { text: 'as recorded', scale: 1 },
};

export function HardwareView({ context, experiment, executor, refresh }: HardwareViewProps) {
  const { run } = context;
  const recording = run.hardware;
  /** Continuations of the pages read before this one; the last names this page. */
  const [afters, setAfters] = useState<HardwareAfter[]>([]);
  const after = afters[afters.length - 1];
  const answer = useReads(executor, recording.enabled ? [{ read: 'hardware', experiment_uid: experiment.uid, run_id: run.run_id, ...(after ? { after } : {}) }] : undefined, refresh);
  const page = answer.state === 'ready' ? outcome<QueryResult>(answer.data[0]) : answer;
  const limitations = recording.limitations ?? [];

  return (
    <section className="panel" aria-labelledby="hw-h">
      <header className="panel-bar">
        <h2 id="hw-h" className="ph">
          Producer hardware
        </h2>
        <span className="muted small">measures the machine and process that ran the experiment, never the Wyrd server</span>
      </header>
      {!recording.enabled ? (
        <p className="note box pad-m" role="status" data-testid="hw-empty">
          Hardware recording was not enabled for {runName(run)}, so no samples exist. This is absence, not zero usage.
        </p>
      ) : page.state === 'loading' ? (
        <Loading what="hardware samples" />
      ) : page.state === 'error' ? (
        <ProblemState problem={page.problem} />
      ) : (
        <HardwareCharts page={page.data} startedAt={run.started_at} recording={recording} />
      )}
      {recording.enabled && page.state === 'ready' && (
        <nav className="foot pager" aria-label="Hardware sample pages">
          {afters.length > 0 && (
            <button type="button" className="btn btn-sm" onClick={() => setAfters([])}>
              First samples
            </button>
          )}
          {hardwareAfter(page.data) && (
            <button type="button" className="btn btn-sm" data-testid="hw-next" onClick={() => setAfters([...afters, hardwareAfter(page.data)!])}>
              Later samples
            </button>
          )}
          <span className="muted small">One page of recorded samples is drawn at a time.</span>
        </nav>
      )}
      {limitations.length > 0 && (
        <div className="pad stack" data-testid="hw-limitations">
          <h3 className="h">Unavailable measurements</h3>
          <ul className="limits small">
            {limitations.map((limitation, index) => (
              <li key={index}>
                <span className="mono">{limitation.measurement}</span>: {limitation.reason} <span className="muted">(reported {utc(limitation.observed_at)} UTC{limitation.producer_id ? ` by ${limitation.producer_id}` : ''})</span>
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}

/** The sampler's per-core CPU family: one series per core, too many to read in one chart on a large host. */
const PER_CORE = 'cpu.cpu_percent_per_core.';
/** Cores in numeric order, so cpu2 precedes cpu10. */
const CORE_ORDER = new Intl.Collator('en', { numeric: true });

/** A series' latest recorded value, or `null` when every sample on the page is a gap. */
const lastValue = (series: HardwareSeries) => series.points.findLast((p) => p.value !== null)?.value ?? null;

/** A series' latest recorded value as drawn, or `none`. */
function latest(series: HardwareSeries, scale: number): string {
  const value = lastValue(series);
  return value === null ? 'none' : (value * scale).toFixed(2);
}

function HardwareCharts({ page, startedAt, recording }: { page: QueryResult; startedAt: string; recording: CardTypes.HardwareRecording }) {
  const shaped = hardwareSeries(page.rows, recording);
  if (!shaped.series.length)
    return (
      <p className="note box pad-m" role="status" data-testid="hw-none">
        No hardware sample is recorded on this page yet.
      </p>
    );
  const start = Date.parse(startedAt);
  const cores = shaped.series.filter((s) => s.name.startsWith(PER_CORE)).sort((a, b) => CORE_ORDER.compare(a.name, b.name));
  const charted = shaped.series.filter((s) => !s.name.startsWith(PER_CORE));
  /** One chart per measurement group and unit, so no axis mixes units. */
  const groups = [...new Set(charted.map((s) => `${s.group}|${s.unit}`))];
  return (
    <>
      <dl className="facts flat">
        <div>
          <dt>Samples</dt>
          <dd className="mono small" data-testid="hw-samples">
            {page.rows.length}
          </dd>
        </div>
        <div>
          <dt>Measurements</dt>
          <dd className="mono small">{shaped.series.length}</dd>
        </div>
      </dl>
      <div className="hw-grid" data-testid="hw-charts">
        {groups.map((group) => (
          <SeriesFigure key={group} series={charted.filter((s) => `${s.group}|${s.unit}` === group)} start={start} />
        ))}
      </div>
      {cores.length > 0 && <CoreUtilization cores={cores} start={start} />}
    </>
  );
}

/** One chart of series sharing a group and unit, titled with their scope and unit. */
function SeriesFigure({ series, start, title = TITLES[series[0].group] }: { series: readonly HardwareSeries[]; start: number; title?: string }) {
  const scope = [...new Set(series.map((s) => s.scope))].join(' and ');
  const { text: unit, scale } = UNITS[series[0].unit];
  return (
    <figure className="fig" data-group={`${series[0].group}|${series[0].unit}`}>
      <div className="fig-h">
        <h3>{title}</h3>
        <span className="tag">
          scope <b>{scope}</b>
        </span>
        <span className="tag">
          unit <b>{unit}</b>
        </span>
      </div>
      <LineChart
        series={series.map((s) => ({ label: s.name, points: s.points.map((p) => [+((p.at - start) / 60_000).toFixed(4), p.value === null ? null : p.value * scale] as const) }))}
        xLabel="Minutes since run start"
        yLabel={unit}
        label={`${title}, ${scope} scope, ${unit}. ${series.map((s) => `${s.name}: latest ${latest(s, scale)}`).join('; ')}`}
        zero
        height={230}
        dp={2}
        unit={unit}
        xText={(x) => `Sample at ${duration(x * 60)}`}
      />
    </figure>
  );
}

/**
 * Per-core CPU utilization, collapsed at first: a host with many cores would
 * otherwise bury the aggregate charts under one line per core. Expanded, each
 * core shows its latest recorded value, and the cores the reader picks are
 * charted from their recorded samples.
 */
function CoreUtilization({ cores, start }: { cores: readonly HardwareSeries[]; start: number }) {
  const [open, setOpen] = useState(false);
  const [picked, setPicked] = useState<readonly string[]>([]);
  const busiest = cores.reduce<{ name: string; value: number } | undefined>((top, s) => {
    const value = lastValue(s);
    return value !== null && (!top || value > top.value) ? { name: s.name, value } : top;
  }, undefined);
  const chosen = cores.filter((s) => picked.includes(s.name));
  const toggle = (name: string) => setPicked(picked.includes(name) ? picked.filter((n) => n !== name) : [...picked, name]);
  return (
    <section className="pad stack" aria-labelledby="hw-cores-h" data-testid="hw-cores">
      <div className="flex flex-wrap items-center gap-3">
        <button type="button" className="btn btn-sm" aria-expanded={open} aria-controls="hw-cores-body" onClick={() => setOpen(!open)} data-testid="hw-cores-toggle">
          <ChevronRight aria-hidden="true" className={cn('h-3.5 w-3.5 transition-transform', open && 'rotate-90')} />
          <span id="hw-cores-h">Per-core CPU utilization</span>
          <span className="muted">
            {cores.length} {cores.length === 1 ? 'core' : 'cores'}
          </span>
        </button>
        {busiest && (
          <span className="muted small">
            Busiest at latest sample <span className="mono">{busiest.name.slice(PER_CORE.length)}</span> {busiest.value.toFixed(2)}%
          </span>
        )}
      </div>
      {open && (
        <div id="hw-cores-body" className="stack">
          <div className="flex flex-wrap items-center gap-2">
            <span className="muted small" aria-live="polite">
              {picked.length ? `${picked.length} plotted` : 'Select cores to plot their samples'}
            </span>
            <span className="grow" />
            <button type="button" className="btn btn-sm" disabled={picked.length === cores.length} onClick={() => setPicked(cores.map((s) => s.name))}>
              Plot all
            </button>
            <button type="button" className="btn btn-sm" disabled={!picked.length} onClick={() => setPicked([])}>
              Clear
            </button>
          </div>
          {chosen.length > 0 && <SeriesFigure series={chosen} start={start} title="Selected CPU cores" />}
          <div role="group" aria-label="CPU cores" className="grid grid-cols-[repeat(auto-fill,minmax(92px,1fr))] gap-1.5">
            {cores.map((s) => {
              const value = lastValue(s);
              return (
                <button
                  key={s.name}
                  type="button"
                  aria-pressed={picked.includes(s.name)}
                  title={s.name}
                  onClick={() => toggle(s.name)}
                  className="flex cursor-pointer flex-col items-start gap-0.5 rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface)] px-2 py-1.5 text-left text-[var(--text)] hover:bg-[var(--surface-hover)] focus-visible:outline-2 focus-visible:outline-[var(--declare)] aria-pressed:border-[var(--selected-border)] aria-pressed:bg-[var(--selected)]"
                >
                  <span className="font-mono text-[11px] text-[var(--muted)]">{s.name.slice(PER_CORE.length)}</span>
                  <span className="font-mono text-[13px] tabular-nums">{value === null ? 'none' : `${value.toFixed(2)}%`}</span>
                </button>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}
