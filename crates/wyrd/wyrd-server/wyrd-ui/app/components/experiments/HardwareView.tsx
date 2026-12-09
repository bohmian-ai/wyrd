/**
 * The selected Run's producer hardware: one bounded page of recorded samples
 * per chart group with each series' scope and unit, and the measurements the
 * producer reported unavailable. A Run without hardware recording shows
 * absence, never zero; an unavailable instant is a gap. Later samples are
 * read only when the reader asks for the next page.
 */
import { useState } from 'react';
import type { QueryResult } from 'wyrd-ai-ui/contract';
import { hardwareAfter, type HardwareAfter } from 'wyrd-ai-ui/loaders';
import type { CardTypes } from 'wyrd-ai';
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

/** A series' latest recorded value as drawn, or `none`. */
function latest(series: HardwareSeries, scale: number): string {
  const value = series.points.findLast((p) => p.value !== null)?.value;
  return value == null ? 'none' : (value * scale).toFixed(2);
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
  /** One chart per measurement group and unit, so no axis mixes units. */
  const groups = [...new Set(shaped.series.map((s) => `${s.group}|${s.unit}`))];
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
        {groups.map((group) => {
          const series = shaped.series.filter((s) => `${s.group}|${s.unit}` === group);
          const scope = [...new Set(series.map((s) => s.scope))].join(' and ');
          const { text: unit, scale } = UNITS[series[0].unit];
          const title = TITLES[series[0].group];
          return (
            <figure key={group} className="fig" data-group={group}>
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
        })}
      </div>
    </>
  );
}
