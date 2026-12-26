/**
 * The workspace's subscription on Settings → Usage, shown only where the
 * session says this deployment sells plans to this member.
 *
 * Every price, allowance, limit and date comes from the server. Choosing a plan
 * opens a preview of its cost and consequences; accepting sends back the quote
 * that was shown. A dearer plan continues on the payment page and a cheaper one
 * waits for the end of the cycle; nothing here says a plan changed until a
 * later read does. Payment methods, addresses and past invoices stay with the
 * billing provider, whose portal also takes a failed renewal's payment: what is
 * paused, and until when, leads the section until the server confirms it.
 */
import { useState, type ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowUpRight, X } from 'lucide-react';
import { Button, Checkbox, KeyValueList, Notice, ProblemNotice, Section, Table, TableCell, TableHead, TableHeaderCell, TableRow } from '@spa/components/ui/core';
import { Meter } from '@spa/features/observe/shared';
import type {
  BrowserSessionView,
  ChangeSubscriptionRequest,
  CycleInvoice,
  InvoiceLineKind,
  SubscriptionDelinquency,
  SubscriptionLimits,
  SubscriptionOffer,
  SubscriptionPlan,
  SubscriptionStatus,
  SubscriptionTerm,
} from '@spa/generated/contracts';
import { fmtHorizon } from '@spa/lib/expiration';
import { exactUnits, fmtExact, fmtInstant, fmtMoney, fmtNumber } from '@spa/lib/format';
import { deleteScheduledSubscription, postBillingPortal, postSubscription } from '@spa/lib/http';
import { problemGuidance, shownProblem } from '@spa/lib/problems';
import { isUnpaid, owesPayment, queryKeys, subscriptionQueryOptions } from '@spa/lib/queries';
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
      `${members(status.members)}, ${fmtNumber(seats)} allowed. Changes and new work are refused until ${fmtNumber(status.members - seats)} ${status.members - seats === 1 ? 'loses' : 'lose'} access. Reading, cleanup and access settings stay available.`,
    );
  }
  if (bytes != null && status.standalone_bytes != null && BigInt(status.standalone_bytes) > BigInt(bytes)) {
    found.push(
      `${fmtCapacity(status.standalone_bytes)} of standalone storage, ${fmtCapacity(bytes)} allowed. New files are refused until some are deleted. Nothing stored is removed.`,
    );
  }
  return found;
}

/** A tax or total the provider calculated, or that there is none to show; never one nobody calculated. */
const known = (amount: string | null | undefined, currency: string) => (amount == null ? 'Not available yet' : fmtExact(amount, currency));

export function SubscriptionSection({ session, returned = false }: { readonly session: BrowserSessionView; readonly returned?: boolean }) {
  const client = useQueryClient();
  const query = useQuery(subscriptionQueryOptions(session.tenant, session.principal_id, returned));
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
  const undo = useMutation({ mutationFn: (scheduleId: string) => deleteScheduledSubscription(session.tenant, scheduleId), onSettled: reread });
  const busy = change.isPending || undo.isPending;
  const failed = change.error ?? undo.error;
  const status = query.data;
  /** A read replacing what is shown is under way, or waits for the network. */
  const reading = query.fetchStatus !== 'idle';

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

  const { pending, offers, invoice } = status;
  const stage = isUnpaid(status) ? status.delinquency?.stage : undefined;
  /** A subscription closed for nonpayment has no current plan, period or limits to show. */
  const closed = stage === 'closed' || stage === 'review';
  const term = closed ? null : status.term;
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
      quote={reading ? 'reading' : query.isError ? 'unread' : 'current'}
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
  const over = closed ? [] : overLimits(status, status.limits);
  const unpaid = status.delinquency && (
    <Recovery
      tenant={session.tenant}
      status={status}
      delinquency={status.delinquency}
      returned={returned}
      checking={query.isFetching}
      onCheck={() => void query.refetch()}
    />
  );
  return (
    <Section title="Subscription" aria-label="Subscription" className="[&>header]:bg-[var(--surface-2)]">
      {unpaid}
      {!closed && <Summary status={status} />}
      {stage !== 'review' && (
        <div className={side ? 'grid items-start gap-5 @min-[760px]:grid-cols-[minmax(0,1fr)_minmax(0,320px)]' : 'grid'}>
          <div className="grid min-w-0 gap-3">
            {failed && <ProblemNotice title="The plan was not changed" problem={shownProblem(failed)} />}
            {query.isError && (
              <Notice tone="warn" title="The latest subscription could not be read" detail="This is the last one that was. Plans can be changed once it is read again.">
                <Button type="button" size="xs" disabled={reading} onClick={() => void query.refetch()}>
                  {reading ? 'Retrying…' : 'Retry'}
                </Button>
              </Notice>
            )}
            {term && <Charges term={term} renewed={invoice} />}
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
                title={`${fmtExact(status.undercharge.amount, term.plan.pricing.currency)} will be added to the invoice after ${DATE.format(Date.parse(term.ends_at))}`}
                detail={`Ingress from the previous billing period was confirmed after its invoice. Noticed ${fmtInstant(Date.parse(status.undercharge.noticed_at))}.`}
              />
            )}
            {term?.scheduled && (
              <Notice
                title={`${term.scheduled.plan.label} starts ${DATE.format(Date.parse(term.ends_at))}`}
                detail={`${term.plan.label} stays until then. ${terms(term.scheduled.plan)}.`}
              >
                <Button type="button" size="xs" disabled={busy} onClick={() => undo.mutate(term.scheduled!.schedule_id)}>
                  {undo.isPending ? 'Undoing…' : `Keep ${term.plan.label}`}
                </Button>
              </Notice>
            )}
            {pending && (
              <Notice
                title={`Waiting for payment of ${pending.plan.label} · ${fmtExact(pending.quote.amount_due, pending.plan.pricing.currency)} now, before tax`}
                detail={
                  `${terms(pending.plan)}. Started ${fmtInstant(Date.parse(pending.created_at))}${pending.can_continue ? '' : ' by another administrator, who alone can continue to its payment'}. ` +
                  `The plan changes once the payment is confirmed.${pending.quote.expires_at ? ` Unpaid, this change is dropped after ${fmtInstant(Date.parse(pending.quote.expires_at))}.` : ''}`
                }
              >
                {pending.can_continue && (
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
                )}
              </Notice>
            )}
            {offers.length > 0 && <Compare status={status} current={term?.plan} chosen={offer?.plan.name} busy={busy} onChoose={choose} />}
          </div>
          {side}
        </div>
      )}
    </Section>
  );
}

