/**
 * What was sent through notification destinations. Delivery history lists each
 * dispatch once, at its latest outcome, with the selected one's attempts,
 * frozen target and execution beside the list. Test sends are listed apart:
 * they belong to no verification. Each page is one read, and a dispatch's
 * detail is read only when it is selected. Retries are automatic, so nothing
 * here sends anything.
 */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { ArrowUpRight, ChevronRight, History } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { ReadFailed } from '@spa/components/settings/controls';
import { Button, EmptyState, LINK, SelectMenu, StatusBadge, cn } from '@spa/components/ui/core';
import type { DeliveryFailureReason, DeliveryOutcome, DestinationDelivery, DestinationView } from '@spa/generated/contracts';
import { CARD_KINDS } from '@spa/lib/investigation';
import { currentData } from '@spa/lib/query';
import { DELIVERY_DAYS, deliveryHistoryQueryOptions, deliveryQueryOptions, destinationQueryOptions, destinationTestsQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  CARD,
  Facts,
  HEAD,
  HEADING,
  INSPECTOR,
  ListRow,
  OutcomeBadge,
  OutcomeCells,
  OutcomeHeads,
  PROVIDERS,
  ProviderIcon,
  Template,
  When,
  messageOf,
  receiverLabel,
  receiverOf,
  routingOf,
  spare,
  split,
  type Receiver,
} from './shared';

export interface HistorySearch {
  /** Only this destination's sends. */
  readonly destination?: string;
  readonly outcome?: string;
  readonly days?: number;
  /** The selected dispatch. */
  readonly delivery?: string;
}
type Change = (change: HistorySearch) => void;

const OUTCOMES: readonly { value: DeliveryOutcome | ''; label: string }[] = [
  { value: '', label: 'All outcomes' },
  { value: 'retrying', label: 'Retry scheduled' },
  { value: 'delivered', label: 'Delivered or accepted' },
  { value: 'failed', label: 'Failed' },
];
const RANGES = [7, 30, 90, 365].map((days) => ({ value: String(days), label: `Last ${days} days` }));

/** What each reason the server defines means to the person reading it. */
const REASONS: Readonly<Record<DeliveryFailureReason, (receiver: string) => string>> = {
  authority_refused: () => 'The owner of the binding may no longer send this. Nothing was sent.',
  authority_unavailable: () => 'The permission to send could not be checked. Nothing was sent.',
  destination_unavailable: () => 'The destination was disabled or removed. Nothing was sent.',
  operator_unavailable: () => 'The reaction can no longer be sent. Nothing was sent.',
  connection_unavailable: () => 'The connection is missing or disabled, or its settings no longer match this delivery. Nothing was sent.',
  credential_store_unavailable: () => 'The credential could not be read. Nothing was sent.',
  credential_invalid: () => 'The stored credential could not be opened. Nothing was sent.',
  invalid_request: () => 'The message could not be built. Nothing was sent.',
  destination_rejected: () => 'The address is not one Wyrd may send to.',
  destination_unreachable: (receiver) => `${receiver} could not be reached.`,
  attempt_timed_out: (receiver) => `${receiver} did not answer in time, so it may have received this.`,
  provider_transient: (receiver) => `${receiver} was temporarily unable to take this.`,
  provider_rejected: (receiver) => `${receiver} refused this. Check the connection and its access.`,
  deadline_exceeded: () => 'The time allowed for delivery ran out.',
  attempts_exhausted: () => 'Every attempt was used.',
};

/** The name in an exact `Kind/name@version`. */
const nameOf = (ref: string) => ref.slice(ref.indexOf('/') + 1, ref.lastIndexOf('@'));

/** Opens the exact Card `ref` names. */
function RefLink({ of: ref, uid, className }: { of: string; uid?: string; className?: string }) {
  const kind = CARD_KINDS.find((each) => ref.startsWith(`${each}/`));
  if (!kind) return ref;
  return <CardLink card={{ kind, name: nameOf(ref), version: ref.slice(ref.lastIndexOf('@') + 1), uid }} className={className} />;
}

/** What became of a delivery; a recorded reason the server no longer defines says only that it failed. */
export function explain({ outcome, reason }: Pick<DestinationDelivery, 'outcome' | 'reason'>, receiver: Receiver): string {
  if (outcome === 'delivered') {
    if (receiver === 'slack') return 'Slack confirmed the message was posted.';
    if (receiver === 'pager_duty') return 'PagerDuty accepted the event. Incident creation and paging are managed in PagerDuty.';
    return 'The endpoint accepted the request.';
  }
  const who = receiver === 'http' ? 'The endpoint' : PROVIDERS[receiver].label;
  const isKnown = (each: string | null): each is DeliveryFailureReason => each !== null && Object.hasOwn(REASONS, each);
  const why = isKnown(reason) ? REASONS[reason](who) : 'Delivery did not succeed.';
  return `${why} ${outcome === 'retrying' ? 'Wyrd will retry it automatically.' : 'Wyrd will not retry it.'}`;
}

