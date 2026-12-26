/** What every list of saved analytics assets shares: its read, its filters and how a row describes an asset. */
import type { ReactNode } from 'react';
import { useInfiniteQuery, type UseQueryResult } from '@tanstack/react-query';
import { CircleAlert, Eye, FileCode2, KeyRound, Search, Server, type LucideIcon } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { Button, FOCUS, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import type { AnalyticsAssetKind, AnalyticsAssetSummary } from '@spa/generated/contracts';
import { isWithdrawn, shownProblem } from '@spa/lib/problems';
import { analyticsLibraryQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

/* ── Sidebar ───────────────────────────────────────────────────────────── */

export const HEADING = 'm-0 mx-[9px] mb-1.5 text-[13px] font-semibold text-[var(--muted)]';
export const ROW = cn(
  'flex min-h-8 w-full cursor-pointer items-center gap-[7px] rounded-md border-0 bg-transparent px-1.5 text-left text-[13px] text-[var(--muted)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
  FOCUS,
  'focus-visible:-outline-offset-2',
);
export const ROW_ACTIVE = 'bg-[var(--declare-soft)] font-semibold text-[var(--declare)]';

/** One choice in a sidebar list. */
export function SidebarRow({
  active = false,
  icon,
  trailing,
  onClick,
  children,
}: {
  readonly active?: boolean;
  readonly icon: ReactNode;
  readonly trailing?: ReactNode;
  readonly onClick: () => void;
  readonly children: ReactNode;
}) {
  return (
    <button type="button" aria-current={active ? 'true' : undefined} onClick={onClick} className={cn(ROW, active && ROW_ACTIVE)}>
      {icon}
      <span className="min-w-0 flex-1 truncate">{children}</span>
      {trailing}
    </button>
  );
}

/* ── Controls ──────────────────────────────────────────────────────────── */

/** A choice between a few named values. */
export function Segmented<T extends string>({
  label,
  options,
  value,
  onChange,
  className,
}: {
  readonly label: string;
  readonly options: readonly { readonly value: T; readonly label: string; readonly icon?: LucideIcon }[];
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
          {option.icon && <option.icon size={15} aria-hidden="true" className="mr-1.5 inline-block shrink-0 align-[-2px] max-[535px]:hidden" />}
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
        // It filters as it is typed, so Enter must not submit a form around it.
        onKeyDown={(event) => event.key === 'Enter' && event.preventDefault()}
        className="w-full min-w-0 pl-8 text-[13px]"
      />
    </div>
  );
}

/* ── Reads ─────────────────────────────────────────────────────────────── */

/**
 * The saved assets of one kind, narrowed to a Service family when one is
 * chosen, with the families the reader can choose from.
 */
export function useAssetLibrary(kind: AnalyticsAssetKind, family: string | null, archived: boolean) {
  const { tenant, principal_id } = useTenantSession();
  const scope = { kind, ...(archived && { include_archived: true }) };
  const everything = useInfiniteQuery(analyticsLibraryQueryOptions(tenant, principal_id, scope));
  const narrowed = useInfiniteQuery({
    ...analyticsLibraryQueryOptions(tenant, principal_id, { ...scope, service_family: family }),
    enabled: family !== null,
  });
  // No read lists every family, so these are the ones the loaded rows name.
  const pages = isWithdrawn(everything.error) ? [] : (everything.data?.pages ?? []);
  const seen = pages.flatMap(({ assets }) => assets.map(familyOf));
  const families = [...new Set([...seen, family])].filter((name) => name !== null).sort();
  return { library: family === null ? everything : narrowed, families };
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
  /** Leave out when the caller places its own `NextPageButton`. */
  readonly more?: string;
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
      {more !== undefined && query.hasNextPage && (
        <div className="p-2">
          <NextPageButton query={query}>{more}</NextPageButton>
        </div>
      )}
    </>
  );
}

/** Reads one more page; absent on the last one. */
export function NextPageButton({
  query,
  variant,
  children,
}: {
  readonly query: {
    readonly hasNextPage: boolean;
    readonly isFetchingNextPage: boolean;
    readonly isFetchNextPageError: boolean;
    readonly fetchNextPage: () => unknown;
  };
  readonly variant?: 'ghost';
  readonly children: ReactNode;
}) {
  if (!query.hasNextPage) return null;
  return (
    <Button type="button" size="xs" variant={variant} disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
      {query.isFetchNextPageError && <CircleAlert size={13} aria-hidden="true" />}
      {query.isFetchingNextPage ? 'Loading…' : children}
    </Button>
  );
}

/* ── Rows ──────────────────────────────────────────────────────────────── */

/** A cell of a library table, in its heading and its rows. */
export const CELL = 'truncate px-3 text-[13px] first:pl-5 last:pr-5 max-[740px]:px-1.5 max-[740px]:first:pl-3 max-[740px]:last:pr-3';
/** Columns a phone has no room for. */
export const WIDE = 'max-[740px]:hidden';

export const familyOf = (asset: AnalyticsAssetSummary): string | null => asset.association?.service_family.name ?? null;

/** A Service family's name; `none` stands in for an asset associated with no family. */
export function Family({ name, none = '—' }: { readonly name: string | null; readonly none?: ReactNode }) {
  if (name === null) return <span className="text-[var(--muted)]">{none}</span>;
  return (
    <span title={name} className="flex min-w-0 items-center gap-2">
      <Server size={14} aria-hidden="true" className={cn('shrink-0 text-[var(--muted)]', WIDE)} />
      <span className="truncate">{name}</span>
    </span>
  );
}

export function Access({ access }: { readonly access: AnalyticsAssetSummary['access'] }) {
  const [Icon, label] = access.manage
    ? ([KeyRound, 'Manage'] as const)
    : access.edit
      ? ([FileCode2, 'Edit'] as const)
      : ([Eye, 'Read'] as const);
  return (
    <span className="inline-flex items-center gap-2">
      <Icon size={14} aria-hidden="true" className="shrink-0" />
      {label}
    </span>
  );
}