/**
 * A failed renewal: what it stops and when, and the way to pay it. Coming back
 * from the portal proves nothing, so the notice then says the payment is being
 * verified, and access returns only when the server says it is settled.
 */
function Recovery({
  tenant,
  status,
  delinquency,
  returned,
  checking,
  onCheck,
}: {
  readonly tenant: string;
  readonly status: SubscriptionStatus;
  readonly delinquency: SubscriptionDelinquency;
  readonly returned: boolean;
  readonly checking: boolean;
  readonly onCheck: () => void;
}) {
  const portal = useMutation({ mutationFn: () => postBillingPortal(tenant), onSuccess: ({ url }) => window.location.assign(url) });
  const { term, invoice } = status;
  const { stage, settled_at: settled } = delinquency;
  const by = (at: string) => fmtInstant(Date.parse(at));
  const owes = owesPayment(status);
  if (settled) {
    return (
      <Notice
        className="mb-4"
        tone="ok"
        title={stage === 'grace' ? 'Payment confirmed' : 'Payment confirmed · access restored'}
        detail={`Confirmed ${by(settled)}. Usage and allowance are unchanged${term ? `, and the plan still renews ${DATE.format(Date.parse(term.ends_at))}` : ''}.`}
      />
    );
  }
  if (stage === 'review') {
    return (
      <Notice
        tone="warn"
        title="Recovery period ended"
        detail={`This workspace is awaiting operator review. Self-service recovery ended ${by(delinquency.review_at)}. It has not been automatically erased.`}
      />
    );
  }
  const owed = invoice?.receipt?.total == null ? 'The latest invoice' : `The ${fmtExact(invoice.receipt.total, invoice.currency)} invoice`;
  const [title, detail] = {
    grace: [`Payment failed · resolve before ${by(delinquency.restricts_at)}`, `${owed} remains unpaid. Normal access and metered billing continue until then.`],
    restricted: [
      'Workspace restricted · payment overdue',
      `Ingestion, uploads, new executions and Gateway calls are paused. Reading, export and cleanup remain available. The subscription closes ${by(delinquency.closes_at)}.`,
    ],
    closed: [
      'Subscription closed',
      `Normal access ended ${by(delinquency.closes_at)}. Administrators can export remaining data${owes ? ' and resolve payment' : ''} through ${by(delinquency.review_at)}. Existing retention policies continue. Resuming service requires a new subscription.`,
    ],
  }[stage];
  const verifying = returned && owes;
  return (
    <div className="mb-4 grid gap-3">
      <Notice tone="warn" title={title} detail={detail}>
        {owes && (
          <Button type="button" variant="primary" size="xs" disabled={portal.isPending || portal.isError} onClick={() => portal.mutate()}>
            {portal.isPending ? 'Opening…' : stage === 'closed' ? 'Review outstanding invoice' : 'Resolve payment'}
            <ArrowUpRight size={14} aria-hidden="true" />
          </Button>
        )}
      </Notice>
      {verifying && (
        <Notice
          title="Verifying payment"
          detail={stage === 'restricted' ? 'Restrictions remain until the billing provider confirms payment.' : 'Waiting for the billing provider. The invoice is open until it confirms payment.'}
        >
          <Button type="button" size="xs" disabled={checking} onClick={onCheck}>
            {checking ? 'Checking…' : 'Check status'}
          </Button>
        </Notice>
      )}
      {portal.isError && (
        <Notice tone="danger" title="Billing portal unavailable" detail="Try again later. The workspace’s status is unchanged." code={shownProblem(portal.error).code}>
          <Button type="button" size="xs" onClick={() => portal.mutate()}>
            Try again
          </Button>
        </Notice>
      )}
    </div>
  );
}

