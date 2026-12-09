/**
 * The selected Run's recorded parameters with their types, read-only, beside
 * each compared Run's. Search narrows the complete recorded set; "Only
 * differences" keeps the keys whose recorded values differ across Runs.
 */
import { useState } from 'react';
import { parameterText, parameterType } from 'wyrd-ai-ui/loaders';
import { parameterRows } from '~/lib/experiment-host';
import { runName } from './metrics';
import type { RunContext } from './types';

export function ParametersView({ context }: { context: RunContext }) {
  const { set } = context;
  const [query, setQuery] = useState('');
  const [onlyDiff, setOnlyDiff] = useState(false);
  const comparing = set.length > 1;
  const all = parameterRows(set, false);
  const q = query.trim().toLowerCase();
  const shown = parameterRows(set, comparing && onlyDiff).filter((row) => !q || row.name.toLowerCase().includes(q) || row.values.some((value) => parameterText(value).toLowerCase().includes(q)));
  return (
    <section className="panel" aria-labelledby="p-h">
      <header className="panel-bar">
        <h2 id="p-h" className="ph">
          Parameters
        </h2>
        <span className="muted small" data-testid="param-count">
          {shown.length} of {all.length}
        </span>
        <span className="grow" />
        <label className="check small">
          <input type="checkbox" checked={onlyDiff} disabled={!comparing} data-testid="only-diff" onChange={(event) => setOnlyDiff(event.currentTarget.checked)} /> Only differences
        </label>
        <input className="search" type="search" value={query} placeholder="Filter keys or values" aria-label="Filter parameters" data-testid="param-search" onChange={(event) => setQuery(event.currentTarget.value)} />
      </header>
      {!all.length ? (
        <p className="note box pad-m" role="status" data-testid="params-empty">
          {runName(context.run)} recorded no parameters.
        </p>
      ) : shown.length ? (
        <div className="scroll" tabIndex={0} role="region" aria-label="Parameters table">
          <table className="outs" data-testid="params">
            <thead>
              <tr>
                <th scope="col">Key</th>
                <th scope="col">Type</th>
                {set.map((run) => (
                  <th key={run.run_id} scope="col">
                    {runName(run)}
                  </th>
                ))}
                {comparing && <th scope="col">Across runs</th>}
              </tr>
            </thead>
            <tbody>
              {shown.map((row) => (
                <tr key={row.name} data-differs={row.differs}>
                  <th scope="row">{row.name}</th>
                  <td>
                    <span className="kt">{parameterType(row.values.find((value) => value !== undefined))}</span>
                  </td>
                  {row.values.map((value, index) => (
                    <td key={index}>{parameterText(value)}</td>
                  ))}
                  {comparing && (
                    <td>
                      <span className="tag">{row.differs ? <b>≠ differs</b> : '= same'}</span>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <p className="note box pad-m" role="status">
          No parameter matches “{query}”{onlyDiff ? ' among the differences' : ''}.
        </p>
      )}
      <p className="foot muted small">A parameter is fixed by its first write in a run. A changed hyperparameter is another run, so differences only ever appear across runs.</p>
    </section>
  );
}
