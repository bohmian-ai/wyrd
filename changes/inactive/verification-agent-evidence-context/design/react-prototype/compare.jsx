import React, { useEffect, useMemo, useState } from 'react';
import { ArrowLeft } from 'lucide-react';
import {
  CardLink, Empty, Num, Segmented, StatusPill, cardKinds, curve, experiment, experimentPath, formatNumber, formatParam,
  navigate, runById, runPath, toMs, usePrefs,
} from './lib.jsx';
import { MetricChart, Swatch } from './chart.jsx';

const X_OPTIONS = [
  ['step', 'Step'],
  ['elapsed', 'Elapsed time'],
];

function CompareChart({ name, runs, x, xMax }) {
  const series = useMemo(() => runs.map((r) => ({ name: r.name, slot: r.slot, data: curve(r, name, x) })), [runs, name, x]);
  return (
    <article className="chart-card">
      <header className="chart-head">
        <h3 className="metric-name">{name}</h3>
      </header>
      <MetricChart
        series={series}
        x={x}
        xMax={xMax}
        height={218}
        group="compare"
        endLabels
        label={`${name} for ${runs.map((r) => r.name).join(', ')}`}
      />
    </article>
  );
}

/** A metric value with its signed difference from the first compared Run. */
function Delta({ value, base, baseName }) {
  const { full } = usePrefs();
  if (typeof value !== 'number' || typeof base !== 'number') return null;
  const d = value - base;
  const text = d === 0 ? '0' : `${d > 0 ? '+' : '−'}${formatNumber(Math.abs(d), full)}`;
  return (
    <span className="delta num" title={`Difference from ${baseName}: ${d}`}>
      Δ {text}
    </span>
  );
}

const cardSet = (run, kind) =>
  run.cards.filter((c) => c.kind === kind).map((c) => c.uid).sort().join(',');

function RunHeader({ run }) {
  return (
    <span className="th-run">
      <Swatch slot={run.slot} />
      {run.name}
    </span>
  );
}

