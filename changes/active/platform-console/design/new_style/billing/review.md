# Billing management in Subscription C

Hybrid ownership and layout C approved. [Interactive review](index.html) · [Source](study.js) · [Styles](study.css) · [Approved billing rules](../usage/anniversary-billing.md)

**Approved layout.** The admin can reconcile the invoice against last cycle's usage and resolve a failed payment beside the amount due. Keep the latest invoice summary in the right panel when viewing the subscription. Reuse this space for the upgrade preview during plan selection. Leave invoice history and documents in the hosted portal.

## Read the fixture

Northstar renewed Team on December 15 at 14:00 UTC. The previous cycle used 112.5 GiB. The 100 GiB allowance leaves 12.5 GiB at $1/GiB. The December 16 invoice after reconciliation combines the $49 prepaid base, $12.50 in prior usage and $4.92 illustrative tax for $66.42. The $49 current-cycle estimate includes that same base. Never add it again. The invoice due time in this fixture is December 16 at 14:00 UTC. The 14-day window ends December 30 at 14:00 UTC.

Try Resolve payment → Simulate payment → Check status. The [offline chooser](portal.png) represents the provider boundary and is never a production dialog. The first return shows verification pending. The next fixture response supplies [confirmed payment](active.png). A card change by itself cannot settle an invoice. Keep restrictions until authoritative recovery. Portal unavailable preserves the previous account status. Pending tax never shows a fabricated zero. The next review covers plan changes and cancellation.

## Ownership and implementation implications

[Wyrd's estimate](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L645) cannot prove an invoice was issued or paid. The latest invoice projection and portal entry are proposed additions to the [hosted adapter design](../usage/delivery-plan.md#5-one-oss-code-path). Return only the authorized summary with existing plan status. Use the invoice's confirmed billed quantities and dates for previous-cycle detail. Never infer them from today's counters or fetch a list of documents. If unavailable, keep a generic portal entry and omit unconfirmed amounts.

Create a short-lived portal session on demand after server-side admin and workspace checks. Use server-owned billing identity and return location. Recheck status on return. No provider calls on ordinary page reads. Keep plan changes and cancellation disabled in the portal. No commercial controls or routes on ordinary OSS installs. In normal integration and dev:full use the approved local simulator for portal actions and confirmation. No real payment credentials in these mocks.

## Comparable workflows

- [Langfuse](https://langfuse.com/faq/all/cloud-billing-usage-and-invoices) pairs usage and invoices with a billing details action that opens the portal. This is the closest ownership precedent.
- [Grafana Cloud](https://grafana.com/docs/grafana-cloud/platform/security-and-account-management/account-management/cloud-portal/) groups invoices, payment information and subscription management in an account portal.
- [Datadog](https://docs.datadoghq.com/account_management/plan_and_usage/) puts billing history in a dedicated Plan & Usage tab. This informs B.
- [Stripe](https://docs.stripe.com/customer-management/configure-portal) provides configurable portal capabilities and a [payment-method update flow](https://docs.stripe.com/customer-management/portal-deep-links). General invoice and tax links open the configured portal. Only payment-method update needs a dedicated flow.