function DeliveryDetail({
  id,
  destinations,
  isListRead,
  onSelect,
}: {
  id: string;
  destinations: readonly DestinationView[];
  isListRead: boolean;
  onSelect: (id: string) => void;
}) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const read = useQuery(deliveryQueryOptions(tenant, viewer, id));
  const sentTo = currentData(read)?.attempts[0].target?.destination_id;
  const listed = destinations.find((view) => view.destination_id === sentTo);
  // Its destination may be beyond the listed page; only then is that one read.
  const lookup = useQuery({ ...destinationQueryOptions(tenant, viewer, sentTo ?? ''), enabled: Boolean(sentTo) && isListRead && !listed });
  if (read.error) {
    return (
      <div className="p-[18px]">
        <ReadFailed read={read} title="This delivery could not be read" />
      </div>
    );
  }
  const detail = currentData(read);
  if (!detail) return <p className="m-0 p-[18px] text-[13px] text-[var(--muted)]">Reading…</p>;
  const [latest] = detail.attempts;
  const { target } = latest;
  const receiver = receiverOf(latest);
  const current = listed ?? currentData(lookup);
  const hasMoved = target && current && routingOf(current.channel) !== routingOf(target.channel);
  return (
    <div className="p-[18px] text-[13px]">
      <div className="flex flex-wrap items-center gap-2.5">
        <ProviderIcon kind={receiver} />
        <div className="min-w-[110px] flex-1">
          <h2 className="m-0 text-[15px] font-semibold tracking-[-0.025em] [overflow-wrap:anywhere]">{target?.name ?? 'HTTP request'}</h2>
          <p className="m-0 text-[12px] text-[var(--muted)]">{target ? PROVIDERS[target.channel.kind].label : 'Declared by the binding'}</p>
        </div>
        <OutcomeBadge receiver={receiver} outcome={latest.outcome} />
      </div>
      <div className="mt-4 rounded-md bg-[var(--surface-2)] p-3">
        <p className="m-0">{explain(latest, receiver)}</p>
        {latest.reason && <code className="mt-1 block font-mono text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">{latest.reason}</code>}
      </div>
      <h3 className={HEADING}>Verification</h3>
      <RefLink of={latest.verifier_ref} uid={latest.verifier_card_uid} className="mb-1 inline-block max-w-full" />
      <Facts
        facts={[
          ['Verified', <RefLink key="subject" of={latest.subject_ref} className="text-[12px]" />],
          [
            'Execution',
            <Link
              key="execution"
              to={`/t/${encodeURIComponent(tenant)}/verify/executions/${encodeURIComponent(latest.execution_id)}` as never}
              className={cn(LINK, 'font-mono text-[12px]')}
            >
              {latest.execution_id}
              <ArrowUpRight size={12} aria-hidden="true" className="ml-1 inline" />
            </Link>,
          ],
          ['Dispatch', latest.dispatch_id, true],
        ]}
      />
      <h3 className={HEADING}>Attempts</h3>
      <ol aria-label="Attempts" className="m-0 list-none p-0">
        {detail.attempts.map((attempt) => (
          <li key={`${attempt.attempt}-${attempt.outcome}`} className="border-b border-[var(--border)] py-1.5 text-[12px]">
            <div className="flex flex-wrap items-center justify-between gap-x-3">
              <OutcomeBadge receiver={receiver} outcome={attempt.outcome} />
              <span className="text-[var(--muted)]">{fmtTimestamp(attempt.occurred_at, 'utc')}</span>
            </div>
            {attempt !== latest && attempt.reason && <code className="font-mono text-[var(--muted)] [overflow-wrap:anywhere]">{attempt.reason}</code>}
            {attempt === latest && attempt.next_attempt_at && (
              <p className="m-0 text-[var(--muted)]">Next attempt from {fmtTimestamp(attempt.next_attempt_at, 'utc')}</p>
            )}
          </li>
        ))}
      </ol>
      {target && (
        <>
          <h3 className={HEADING}>At dispatch</h3>
          <Facts
            facts={[
              [PROVIDERS[target.channel.kind].routing, routingOf(target.channel), true],
              ...(hasMoved ? ([[`Current ${PROVIDERS[current.channel.kind].routing.toLowerCase()}`, routingOf(current.channel), true]] as const) : []),
              ['Connection', target.channel.connection],
              ['Revision', target.revision],
            ]}
          />
          {latest.outcome === 'retrying' && <p className="m-0 mt-2 text-[12px] text-[var(--muted)]">This retry keeps the original target and message.</p>}
          <h3 className={HEADING}>{target.message_source === 'binding' ? 'Binding override' : 'Destination default'}</h3>
          <Template text={messageOf(target.channel)} />
        </>
      )}
      {detail.siblings.length > 0 && (
        <>
          <h3 className={HEADING}>Same execution</h3>
          <ul aria-label="Same execution" className="m-0 grid list-none gap-1.5 p-0">
            {detail.siblings.map((sibling) => (
              <li key={sibling.dispatch_id}>
                <button
                  type="button"
                  onClick={() => onSelect(sibling.dispatch_id)}
                  className={cn(LINK, 'flex w-full items-center gap-2 rounded-md bg-[var(--surface-2)] px-3 py-2.5 text-left text-[12px] text-[var(--text)]')}
                >
                  <span className="min-w-0 flex-1 font-semibold [overflow-wrap:anywhere]">{sibling.target?.name ?? receiverLabel('http')}</span>
                  <OutcomeBadge receiver={receiverOf(sibling)} outcome={sibling.outcome} />
                  <ChevronRight size={14} aria-hidden="true" className="shrink-0" />
                </button>
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

function Filters({
  search,
  destinations,
  onChange,
  children,
}: {
  search: HistorySearch;
  destinations: readonly DestinationView[];
  onChange: Change;
  children?: ReactNode;
}) {
  const names = destinations.map((view) => ({ value: view.destination_id as string, label: view.name as string }));
  const isUnlisted = search.destination && !names.some(({ value }) => value === search.destination);
  return (
    <div className="mb-3.5 flex flex-wrap gap-2">
      <SelectMenu
        ariaLabel="Destination"
        options={[{ value: '', label: 'All destinations' }, ...(isUnlisted ? [{ value: search.destination!, label: 'One destination' }] : []), ...names]}
        value={search.destination ?? ''}
        onChange={(destination) => onChange({ destination: destination || undefined })}
      />
      {children}
      <SelectMenu
        ariaLabel="Range"
        options={RANGES}
        value={String(search.days ?? DELIVERY_DAYS)}
        placeholder={`Last ${search.days} days`}
        onChange={(days) => onChange({ days: Number(days) === DELIVERY_DAYS ? undefined : Number(days) })}
      />
    </div>
  );
}

/** The part of a paged list below its rows: reading, empty, a failed page, and the way to the next. */
function ListEnd({ read, isEmpty, empty, more }: {
  read: { isPending: boolean; hasNextPage: boolean; isFetchingNextPage: boolean; error: unknown; fetchNextPage: () => unknown };
  isEmpty: boolean;
  empty: ReactNode;
  more: string;
}) {
  if (read.isPending) return <p className="m-0 p-4 text-[13px] text-[var(--muted)]">Reading…</p>;
  if (isEmpty) return empty;
  if (!read.hasNextPage) return null;
  return (
    <div className="grid justify-items-start gap-2 border-t border-[var(--border)] px-3.5 py-3">
      {read.error ? <ReadFailed read={{ error: read.error, refetch: read.fetchNextPage }} title="The next page could not be read" /> : (
        <Button type="button" size="xs" disabled={read.isFetchingNextPage} onClick={() => void read.fetchNextPage()}>
          {read.isFetchingNextPage ? 'Reading…' : more}
        </Button>
      )}
    </div>
  );
}

const daysOf = ({ days }: HistorySearch) => (days && days > 0 && days <= 3_650 ? days : DELIVERY_DAYS);

export function DeliveryHistory({
  search,
  destinations,
  isListRead,
  onChange,
}: {
  search: HistorySearch;
  destinations: readonly DestinationView[];
  /** Whether `destinations` is what the viewer may list, rather than still being read. */
  isListRead: boolean;
  onChange: Change;
}) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const outcome = OUTCOMES.find((each) => each.value && each.value === search.outcome)?.value || undefined;
  const read = useInfiniteQuery(
    deliveryHistoryQueryOptions(tenant, viewer, { days: daysOf(search), destination_id: search.destination, outcome }),
  );
  const rows = read.data?.pages.flatMap((page) => page.items) ?? [];
  const isOpen = Boolean(search.delivery);
  return (
    <>
      <Filters search={search} destinations={destinations} onChange={(change) => onChange({ ...change, delivery: undefined })}>
        <SelectMenu ariaLabel="Outcome" options={OUTCOMES} value={outcome ?? ''} onChange={(value) => onChange({ outcome: value || undefined, delivery: undefined })} />
      </Filters>
      <div className={split(isOpen)}>
        {read.error && !read.data ? (
          <ReadFailed read={read} title="Delivery history unavailable" />
        ) : (
          <div className={cn(CARD, 'min-w-0 overflow-hidden')}>
            <table aria-label="Delivery history" className="w-full table-fixed border-collapse text-[13px]">
              <thead className={HEAD}>
                <tr className="h-9">
                  <th scope="col" className="px-3.5 font-normal">
                    Destination / Verifier
                  </th>
                  <th scope="col" className={cn(spare(isOpen), 'w-[24%] font-normal')}>
                    Execution
                  </th>
                  <OutcomeHeads outcome="Outcome" />
                </tr>
              </thead>
              <tbody>
                {rows.map((row) => (
                  <ListRow
                    key={row.dispatch_id}
                    id={row.dispatch_id}
                    kind={receiverOf(row)}
                    name={row.target?.name ?? receiverLabel('http')}
                    detail={nameOf(row.verifier_ref)}
                    selected={row.dispatch_id === search.delivery}
                    onSelect={() => onChange({ delivery: row.dispatch_id })}
                  >
                    <td className={cn(spare(isOpen), 'truncate font-mono text-[12px] text-[var(--muted)]')} title={row.execution_id}>
                      {row.execution_id}
                    </td>
                    <OutcomeCells delivery={row} />
                  </ListRow>
                ))}
              </tbody>
            </table>
            <ListEnd
              read={read}
              isEmpty={!rows.length}
              more="More deliveries"
              empty={
                <EmptyState
                  icon={<History size={18} />}
                  title={search.destination || outcome ? 'No deliveries match these filters' : 'No deliveries in this range'}
                  description="A delivery appears here once a verification has notified a destination you may read."
                />
              }
            />
          </div>
        )}
        {search.delivery && (
          <aside aria-label="Delivery details" className={INSPECTOR}>
            <DeliveryDetail key={search.delivery} id={search.delivery} destinations={destinations} isListRead={isListRead} onSelect={(delivery) => onChange({ delivery })} />
          </aside>
        )}
      </div>
    </>
  );
}

export function TestHistory({ search, destinations, onChange }: { search: HistorySearch; destinations: readonly DestinationView[]; onChange: Change }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const read = useInfiniteQuery(destinationTestsQueryOptions(tenant, viewer, { days: daysOf(search), destination_id: search.destination }));
  const rows = read.data?.pages.flatMap((page) => page.items) ?? [];
  return (
    <>
      <Filters search={search} destinations={destinations} onChange={onChange} />
      {read.error && !read.data ? (
        <ReadFailed read={read} title="Test sends unavailable" />
      ) : (
        <div className={cn(CARD, 'overflow-hidden')}>
          <table aria-label="Test sends" className="w-full table-fixed border-collapse text-[13px]">
            <thead className={HEAD}>
              <tr className="h-9">
                <th scope="col" className="px-3.5 font-normal">
                  Destination
                </th>
                <th scope="col" className={cn(spare(false), 'w-[30%] font-normal')}>
                  Target
                </th>
                <th scope="col" className="w-[180px] px-3.5 font-normal @max-[600px]:w-[150px]">
                  Outcome
                </th>
                <th scope="col" className="w-[150px] px-3.5 font-normal @max-[600px]:hidden">
                  Time · UTC
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map(({ destination_id, draft, connection, routing, result }) => {
                const saved = destinations.find((view) => view.destination_id === destination_id);
                return (
                  <ListRow
                    key={result.test_id}
                    id={result.test_id}
                    kind={result.provider}
                    name={saved?.name ?? (destination_id ? 'Saved destination' : 'New destination')}
                    detail={draft ? 'Unsaved settings' : 'Saved settings'}
                  >
                    <td className={cn(spare(false), 'text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]')}>
                      <span className="block font-mono">{routing}</span>
                      {connection}
                    </td>
                    <td className="px-3.5">
                      {result.outcome === 'unknown' ? (
                        <StatusBadge tone="warn">Unknown</StatusBadge>
                      ) : (
                        <OutcomeBadge receiver={result.provider} outcome={result.outcome === 'accepted' ? 'delivered' : 'failed'} />
                      )}
                      {result.reason && <code className="block font-mono text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">{result.reason}</code>}
                      <span className="hidden @max-[600px]:block">
                        <When at={result.tested_at} />
                      </span>
                    </td>
                    <td className="px-3.5 @max-[600px]:hidden">
                      <When at={result.tested_at} />
                    </td>
                  </ListRow>
                );
              })}
            </tbody>
          </table>
          <ListEnd
            read={read}
            isEmpty={!rows.length}
            more="More tests"
            empty={<EmptyState icon={<History size={18} />} title="No test sends in this range" description="Tests are recorded here, apart from deliveries." />}
          />
        </div>
      )}
    </>
  );
}