export function ComparePage({ params, setSelected }) {
  const requested = params.get('runs') ?? '';
  const ids = useMemo(() => [...new Set(requested.split(',').filter(Boolean))], [requested]);
  const chosen = useMemo(
    () => ids.map((id) => runById.get(id)).filter(Boolean).sort((a, b) => a.slot - b.slot),
    [ids],
  );
  const valid = chosen.length >= 2 && chosen.length <= 3 && chosen.length === ids.length;
  const [allParams, setAllParams] = useState(false);
  useEffect(() => {
    if (valid) setSelected(chosen.map((r) => r.id));
  }, [valid, chosen, setSelected]);

  const x = params.get('x') === 'elapsed' ? 'elapsed' : 'step';
  const metrics = useMemo(
    () => [...new Set(chosen.flatMap((r) => [...Object.keys(r.metrics), ...Object.keys(r.history)]))].sort(),
    [chosen],
  );
  const xMax = useMemo(() => {
    const ends = chosen.flatMap((r) =>
      Object.values(r.history).map((h) => {
        const last = h.at(-1);
        if (!last) return 0;
        return x === 'elapsed' ? (toMs(last.timestamp) - r.start) / 1000 : last.step;
      }),
    );
    return ends.length ? Math.max(...ends) : undefined;
  }, [chosen, x]);

  if (!valid) {
    return (
      <div className="page">
        <Empty title="Choose two or three Runs to compare">
          <a href={`#${experimentPath}`}>Back to Runs</a>
        </Empty>
      </div>
    );
  }

  const paramList = [...new Set(chosen.flatMap((r) => Object.keys(r.parameters)))].sort();
  const differs = (p) => new Set(chosen.map((r) => JSON.stringify(r.parameters[p] ?? null))).size > 1;
  const differing = paramList.filter(differs);
  const shownParams = allParams ? paramList : differing;
  const setX = (v) => navigate(`${experimentPath}/compare`, { runs: requested, x: v === 'step' ? undefined : v }, { replace: true });
  const kindDiffers = (kind) => new Set(chosen.map((r) => cardSet(r, kind))).size > 1;
  const changedKinds = cardKinds.filter(kindDiffers);
  const sharedKinds = cardKinds.filter((k) => !kindDiffers(k) && chosen.some((r) => cardSet(r, k)));
  const [base] = chosen;

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <h1>Compare Runs</h1>
          <p className="page-meta">
            <span>
              {chosen.length} Runs in <a href={`#${experimentPath}`}>{experiment.name}</a>
            </span>
          </p>
        </div>
        <a className="btn" href={`#${experimentPath}`}>
          <ArrowLeft size={16} aria-hidden="true" />
          Back to Runs
        </a>
      </header>

      <ul className="run-legend" aria-label="Compared Runs">
        {chosen.map((r) => (
          <li key={r.id}>
            <a className="run-chip panel" href={`#${runPath(r.id)}`}>
              <Swatch slot={r.slot} />
              <span className="row-title">{r.name}</span>
              <StatusPill status={r.status} />
            </a>
          </li>
        ))}
      </ul>

      <dl className="changes panel" aria-label="What differs between these Runs">
        <div>
          <dt>Differs</dt>
          <dd>
            {differing.map((p) => (
              <span key={p} className="tag mono">{p}</span>
            ))}
            {changedKinds.map((k) => (
              <span key={k} className="tag">{k} Card</span>
            ))}
            {!differing.length && !changedKinds.length && <span className="muted">No parameter or linked Card differs.</span>}
          </dd>
        </div>
        {(sharedKinds.length > 0 || paramList.length > differing.length) && (
          <div>
            <dt>Shared</dt>
            <dd>
              {sharedKinds.map((k) => (
                <span key={k} className="tag quiet">{k} Card</span>
              ))}
              {paramList.length > differing.length && (
                <span className="muted">
                  {paramList.length - differing.length} of {paramList.length} parameters
                </span>
              )}
            </dd>
          </div>
        )}
      </dl>

      {metrics.length > 0 && (
        <section className="section">
          <div className="section-head">
            <h2>Metrics over training</h2>
            <Segmented value={x} options={X_OPTIONS} onChange={setX} label="X axis" />
          </div>
          <div className="chart-grid trio">
            {metrics.map((m) => (
              <CompareChart key={m} name={m} runs={chosen} x={x} xMax={xMax} />
            ))}
          </div>
        </section>
      )}

      <div className="cols comparison">
        <section className="section">
          <div className="section-head">
            <h2>Latest metric values</h2>
            <span className="muted section-note">Δ is the difference from {base.name}</span>
          </div>
          <div className="panel">
            <div className="table-scroll" role="region" aria-label="Latest metric values" tabIndex={0}>
              <table className="data">
                <thead>
                  <tr>
                    <th>Metric</th>
                    {chosen.map((r) => (
                      <th key={r.id} className="r"><RunHeader run={r} /></th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {metrics.map((m) => (
                    <tr key={m}>
                      <td className="mono">{m}</td>
                      {chosen.map((r) => (
                        <td key={r.id} className="r">
                          <span className="value-delta">
                            <Num value={r.metrics[m]} />
                            {r !== base && <Delta value={r.metrics[m]} base={base.metrics[m]} baseName={base.name} />}
                          </span>
                        </td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        </section>

        <section className="section">
          <div className="section-head">
            <h2>Parameters</h2>
            <Segmented
              value={allParams ? 'all' : 'diff'}
              options={[['diff', `Differences · ${differing.length}`], ['all', `All · ${paramList.length}`]]}
              onChange={(v) => setAllParams(v === 'all')}
              label="Parameters shown"
            />
          </div>
          <div className="panel">
            <div className="table-scroll" role="region" aria-label="Parameters" tabIndex={0}>
              <table className="data">
                <thead>
                  <tr>
                    <th>Parameter</th>
                    {chosen.map((r) => (
                      <th key={r.id} className="r"><RunHeader run={r} /></th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {shownParams.map((p) => (
                    <tr key={p}>
                      <td>
                        <span className="mono">{p}</span>
                        {allParams && differs(p) && <span className="tag">differs</span>}
                      </td>
                      {chosen.map((r) => (
                        <td key={r.id} className="r num" title={String(r.parameters[p] ?? '')}>{formatParam(r.parameters[p])}</td>
                      ))}
                    </tr>
                  ))}
                  {!shownParams.length && (
                    <tr>
                      <td colSpan={chosen.length + 1} className="empty-cell">These Runs share every parameter value.</td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          </div>
        </section>
      </div>

      {cardKinds.length > 0 && (
        <section className="section">
          <h2>Linked Cards</h2>
          <div className="panel">
            <div className="table-scroll" role="region" aria-label="Linked Cards" tabIndex={0}>
              <table className="data">
                <thead>
                  <tr>
                    <th>Kind</th>
                    {chosen.map((r) => (
                      <th key={r.id}><RunHeader run={r} /></th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {cardKinds.map((kind) => (
                    <tr key={kind}>
                      <td>
                        {kind}
                        {kindDiffers(kind) ? <span className="tag">differs</span> : <span className="tag quiet">same</span>}
                      </td>
                      {chosen.map((r) => {
                        const linked = r.cards.filter((c) => c.kind === kind);
                        return (
                          <td key={r.id}>
                            {linked.length ? (
                              <span className="card-cell">{linked.map((c) => <CardLink key={c.uid} card={c} compact />)}</span>
                            ) : (
                              <span className="muted">—</span>
                            )}
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
