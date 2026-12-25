/**
 * The workspace's subscription on Settings → Usage, shown only where the
 * session says this deployment sells plans to this member.
 *
 * Every price, allowance, limit and date comes from the server. Choosing a plan
 * opens a preview of its cost and consequences; accepting sends back the quote
 * that was shown. A dearer plan continues on the payment page and a cheaper one
 * waits for the end of the cycle; nothing here says a plan changed until a
 * later read does. Payment methods, addresses and past invoices stay with the
 * billing provider.
 */
import { useState, type ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { X } from 'lucide-react';
import { Button, Checkbox, KeyValueList, Notice, ProblemNotice, Section } from '@spa/components/ui/core';
import type {
  BrowserSessionView,
  ChangeSubscriptionRequest,
  CycleInvoice,
  InvoiceLineKind,
  SubscriptionLimits,
  SubscriptionOffer,
  SubscriptionPlan,
  SubscriptionStatus,
  SubscriptionTerm,
} from '@spa/generated/contracts';
import { fmtHorizon } from '@spa/lib/expiration';
import { fmtExact, fmtInstant, fmtMoney, fmtNumber } from '@spa/lib/format';
import { deleteScheduledSubscription, postSubscription } from '@spa/lib/http';
import { problemGuidance, shownProblem } from '@spa/lib/problems';
import { queryKeys, subscriptionQueryOptions } from '@spa/lib/queries';
import { fmtCapacity } from '@spa/lib/quota';

const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
const LEAD = 'm-0 text-[14px] font-semibold';
const DATE = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });
const LINE: Readonly<Record<InvoiceLineKind, string>> = { renewal: 'Renewal', excess: 'Ingress past the allowance', prior_period: 'Earlier period' };
const DECIDED = { start: 'Continue to payment', upgrade: 'Continue to payment', downgrade: 'Schedule change', cancel: 'Schedule cancellation' } as const;

/** An instant's UTC day, carrying the exact instant. */
function Day({ at }: { readonly at: string }) {
  return <time dateTime={at}>{DATE.format(Date.parse(at))}</time>;
}

function price({ pricing }: SubscriptionPlan): string {
  return `${fmtExact(pricing.base_fee, pricing.currency)} per month`;
}

const members = (count: number) => `${fmtNumber(count)} ${count === 1 ? 'member' : 'members'}`;

/** What a month of `plan` includes, and what more costs. */
function terms({ pricing, resources }: SubscriptionPlan): string {
  const { bifrost_ingress: ingress } = pricing;
  const included = ingress && `${fmtCapacity(ingress.included_bytes)} ingress`;
  return [
    included && (Number(pricing.base_fee) === 0 ? included : `${included}, then ${fmtExact(ingress.overage.amount, pricing.currency)} per ${fmtCapacity(ingress.overage.per_bytes)}`),
    resources.object_storage && `${fmtCapacity(resources.object_storage.bytes)} standalone storage`,
    resources.member_limit ? members(resources.member_limit) : 'Unlimited members',
  ]
    .filter(Boolean)
    .join(' · ');
}

/** The restrictions `limits` put on what the workspace holds now, each with its own way out. */
function overLimits(status: SubscriptionStatus, limits: SubscriptionLimits): string[] {
  const { member_limit: seats, object_storage_bytes: bytes } = limits;
  const found = [];
  if (seats && status.members > seats) {
    found.push(
      `${members(status.members)}, ${fmtNumber(seats)} allowed. New work is refused until ${fmtNumber(status.members - seats)} ${status.members - seats === 1 ? 'is' : 'are'} removed. Reading and cleanup stay available.`,
    );
  }
  if (bytes != null && status.standalone_bytes != null && BigInt(status.standalone_bytes) > BigInt(bytes)) {
    found.push(
      `${fmtCapacity(status.standalone_bytes)} of standalone storage, ${fmtCapacity(bytes)} allowed. New files are refused until some are deleted. Nothing stored is removed.`,
    );
  }
  return found;
}

/** Provider-calculated tax, or that there is none to show; never a zero nobody calculated. */
const tax = (amount: string | null | undefined, currency: string) => (amount == null ? 'Not available yet' : fmtExact(amount, currency));

