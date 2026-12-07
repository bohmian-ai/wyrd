/**
 * A row of totals over the range, each with its per-bucket trend. A stat with
 * nothing recorded reads "—", never 0; cost shows one amount per recorded
 * currency and never adds currencies together.
 */
import { Fragment } from 'react';
import type { Stat, StatStripProps } from '../loaders.js';
import { fmtDuration, fmtNumber } from '../format.js';
import { numeric } from '../plot.js';
import EmptyState from './EmptyState.js';
import Sparkline from './Sparkline.js';
import './StatStrip.css';

const LABELS: Record<Stat, string> = {
  traces: 'Traces',
  spans: 'Spans',
  errors: 'Error spans',
  duration_p95: 'p95 duration',
  invocations: 'Agent invocations',
  logs: 'Log records',
  log_errors: 'Error logs',
  tokens: 'Tokens',
  calls: 'Gateway calls',
  cost: 'Cost'
};

/** One total as text; `undefined` when nothing was recorded. */
function value(stat: Stat, cell: unknown, currency?: unknown): string | undefined {
  if (cell === null || cell === undefined) return undefined;
  if (stat === 'duration_p95') return fmtDuration(Math.round(numeric(cell) / 1e6));
  // Decimal text, trimmed of trailing zeros but never rounded.
  if (stat === 'cost') return `${String(cell).replace(/(\.\d*?)0+$/, '$1').replace(/\.$/, '')} ${String(currency)}`;
  return fmtNumber(numeric(cell));
}

/** Per-bucket values in order, of one currency when given; null buckets are skipped, never zero. */
function trend(rows: readonly (readonly unknown[])[], currency?: unknown): number[] {
  return rows.filter((row) => row[1] !== null && (currency === undefined || row[2] === currency)).map((row) => numeric(row[1]));
}

export default function StatStrip({ input, result }: StatStripProps) {
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.stats.map((stat) => LABELS[stat]).join(', ')}`} />;
  if (result.state !== 'populated' && result.state !== 'empty') return <EmptyState state={result.state} problem={result.problem} />;
  return (
    <div className="wyrd-stat-strip stats">
      <dl className="wyrd-stat-strip-strip" aria-label="Totals over the range">
        {result.data.stats.map(({ stat, total, series }) => {
          // Cost has one total and one trend per recorded currency.
          const values = total.rows
            .map((row) => ({ text: value(stat, row[0], row[1]), currency: stat === 'cost' ? String(row[1]) : '', points: trend(series.rows, stat === 'cost' ? row[1] : undefined) }))
            .filter((each) => each.text !== undefined);
          return (
            <div className="wyrd-stat-strip-stat" key={stat}>
              <dt className="wyrd-stat-strip-label">{LABELS[stat]}</dt>
              <dd className="wyrd-stat-strip-values">
                {values.length === 0 ? (
                  <>
                    <span className="wyrd-stat-strip-value" title="Nothing recorded in this range">
                      —
                    </span>
                    <Sparkline points={[]} label={`${LABELS[stat]} per bucket`} />
                  </>
                ) : (
                  values.map(({ text, currency, points }, index) => (
                    <Fragment key={index}>
                      <span className="wyrd-stat-strip-value">{text}</span>
                      <Sparkline points={points} label={`${LABELS[stat]}${currency ? ` in ${currency}` : ''} per bucket`} />
                    </Fragment>
                  ))
                )}
              </dd>
            </div>
          );
        })}
      </dl>
      {result.state === 'empty' && <p className="wyrd-stat-strip-reason">{result.reason}</p>}
    </div>
  );
}
