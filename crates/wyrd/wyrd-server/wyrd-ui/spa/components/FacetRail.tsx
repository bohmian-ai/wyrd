/**
 * The controls shared by the investigation lists: the facet rail, the WHERE
 * bar, paging, and the region that holds live rows still.
 *
 * Every open facet field reads its own population: the complete committed filter
 * without that field's own selection. A closed field reads nothing, one failed
 * field never hides its siblings, and a selected value stays listed even when
 * the page of values does not contain it.
 */
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { hashKey, useQueries, type UseQueryResult } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, Maximize2, Minimize2, Play, Search, X } from 'lucide-react';
import { Button, Checkbox, FOCUS, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import { SqlEditor } from '@spa/components/SqlEditor';
import { fmtNumber, hashText } from '@spa/lib/format';
import { useSettled, type HoldSource, type InvestigationPhase, type LiveState } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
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
  variant,
}: FacetRailProps<TField> & {
  /**
   * `sidebar` is flat rows under a Filters heading for the shell's sidebar, and
   * `drawer` is the same rows for a container that already has a title. `menu`
   * drops the field headings too, for a dropdown that names its one field.
   */
  readonly variant: 'sidebar' | 'drawer' | 'menu';
}) {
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

type FacetPageResult = Pick<
  UseQueryResult<FacetSection, Error>,
  'data' | 'error' | 'isPending' | 'isFetching' | 'refetch'
>;

function FacetValues({
  selected,
  valueLabel,
  renderValue,
  results,
  onToggle,
  onMore,
}: {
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
    <div className="grid min-w-0">
      {values.map(({ value, label, count }) => {
        const checked = selected.includes(value);
        const labelText =
          valueLabel?.(value) ?? (value === '__null__' ? 'Unfinished (null)' : (label ?? value) || '(empty)');
        return (
          <div
            key={value}
            className={cn(
              'flex h-[30px] min-w-0 items-center justify-between gap-2 rounded-md px-1.5 text-[13px] hover:bg-[var(--declare-soft)]',
              checked && 'bg-[var(--selected)]',
            )}
          >
            <Checkbox
              checked={checked}
              onChange={() => onToggle(value)}
              label={
                <span className="truncate" title={labelText}>
                  {renderValue?.(value) ?? labelText}
                </span>
              }
              className={cn(
                'h-full min-w-0 flex-1 cursor-pointer text-[13px] text-[var(--muted)] [&>input]:shrink-0',
                checked && 'text-[var(--declare)]',
              )}
            />
            {count !== undefined && (
              <span className="shrink-0 text-[13px] text-[var(--muted)] tabular-nums">{fmtNumber(count)}</span>
            )}
          </div>
        );
      })}
      {last?.error ? (
        <div className="grid gap-1.5">
          <ProblemNotice problem={shownProblem(last.error)} />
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

/** One read on its own: its data as soon as it has any, otherwise its own loading or problem. */
export function ReadState<T>({
  query,
  loading,
  children,
}: {
  readonly query: Pick<UseQueryResult<T, Error>, 'data' | 'error' | 'isFetching'> & { readonly refetch: () => unknown };
  readonly loading: string;
  readonly children: (data: T) => ReactNode;
}) {
  return (
    <>
      {query.error && (
        <div className="grid gap-3 p-4">
          <ProblemNotice problem={shownProblem(query.error)} />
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

/** Where the reader left one list on one visit, kept for this browser tab. */
const scrollKey = (entryKey: string, listKey: string) => `wyrd-list-scroll:${entryKey}:${hashText(listKey)}`;

/** Null when this visit has not shown the list yet. */
function savedScroll(entryKey: string, listKey: string): number | null {
  try {
    const top = sessionStorage.getItem(scrollKey(entryKey, listKey));
    return top === null ? null : Number(top);
  } catch {
    return null;
  }
}

function saveScroll(entryKey: string, listKey: string, top: number): void {
  try {
    sessionStorage.setItem(scrollKey(entryKey, listKey), String(top));
  } catch {
    // Without storage the list opens at its top.
  }
}

/**
 * A scrolling list whose live rows stay still while the reader points at,
 * focuses, or scrolls it, and which Back and reload reopen where the reader left it.
 */
export function HoldRegion({
  entryKey,
  listKey,
  live,
  onHold,
  className,
  children,
}: {
  /** Names the visit: two history entries showing the same rows each keep their own place. */
  readonly entryKey: string;
  /** Names the rows listed; other rows start at their own place. */
  readonly listKey: string;
  readonly live: LiveState<unknown>['status'];
  readonly onHold: (source: HoldSource, on: boolean) => void;
  readonly className?: string;
  readonly children: ReactNode;
}) {
  const region = useRef<HTMLDivElement>(null);
  const hold = useRef(onHold);
  hold.current = onHold;

  // The rows are already laid out here, so the list never paints at the wrong place first.
  const shownList = useRef<string>(undefined);
  useLayoutEffect(() => {
    if (!region.current) return;
    // Opening a record beside these rows adds a history entry without moving them.
    const top = savedScroll(entryKey, listKey) ?? (shownList.current === listKey ? region.current.scrollTop : 0);
    shownList.current = listKey;
    region.current.scrollTop = top;
    saveScroll(entryKey, listKey, top);
  }, [entryKey, listKey]);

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
        if (event.target !== event.currentTarget) return;
        const { scrollTop } = event.currentTarget;
        saveScroll(entryKey, listKey, scrollTop);
        onHold('scroll', scrollTop > 0);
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
