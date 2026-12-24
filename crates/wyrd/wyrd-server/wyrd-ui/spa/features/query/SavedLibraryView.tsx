/**
 * Saved queries and charts (`/query?tab=saved`), most recently saved first.
 * Rows come from the list alone; opening one shows its SQL without running it.
 */
import { useState } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ArrowDown, Eye, FileCode2, KeyRound, Layers, Server } from 'lucide-react';
import { Badge, Button, Checkbox, FOCUS, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { AnalyticsAssetSummary } from '@spa/generated/contracts';
import { fmtAgo } from '@spa/lib/format';
import { isWithdrawn } from '@spa/lib/problems';
import { analyticsLibraryQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { SidebarExtra, TopBarActions, useSidebarVisible, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  CurrentDraftLink,
  HEADING,
  KindIcon,
  PagedRead,
  RecentlyOpened,
  ResumeDraft,
  SearchInput,
  Segmented,
  SidebarRow,
  queryLocation,
} from './shared';

const KINDS = [
  { value: 'query', label: 'Queries' },
  { value: 'chart', label: 'Charts' },
] as const;
type Kind = (typeof KINDS)[number]['value'];

export function SavedLibraryView() {
  const { tenant, principal_id } = useTenantSession();
  const sidebar = useSidebarVisible();
  const [kind, setKind] = useState<Kind>('query');
  const [search, setSearch] = useState('');
  const [family, setFamily] = useState<string | null>(null);
  const [archived, setArchived] = useState(false);

  const scope = { kind, ...(archived && { include_archived: true }) };
  const everything = useInfiniteQuery(analyticsLibraryQueryOptions(tenant, principal_id, scope));
  const narrowed = useInfiniteQuery({
    ...analyticsLibraryQueryOptions(tenant, principal_id, { ...scope, service_family: family }),
    enabled: family !== null,
  });
  const library = family === null ? everything : narrowed;

  // No read lists every family, so these are the ones the loaded rows name.
  const pages = isWithdrawn(everything.error) ? [] : (everything.data?.pages ?? []);
  const seen = pages.flatMap(({ assets }) => assets.map(familyOf));
  const families = [...new Set([...seen, family])].filter((name) => name !== null).sort();
  const noun = kind === 'query' ? 'queries' : 'charts';
  const needle = search.trim().toLowerCase();
  const filtered = needle !== '' || family !== null;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <h1 className="sr-only">Saved queries and charts</h1>
      <TopBarActions>
        <ResumeDraft />
      </TopBarActions>
      <SidebarExtra>
        <div className="grid gap-4 pt-1">
          <RecentlyOpened />
          <section aria-label="Service family">
            <h2 className={HEADING}>Service family</h2>
            <SidebarRow active={family === null} icon={<Layers size={15} aria-hidden="true" className="shrink-0" />} onClick={() => setFamily(null)}>
              All services
            </SidebarRow>
            {families.map((name) => (
              <SidebarRow
                key={name}
                active={family === name}
                icon={<Server size={15} aria-hidden="true" className="shrink-0" />}
                onClick={() => setFamily(name)}
              >
                {name}
              </SidebarRow>
            ))}
          </section>
          <CurrentDraftLink />
        </div>
      </SidebarExtra>

      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-2.5 max-[740px]:px-3">
        <Segmented label="Kind" options={KINDS} value={kind} onChange={setKind} />
        <SearchInput
          label={`Search ${noun}`}
          value={search}
          onChange={setSearch}
          className="min-w-[180px] flex-1 max-[740px]:basis-full"
        />
        {!sidebar && (
          <SelectMenu
            ariaLabel="Service family"
            value={family ?? ''}
            options={[{ value: '', label: 'All services' }, ...families.map((name) => ({ value: name, label: name }))]}
            onChange={(name) => setFamily(name || null)}
            triggerClassName="px-2.5 text-[13px]"
          />
        )}
        <Checkbox
          label="With archived"
          checked={archived}
          onChange={(event) => setArchived(event.currentTarget.checked)}
          className="text-[13px] text-[var(--muted)]"
        />
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto">
        <PagedRead query={library} loading={`Loading saved ${noun}…`} more="Older">
          {(pages) => {
            const loaded = pages.flatMap(({ assets }) => assets);
            const shown = loaded.filter(({ title }) => title.toLowerCase().includes(needle));
            return (
              <>
                <div className="flex min-h-[46px] flex-wrap items-center gap-x-2.5 px-5 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{kind === 'query' ? 'Queries' : 'Charts'}</h2>
                  <span role="status">
                    {shown.length} shown
                    {needle !== '' && library.hasNextPage && ` · searched the ${loaded.length} loaded so far`}
                  </span>
                  <span className="ml-auto">Last saved first</span>
                </div>
                {shown.length === 0 ? (
                  <div className="border-t border-[var(--border)] px-5 py-6 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                    {filtered ? 'No matches.' : library.hasNextPage ? `No ${noun} you can read on this page.` : `No saved ${noun}.`}{' '}
                    {filtered && (
                      <Button
                        type="button"
                        size="xs"
                        variant="ghost"
                        onClick={() => {
                          setSearch('');
                          setFamily(null);
                        }}
                      >
                        Clear filters
                      </Button>
                    )}
                  </div>
                ) : (
                  <Library tenant={tenant} kind={kind} assets={shown} />
                )}
              </>
            );
          }}
        </PagedRead>
      </div>
    </div>
  );
}

const familyOf = (asset: AnalyticsAssetSummary): string | null => asset.association?.service_family.name ?? null;

const CELL = 'truncate px-3 text-[13px] first:pl-5 last:pr-5 max-[740px]:px-1.5 max-[740px]:first:pl-3 max-[740px]:last:pr-3';
/** Columns a phone has no room for. */
const WIDE = 'max-[740px]:hidden';

function Library({
  tenant,
  kind,
  assets,
}: {
  readonly tenant: string;
  readonly kind: Kind;
  readonly assets: readonly AnalyticsAssetSummary[];
}) {
  const timeZone = readTimeZoneMode();
  return (
    <table aria-label="Saved definitions" className="w-full table-fixed border-collapse text-left">
      <TableHead className="border-b-0 shadow-[inset_0_1px_0_var(--border),inset_0_-1px_0_var(--border)]">
        <tr>
          <th scope="col" className={cn(CELL, 'w-[36%] max-[740px]:w-[44%]')}>
            Title
          </th>
          <th scope="col" className={CELL}>
            Service family
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[12%]')}>
            Revision
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[14%]')}>
            Access
          </th>
          <th scope="col" aria-sort="descending" className={CELL}>
            <span className="inline-flex items-center gap-1">
              Last saved
              <ArrowDown size={13} aria-hidden="true" className="text-[var(--declare)]" />
            </span>
          </th>
        </tr>
      </TableHead>
      <tbody>
        {assets.map((asset) => (
          <TableRow key={asset.id} className="border-[var(--border-soft)]">
            <td className={CELL}>
              <span className="flex min-w-0 items-center gap-2">
                <span className={cn('inline-flex text-[var(--declare)]', WIDE)}>
                  <KindIcon kind={kind} size={15} />
                </span>
                <Link
                  {...queryLocation(tenant, { asset: asset.id })}
                  data-saved-asset-id={asset.id}
                  title={asset.title}
                  className={cn(
                    'min-w-0 truncate rounded-sm font-semibold text-[var(--text)] no-underline hover:text-[var(--declare)] hover:underline',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  {asset.title}
                </Link>
                {asset.archived_at && <Badge>Archived</Badge>}
              </span>
            </td>
            <td className={cn(CELL, 'text-[var(--text)]')}>
              <Family name={familyOf(asset)} />
            </td>
            <td className={cn(CELL, WIDE, 'font-mono text-[12px] text-[var(--muted)]')}>r{asset.revision}</td>
            <td className={cn(CELL, WIDE, 'text-[var(--muted)]')}>
              <Access access={asset.access} />
            </td>
            <td title={fmtTimestamp(asset.updated_at, timeZone)} className={cn(CELL, 'text-[var(--muted)]')}>
              {fmtAgo(Date.parse(asset.updated_at))}
            </td>
          </TableRow>
        ))}
      </tbody>
    </table>
  );
}

function Family({ name }: { readonly name: string | null }) {
  if (name === null) return <span className="text-[var(--muted)]">—</span>;
  return (
    <span title={name} className="flex min-w-0 items-center gap-2">
      <Server size={14} aria-hidden="true" className={cn('shrink-0 text-[var(--muted)]', WIDE)} />
      <span className="truncate">{name}</span>
    </span>
  );
}

function Access({ access }: { readonly access: AnalyticsAssetSummary['access'] }) {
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
