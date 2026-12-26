/** How notification destinations and what was sent through them are named and drawn. */
import type { ReactNode } from 'react';
import { Bell, ChevronRight, CircleCheck, Clock, Hash, Webhook } from 'lucide-react';
import { LINK, StatusBadge, cn } from '@spa/components/ui/core';
import type { DeliveryOutcome, DestinationDelivery, NotifyChannel } from '@spa/generated/contracts';
import { fmtTimestamp } from '@spa/lib/time';

export const PROVIDERS = {
  slack: { label: 'Slack', routing: 'Channel ID', message: 'Default message', icon: Hash },
  pager_duty: { label: 'PagerDuty', routing: 'Route', message: 'Default summary', icon: Bell },
} as const;
/** What received a reaction: a notification provider, or the endpoint of an HTTP request. */
export type Receiver = NotifyChannel['kind'] | 'http';

export const CARD = 'rounded-lg border border-[var(--border)]';
export const HEADING = 'm-0 mt-[19px] mb-2 text-[13px] font-semibold';
export const HEAD = 'border-b border-[var(--border)] bg-[var(--surface-2)] text-left text-[12px] text-[var(--muted)]';
/** Holds a list and, when `open`, its inspector beside it, or above it where there is no room. */
export const split = (open: boolean) => cn('grid items-start gap-[18px]', open && '@min-[831px]:grid-cols-[minmax(0,1fr)_345px]');
export const INSPECTOR = cn(CARD, 'min-w-0 @max-[830px]:row-start-1');
/** A column that gives way first, on a narrow page or beside an open inspector. */
export const spare = (open: boolean) => cn('px-3.5 @max-[600px]:hidden', open && '@max-[1000px]:hidden');

export const routingOf = (channel: NotifyChannel) => (channel.kind === 'slack' ? channel.channel_id : channel.route);
export const messageOf = (channel: NotifyChannel) => (channel.kind === 'slack' ? channel.text : channel.summary);
export const receiverOf = ({ target }: DestinationDelivery): Receiver => target?.channel.kind ?? 'http';
export const receiverLabel = (receiver: Receiver) => (receiver === 'http' ? 'HTTP request' : PROVIDERS[receiver].label);

export function ProviderIcon({ kind }: { kind: Receiver }) {
  const Icon = kind === 'http' ? Webhook : PROVIDERS[kind].icon;
  return (
    <span
      aria-hidden="true"
      className={cn(
        'inline-flex h-[31px] w-[31px] shrink-0 items-center justify-center rounded-lg',
        kind === 'pager_duty' ? 'bg-[var(--ok-soft)] text-[var(--ok-text)]' : 'bg-[var(--declare-soft)] text-[var(--declare)]',
      )}
    >
      <Icon size={16} />
    </span>
  );
}

/** How a delivery stands. PagerDuty accepts an event; whether it paged anyone is not known. */
export function OutcomeBadge({ receiver, outcome }: { receiver: Receiver; outcome: DeliveryOutcome }) {
  if (outcome === 'retrying') {
    return (
      <StatusBadge tone="warn" icon={Clock}>
        Retry scheduled
      </StatusBadge>
    );
  }
  if (outcome === 'failed') return <StatusBadge tone="danger">Failed</StatusBadge>;
  return (
    <StatusBadge tone="ok" icon={CircleCheck}>
      {receiver === 'pager_duty' ? 'Accepted' : 'Delivered'}
    </StatusBadge>
  );
}

/** A message with its template fields set apart from its words. */
export function Template({ text }: { text: string }) {
  return (
    <p className="m-0 rounded-md bg-[var(--surface-2)] p-3 font-mono text-[12px] leading-[1.6] whitespace-pre-wrap [overflow-wrap:anywhere]">
      {text.split(/(\{\{[^{}]*\}\})/).map((part, index) => (index % 2 ? <span key={index} className="text-[var(--declare)]">{part}</span> : part))}
    </p>
  );
}

export type Fact = readonly [term: string, value: ReactNode, isCode?: boolean];

export function Facts({ facts }: { facts: readonly Fact[] }) {
  return (
    <dl className="m-0">
      {facts.map(([term, value, isCode]) => (
        <div key={term} className="flex items-baseline justify-between gap-4 border-b border-[var(--border)] py-1.5 text-[12px]">
          <dt className="shrink-0 text-[var(--muted)]">{term}</dt>
          <dd className={cn('m-0 min-w-0 text-right [overflow-wrap:anywhere]', isCode && 'font-mono')}>{value}</dd>
        </div>
      ))}
    </dl>
  );
}

/** One row of a notification list, named by its first cell; `onSelect` opens its inspector. */
export function ListRow({
  id,
  kind,
  name,
  detail,
  selected,
  onSelect,
  children,
}: {
  /** The dispatch or test the row stands for. */
  id?: string;
  kind: Receiver;
  name: string;
  detail: string;
  selected?: boolean;
  onSelect?: () => void;
  /** The remaining cells. */
  children: ReactNode;
}) {
  const title = (
    <>
      <ProviderIcon kind={kind} />
      <span className="min-w-0">
        <span className="block font-semibold [overflow-wrap:anywhere]">{name}</span>
        <span className="block text-[12px] font-normal text-[var(--muted)] [overflow-wrap:anywhere]">{detail}</span>
      </span>
    </>
  );
  return (
    <tr
      data-send={id}
      aria-selected={selected}
      onClick={onSelect}
      className={cn(
        'h-[63px] border-b border-[var(--border)] last:border-0',
        onSelect && 'cursor-pointer hover:bg-[var(--surface-hover)]',
        selected && 'bg-[var(--selected)] shadow-[inset_3px_0_0_var(--declare)]',
      )}
    >
      <td className="px-3.5">
        {onSelect ? (
          <button type="button" className={cn(LINK, 'flex w-full items-center gap-2.5 text-left text-[var(--text)]')}>
            {title}
          </button>
        ) : (
          <span className="flex items-center gap-2.5">{title}</span>
        )}
      </td>
      {children}
    </tr>
  );
}

/** An instant to the second in UTC; its year is in the title. */
export function When({ at }: { at: string }) {
  const time = fmtTimestamp(at, 'utc');
  return (
    <time dateTime={at} title={time} className="font-mono text-[12px]">
      {time.slice(5, 19)}
    </time>
  );
}

/** The heads of `OutcomeCells`. */
export function OutcomeHeads({ outcome }: { outcome: string }) {
  return (
    <>
      <th scope="col" className="w-[150px] px-3.5 font-normal">
        {outcome}
      </th>
      <th scope="col" className="w-[150px] px-3.5 font-normal @max-[600px]:hidden">
        Time · UTC
      </th>
    </>
  );
}

/** A row's last two cells: how its delivery stands and since when, in one cell on a narrow page. */
export function OutcomeCells({ delivery, none }: { delivery?: DestinationDelivery; /** Stands in for an absent delivery. */ none?: string }) {
  return (
    <>
      <td className="px-3.5">
        {delivery ? <OutcomeBadge receiver={receiverOf(delivery)} outcome={delivery.outcome} /> : <span className="text-[var(--muted)]">{none}</span>}
        {delivery && (
          <span className="hidden @max-[600px]:block">
            <When at={delivery.occurred_at} />
          </span>
        )}
      </td>
      <td className="px-3.5 @max-[600px]:hidden">
        <span className="flex items-center gap-2">
          {delivery && <When at={delivery.occurred_at} />}
          <ChevronRight size={14} aria-hidden="true" className="ml-auto shrink-0" />
        </span>
      </td>
    </>
  );
}