/** What of the period's price is paid, and what the rest waits for. */
function paidText({ base_amount: owed, paid_amount: paid, plan }: SubscriptionTerm, renewed: CycleInvoice | null | undefined): string {
  const { currency } = plan.pricing;
  if (exactUnits(paid) >= exactUnits(owed)) return fmtExact(paid, currency);
  const waits = renewed ? 'see the latest invoice' : 'the renewal is invoiced a day after it starts';
  return `${Number(paid) === 0 ? 'Not yet' : fmtExact(paid, currency)}, ${waits}`;
}

/** One figure of the summary: its value, what bounds it, a meter where it has one, and what follows from it. */
function Figure({ label, value, of, share, children }: { readonly label: string; readonly value: string; readonly of?: string; readonly share?: number; readonly children?: ReactNode }) {
  return (
    <div className="grid min-w-0 content-start gap-1">
      <dt className="text-[13px] text-[var(--muted)]">{label}</dt>
      <dd className="m-0 grid gap-1.5">
        <span>
          <span className="text-[18px] font-semibold">{value}</span>
          {of && <span className="text-[13px] font-semibold text-[var(--muted)]"> · {of}</span>}
        </span>
        {share !== undefined && <Meter share={share} color="var(--declare)" />}
        {children && <span className="text-[13px] text-[var(--muted)]">{children}</span>}
      </dd>
    </div>
  );
}

/** What the workspace is on and how much of it is used, kept in view while plans are compared. */
function Summary({ status }: { readonly status: SubscriptionStatus }) {
  const { term, limits, members: held, standalone_bytes: stored } = status;
  const { object_storage_bytes: room, member_limit: seats } = limits;
  const usage = term?.usage;
  return (
    <dl className="m-0 mb-4 grid gap-x-6 gap-y-4 border-b border-[var(--border)] pb-4 @min-[420px]:grid-cols-2 @min-[760px]:grid-cols-4">
      <Figure label="Current plan" value={term ? term.plan.label : 'No paid plan'}>
        {term ? price(term.plan) : 'Current limits stay until a payment is confirmed.'}
      </Figure>
      {term && (
        <Figure
          label="Ingress this period"
          value={usage ? fmtCapacity(usage.accepted_bytes) : 'Not measured yet'}
          of={`${fmtCapacity(term.included_bytes)} included`}
          share={usage ? Number(usage.accepted_bytes) / Number(term.included_bytes) : undefined}
        >
          {usage && (Number(usage.excess_amount) > 0 ? `${fmtCapacity(usage.remaining_bytes)} left · ${fmtMoney(usage.excess_amount, term.plan.pricing.currency)} past the allowance` : `${fmtCapacity(usage.remaining_bytes)} left`)}
        </Figure>
      )}
      <Figure
        label="Standalone storage"
        value={stored == null ? 'Not measured yet' : fmtCapacity(stored)}
        of={room == null ? undefined : `${fmtCapacity(room)} limit`}
        share={stored == null || room == null ? undefined : Number(stored) / Number(room)}
      >
        {room == null ? 'No limit' : stored != null && BigInt(stored) <= BigInt(room) && `${fmtCapacity(BigInt(room) - BigInt(stored))} available`}
      </Figure>
      <Figure label="Members" value={fmtNumber(held)}>
        {seats ? `${fmtNumber(seats)} allowed` : 'No limit'}
      </Figure>
    </dl>
  );
}

