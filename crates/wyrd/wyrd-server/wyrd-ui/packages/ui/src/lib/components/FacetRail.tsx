/**
 * Value counts of each facet column under the list's own WHERE and range.
 * Choosing a value asks the host to filter by it; a null value reads "not set"
 * and filters by IS NULL. Values already in the WHERE render pressed. A facet
 * shows its first values and expands to every value read; when the read found
 * more than it returns, the count of hidden values says so with "+". A
 * severity text value reads in the colour of the highest severity number
 * recorded with it. An execution facet shows four values first; its failed
 * verdict and its errored and timed out statuses read in the danger colour,
 * and an execution with no recorded verdict is counted as "no recorded
 * verdict". A trace facet counts distinct traces by estimate and marks each
 * count "≈". A host `link` puts an exact page beside a value, and a host that passes `labels` names a value it read, such as a
 * Verifier Card UID; the filter still carries the value itself.
 */
import { useState } from 'react';
import type { ActionProps } from '../contract.js';
import { EXECUTION_MARKS, FACET_VALUES, STATUS_NAMES, columnLabel, severityLevel, type FacetRailProps } from '../loaders.js';
import { fmtCount } from '../format.js';
import { numeric } from '../plot.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import './FacetRail.css';

type Props = FacetRailProps &
  ActionProps & {
    labels?: Readonly<Record<string, string>>;
    link?: (column: string, value: unknown) => { href: string; label: string } | undefined;
  };

const failing = (column: string, value: unknown) => (column === 'verdict' && value === 'failed') || (column === 'status' && (value === 'errored' || value === 'timed_out'));

export default function FacetRail({ input, result, actions = {}, onaction, labels = {}, link }: Props) {
  /** Facets the reader expanded. */
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set());

  const filterState = actions['facet.filter'];
  const blocked = !onaction || filterState?.state === 'pending' || filterState?.state === 'unavailable';
  const active = (column: string, value: unknown) => (input.where ?? []).some((filter) => filter.column === column && filter.value === value && !filter.not);
  /** Values a collapsed facet shows. */
  const FIRST = input.signal === 'executions' ? 4 : 5;

  if (result.state === 'populated' || result.state === 'empty') {
    return (
      <>
        <nav className="wyrd-facet-rail" aria-label={`Filter ${input.signal}`}>
          {onaction && <p className="wyrd-facet-rail-hint">Click a value to add it to WHERE</p>}
          {result.data.facets.map(({ column, values }) => {
            const read = values.rows.slice(0, FACET_VALUES);
            const more = values.rows.length > FACET_VALUES;
            const open = expanded.has(column);
            return (
              <section key={column}>
                <h3 className="wyrd-facet-rail-heading" title={column}>
                  {columnLabel(column)}
                </h3>
                {values.rows.length === 0 ? (
                  <p className="wyrd-facet-rail-none">No {column} recorded in this range.</p>
                ) : (
                  <>
                    <ul className="wyrd-facet-rail-list">
                      {(open ? read : read.slice(0, FIRST)).map((row, index) => {
                        const [value, n, number] = row;
                        const to = link?.(column, value);
                        const valueClass = [
                          'wyrd-facet-rail-value',
                          (value === null || (column === 'verdict' && value === 'inconclusive')) && 'wyrd-facet-rail-unset',
                          (failing(column, value) || (column === 'status_code' && value !== null && numeric(value) === 2) || (column === 'severity_text' && severityLevel(number) === 'error')) &&
                            'wyrd-facet-rail-error',
                          column === 'severity_text' && severityLevel(number) === 'warn' && 'wyrd-facet-rail-warn'
                        ]
                          .filter(Boolean)
                          .join(' ');
                        return (
                          <li key={index} className="wyrd-facet-rail-item">
                            <button
                              type="button"
                              className="wyrd-facet-rail-button"
                              aria-pressed={active(column, value)}
                              disabled={blocked}
                              onClick={() => onaction?.({ name: 'facet.filter', input: { signal: input.signal, column, value: value as string | number | boolean | null } })}
                            >
                              <span className={valueClass} title={labels[String(value)] ? String(value) : undefined}>
                                {value === null
                                  ? column === 'verdict'
                                    ? 'no recorded verdict'
                                    : 'not set'
                                  : column === 'status_code'
                                    ? (STATUS_NAMES[Number(value)] ?? String(value))
                                    : column === 'status' && input.signal === 'executions'
                                      ? (EXECUTION_MARKS[String(value)]?.[1] ?? String(value))
                                      : (labels[String(value)] ?? String(value))}
                              </span>
                              {input.signal === 'traces' ? (
                                <span className="wyrd-facet-rail-count" title="Estimated distinct traces">
                                  ≈{fmtCount(numeric(n))}
                                </span>
                              ) : (
                                <span className="wyrd-facet-rail-count">{fmtCount(numeric(n))}</span>
                              )}
                            </button>
                            {to && (
                              <a className="wyrd-facet-rail-def" href={to.href} aria-label={to.label} title={to.label}>
                                ↗
                              </a>
                            )}
                          </li>
                        );
                      })}
                    </ul>
                    {!open && (read.length > FIRST || more) ? (
                      <button
                        type="button"
                        className="wyrd-facet-rail-button wyrd-facet-rail-more"
                        aria-expanded="false"
                        onClick={() => setExpanded(new Set([...expanded, column]))}
                      >
                        + {read.length - FIRST}
                        {more ? '+' : ''} more
                      </button>
                    ) : open && more ? (
                      <p className="wyrd-facet-rail-none">More values exist; filter to narrow them.</p>
                    ) : null}
                  </>
                )}
              </section>
            );
          })}
          <ActionNote state={filterState} />
        </nav>
        {result.state === 'empty' && <p className="wyrd-facet-rail-none">{result.reason}</p>}
      </>
    );
  }
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.facets.join(', ')}`} />;
  return <EmptyState state={result.state} problem={result.problem} />;
}
