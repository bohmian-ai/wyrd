/**
 * The workspace's subscription on Settings → Usage, shown only where the
 * session says this deployment sells plans to this member.
 *
 * Every price, allowance and date comes from the server. Choosing a plan sends
 * back the revisions it was read at and opens the payment page; nothing here
 * says the plan changed until a later read does.
 */
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Button, Notice, ProblemNotice, Section } from '@spa/components/ui/core';
import type { BrowserSessionView, StartSubscriptionRequest, SubscriptionPlan } from '@spa/generated/contracts';
import { fmtInstant, fmtMoney } from '@spa/lib/format';
import { postSubscription } from '@spa/lib/http';
import { problemGuidance, shownProblem } from '@spa/lib/problems';
import { queryKeys, subscriptionQueryOptions } from '@spa/lib/queries';
import { fmtCapacity } from '@spa/lib/quota';

const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
const DATE = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });

function price({ pricing }: SubscriptionPlan): string {
  return `${fmtMoney(pricing.base_fee, pricing.currency)} per month`;
}

/** What a month of `plan` includes, and what more costs. */
function terms({ pricing, resources }: SubscriptionPlan): string {
  const { bifrost_ingress: ingress } = pricing;
  const members = resources.member_limit;
  return [
    ingress && `${fmtCapacity(ingress.included_bytes)} ingress, then ${fmtMoney(ingress.overage.amount, pricing.currency)} per ${fmtCapacity(ingress.overage.per_bytes)}`,
    resources.object_storage && `${fmtCapacity(resources.object_storage.bytes)} standalone storage`,
    members ? `${members} ${members === 1 ? 'member' : 'members'}` : 'Unlimited members',
  ]
    .filter(Boolean)
    .join(' · ');
}

export function SubscriptionSection({ session }: { readonly session: BrowserSessionView }) {
  const client = useQueryClient();
  const query = useQuery(subscriptionQueryOptions(session.tenant, session.principal_id));
  const reread = () => client.invalidateQueries({ queryKey: queryKeys.subscription(session.tenant, session.principal_id) });
  const start = useMutation({
    mutationFn: (request: StartSubscriptionRequest) => postSubscription(session.tenant, request),
    // Read again first, so pressing Back on the payment page shows the pending change.
    onSuccess: async ({ checkout_url }) => {
      await reread();
      window.location.assign(checkout_url);
    },
    // The change may have been reserved before the start failed.
    onError: reread,
  });
  const busy = start.isPending;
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

  const { term, pending, plans } = status;
  return (
    <Section title="Subscription" aria-label="Subscription" className="[&>header]:bg-[var(--surface-2)]">
      <div className="grid gap-3">
        {start.isError && <ProblemNotice title="The plan was not changed" problem={shownProblem(start.error)} />}
        {query.isError && <p className={NOTE}>The latest subscription could not be read. This is the last one that was.</p>}
        {term ? (
          <div className="grid gap-1">
            <p className="m-0 text-[14px] font-semibold">
              {term.plan.label} · {price(term.plan)}
            </p>
            <p className={NOTE}>{terms(term.plan)}</p>
            <p className={NOTE}>
              Billing period <time dateTime={term.starts_at}>{DATE.format(Date.parse(term.starts_at))}</time> to{' '}
              <time dateTime={term.ends_at}>{DATE.format(Date.parse(term.ends_at))}</time> · UTC
            </p>
          </div>
        ) : (
          <p className="m-0 text-[14px]">
            <span className="font-semibold">No paid plan.</span> Current limits stay until a payment is confirmed.
          </p>
        )}
        {pending && (
          <Notice
            title={`Waiting for payment of ${pending.plan.label} · ${price(pending.plan)}`}
            detail={`${terms(pending.plan)}. Started ${fmtInstant(Date.parse(pending.created_at))}. The plan changes once the payment is confirmed.`}
          >
            <Button
              type="button"
              size="xs"
              disabled={busy}
              onClick={() =>
                start.mutate({
                  request_id: pending.request_id,
                  plan: pending.plan.name,
                  catalog_revision: pending.catalog_revision,
                  expected_revision: pending.expected_revision,
                })
              }
            >
              {busy ? 'Opening…' : 'Continue to payment'}
            </Button>
          </Notice>
        )}
        {plans.length > 0 && (
          <ul className="m-0 grid list-none gap-0 border-t border-[var(--border)] p-0">
            {plans.map((plan) => (
              <li key={plan.name} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b border-[var(--border)] py-3 last:border-b-0 last:pb-0">
                <div className="grid min-w-0 gap-0.5">
                  <p className="m-0 text-[14px] font-semibold">
                    {plan.label} · {price(plan)}
                  </p>
                  <p className={NOTE}>{terms(plan)}</p>
                </div>
                <Button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    start.mutate({
                      request_id: crypto.randomUUID(),
                      plan: plan.name,
                      catalog_revision: status.catalog_revision,
                      expected_revision: status.policy_revision,
                    })
                  }
                >
                  Choose {plan.label}
                </Button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </Section>
  );
}