export function SubscriptionSection({ session }: { readonly session: BrowserSessionView }) {
  const client = useQueryClient();
  const query = useQuery(subscriptionQueryOptions(session.tenant, session.principal_id));
  /** The plan being previewed. */
  const [chosen, setChosen] = useState<string | null>(null);
  const reread = () => client.invalidateQueries({ queryKey: queryKeys.subscription(session.tenant, session.principal_id) });
  const change = useMutation({
    mutationFn: (request: ChangeSubscriptionRequest) => postSubscription(session.tenant, request),
    // Read again first, so pressing Back on the payment page shows the pending change.
    onSuccess: async ({ checkout }) => {
      await reread();
      setChosen(null);
      if (checkout) window.location.assign(checkout.url);
    },
    // The change may have been reserved before it failed, and a refused quote needs a new one.
    onError: reread,
  });
  const undo = useMutation({ mutationFn: () => deleteScheduledSubscription(session.tenant), onSettled: reread });
  const busy = change.isPending || undo.isPending;
  const failed = change.error ?? undo.error;
  const status = query.data;

  if (!status) {
    if (!query.isError) {
      return (
        <p role="status" className={NOTE}>
          Loading subscription…
        </p>
      );
    }
    const problem = shownProblem(query.error);
    return (
      <Notice tone="danger" title="Subscription is unavailable" detail={problemGuidance(problem)} code={problem.code}>
        <Button type="button" size="xs" disabled={query.isFetching} onClick={() => void query.refetch()}>
          {query.isFetching ? 'Retrying…' : 'Retry'}
        </Button>
      </Notice>
    );
  }

  const { term, pending, offers, invoice } = status;
  const offer = offers.find(({ plan }) => plan.name === chosen);
  const choose = (plan: string | null) => {
    change.reset();
    undo.reset();
    setChosen(plan);
  };
  const side = offer ? (
    <Preview
      key={offer.plan.name}
      status={status}
      offer={offer}
      busy={busy}
      onClose={() => choose(null)}
      onAccept={(acknowledged) =>
        change.mutate({
          request_id: crypto.randomUUID(),
          plan: offer.plan.name,
          catalog_revision: status.catalog_revision,
          expected_revision: status.policy_revision,
          quoted_at: status.quoted_at,
          acknowledge_shorter_retention: acknowledged,
        })
      }
    />
  ) : (
    invoice && <Invoice invoice={invoice} status={status} />
  );
  const over = overLimits(status, status.limits);
  return (
    <Section title="Subscription" aria-label="Subscription" className="[&>header]:bg-[var(--surface-2)]">
      <div className={side ? 'grid items-start gap-5 @min-[760px]:grid-cols-[minmax(0,1fr)_minmax(0,320px)]' : 'grid'}>
        <div className="grid min-w-0 gap-3">
          {failed && <ProblemNotice title="The plan was not changed" problem={shownProblem(failed)} />}
          {query.isError && <p className={NOTE}>The latest subscription could not be read. This is the last one that was.</p>}
          {term ? (
            <Term term={term} />
          ) : (
            <p className="m-0 text-[14px]">
              <span className="font-semibold">No paid plan.</span> Current limits stay until a payment is confirmed.
            </p>
          )}
          {over.length > 0 && (
            <Notice tone="warn" title="Over this plan’s limits">
              {over.map((text) => (
                <p key={text} className="m-0">
                  {text}
                </p>
              ))}
            </Notice>
          )}
          {status.undercharge && term && (
            <Notice
              title={`${fmtExact(status.undercharge.amount, term.plan.pricing.currency)} will be added to the next invoice`}
              detail={`Ingress from the previous billing period was confirmed after its invoice. Noticed ${fmtInstant(Date.parse(status.undercharge.noticed_at))}.`}
            />
          )}
          {term?.scheduled && (
            <Notice
              title={`${term.scheduled.plan.label} starts ${DATE.format(Date.parse(term.ends_at))}`}
              detail={`${term.plan.label} stays until then. ${terms(term.scheduled.plan)}.`}
            >
              <Button type="button" size="xs" disabled={busy} onClick={() => undo.mutate()}>
                {undo.isPending ? 'Undoing…' : `Keep ${term.plan.label}`}
              </Button>
            </Notice>
          )}
          {pending && (
            <Notice
              title={`Waiting for payment of ${pending.plan.label} · ${fmtExact(pending.quote.amount_due, pending.plan.pricing.currency)} now, before tax`}
              detail={`${terms(pending.plan)}. Started ${fmtInstant(Date.parse(pending.created_at))}. The plan changes once the payment is confirmed.`}
            >
              <Button
                type="button"
                size="xs"
                disabled={busy}
                onClick={() =>
                  change.mutate({
                    request_id: pending.request_id,
                    plan: pending.plan.name,
                    catalog_revision: pending.catalog_revision,
                    expected_revision: pending.expected_revision,
                    quoted_at: pending.quote.quoted_at,
                    acknowledge_shorter_retention: true,
                  })
                }
              >
                {busy ? 'Opening…' : 'Continue to payment'}
              </Button>
            </Notice>
          )}
          {offers.length > 0 && (
            <ul className="m-0 grid list-none gap-0 border-t border-[var(--border)] p-0">
              {offers.map(({ plan, change: kind }) => (
                <li key={plan.name} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b border-[var(--border)] py-3 last:border-b-0 last:pb-0">
                  <div className="grid min-w-0 gap-0.5">
                    <p className={LEAD}>
                      {plan.label} · {price(plan)}
                    </p>
                    <p className={NOTE}>{terms(plan)}</p>
                  </div>
                  <Button type="button" disabled={busy} aria-pressed={plan.name === chosen} onClick={() => choose(plan.name)}>
                    {kind === 'cancel' ? 'Cancel plan' : `Choose ${plan.label}`}
                  </Button>
                </li>
              ))}
            </ul>
          )}
        </div>
        {side}
      </div>
    </Section>
  );
}

