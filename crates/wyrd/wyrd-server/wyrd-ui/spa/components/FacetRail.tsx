/**
 * The controls shared by the investigation lists: the facet rail, the WHERE
 * bar, paging, and the region that holds live rows still.
 *
 * Every open facet field reads its own population: the complete committed filter
 * without that field's own selection. A closed field reads nothing, one failed
 * field never hides its siblings, and a selected value stays listed even when
 * the page of values does not contain it.
 */
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { hashKey, useQueries, type UseQueryResult } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, Search } from 'lucide-react';
import { Button, Checkbox, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import { SqlEditor } from '@spa/components/SqlEditor';
import { fmtCount } from '@spa/lib/format';
import { useSettled, type HoldSource, type InvestigationPhase, type LiveState } from '@spa/lib/investigation';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from '@spa/lib/problems';
import { facetFieldQueryOptions, type FacetKeyInput, type FacetSection } from '@spa/lib/queries';

export interface FacetRailField<TField extends string> {
  readonly id: TField;
  readonly title: string;
  readonly selected: readonly string[];
}

export interface FacetRailProps<TField extends string> {
  readonly tenantKey: string;
  readonly viewerId: string;
  readonly open: boolean;
  readonly onToggleOpen: () => void;
  readonly fields: readonly FacetRailField<TField>[];
  readonly expandedFields: readonly TField[];
  readonly onToggleField: (fieldId: TField) => void;
  readonly onToggleValue: (fieldId: TField, value: string) => void;
  /** The first unsearched page of one field, exactly as the page itself reads it. */
  readonly facetInput: (fieldId: TField) => FacetKeyInput;
}

/** Continuation pages of one field, valid only for the population they were read from. */
interface Continuation {
  readonly population: string;
  readonly cursors: readonly string[];
}

export function FacetRail<TField extends string>({
  tenantKey,
  viewerId,
  open,
  onToggleOpen,
  fields,
  expandedFields,
  onToggleField,
  onToggleValue,
  facetInput,
}: FacetRailProps<TField>) {
  const [draftSearch, setDraftSearch] = useState('');
  const search = useSettled(draftSearch.trim());
  const [continuations, setContinuations] = useState<Readonly<Record<string, Continuation>>>({});

  const reads = (open ? fields : [])
    .filter((field) => expandedFields.includes(field.id))
    .map(({ id }) => {
      const first = facetFieldQueryOptions(tenantKey, viewerId, { ...facetInput(id), search });
      const population = hashKey(first.queryKey);
      const known = continuations[id];
      const cursors = known?.population === population ? known.cursors : [];
      const pages = [
        first,
        ...cursors.map((cursor) =>
          facetFieldQueryOptions(tenantKey, viewerId, { ...facetInput(id), search, cursor }),
        ),
      ];
      return { id, population, cursors, pages };
    });
  const results = useQueries({ queries: reads.flatMap((read) => read.pages) });

  const loaded = new Map<string, (typeof reads)[number] & { readonly results: typeof results }>();
  let offset = 0;
  for (const read of reads) {
    loaded.set(read.id, { ...read, results: results.slice(offset, offset + read.pages.length) });
    offset += read.pages.length;
  }

  if (!open) {
    return (
      <div className="shrink-0 border-r border-[var(--border-soft)] bg-[var(--surface)] p-2">
        <Button type="button" size="xs" onClick={onToggleOpen} aria-expanded={false}>
          Facets
        </Button>
      </div>
    );
  }

  return (
    <aside
      aria-label="Facets"
      className="flex w-[240px] shrink-0 flex-col border-r border-[var(--border-soft)] bg-[var(--surface)]"
    >
      <div className="flex items-center justify-between border-b border-[var(--border-soft)] px-3 py-2">
        <span className="text-[12px] font-semibold uppercase tracking-[0.06em] text-[var(--muted)]">
          Facets
        </span>
        <Button type="button" size="xs" variant="ghost" onClick={onToggleOpen} aria-expanded={true}>
          Hide
        </Button>
      </div>

      <div className="relative border-b border-[var(--border-soft)] p-2">
        <Search
          size={12}
          aria-hidden="true"
          className="pointer-events-none absolute left-4 top-4.5 text-[var(--muted)]"
        />
        <Input
          type="search"
          aria-label="Filter facet values"
          placeholder="Search values…"
          value={draftSearch}
          onChange={(event) => setDraftSearch(event.currentTarget.value)}
          className="h-7 pl-7 text-[12px]"
        />
      </div>

      <div className="flex-1 divide-y divide-[var(--border-soft)] overflow-y-auto">
        {fields.map((field) => {
          const read = loaded.get(field.id);
          return (
            <div key={field.id} data-facet-field={field.id} className="px-2.5 py-2">
              <button
                type="button"
                aria-expanded={read !== undefined}
                onClick={() => onToggleField(field.id)}
                className="flex w-full cursor-pointer items-center justify-between border-0 bg-transparent p-0 text-left text-[12.5px] font-medium text-[var(--text)]"
              >
                <span className="inline-flex items-center gap-1">
                  {read ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                  {field.title}
                </span>
                {field.selected.length > 0 && (
                  <span className="rounded-[2px] bg-[var(--declare-soft)] px-1.5 text-[11px] font-semibold text-[var(--declare)]">
                    {field.selected.length}
                  </span>
                )}
              </button>

              {read && (
                <FacetValues
                  selected={field.selected}
                  results={read.results}
                  onToggle={(value) => onToggleValue(field.id, value)}
                  onMore={(cursor) =>
                    setContinuations((current) => ({
                      ...current,
                      [field.id]: { population: read.population, cursors: [...read.cursors, cursor] },
                    }))
                  }
                />
              )}
            </div>
          );
        })}
      </div>
    </aside>
  );
}

type FacetPageResult = Pick<
  UseQueryResult<FacetSection, Error>,
  'data' | 'error' | 'isPending' | 'isFetching' | 'refetch'
>;

function FacetValues({
  selected,
  results,
  onToggle,
  onMore,
}: {
  readonly selected: readonly string[];
  readonly results: readonly FacetPageResult[];
  readonly onToggle: (value: string) => void;
  readonly onMore: (cursor: string) => void;
}) {
  const counted = new Map(results.flatMap((page) => page.data?.values ?? []).map((each) => [each.value, each]));
  const uncounted = selected.filter((value) => !counted.has(value)).map((value) => ({ value }));
  const values: readonly { readonly value: string; readonly label?: string | null; readonly count?: number }[] = [
    ...uncounted,
    ...counted.values(),
  ];
  const last = results.at(-1);
  const nextCursor = last?.data?.next_cursor;

  return (
    <div className="mt-2 grid gap-1.5">
      {values.map(({ value, label, count }) => {
        const checked = selected.includes(value);
        const labelText = value === '__null__' ? 'Unfinished (null)' : (label ?? value) || '(empty)';
        return (
          <div
            key={value}
            className={cn(
              'flex items-center justify-between gap-2 rounded-[2px] px-1 py-0.5 text-[12px]',
              checked && 'bg-[var(--selected)]',
            )}
          >
            <Checkbox
              checked={checked}
              onChange={() => onToggle(value)}
              label={
                <span className="max-w-[140px] truncate" title={labelText}>
                  {labelText}
                </span>
              }
              className="min-w-0 flex-1 text-[12px]"
            />
            {count !== undefined && (
              <span className="shrink-0 font-mono text-[11px] tabular-nums text-[var(--muted)]">
                {fmtCount(count)}
              </span>
            )}
          </div>
        );
      })}
      {last?.error ? (
        <div className="grid gap-1.5">
          <ProblemNotice problem={readProblem(last.error)} />
          <Button type="button" size="xs" disabled={last.isFetching} onClick={() => void last.refetch()}>
            Retry
          </Button>
        </div>
      ) : last?.isPending ? (
        <p className="m-0 text-[11.5px] text-[var(--muted)]">Loading…</p>
      ) : values.length === 0 ? (
        <p className="m-0 text-[11.5px] text-[var(--muted)]">No values</p>
      ) : (
        nextCursor && (
          <Button
            type="button"
            size="xs"
            variant="ghost"
            onClick={() => onMore(nextCursor)}
            className="justify-start px-1 text-[11.5px]"
          >
            More values…
          </Button>
        )
      )}
    </div>
  );
}

export function readProblem(error: Error): ShownProblem {
  return error instanceof SpaHttpError ? error.problem : localFailureDisplay('network');
}

/** One read on its own: its data as soon as it has any, otherwise its own loading or problem. */
export function ReadState<T>({
  query,
  loading,
  children,
}: {
  readonly query: Pick<UseQueryResult<T, Error>, 'data' | 'error' | 'isFetching' | 'refetch'>;
  readonly loading: string;
  readonly children: (data: T) => ReactNode;
}) {
  return (
    <>
      {query.error && (
        <div className="grid gap-3 p-4">
          <ProblemNotice problem={readProblem(query.error)} />
          <div>
            <Button type="button" size="xs" disabled={query.isFetching} onClick={() => void query.refetch()}>
              Retry
            </Button>
          </div>
        </div>
      )}
      {query.data !== undefined
        ? children(query.data)
        : !query.error && (
            <p role="status" className="m-0 p-4 text-[12.5px] text-[var(--muted)]">
              {loading}
            </p>
          )}
    </>
  );
}

/** Whether the results on screen are the ones the reader last asked for, and why not. */
export function PhaseNotice({ phase }: { readonly phase: InvestigationPhase<unknown> }) {
  if (phase.status === 'rejected') return <ProblemNotice problem={phase.problem} />;
  if (phase.status === 'applying') {
    return (
      <p role="status" className="m-0 text-[12px] text-[var(--muted)]">
        Applying… showing the previous results.
      </p>
    );
  }
  return null;
}

export function PredicateBar({
  ariaLabel,
  placeholder,
  phase,
  committed,
  draft,
  onDraft,
  onApply,
  children,
}: {
  readonly ariaLabel: string;
  readonly placeholder: string;
  readonly phase: InvestigationPhase<unknown>;
  readonly committed: string | undefined;
  readonly draft: string;
  readonly onDraft: (value: string) => void;
  readonly onApply: (value: string) => void;
  readonly children?: ReactNode;
}) {
  return (
    <div className="grid gap-2 border-b border-[var(--border-soft)] bg-[var(--surface)] px-6 py-3">
      <div className="flex flex-wrap items-center gap-2">
        {children}
        <div className="min-w-[260px] flex-1">
          <SqlEditor
            mode="where"
            ariaLabel={ariaLabel}
            placeholder={placeholder}
            value={draft}
            onChange={onDraft}
            onSubmit={onApply}
          />
        </div>
        <Button type="button" variant="primary" size="sm" onClick={() => onApply(draft)}>
          Apply
        </Button>
        {committed !== undefined && (
          <Button type="button" size="sm" onClick={() => onApply('')}>
            Clear filter
          </Button>
        )}
      </div>
      <PhaseNotice phase={phase} />
    </div>
  );
}

export function PageControls({
  summary,
  canGoNewer,
  onNewer,
  nextCursor,
  onOlder,
}: {
  readonly summary: string;
  readonly canGoNewer: boolean;
  readonly onNewer: () => void;
  readonly nextCursor: string | null | undefined;
  readonly onOlder: (cursor: string) => void;
}) {
  return (
    <div className="flex items-center justify-between border-t border-[var(--border-soft)] px-4 py-2 text-[12px]">
      <span className="text-[var(--muted)]">{summary}</span>
      <div className="flex items-center gap-2">
        <Button type="button" size="xs" disabled={!canGoNewer} onClick={onNewer}>
          Newer
        </Button>
        <Button type="button" size="xs" disabled={!nextCursor} onClick={() => nextCursor && onOlder(nextCursor)}>
          Older
        </Button>
      </div>
    </div>
  );
}

/** A scrolling list whose live rows stay still while the reader points at, focuses, or scrolls it. */
export function HoldRegion({
  live,
  onHold,
  children,
}: {
  readonly live: LiveState<unknown>['status'];
  readonly onHold: (source: HoldSource, on: boolean) => void;
  readonly children: ReactNode;
}) {
  const region = useRef<HTMLDivElement>(null);
  const hold = useRef(onHold);
  hold.current = onHold;

  // Resuming reveals the newest rows, which are at the top.
  useEffect(() => {
    if (live === 'following' && region.current) region.current.scrollTop = 0;
  }, [live]);

  // A list that disappears can no longer be hovered, focused, or scrolled.
  useEffect(
    () => () => {
      for (const source of ['hover', 'focus', 'scroll'] as const) hold.current(source, false);
    },
    [],
  );

  return (
    <div
      ref={region}
      className="max-h-[640px] overflow-auto"
      onScroll={(event) => {
        if (event.target === event.currentTarget) onHold('scroll', event.currentTarget.scrollTop > 0);
      }}
      onMouseEnter={() => onHold('hover', true)}
      onMouseLeave={() => onHold('hover', false)}
      onFocus={() => onHold('focus', true)}
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) onHold('focus', false);
      }}
    >
      {children}
    </div>
  );
}
