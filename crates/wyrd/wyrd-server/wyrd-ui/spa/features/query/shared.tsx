/** The controls and lists the Bifrost views share. */
import { Fragment, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery, type UseQueryResult } from '@tanstack/react-query';
import { Braces, ChartColumn, CircleAlert, Clock3, FileCode2, Hash, Search, SquareTerminal } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { Button, CONTROL, FOCUS, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import type { BifrostTableDescription, FieldSpec2 } from '@spa/generated/contracts';
import { isWithdrawn, shownProblem } from '@spa/lib/problems';
import { bifrostTableDescriptionQueryOptions, bifrostTablesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  fullName,
  namePrefix,
  shortName,
  targetSearch,
  typeGroup,
  typeLabel,
  type QueryRouteSearch,
  type TableName,
  type TypeGroup,
  type WorkbenchDefinition,
} from './definition';
import { useQuerySession } from './session';

export const HEADING = 'm-0 mx-[9px] mb-1.5 text-[13px] font-semibold text-[var(--muted)]';
const ROW = cn(
  'flex min-h-8 w-full cursor-pointer items-center gap-[7px] rounded-md border-0 bg-transparent px-1.5 text-left text-[13px] text-[var(--muted)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
  FOCUS,
  'focus-visible:-outline-offset-2',
);
export const ROW_ACTIVE = 'bg-[var(--declare-soft)] font-semibold text-[var(--declare)]';

/** One choice in a sidebar list. */
export function SidebarRow({
  active = false,
  icon,
  onClick,
  children,
}: {
  readonly active?: boolean;
  readonly icon: ReactNode;
  readonly onClick: () => void;
  readonly children: ReactNode;
}) {
  return (
    <button type="button" aria-current={active ? 'true' : undefined} onClick={onClick} className={cn(ROW, active && ROW_ACTIVE)}>
      {icon}
      <span className="min-w-0 truncate">{children}</span>
    </button>
  );
}

export function KindIcon({ kind, size = 16 }: { readonly kind: WorkbenchDefinition['kind']; readonly size?: number }) {
  const Icon = kind === 'chart' ? ChartColumn : FileCode2;
  return <Icon size={size} aria-hidden="true" className="shrink-0" />;
}

/** A choice between two or three named views of the same list. */
export function Segmented<T extends string>({
  label,
  options,
  value,
  onChange,
  className,
}: {
  readonly label: string;
  readonly options: readonly { readonly value: T; readonly label: string }[];
  readonly value: T;
  readonly onChange: (value: T) => void;
  readonly className?: string;
}) {
  return (
    <div
      role="group"
      aria-label={label}
      className={cn('flex h-8 min-w-0 shrink-0 rounded-md border border-[var(--border)] bg-[var(--surface-2)] p-[3px]', className)}
    >
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          aria-pressed={option.value === value}
          onClick={() => onChange(option.value)}
          className={cn(
            'min-w-0 flex-auto cursor-pointer truncate rounded-[4px] border border-transparent bg-transparent px-2 text-[13px] font-medium text-[var(--muted)] hover:text-[var(--declare)]',
            option.value === value && 'border-[var(--border)] bg-[var(--bg)] text-[var(--declare)]',
            FOCUS,
          )}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

export function SearchInput({
  label,
  placeholder = `${label}…`,
  value,
  onChange,
  className,
}: {
  readonly label: string;
  readonly placeholder?: string;
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly className?: string;
}) {
  return (
    <div className={cn('relative w-full min-w-0', className)}>
      <Search
        size={14}
        aria-hidden="true"
        className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-[var(--muted)]"
      />
      <Input
        type="search"
        aria-label={label}
        placeholder={placeholder}
        value={value}
        onChange={(event) => onChange(event.currentTarget.value)}
        className="w-full min-w-0 pl-8 text-[13px]"
      />
    </div>
  );
}

/* ── Navigation ────────────────────────────────────────────────────────── */

/** A `/query` location, as `Link` and `navigate` take it. */
export function queryLocation(tenant: string, search: QueryRouteSearch) {
  return { to: `/t/${encodeURIComponent(tenant)}/query` as never, search: search as never, resetScroll: false } as const;
}

/** The search that opens the current draft again. */
export function useDraftSearch(): QueryRouteSearch {
  const [, { current }] = useQuerySession();
  return { ...targetSearch(current.target), ...current.bounds };
}

export function ResumeDraft() {
  const { tenant } = useTenantSession();
  return (
    <Link {...queryLocation(tenant, useDraftSearch())} className={cn(CONTROL, 'text-[13px]')}>
      <SquareTerminal size={15} aria-hidden="true" />
      Resume draft
    </Link>
  );
}

/** Queries and charts opened in this tab, latest first. Opening one never runs it. */
export function RecentlyOpened() {
  const { tenant } = useTenantSession();
  const [, { opened }] = useQuerySession();
  return (
    <section data-testid="sidebar-recent" aria-label="Recently opened">
      <h2 className={HEADING}>Recently opened</h2>
      {opened.length === 0 ? (
        <p className="m-0 px-[9px] py-1 text-[13px] text-[var(--muted)]">No recent items</p>
      ) : (
        <ul className="m-0 list-none p-0">
          {opened.map(({ id, title, kind }) => (
            <li key={id}>
              <Link {...queryLocation(tenant, { asset: id })} title={title} className={ROW}>
                <KindIcon kind={kind} />
                <span className="truncate">{title}</span>
              </Link>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/** The draft Resume returns to, with a dot while it holds unsaved changes. */
export function CurrentDraftLink() {
  const { tenant } = useTenantSession();
  const [session, { current }] = useQuerySession();
  return (
    <section aria-label="Current draft">
      <h2 className={HEADING}>Current draft</h2>
      <Link {...queryLocation(tenant, useDraftSearch())} title={current.title} className={ROW}>
        <KindIcon kind={current.kind} />
        <span className="min-w-0 flex-1 truncate">{current.title}</span>
        {session.dirty && (
          <span role="img" aria-label="Unsaved changes" className="h-1.5 w-1.5 shrink-0 rounded-full bg-[var(--declare)]" />
        )}
      </Link>
    </section>
  );
}

/* ── Schema ────────────────────────────────────────────────────────────── */

/** The described columns of one table; every view of the table shares this read. */
export function useTableDescription(table: TableName | null) {
  const { tenant, principal_id } = useTenantSession();
  return useQuery({
    ...bifrostTableDescriptionQueryOptions(tenant, principal_id, table?.namespace ?? '', table?.name ?? ''),
    enabled: table !== null,
  });
}

/**
 * The columns the shared filter leaves in the shared group. Managed columns
 * already include the two correlation columns a writer supplies.
 */
export function useShownFields(description: BifrostTableDescription) {
  const [, { managed, columnFilter }] = useQuerySession();
  const all = managed ? description.envelope_fields : description.user_fields;
  const needle = columnFilter.trim().toLowerCase();
  return { all, shown: all.filter((field) => field.name.toLowerCase().includes(needle)) };
}

const GROUPS = [
  { value: 'declared', label: 'Declared' },
  { value: 'managed', label: 'Managed' },
] as const;

export function ColumnGroups({ className }: { readonly className?: string }) {
  const [session, { managed }] = useQuerySession();
  return (
    <Segmented
      label="Column group"
      options={GROUPS}
      value={managed ? 'managed' : 'declared'}
      onChange={(group) => session.update({ managed: group === 'managed' })}
      className={className}
    />
  );
}

export function ColumnSearch({ className }: { readonly className?: string }) {
  const [session, { columnFilter }] = useQuerySession();
  return (
    <SearchInput
      label="Find a column"
      value={columnFilter}
      onChange={(value) => session.update({ columnFilter: value })}
      className={className}
    />
  );
}

export function NoColumns() {
  const [session, { columnFilter }] = useQuerySession();
  return (
    <div className="px-2 py-3 text-[13px] text-[var(--muted)]">
      {columnFilter ? 'No matching columns.' : 'No columns in this group.'}{' '}
      {columnFilter && (
        <Button type="button" size="xs" variant="ghost" onClick={() => session.update({ columnFilter: '' })}>
          Clear filter
        </Button>
      )}
    </div>
  );
}

const GLYPHS = { number: Hash, time: Clock3, nested: Braces } as const satisfies Partial<Record<TypeGroup, unknown>>;

export function TypeGlyph({ field }: { readonly field: FieldSpec2 }) {
  const group = typeGroup(typeLabel(field.data_type));
  if (group === 'text') {
    return (
      <span aria-hidden="true" className="w-4 shrink-0 text-center font-mono text-[11px] text-[var(--muted)]">
        Aa
      </span>
    );
  }
  const Glyph = GLYPHS[group];
  return <Glyph size={12} aria-hidden="true" className="w-4 shrink-0 text-[var(--muted)]" />;
}

/** A name that may break after its underscores. */
export function WrappedName({ name }: { readonly name: string }) {
  return name.split('_').map((part, index, parts) => (
    <Fragment key={index}>
      {part}
      {index < parts.length - 1 && (
        <>
          _<wbr />
        </>
      )}
    </Fragment>
  ));
}

export const nullability = (field: FieldSpec2) => (field.nullable ? 'Nullable' : 'Required');

/** One page at a time of the authorized tables, by namespace. Listing never describes them. */
function TableList({
  prefix,
  onPick,
}: {
  /** What the reader typed; the server matches it from the start of a table's name. */
  readonly prefix: string;
  readonly onPick: () => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const [session, { table: selected }] = useQuerySession();
  const query = useInfiniteQuery(bifrostTablesQueryOptions(tenant, principal_id, namePrefix(prefix.trim())));
  return (
    <PagedRead query={query} loading="Loading tables…" more="Load more">
      {(pages) => {
        const tables = pages.flat();
        if (tables.length === 0) return <p className="m-0 px-2 py-2 text-[13px] text-[var(--muted)]">No matching tables.</p>;
        return tables.map((table, index) => {
          const { namespace, name, status } = table;
          const active = selected !== null && fullName(selected) === fullName(table);
          return (
            <Fragment key={fullName(table)}>
              {/* The listing is in name order, so each namespace is one run. */}
              {tables[index - 1]?.namespace !== namespace && (
                <h3 className="m-0 px-[9px] pt-2 pb-1 text-[12px] font-medium text-[var(--muted)]">{shortName(namespace)}</h3>
              )}
              <button
                type="button"
                aria-current={active ? 'true' : undefined}
                title={fullName(table)}
                onClick={() => {
                  if (!active) session.update({ table: { namespace, name }, columnFilter: '', managed: false });
                  onPick();
                }}
                className={cn(ROW, 'font-mono text-[12px]', active && ROW_ACTIVE)}
              >
                <span className="min-w-0 truncate">{name}</span>
                {status !== 'Active' && <span className="ml-auto font-sans text-[11px]">{status}</span>}
              </button>
            </Fragment>
          );
        });
      }}
    </PagedRead>
  );
}

/** The authorized tables, narrowed by what the reader types. The caller holds the prefix, so it outlives a hidden list. */
export function TableBrowserList({
  prefix,
  onPrefix,
  onPick = () => {},
  listClassName,
}: {
  readonly prefix: string;
  readonly onPrefix: (prefix: string) => void;
  readonly onPick?: () => void;
  readonly listClassName?: string;
}) {
  return (
    <>
      <SearchInput label="Filter tables by prefix" placeholder="Starts with, e.g. traces" value={prefix} onChange={onPrefix} />
      <div className={listClassName}>
        <TableList prefix={prefix} onPick={onPick} />
      </div>
    </>
  );
}

/**
 * What a paged read has so far, then the button for its next page or the reason there is none.
 * A refusal that withdraws the list also withdraws the pages already read.
 */
export function PagedRead<T>({
  query,
  loading,
  more,
  children,
}: {
  readonly query: Pick<
    UseQueryResult<{ readonly pages: readonly T[] }, Error>,
    'data' | 'error' | 'isFetching'
  > & {
    readonly refetch: () => unknown;
    readonly hasNextPage: boolean;
    readonly isFetchingNextPage: boolean;
    readonly isFetchNextPageError: boolean;
    readonly fetchNextPage: () => unknown;
  };
  readonly loading: string;
  readonly more: string;
  readonly children: (pages: readonly T[]) => ReactNode;
}) {
  const { data, error, isFetching, refetch } = query;
  if (!data || isWithdrawn(error)) {
    return (
      <ReadState query={{ data: undefined, error, isFetching, refetch }} loading={loading}>
        {() => null}
      </ReadState>
    );
  }
  return (
    <>
      {children(data.pages)}
      {error && <ProblemNotice problem={shownProblem(error)} />}
      {query.hasNextPage && (
        <div className="p-2">
          <Button type="button" size="xs" disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
            {query.isFetchNextPageError && <CircleAlert size={13} aria-hidden="true" />}
            {query.isFetchingNextPage ? 'Loading…' : more}
          </Button>
        </div>
      )}
    </>
  );
}