/** The cycle's terms, use and running charges. */
function Term({ term }: { readonly term: SubscriptionTerm }) {
  const { plan, usage } = term;
  const { currency } = plan.pricing;
  return (
    <div className="grid gap-1">
      <p className={LEAD}>
        {plan.label} · {price(plan)}
      </p>
      <p className={NOTE}>{terms(plan)}</p>
      <p className={NOTE}>
        Billing period <Day at={term.starts_at} /> to <Day at={term.ends_at} /> · UTC
      </p>
      <KeyValueList
        layout="grid"
        className="mt-2"
        items={[
          { label: 'Included left', value: usage ? `${fmtCapacity(usage.remaining_bytes)} of ${fmtCapacity(term.included_bytes)}` : 'Not measured yet' },
          { label: 'Accepted', value: usage ? fmtCapacity(usage.accepted_bytes) : 'Not measured yet' },
          { label: 'Paid for this period', value: fmtExact(term.base_amount, currency) },
          { label: 'Past the allowance', value: usage ? fmtMoney(usage.excess_amount, currency) : 'Not measured yet' },
          { label: 'Period total before tax', value: usage ? fmtMoney(usage.total_amount, currency) : 'Not measured yet' },
          ...(Number(plan.pricing.base_fee) === 0 ? [] : [{ label: 'Tax paid', value: tax(term.base_tax, currency) }]),
        ]}
      />
      {usage && <p className={NOTE}>Measured {fmtInstant(Date.parse(usage.measured_at))}. Ingress past the allowance is billed after renewal.</p>}
    </div>
  );
}

/** The panel beside the plans. */
function Panel({ title, action, children }: { readonly title: string; readonly action?: ReactNode; readonly children: ReactNode }) {
  return (
    <section aria-label={title} className="grid min-w-0 gap-3 rounded-md border border-[var(--border)] bg-[var(--surface-2)] p-4">
      <div className="flex items-center justify-between gap-2">
        <h3 className={LEAD}>{title}</h3>
        {action}
      </div>
      {children}
    </section>
  );
}

