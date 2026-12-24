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
import { ChevronDown, ChevronRight, Maximize2, Minimize2, Play, Search, X } from 'lucide-react';
import { Button, Checkbox, FOCUS, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import { SqlEditor } from '@spa/components/SqlEditor';
import { fmtCount, fmtNumber } from '@spa/lib/format';
import { useSettled, type HoldSource, type InvestigationPhase, type LiveState } from '@spa/lib/investigation';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from '@spa/lib/problems';
import { facetFieldQueryOptions, type FacetKeyInput, type FacetSection } from '@spa/lib/queries';

export interface FacetRailField<TField extends string> {
  readonly id: TField;
  readonly title: string;
  readonly selected: readonly string[];
  /** A value as readers know it; without one the server's label or the value itself is shown. */
  readonly valueLabel?: (value: string) => string | undefined;
  /** Draws a value with more than text, such as a symbol; its label stays the tooltip. */
  readonly renderValue?: (value: string) => ReactNode;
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
  /**
   * `rail` is a boxed column beside the results. `sidebar` is flat rows under a
   * Filters heading for the shell's sidebar, and `drawer` is the same rows for a
   * container that already has a title. `menu` drops the field headings too, for
   * a dropdown that names its one field.
   */
  readonly variant?: 'rail' | 'sidebar' | 'drawer' | 'menu';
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
  variant = 'rail',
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

  function showMore(field: TField, cursor: string) {
    const read = loaded.get(field);
    if (!read) return;
    setContinuations((current) => ({
      ...current,
      [field]: { population: read.population, cursors: [...read.cursors, cursor] },
    }));
  }

  if (variant !== 'rail') {
    // Searching only helps once a field holds more values than it lists.
    const searchable = draftSearch !== '' || search !== '' || results.some((page) => page.data?.next_cursor);
    return (
      <section aria-label="Filters" className="text-[13px]">
        {variant === 'sidebar' && (
          <button
            type="button"
            aria-expanded={open}
            onClick={onToggleOpen}
            className={cn(
              'flex h-8 w-full cursor-pointer items-center justify-between rounded-md border-0 bg-transparent px-[9px] text-[13px] font-semibold text-[var(--muted)] hover:text-[var(--declare)]',
              FOCUS,
              'focus-visible:-outline-offset-2',
            )}
          >
            Filters
            {!open && <ChevronRight size={14} aria-hidden="true" />}
          </button>
        )}
        {open && (
          <>
            {searchable && (
              <div className="relative my-1 px-1.5">
                <Search
                  size={13}
                  aria-hidden="true"
                  className="pointer-events-none absolute top-1/2 left-3.5 -translate-y-1/2 text-[var(--muted)]"
                />
                <Input
                  type="search"
                  aria-label="Filter facet values"
                  placeholder="Search values…"
                  value={draftSearch}
                  onChange={(event) => setDraftSearch(event.currentTarget.value)}
                  className="h-7 bg-transparent pl-7 text-[13px]"
                />
              </div>
            )}
            {fields.map((field) => {
              const read = loaded.get(field.id);
              return (
                <div
                  key={field.id}
                  data-facet-field={field.id}
                  className={cn(read && 'mb-1 border-b border-[var(--border)] pb-1.5 last:border-b-0')}
                >
                  {variant !== 'menu' && (
                    <button
                      type="button"
                      aria-expanded={read !== undefined}
                      onClick={() => onToggleField(field.id)}
                      className={cn(
                        'flex h-[30px] w-full cursor-pointer items-center gap-2 rounded-md border-0 bg-transparent px-1.5 text-left text-[13px] text-[var(--muted)] hover:text-[var(--declare)]',
                        read && 'font-semibold text-[var(--text)]',
                        FOCUS,
                        'focus-visible:-outline-offset-2',
                      )}
                    >
                      {read ? (
                        <ChevronDown size={14} aria-hidden="true" className="shrink-0" />
                      ) : (
                        <ChevronRight size={14} aria-hidden="true" className="shrink-0" />
                      )}
                      <span className="truncate">{field.title}</span>
                      {field.selected.length > 0 && (
                        <span className="ml-auto rounded-sm bg-[var(--declare-soft)] px-1.5 text-[12px] font-semibold text-[var(--declare)]">
                          {field.selected.length}
                        </span>
                      )}
                    </button>
                  )}
                  {read && (
                    <FacetValues
                      flat
                      selected={field.selected}
                      valueLabel={field.valueLabel}
                      renderValue={field.renderValue}
                      results={read.results}
                      onToggle={(value) => onToggleValue(field.id, value)}
                      onMore={(cursor) => showMore(field.id, cursor)}
                    />
                  )}
                </div>
              );
            })}
          </>
        )}
      </section>
    );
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
                  valueLabel={field.valueLabel}
                  renderValue={field.renderValue}
                  results={read.results}
                  onToggle={(value) => onToggleValue(field.id, value)}
                  onMore={(cursor) => showMore(field.id, cursor)}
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
  flat = false,
  selected,
  valueLabel,
  renderValue,
  results,
  onToggle,
  onMore,
}: {
  /** Full-width 30px rows with exact counts, for the sidebar. */
  readonly flat?: boolean;
  readonly selected: readonly string[];
  readonly valueLabel?: (value: string) => string | undefined;
  readonly renderValue?: (value: string) => ReactNode;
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
    <div className={flat ? 'grid min-w-0' : 'mt-2 grid gap-1.5'}>
      {values.map(({ value, label, count }) => {
        const checked = selected.includes(value);
        const labelText =
          valueLabel?.(value) ?? (value === '__null__' ? 'Unfinished (null)' : (label ?? value) || '(empty)');
        return (
          <div
            key={value}
            className={cn(
              'flex items-center justify-between gap-2 rounded-[2px] px-1 py-0.5 text-[12px]',
              flat && 'h-[30px] min-w-0 rounded-md px-1.5 py-0 text-[13px] hover:bg-[var(--declare-soft)]',
              checked && 'bg-[var(--selected)]',
            )}
          >
            <Checkbox
              checked={checked}
              onChange={() => onToggle(value)}
              label={
                <span className={cn('truncate', !flat && 'max-w-[140px]')} title={labelText}>
                  {renderValue?.(value) ?? labelText}
                </span>
              }
              className={cn(
                'min-w-0 flex-1 text-[12px]',
                flat && 'h-full cursor-pointer text-[13px] text-[var(--muted)] [&>input]:shrink-0',
                flat && checked && 'text-[var(--declare)]',
              )}
            />
            {count !== undefined && (
              <span
                className={cn(
                  'shrink-0 tabular-nums text-[var(--muted)]',
                  flat ? 'text-[13px]' : 'font-mono text-[11px]',
                )}
              >
                {flat ? fmtNumber(count) : fmtCount(count)}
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

/** One WHERE predicate in a tinted strip that grows with its text, or stays tall while expanded. */
function PredicateStrip({
  ariaLabel,
  placeholder,
  clearable,
  draft,
  onDraft,
  onApply,
}: {
  readonly ariaLabel: string;
  readonly placeholder: string;
  readonly clearable: boolean;
  readonly draft: string;
  readonly onDraft: (value: string) => void;
  readonly onApply: (value: string) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const expandLabel = expanded ? 'Collapse filter editor' : 'Expand filter editor';
  return (
    <div className="mt-2 flex items-start gap-1 rounded-md border border-[var(--border)] bg-[var(--surface-2)] py-0.5 pr-1.5 pl-2.5 focus-within:border-[var(--declare)]">
      <span aria-hidden="true" className="shrink-0 pt-[6px] font-mono text-[13px] leading-[20px] text-[var(--code-keyword)]">
        WHERE
      </span>
      <div className="relative min-w-0 flex-1">
        <SqlEditor
          mode="where"
          ariaLabel={ariaLabel}
          value={draft}
          onChange={onDraft}
          onSubmit={onApply}
          className={cn(
            'border-0 [&_.monaco-editor]:outline-none!',
            expanded && '[&_[data-testid=monaco-where-editor]]:h-40!',
          )}
        />
        {draft === '' && (
          <span
            aria-hidden="true"
            className="pointer-events-none absolute inset-x-2 top-[6px] truncate font-mono text-[13px] leading-[20px] text-[var(--code-muted)]"
          >
            {placeholder}
          </span>
        )}
      </div>
      <Button
        type="button"
        size="xs"
        variant="ghost"
        aria-label={expandLabel}
        title={expandLabel}
        aria-expanded={expanded}
        onClick={() => setExpanded(!expanded)}
        className="mt-0.5 w-7 shrink-0 px-0"
      >
        {expanded ? <Minimize2 size={14} aria-hidden="true" /> : <Maximize2 size={14} aria-hidden="true" />}
      </Button>
      {clearable && (
        <Button
          type="button"
          size="xs"
          variant="ghost"
          aria-label="Clear filter"
          title="Clear filter"
          onClick={() => onApply('')}
          className="mt-0.5 w-7 shrink-0 px-0"
        >
          <X size={15} aria-hidden="true" />
        </Button>
      )}
    </div>
  );
}

/**
 * The WHERE predicate and what applying it did. The `toolbar` variant puts
 * `children` and Apply in one row above a full-width predicate strip.
 */
export function PredicateBar({
  ariaLabel,
  placeholder,
  phase,
  committed,
  draft,
  onDraft,
  onApply,
  variant = 'default',
  children,
}: {
  readonly ariaLabel: string;
  readonly placeholder: string;
  readonly phase: InvestigationPhase<unknown>;
  readonly committed: string | undefined;
  readonly draft: string;
  readonly onDraft: (value: string) => void;
  readonly onApply: (value: string) => void;
  readonly variant?: 'default' | 'toolbar';
  readonly children?: ReactNode;
}) {
  if (variant === 'toolbar') {
    return (
      // Raised so its menus open over the results below.
      <div className="relative z-10 shrink-0 border-b border-[var(--border)] bg-[var(--bg)] px-5 py-2.5 max-[900px]:px-3">
        <div className="flex flex-wrap items-center gap-2">
          {children}
          <Button type="button" variant="primary" className="text-[13px]" onClick={() => onApply(draft)}>
            <Play size={14} aria-hidden="true" />
            Apply
          </Button>
        </div>
        <PredicateStrip
          ariaLabel={ariaLabel}
          placeholder={placeholder}
          clearable={committed !== undefined || draft !== ''}
          draft={draft}
          onDraft={onDraft}
          onApply={onApply}
        />
        <div className="mt-2 empty:hidden">
          <PhaseNotice phase={phase} />
        </div>
      </div>
    );
  }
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
  className,
  children,
}: {
  readonly live: LiveState<unknown>['status'];
  readonly onHold: (source: HoldSource, on: boolean) => void;
  readonly className?: string;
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
      className={cn('max-h-[640px] overflow-auto', className)}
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
