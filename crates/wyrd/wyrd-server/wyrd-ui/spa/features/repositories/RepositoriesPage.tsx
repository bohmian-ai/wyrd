/**
 * Review → Repositories (`/t/$tenantKey/repositories`): every Repository Card
 * family and every repository the GitHub connection reaches without a Card.
 * GitHub access, the selected version and readiness are separate facts, so
 * each has its own column.
 */
import { useEffect, useState } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { ArrowRight, GitBranch } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { CELL, NextPageButton, PagedRead, SearchInput, Segmented, WIDE } from '@spa/components/library';
import { Mark } from '@spa/components/settings/controls';
import { FOCUS, LINK, Notice, StatusBadge, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { RepositoryEntry } from '@spa/generated/contracts';
import { holdsPermission } from '@spa/lib/account';
import { REPOSITORY_SHOWS, useSettled, type RepositoriesSearch } from '@spa/lib/investigation';
import { githubConnectionQueryOptions, repositoriesQueryOptions } from '@spa/lib/queries';
import { TopBarActions, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { READINESS } from './readiness';

const SHOW_LABELS = { ready: 'Ready', inactive: 'Not verifying', undeclared: 'No Card' } as const;

export default function RepositoriesPage({ search }: { readonly search: RepositoriesSearch }) {
  const { tenant, principal_id, permissions } = useTenantSession();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(tenant)}`;
  const apply = (change: Partial<RepositoriesSearch>) =>
    void navigate({ to: '.', search: { ...search, ...change } as never, replace: 'q' in change, resetScroll: false });

  // The field leads the URL while typing, and follows it when a link or Back changes it.
  const [text, setText] = useState(search.q ?? '');
  const [shownQuery, setShownQuery] = useState(search.q);
  if (search.q !== shownQuery) {
    setShownQuery(search.q);
    if ((search.q ?? '') !== text.trim()) setText(search.q ?? '');
  }
  const settled = useSettled(text).trim();
  useEffect(() => {
    if (settled === text.trim() && settled !== (search.q ?? '')) apply({ q: settled || undefined });
    // Only settled typing moves the URL.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [settled]);

  const readsConnection = holdsPermission(permissions, 'github_connections:read');
  const connection = useQuery({ ...githubConnectionQueryOptions(tenant, principal_id), enabled: readsConnection });
  const repositories = useInfiniteQuery(
    repositoriesQueryOptions(tenant, principal_id, {
      ...(search.q && { query: search.q }),
      ...(search.show && { show: search.show }),
    }),
  );

  return (
    <div className="flex h-full min-h-0 flex-col">
      <TopBarActions>
        <Link to={`${base}/settings/integrations` as never} className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]')}>
          <Mark method="github" size={14} />
          GitHub connection
        </Link>
      </TopBarActions>
      <h1 className="sr-only">Repositories</h1>
      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-2.5 max-[740px]:px-3">
        <SearchInput
          label="Search repositories"
          placeholder="Search by Card or GitHub repository"
          value={text}
          onChange={setText}
          className="min-w-[180px] flex-1"
        />
        <Segmented
          label="Readiness"
          value={search.show ?? 'all'}
          onChange={(show) => apply({ show: show === 'all' ? undefined : show })}
          options={[{ value: 'all', label: 'All' }, ...REPOSITORY_SHOWS.map((each) => ({ value: each, label: SHOW_LABELS[each] }))]}
        />
      </div>
      {connection.data && connection.data.state !== 'active' && (
        <div className="px-5 pt-3 max-[740px]:px-3">
          <Notice
            title={connection.data.state === 'suspended' ? 'The GitHub installation is suspended' : 'GitHub is not connected'}
            detail={
              <>
                Pull requests do not start verification.{' '}
                <Link to={`${base}/settings/integrations` as never} className={LINK}>
                  Open the GitHub connection
                </Link>
              </>
            }
          />
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-y-auto">
        <PagedRead query={repositories} loading="Loading repositories…">
          {(pages) => {
            const items = pages.flatMap((page) => page.items);
            const total = pages[0]?.total ?? 0;
            if (items.length === 0) {
              return (
                <p className="m-0 px-5 py-6 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  {search.q || search.show ? 'No matching repositories.' : 'No repositories you can read.'}
                </p>
              );
            }
            return (
              <>
                <RepositoryTable items={items} readsConnection={readsConnection} />
                <div className="flex min-h-[46px] items-center gap-3 px-5 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  <span role="status">
                    {items.length} of {total} shown
                    {pages[0]?.undeclared_included === false && ' · repositories without a Card are hidden from you'}
                  </span>
                  <span className="ml-auto">
                    <NextPageButton query={repositories} variant="ghost">
                      More repositories
                      <ArrowRight size={14} aria-hidden="true" />
                    </NextPageButton>
                  </span>
                </div>
              </>
            );
          }}
        </PagedRead>
      </div>
    </div>
  );
}

function RepositoryTable({ items, readsConnection }: { readonly items: readonly RepositoryEntry[]; readonly readsConnection: boolean }) {
  const { tenant } = useTenantSession();
  return (
    <table aria-label="Repositories" className="w-full table-fixed border-collapse text-left">
      <TableHead>
        <tr>
          <th scope="col" className={CELL}>
            Repository
          </th>
          <th scope="col" className={cn(CELL, 'w-[26%] max-[740px]:w-[40%]')}>
            Auto-verification
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[13%]')}>
            GitHub access
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[17%]')}>
            Selected version
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[9%] text-right')}>
            Bindings
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[10%]')}>
            <span className="sr-only">Declare</span>
          </th>
        </tr>
      </TableHead>
      <tbody>
        {items.map((each) => {
          const { tone, label, why } = READINESS[each.readiness];
          const name = each.name ?? each.full_name ?? each.repository_id ?? 'Unknown repository';
          return (
            <TableRow
              key={`${each.name ?? ''}:${each.repository_id ?? ''}`}
              data-repository={each.name ?? each.repository_id}
              data-readiness={each.readiness}
              className="h-[52px] border-[var(--border-soft)]"
            >
              <td className={CELL}>
                <span className="flex min-w-0 items-center gap-2.5">
                  <GitBranch size={15} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
                  <span className="min-w-0">
                    {each.name && each.opens ? (
                      <CardLink
                        card={{ kind: 'Repository', name: each.name, version: each.opens }}
                        className="block font-semibold text-[var(--text)] hover:text-[var(--declare)]"
                      >
                        {name}
                      </CardLink>
                    ) : (
                      <span className="block truncate font-semibold">{name}</span>
                    )}
                    {each.name && each.full_name && (
                      <span className="block truncate text-[12.5px] text-[var(--muted)]">{each.full_name}</span>
                    )}
                  </span>
                </span>
              </td>
              <td className={CELL}>
                <StatusBadge tone={tone} className="text-[13px]">
                  {label}
                </StatusBadge>
                <span className={cn('block truncate text-[12.5px] text-[var(--muted)]', WIDE)}>{why}</span>
              </td>
              <td className={cn(CELL, WIDE)}>{each.full_name ? 'Granted' : 'Not granted'}</td>
              <td className={cn(CELL, WIDE)}>
                {each.selected_version ? <span className="font-mono text-[12.5px]">v{each.selected_version}</span> : '—'}
                {each.versions > 1 && <span className="text-[var(--muted)]"> +{each.versions - 1}</span>}
              </td>
              <td className={cn(CELL, WIDE, 'text-right tabular-nums')}>{each.bindings}</td>
              <td className={cn(CELL, WIDE, 'text-right')}>
                {each.readiness === 'undeclared' && each.repository_id && readsConnection && (
                  <Link
                    to={`/t/${encodeURIComponent(tenant)}/repositories/declare/${encodeURIComponent(each.repository_id)}` as never}
                    aria-label={`Declare ${name}`}
                    className={cn(LINK, 'text-[13px]', FOCUS)}
                  >
                    Declare
                  </Link>
                )}
              </td>
            </TableRow>
          );
        })}
      </tbody>
    </table>
  );
}
