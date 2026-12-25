/**
 * The Registry (`/t/$tenantKey/cards`): every readable Card version, one row
 * each, oldest registration first. The URL holds the filters, so a link, a
 * reload or Back restores the same list. Rows come from the list alone.
 */
import { useEffect, useState } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ArrowRight, Boxes } from 'lucide-react';
import { CardLink, KIND_ICONS } from '@spa/components/CardLink';
import {
  CELL,
  HEADING,
  NextPageButton,
  PagedRead,
  ROW,
  ROW_ACTIVE,
  SearchInput,
  WIDE,
} from '@spa/components/library';
import { Button, Checkbox, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { CardKind, CardSummary } from '@spa/generated/contracts';
import { fmtAgo, fmtCode, fmtShortId } from '@spa/lib/format';
import { CARD_KINDS, CARD_STATUSES, cardFilter, useSettled, type CardsSearch } from '@spa/lib/investigation';
import { cardListQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { SidebarExtra, useSidebarVisible, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { CopyIcon, Lifecycle } from './parts';

/** The Registry's kinds in the sidebar, on the list and on each Card. */
export function KindSidebar({ kind, search }: { readonly kind?: CardKind; readonly search?: CardsSearch }) {
  const { tenant } = useTenantSession();
  return (
    <SidebarExtra>
      <nav aria-label="Card kind" className="grid min-w-0 grid-cols-[minmax(0,1fr)] pt-1">
        <h2 className={HEADING}>Card kind</h2>
        {[undefined, ...CARD_KINDS].map((each) => {
          const Icon = each ? KIND_ICONS[each] : Boxes;
          return (
            <Link
              key={each ?? 'all'}
              to={`/t/${encodeURIComponent(tenant)}/cards` as never}
              search={{ ...search, kind: each } as never}
              activeOptions={{ exact: true }}
              aria-current={each === kind ? 'true' : undefined}
              className={cn(ROW, each === kind && ROW_ACTIVE)}
            >
              <Icon size={15} aria-hidden="true" className="shrink-0" />
              {each ?? 'All kinds'}
            </Link>
          );
        })}
      </nav>
    </SidebarExtra>
  );
}

export default function CardsPage({ search }: { readonly search: CardsSearch }) {
  const { tenant, principal_id } = useTenantSession();
  const navigate = useNavigate();
  const sidebar = useSidebarVisible();
  const { kind, status, prerelease } = search;

  const apply = (change: Partial<CardsSearch>) =>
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

  const cards = useInfiniteQuery(
    cardListQueryOptions(tenant, principal_id, {
      kind,
      status,
      filter: cardFilter(search.q),
      include_prerelease: prerelease === 1 || undefined,
    }),
  );
  const filtered = Boolean(search.q || kind || status);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <h1 className="sr-only">Cards</h1>
      <KindSidebar kind={kind} search={search} />
      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-2.5 max-[740px]:px-3">
        <SearchInput
          label="Filter Cards"
          placeholder={'Filter by name or labels.team = "support"'}
          value={text}
          onChange={setText}
          className="min-w-[180px] flex-1 max-[740px]:basis-full"
        />
        {!sidebar && (
          <SelectMenu
            ariaLabel="Card kind"
            value={kind ?? ''}
            options={[{ value: '', label: 'All kinds' }, ...CARD_KINDS.map((each) => ({ value: each, label: each }))]}
            onChange={(next) => apply({ kind: (next || undefined) as CardKind | undefined })}
            triggerClassName="px-2.5 text-[13px]"
          />
        )}
        <SelectMenu
          ariaLabel="Status"
          value={status ?? ''}
          options={[
            { value: '', label: 'All statuses' },
            ...CARD_STATUSES.map((each) => ({ value: each, label: fmtCode(each) })),
          ]}
          onChange={(next) => apply({ status: (next || undefined) as CardsSearch['status'] })}
          triggerClassName="px-2.5 text-[13px]"
        />
        <Checkbox
          label="Include prereleases"
          checked={prerelease === 1}
          onChange={(event) => apply({ prerelease: event.currentTarget.checked ? 1 : undefined })}
          className="text-[13px]"
        />
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto">
        <PagedRead query={cards} loading="Loading Cards…">
          {(pages) => {
            const shown = pages.flatMap(({ items }) => items);
            if (shown.length === 0) {
              return (
                <div className="px-5 py-6 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  {filtered ? (
                    <>
                      No matching Cards.{' '}
                      <Button
                        type="button"
                        size="xs"
                        variant="ghost"
                        onClick={() => {
                          setText('');
                          apply({ q: undefined, kind: undefined, status: undefined });
                        }}
                      >
                        Clear filters
                      </Button>
                    </>
                  ) : (
                    'No Cards you can read.'
                  )}
                </div>
              );
            }
            return (
              <>
                <CardTable cards={shown} />
                <div className="flex min-h-[46px] items-center gap-3 px-5 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  <span role="status">{shown.length} shown · registration order, oldest first</span>
                  <span className="ml-auto">
                    <NextPageButton query={cards} variant="ghost">
                      More Cards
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

function CardTable({ cards }: { readonly cards: readonly CardSummary[] }) {
  const timeZone = readTimeZoneMode();
  return (
    <table aria-label="Cards" className="w-full table-fixed border-collapse text-left">
      <TableHead>
        <tr>
          <th scope="col" className={cn(CELL, 'w-[16%] max-[740px]:w-[30%]')}>
            Kind
          </th>
          <th scope="col" className={CELL}>
            Name
          </th>
          <th scope="col" className={cn(CELL, 'w-[14%] max-[740px]:w-[24%]')}>
            Version
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[15%]')}>
            Status
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[16%]')}>
            UID
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[11%] text-right')}>
            Updated
          </th>
        </tr>
      </TableHead>
      <tbody>
        {cards.map((card) => {
          const Icon = KIND_ICONS[card.kind];
          return (
            <TableRow key={card.card_uid} data-card-uid={card.card_uid} className="h-9 border-[var(--border-soft)]">
              <td className={CELL}>
                <span className="flex min-w-0 items-center gap-2">
                  <Icon size={15} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
                  <span className="truncate">{card.kind}</span>
                </span>
              </td>
              <td className={CELL}>
                <CardLink
                  card={{ ...card, uid: card.card_uid }}
                  className="block font-semibold text-[var(--text)] hover:text-[var(--declare)]"
                >
                  {card.name}
                </CardLink>
              </td>
              <td className={cn(CELL, 'font-mono text-[12px]')}>{card.version}</td>
              <td className={cn(CELL, WIDE)}>
                <Lifecycle phase={card.status} />
              </td>
              <td className={cn(CELL, WIDE, 'font-mono text-[12px] text-[var(--muted)]')}>
                <span className="inline-flex items-center gap-2" title={card.card_uid}>
                  {fmtShortId(card.card_uid)}
                  <CopyIcon text={card.card_uid} label={`Copy UID of ${card.name} ${card.version}`} />
                </span>
              </td>
              <td title={fmtTimestamp(card.updated_at, timeZone)} className={cn(CELL, WIDE, 'text-right text-[var(--muted)]')}>
                {fmtAgo(Date.parse(card.updated_at))}
              </td>
            </TableRow>
          );
        })}
      </tbody>
    </table>
  );
}
