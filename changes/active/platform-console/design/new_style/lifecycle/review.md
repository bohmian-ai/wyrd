# Subscription lifecycle

**Approved layout C.** [Open the offline study](index.html) · [Interaction source](study.js) · [Styles](study.css) · [Approved lifecycle rules](../usage/anniversary-billing.md) · [Billing C](../billing/review.md)

The layout decision is where to review a plan change. Keep Subscription C’s meters and comparison. Billing C shows the latest invoice at rest. When a plan is selected, use the right panel for the consequences and the amount due. Return to the confirmed plan after settlement. On [narrow screens](narrow.png) stack the preview under the comparison. [Dark mode](dark.png).

## Walkthrough

Select an example in the toolbar. These are connected sample journeys, with separate starting populations for downgrade, cancellation and collection.  View-example buttons advance the simulation only. The external billing and cleanup studies have independent fixture data.

1. [Free at capacity](free.png) → [first paid activation](started.png). November 1 begins a new paid month after a $15 purchase plus illustrative 8% tax. Free usage remains historical.
2. [Active](active.png) → [upgrade](c.png) → [pending](pending.png) or [declined](declined.png) → [confirmed](confirmed.png). November 16 at 00:00 UTC is halfway through the November 1–December 1 cycle. The $34 base difference costs $17 plus $1.36 tax. Of 30 GiB accepted, 25 consumed the original grant and 5 incurred $5. All 37.5 new GiB are available. Only confirmation changes terms.
3. Second upgrade → Growth → renewal. November 23 at noon leaves one quarter of the cycle. Charge $50 plus $4 sample tax, add 100 GiB and apply $0.75/GiB to future excess. No rollover. A prior-period correction uses a linked credit note.
4. Downgrade → scheduled → over limits. Keep Team through the cycle. Honor Individual at renewal even with eight members and 35 GiB stored. Show separate remediation for membership and storage. Keep authorized exports and cleanup available.
5. [Cancel](cancel.png) → scheduled → undo or Free → new purchase. Require acknowledgment of shorter retention. Ordinary cancellation leaves the workspace intact. The December 6 purchase establishes a January 6 renewal.
6. Failed renewal → [portal recovery](../billing/index.html?layout=c&state=due) → verification → confirmed. The separate December invoice is due December 16 at 14:00 UTC after reconciliation. If unpaid, show day 14 restrictions, day 30 closure and day 90 operator review. Day 90 does not erase content. Keep outage and unknown tax separate from delinquency.

## Evidence and boundaries

- [Langfuse](https://langfuse.com/faq/all/cloud-billing-usage-and-invoices) puts plan, usage and next invoice together, prorates upgrades and allows cancellation reversal until period end.
- [Datadog](https://docs.datadoghq.com/account_management/plan_and_usage/) keeps plan changes under Plan & Usage with separate billing history.
- [Grafana Cloud](https://grafana.com/docs/grafana-cloud/platform/security-and-account-management/account-management/cloud-portal/) groups invoices, payment methods and subscriptions at the account level.
- [Stripe](https://docs.stripe.com/billing/subscriptions/cancel) distinguishes a reversible scheduled cancellation from a terminated subscription that needs a new purchase. Wyrd keeps plan changes in its own UI and [delegates payment management](https://docs.stripe.com/customer-management/configure-portal).

These are public workflow references. Wyrd's timing and allowance rules come from the approved design. The [present pricing owner](../../../../../../crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs#L156) schedules by calendar month. The lifecycle is proposed and requires revised contracts. The mock uses fixed examples and illustrative tax, no real calls. Production consumes authoritative quotes, effective timestamps, restrictions and provider status. Reconcile stale quotes and asynchronous results, never grant on browser return. Use the normal integration and dev:full simulator for contractual arithmetic, replay, grace and boundary coverage. Hide commercial routes on ordinary OSS installations.