/** What accepting `offer` costs and does, before anything is sent. */
function Preview({
  status,
  offer,
  busy,
  onClose,
  onAccept,
}: {
  readonly status: SubscriptionStatus;
  readonly offer: SubscriptionOffer;
  readonly busy: boolean;
  readonly onClose: () => void;
  readonly onAccept: (acknowledged: boolean) => void;
}) {
  const [acknowledged, setAcknowledged] = useState(false);
  const { plan, change, effective_at: later, shorter_retention: shorter, limits } = offer;
  const { currency } = plan.pricing;
  const current = status.term;
  const over = overLimits(status, limits);
  return (
    <Panel
      title={change === 'cancel' ? `Cancel ${current?.plan.label ?? 'plan'}` : `Change to ${plan.label}`}
      action={
        <Button type="button" variant="ghost" size="xs" className="w-7 px-0" aria-label="Close preview" disabled={busy} onClick={onClose}>
          <X size={16} aria-hidden="true" />
        </Button>
      }
    >
      <KeyValueList
        items={[
          { label: 'Due now', value: `${fmtExact(offer.amount_due, currency)} before tax` },
          { label: 'Starts', value: later ? <Day at={later} /> : 'When payment is confirmed' },
          {
            label: 'Renews',
            value: change === 'start' ? 'One month after payment' : current && <Day at={current.ends_at} />,
          },
          { label: 'Then', value: price(plan) },
          ...(offer.added_bytes ? [{ label: 'Adds now', value: `${fmtCapacity(offer.added_bytes)} ingress` }] : []),
          { label: 'Members', value: limits.member_limit ? `${fmtNumber(limits.member_limit)} at most` : 'Unlimited' },
          { label: 'Storage', value: limits.object_storage_bytes == null ? 'Unlimited' : `${fmtCapacity(limits.object_storage_bytes)} standalone` },
        ]}
      />
      <p className={NOTE}>
        {change === 'upgrade' && 'Charges already accrued stay, and the renewal date does not move. '}
        {change === 'start' && 'Earlier use is not charged. '}
        {later && current ? `${current.plan.label} and its allowance stay until then, and you can undo this. Ingress past the allowance is still billed.` : 'Tax is shown on the payment page.'}
      </p>
      {over.map((text) => (
        <Notice key={text} tone="warn" title="Over the new limit" detail={text} />
      ))}
      {shorter && (
        <Notice tone="warn" title={`Data is kept for ${fmtHorizon(shorter)}`} detail="Tables that follow the default lose older data permanently. Changing back does not restore it.">
          <Checkbox label="I understand" checked={acknowledged} disabled={busy} onChange={(event) => setAcknowledged(event.currentTarget.checked)} />
        </Notice>
      )}
      <Button type="button" variant="primary" disabled={busy || (Boolean(shorter) && !acknowledged)} onClick={() => onAccept(acknowledged)}>
        {busy ? 'Sending…' : DECIDED[change]}
      </Button>
    </Panel>
  );
}

/** The latest invoice, its tax and anything returned since. */
function Invoice({ invoice, status }: { readonly invoice: CycleInvoice; readonly status: SubscriptionStatus }) {
  const { currency, receipt } = invoice;
  return (
    <Panel title="Latest invoice">
      <KeyValueList
        items={[
          ...invoice.lines.map((line) => ({
            label: LINE[line.kind],
            value: (
              <>
                {fmtExact(line.amount, currency)}
                <span className={`${NOTE} block`}>
                  <Day at={line.from} /> to <Day at={line.to} />
                </span>
              </>
            ),
          })),
          { label: 'Before tax', value: fmtExact(invoice.subtotal, currency) },
          { label: 'Tax', value: tax(receipt?.tax, currency) },
          ...status.credits.map((credit) => ({
            label: credit.receipt ? 'Credited' : 'Credit waiting',
            value: `${fmtExact(credit.amount, currency)} before tax`,
          })),
        ]}
      />
      {invoice.excess_withheld && <p className={NOTE}>Ingress past the allowance could not be confirmed in time and was left out.</p>}
      <p className={NOTE}>
        Issued {fmtInstant(Date.parse(invoice.issued_at))}.{!receipt && Number(invoice.subtotal) > 0 && ' Waiting for the billing service.'}
      </p>
    </Panel>
  );
}
