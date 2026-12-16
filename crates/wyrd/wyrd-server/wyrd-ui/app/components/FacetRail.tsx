import { useState } from 'react';
import {
  EXECUTION_MARKS,
  FACET_VALUES,
  STATUS_NAMES,
  columnLabel,
  severityLevel,
  type FacetRailProps,
} from 'wyrd-ai-ui/loaders';
import { fmtCount } from 'wyrd-ai-ui/format';
import { numeric } from 'wyrd-ai-ui/plot';
import { cn } from './ui/primitives';

interface LiveFacetRailProps {
  rail: FacetRailProps;
  labels?: Readonly<Record<string, string>>;
  onFilter: (column: string, value: string | number | boolean | null) => void;
}

/**
 * 1:1 React port of `packages/ui/src/lib/components/FacetRail.svelte`.
 */
export function LiveFacetRail({ rail, labels = {}, onFilter }: LiveFacetRailProps) {
  const { input, result } = rail;
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());

  const first = input.signal === 'executions' ? 4 : 5;
  const isActive = (column: string, value: unknown) =>
    (input.where ?? []).some((f) => f.column === column && f.value === value && !f.not);
  const isFailing = (column: string, value: unknown) =>
    (column === 'verdict' && value === 'failed') ||
    (column === 'status' && (value === 'errored' || value === 'timed_out'));

  if (result.state === 'loading') {
    return <p className="font-mono text-[11px] text-[var(--muted)]">Loading {input.facets.join(', ')}…</p>;
  }
  if (result.state === 'error' || result.state === 'denied') {
    return <p className="font-mono text-[11px] text-[var(--danger-text)]">{result.problem.title}</p>;
  }

  return (
    <nav className="flex min-w-0 flex-col gap-3.5 text-[var(--text)]" aria-label={`Filter ${input.signal}`}>
      <p className="m-0 text-[11px] text-[var(--muted)]">Click a value to add it to WHERE</p>
      {result.data.facets.map(({ column, values }) => {
        const read = values.rows.slice(0, FACET_VALUES);
        const more = values.rows.length > FACET_VALUES;
        const open = expanded.has(column);
        return (
          <section key={column}>
            <h3
              title={column}
              className="m-0 mb-1.5 font-mono text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]"
            >
              {columnLabel(column)}
            </h3>
            {values.rows.length === 0 ? (
              <p className="m-0 text-[11.5px] text-[var(--muted)]">No {column} recorded in this range.</p>
            ) : (
              <>
                <ul className="m-0 list-none space-y-0.5 p-0">
                  {(open ? read : read.slice(0, first)).map(([value, n, number], idx) => {
                    const active = isActive(column, value);
                    const isUnset = value === null || (column === 'verdict' && value === 'inconclusive');
                    const isErr =
                      isFailing(column, value) ||
                      (column === 'status_code' && value !== null && numeric(value) === 2) ||
                      (column === 'severity_text' && severityLevel(number) === 'error');
                    const isWarn = column === 'severity_text' && severityLevel(number) === 'warn';
                    const display =
                      value === null
                        ? column === 'verdict'
                          ? 'no recorded verdict'
                          : 'not set'
                        : column === 'status_code'
                          ? (STATUS_NAMES[Number(value)] ?? String(value))
                          : column === 'status' && input.signal === 'executions'
                            ? (EXECUTION_MARKS[String(value)]?.[1] ?? String(value))
                            : (labels[String(value)] ?? String(value));

                    return (
                      <li key={idx}>
                        <button
                          type="button"
                          aria-pressed={active}
                          onClick={() => onFilter(column, value as string | number | boolean | null)}
                          className={cn(
                            'flex w-full items-center justify-between gap-2 rounded-[2px] border px-2 py-1 text-left font-mono text-[12px] cursor-pointer transition-colors',
                            active
                              ? 'border-[var(--selected-border)] bg-[var(--declare-soft)] text-[var(--text)]'
                              : 'border-transparent bg-transparent hover:bg-[var(--surface-hover)]'
                          )}
                        >
                          <span
                            title={labels[String(value)] ? String(value) : undefined}
                            className={cn(
                              'min-w-0 truncate',
                              isErr
                                ? 'text-[var(--danger-text)]'
                                : isWarn
                                  ? 'text-[var(--warn-text)]'
                                  : isUnset
                                    ? 'text-[var(--muted)]'
                                    : 'text-[var(--text)]'
                            )}
                          >
                            {display}
                          </span>
                          <span className="shrink-0 text-[11px] tabular-nums text-[var(--muted)]">
                            {input.signal === 'traces' ? `≈${fmtCount(numeric(n))}` : fmtCount(numeric(n))}
                          </span>
                        </button>
                      </li>
                    );
                  })}
                </ul>
                {!open && (read.length > first || more) && (
                  <button
                    type="button"
                    onClick={() => setExpanded((prev) => new Set([...prev, column]))}
                    className="mt-1 border-0 bg-transparent p-0 font-mono text-[11px] text-[var(--declare)] hover:underline cursor-pointer"
                  >
                    + {read.length - first}
                    {more ? '+' : ''} more
                  </button>
                )}
              </>
            )}
          </section>
        );
      })}
    </nav>
  );
}