/** The billing period and what it costs, apart from what of that is paid. */
function Charges({ term, renewed }: { readonly term: SubscriptionTerm; readonly renewed: CycleInvoice | null | undefined }) {
  const { plan, usage, checkout } = term;
  const { currency } = plan.pricing;
  return (
    <div className="grid gap-2">
      <h3 className={LEAD}>Billing period</h3>
      <KeyValueList
        items={[
          {
            label: 'Dates',
            value: (
              <>
                <Day at={term.starts_at} /> to <Day at={term.ends_at} /> · UTC
              </>
            ),
          },
          { label: 'Price this period', value: fmtExact(term.base_amount, currency) },
          ...(Number(term.base_amount) === 0 ? [] : [{ label: 'Paid before tax', value: paidText(term, renewed) }]),
          { label: 'Past the allowance', value: usage ? fmtMoney(usage.excess_amount, currency) : 'Not measured yet' },
          { label: 'Period total before tax', value: usage ? fmtMoney(usage.total_amount, currency) : 'Not measured yet' },
          ...(checkout
            ? [
                { label: 'Tax at checkout', value: known(checkout.tax, currency) },
                { label: 'Charged at checkout', value: known(checkout.total, currency) },
              ]
            : []),
        ]}
      />
      {usage && <p className={NOTE}>Measured {fmtInstant(Date.parse(usage.measured_at))}. Ingress past the allowance is billed after renewal.</p>}
    </div>
  );
}

const FEATURES: readonly (readonly [string, (plan: SubscriptionPlan) => string])[] = [
  ['Monthly price', ({ pricing }) => fmtExact(pricing.base_fee, pricing.currency)],
  ['Included ingress', ({ pricing: { bifrost_ingress: ingress } }) => (ingress ? fmtCapacity(ingress.included_bytes) : 'None')],
  [
    'Extra ingress',
    ({ pricing: { base_fee, bifrost_ingress: ingress, currency } }) =>
      ingress && Number(base_fee) > 0 ? `${fmtExact(ingress.overage.amount, currency)} per ${fmtCapacity(ingress.overage.per_bytes)}` : 'Not available',
  ],
  ['Standalone storage', ({ resources: { object_storage: storage } }) => (storage ? fmtCapacity(storage.bytes) : 'No limit')],
  ['Default retention', ({ resources: { default_retention: kept } }) => (kept ? fmtHorizon(kept) : 'No limit')],
  ['Members', ({ resources: { member_limit: seats } }) => (seats ? fmtNumber(seats) : 'No limit')],
];

/** The current plan beside every plan on offer, cheapest first; on a narrow screen the plans scroll beside their feature names. */
function Compare({ status, current, chosen, busy, onChoose }: { readonly status: SubscriptionStatus; readonly current?: SubscriptionPlan; readonly chosen?: string; readonly busy: boolean; readonly onChoose: (plan: string) => void }) {
  const plans = [...status.offers.map(({ plan, change }) => ({ plan, change })), ...(current ? [{ plan: current, change: null }] : [])].sort(
    (a, b) => Number(a.plan.pricing.base_fee) - Number(b.plan.pricing.base_fee),
  );
  const tint = (name: string) => (name === chosen ? 'bg-[var(--selected)]' : '');
  const named = 'sticky left-0 z-[1] bg-[var(--bg)] text-left font-normal text-[var(--muted)]';
  return (
    <div className="grid min-w-0 gap-2">
      <h3 className={LEAD}>Compare plans</h3>
      <div className="min-w-0 overflow-hidden rounded-md border border-[var(--border)]">
        <Table aria-label="Compare plans">
          <TableHead>
            <tr>
              <TableHeaderCell scope="col" className="sticky left-0 z-[1] bg-[var(--surface-2)]">
                Plan features
              </TableHeaderCell>
              {plans.map(({ plan }) => (
                <TableHeaderCell key={plan.name} scope="col" className={tint(plan.name)}>
                  {plan.label}
                </TableHeaderCell>
              ))}
            </tr>
          </TableHead>
          <tbody>
            {FEATURES.map(([feature, value]) => (
              <TableRow key={feature}>
                <TableHeaderCell scope="row" className={named}>
                  {feature}
                </TableHeaderCell>
                {plans.map(({ plan }) => (
                  <TableCell key={plan.name} className={`whitespace-nowrap ${tint(plan.name)}`}>
                    {value(plan)}
                  </TableCell>
                ))}
              </TableRow>
            ))}
            <TableRow>
              <TableHeaderCell scope="row" className={named}>
                Change
              </TableHeaderCell>
              {plans.map(({ plan, change }) => (
                <TableCell key={plan.name} className={`whitespace-nowrap ${tint(plan.name)}`}>
                  {change ? (
                    <Button type="button" size="xs" disabled={busy} aria-pressed={plan.name === chosen} onClick={() => onChoose(plan.name)}>
                      {change === 'cancel' ? 'Cancel plan' : `Choose ${plan.label}`}
                    </Button>
                  ) : (
                    'Current plan'
                  )}
                </TableCell>
              ))}
            </TableRow>
          </tbody>
        </Table>
      </div>
      <p className={NOTE}>Prices are per workspace and month, before tax. Storage is measured separately from ingress.</p>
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
  quote,
  onClose,
  onAccept,
}: {
  readonly status: SubscriptionStatus;
  readonly offer: SubscriptionOffer;
  readonly busy: boolean;
  /** Whether the quote shown is the latest, is being replaced, or could not be; only the latest can be accepted. */
  readonly quote: 'current' | 'reading' | 'unread';
  readonly onClose: () => void;
  readonly onAccept: (acknowledged: boolean) => void;
}) {
  /** The retention that was agreed to; a newer offer of any other asks again. */
  const [agreed, setAgreed] = useState<string | null>(null);
  const { plan, change, effective_at: later, shorter_retention: shorter, limits } = offer;
  const kept = shorter && fmtHorizon(shorter);
  const acknowledged = Boolean(kept) && agreed === kept;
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
      {kept && (
        <Notice tone="warn" title={`Data is kept for ${kept}`} detail="Tables that follow the default lose older data permanently. Changing back does not restore it.">
          <Checkbox label="I understand" checked={acknowledged} disabled={busy} onChange={(event) => setAgreed(event.currentTarget.checked ? kept : null)} />
        </Notice>
      )}
      <p className="m-0 flex flex-wrap items-baseline justify-between gap-2 border-t border-[var(--border)] pt-3 text-[14px]">
        Due now
        <span>
          <span className="text-[18px] font-semibold">{fmtExact(offer.amount_due, currency)}</span> <span className="text-[13px] text-[var(--muted)]">before tax</span>
        </span>
      </p>
      <Button type="button" variant="primary" disabled={busy || quote !== 'current' || (Boolean(kept) && !acknowledged)} onClick={() => onAccept(acknowledged)}>
        {busy ? 'Sending…' : quote === 'reading' ? 'Updating price…' : quote === 'unread' ? 'Price not updated' : DECIDED[change]}
      </Button>
    </Panel>
  );
}

/** The latest invoice, what the provider says of its tax and payment, and anything returned since. */
function Invoice({ invoice, status }: { readonly invoice: CycleInvoice; readonly status: SubscriptionStatus }) {
  const { currency, receipt } = invoice;
  const owed = Number(invoice.subtotal) > 0;
  const sold = [status.term?.plan, status.pending?.plan, ...status.offers.map(({ plan }) => plan)];
  return (
    <Panel title="Latest invoice">
      <KeyValueList
        items={[
          ...invoice.lines.map((line) => ({
            label: LINE[line.kind],
            value: (
              <>
                {fmtExact(line.amount, currency)}
                {line.plans.length > 0 && (
                  <span className={`${NOTE} block`}>
                    {line.plans.map((name) => sold.find((plan) => plan?.name === name)?.label ?? name).join(' and ')}
                    {line.bytes != null && ` · ${fmtCapacity(line.bytes)} extra`}
                  </span>
                )}
                <span className={`${NOTE} block`}>
                  <Day at={line.from} /> to <Day at={line.to} />
                </span>
              </>
            ),
          })),
          { label: 'Before tax', value: fmtExact(invoice.subtotal, currency) },
          ...(owed
            ? [
                { label: 'Tax', value: known(receipt?.tax, currency) },
                { label: 'Total', value: known(receipt?.total, currency) },
                { label: 'Payment', value: !receipt ? 'Waiting for the billing service' : receipt.paid_at ? <>Paid <Day at={receipt.paid_at} /></> : receipt.failed_at ? 'Failed, not paid yet' : 'Not paid yet' },
              ]
            : []),
          ...status.credits.map(({ amount, receipt: returned }) => ({
            label: !returned ? 'Credit waiting' : returned.paid_at ? 'Refunded' : 'Taken off this invoice',
            value: returned?.total == null ? `${fmtExact(amount, currency)} before tax` : `${fmtExact(returned.total, currency)} with tax`,
          })),
        ]}
      />
      {invoice.excess_withheld && <p className={NOTE}>Ingress past the allowance could not be confirmed in time and was left out.</p>}
      <p className={NOTE}>
        Issued {fmtInstant(Date.parse(invoice.issued_at))}.{!owed && ' Nothing to pay.'}
      </p>
    </Panel>
  );
}
