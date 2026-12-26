# Hosted subscription billing

## Approved timing · Option A

Confirmed first paid activation starts a full paid month and charges the full base fee. Subsequent paid upgrades preserve the renewal date and charge the difference in base fees for the remaining fraction of the cycle. Apply confirmed benefits immediately. Downgrades and cancellation take effect at renewal. Meter accepted ingress in arrears. Preserve usage through upgrades. Storage is current capacity. Existing independent restrictions still apply.

The [delivery plan](delivery-plan.md) and [subscription lifecycle](../lifecycle/review.md) use these rules.

## Approved ingress treatment · Option A

Free usage stays in history. The first paid purchase grants the full paid allowance for the new cycle. Each confirmed paid upgrade adds the increase in included bytes multiplied by remaining cycle time divided by full cycle time. Carry unused included bytes forward within this cycle. Apply the grant to subsequent accepted bytes only, preserve already accrued overages and leave historical rates intact. An upgrade's price and grant are locked at the quote and [start at payment confirmation](#approved--multiple-upgrades-and-overage-rates). Never grant the same change twice.

[GitHub Copilot](https://docs.github.com/en/copilot/concepts/billing-and-usage/individuals/billing) charges the full price difference and counts prior usage against the larger allowance. [StackBlaze](https://www.stackblaze.com/docs/billing/usage) prorates included usage. [Langfuse](https://langfuse.com/faq/all/cloud-billing-usage-and-invoices) prorates upgrades and defers downgrades. [Stripe](https://docs.stripe.com/billing/subscriptions/prorations) distinguishes prepaid charges from metered usage. The approved prospective grant is a Wyrd choice.

At the midpoint, Individual → Team costs $17 now and grants 37.5 GiB more. At 10 GiB used, 52.5 GiB remains. At 30 GiB used, keep the $5 accrued overage and make 37.5 GiB available. Show both amounts separately. Recalculating against a pooled 62.5 GiB would instead erase the $5 and leave 32.5 GiB. At renewal charge $49 base plus any prior excess still due and grant the new 100 GiB allowance.

## Approved renewal · no rollover

Unused included ingress, including mid-cycle increases, expires at renewal. A Team workspace with 12 GiB left starts its next cycle with 100 GiB. Preserve measured usage and overages from the prior cycle. Storage occupancy persists. [GitHub](https://docs.github.com/en/copilot/concepts/billing-and-usage/individuals/billing) and [Supabase](https://supabase.com/docs/guides/platform/manage-your-usage/compute) reset included credits. [GitLab](https://docs.gitlab.com/subscriptions/gitlab_com/compute_minutes/) treats separately purchased minutes differently.

## Approved · multiple upgrades and overage rates

Allow one pending checkout at a time. After confirmation, allow another upgrade from the active tier. Keep the original renewal date. For each change multiply the difference in monthly fees and the difference in included bytes by the fraction of the original cycle remaining at the quote. The quote locks that price and allowance for at most 15 minutes, never past the cycle end, and cannot be renewed. After expiry require a fresh quote and refuse payment on the old one. Payment confirmed within the window activates the new plan and allowance immediately and prospectively at `confirmed_at`: excess accrued during checkout stays owed, and activation never waits for the quote to expire. Preserve unspent allowances within the cycle. Price excess bytes at the rate in effect when accepted, even when reported later. Failed or duplicate changes grant nothing extra.

In the test catalog, halfway from Individual to Team adds $17 and 37.5 GiB. With one quarter of that same cycle left, Team to Growth adds $50 and 100 GiB. Earlier excess stays at $1/GiB. Future excess after the remaining allowance is consumed costs $0.75/GiB. [Paddle](https://developer.paddle.com/concepts/subscriptions/proration/) supports time-based price adjustments. [Stripe flexible billing](https://docs.stripe.com/billing/subscriptions/billing-mode/compare) splits metered usage by price. Wyrd uses acceptance time.

## Approved · monthly renewal dates

Use the original paid activation day and time in UTC. For each target month use the earlier of the original day number and the last valid day. January 30 at 14:00 UTC renews on February 28 (29 in a leap year) at 14:00 UTC, then March 30 at 14:00 UTC. An activation on February 28 keeps the 28th. Compute proration from actual elapsed and remaining time between these boundaries. Usage accepted exactly at renewal belongs to the new cycle. Keep calendar reports separate. [Stripe](https://docs.stripe.com/billing/subscriptions/billing-cycle) and [Chargebee](https://www.chargebee.com/docs/billing/2.0/kb/billing/when-is-the-next-billing-date-for-my-customer) document short-month behavior.

## Approved · downgrade over the destination limits

Honor the lower price at renewal even if the workspace is over capacity. Preview effective limits and consequences before scheduling and recheck at renewal. Keep independent restrictions and explicit operator overrides. Never auto-remove people or delete files to meet a quota.

- Storage alone over limit blocks new standalone growth. Keep authorized inspection, cleanup and unrelated ingress available. [Google storage](https://support.google.com/accounts/answer/9312312) similarly restricts uploads.
- Above the seat limit, preserve membership and restrict normal workspace writes until an admin reduces membership or upgrades. Keep administrative recovery, cleanup and removal available. [GitLab](https://docs.gitlab.com/user/free_user_limit/) uses read-only mode. This goes beyond Wyrd’s existing provisioning check.
- Show any shorter eligible retention separately and require acknowledgment before scheduling a voluntary downgrade. Apply at renewal through existing expiration rules, respecting table minimums. Older eligible partitions may be permanently removed by later maintenance. [Langfuse](https://langfuse.com/faq/all/data-access-vs-data-retention) distinguishes visibility from physical expiration. Wyrd enforces actual expiration.

## Approved · failed renewals

Provide 14 days of normal service from the original renewal due time after a confirmed failed renewal. Notify workspace admins immediately with the deadline, payment recovery link and notice that metered charges continue. Send reminders on days 7 and 13. Keep existing budgets and billing dates. The provider owns retries and payment updates. A retry or duplicate event cannot extend the deadline. A provider outage alone cannot trigger delinquency. A failed purchase or upgrade leaves the previous terms intact.

If still confirmed unpaid at the deadline, restrict new ingest, uploads, execution starts and Gateway calls. Preserve authorized reads, export, cleanup, access administration and payment recovery. Avoid automatic demotion to Free and any retention change from nonpayment. Restore access on confirmed settlement without resetting usage, subject to independent restrictions. Define terminal cancellation and outstanding balances separately.

[GitLab](https://docs.gitlab.com/subscriptions/manage_subscription/) allows 14 days before downgrade. [Stripe](https://docs.stripe.com/billing/revenue-recovery/smart-retries) supports configurable retries. [GitHub](https://docs.github.com/en/billing/how-tos/troubleshooting/locked-account) restricts paid features. The combined policy is a Wyrd decision.

## Approved · prolonged nonpayment on hosted workspaces

Count from the original renewal due time. Stop future recurring renewals at restriction on day 14. Preserve legitimate outstanding balances. On day 30 close the unpaid subscription and limit workspace access to authorized administrators for export, cleanup, payment and recovery. Require a new subscription after closure. Keep access to remaining data for 60 more days. Continue normal expiration throughout. Send the dated closure and export notices at restriction, closure and seven days before the deadline.

On day 90 end self-service recovery and refer the workspace for operator review. No billing-triggered purge. Reconcile payment status before closure or any irreversible action. A separate approved offboarding policy must cover notices, holds, accounting minimums, backups and verified removal. [Wyrd security posture](../../../../../../architecture/wyrd-security-posture.md#L1588) does not provide per-tenant crypto-erasure of backups.

[AWS](https://aws.amazon.com/legal/non-payment-and-service-continuity-terms/) provides 60 days after closure to reopen. [Azure](https://learn.microsoft.com/en-us/azure/cost-management-billing/manage/subscription-states) varies the disabled period by subscription type. [DigitalOcean](https://docs.digitalocean.com/platform/billing/late-payments/) separates suspension from eventual deletion without promising a fixed interval. These dates are approved for hosted Wyrd.

## Approved · erasure after operator approval

Use staged deletion after day-90 review with no second recovery period. Recheck payment and holds, revoke credentials and fence reads and writes before irreversible removal. Delete eligible live workspace data and verify results across Bifrost, standalone objects, identity and metadata. Track retained snapshots, versions, WAL and backups until expiry. Retain only necessary restricted records for their applicable periods. No trigger on ordinary cancellation, downgrade or an OSS install.

- Respect the existing 13-calendar-month minimum for [usage](../../../../../../crates/vala/vala-bifrost-redux/src/tables/audit/usage_hourly.rs) and [storage](../../../../../../crates/vala/vala-bifrost-redux/src/tables/audit/storage_hourly.rs) aggregates measured from their original periods. Invoice and legally required record schedules are separate. No blanket retention of evidence for billing.
- Let [immutable backups](../../../../../../architecture/operations/reliability-and-recovery.md#L170) expire on the documented schedule. Before reopening a restore, reapply completed and pending deletion decisions from outside the rollback point. Verify no erased workspace is accessible and other tenants remain intact. Distinguish live removal from backup expiry. Set and verify actual hosted retention windows before making deletion promises.
- [Google Cloud](https://docs.cloud.google.com/docs/security/deletion) distinguishes active deletion and backup rotation. [GitHub](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service) separates content deletion from necessary retained records. [UK ICO](https://ico.org.uk/for-organisations/uk-gdpr-guidance-and-resources/individual-rights/individual-rights/right-to-erasure/) describes keeping backup data beyond use pending expiry.

## Approved · voluntary workspace deletion

Use a separate workspace action linked from the read-only Settings overview. A human workspace administrator reauthenticates, reviews the target, export options and billing consequences, then types the workspace name. Bind the request to the immutable tenant ID. Recheck authorization server-side. Notify all workspace administrators.

Immediately block normal access and workload activity. Preserve administrator-only recovery for 30 days. Ordinary expiration continues. On hosted workspaces stop future renewals and keep accrued charges. Undoing deletion does not silently resume billing or reset allowances. At expiry recheck holds and cancellation state, then enter the approved staged removal process. Do not add the 90-day delinquency window. Subscription cancellation alone never requests deletion.

[GitHub](https://docs.github.com/en/organizations/managing-organization-settings/deleting-an-organization-account) requires typed confirmation by an owner. [GitLab.com](https://docs.gitlab.com/user/group/) and [Google Cloud](https://docs.cloud.google.com/resource-manager/docs/delete-restore-projects) offer 30 days for recovery. This is an approved design for a new capability. [Wyrd authority](../../../../../../architecture/wyrd-security-posture.md#L207) distinguishes human administrators from bootstrap credentials.

## Approved · invoice corrections

Use a 24-hour window after renewal to reconcile prior-cycle metered charges. New allowances start on time. Use the original acceptance timestamp, applicable terms and delivery identity. Recompute affected usage before assessing any difference. Withhold unverifiable amounts. Never shift late bytes into the new allowance.

For an issued invoice preserve the original. Reduce an unpaid balance or refund a paid overcharge through a linked credit note. Show a verified undercharge as a dated prior-period line on the next invoice only, with advance notice. Waive later shortfalls or those without a next invoice. Deduplicate adjustments. Test late data on both sides of an upgrade, duplicate deliveries, corrections and payment status changes.

[Stripe](https://docs.stripe.com/billing/subscriptions/usage-based/configure-grace-period) supports delayed finalization and [credit notes](https://docs.stripe.com/invoicing/dashboard/credit-notes). [Google Cloud](https://docs.cloud.google.com/billing/docs/how-to/cost-table) carries late costs to the next invoice. The 24-hour window and recovery limit are approved Wyrd decisions.

## Approved · invoice precision

Use the [existing byte-rate calculation](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L645) over accepted integer bytes. One GiB is 1,073,741,824 bytes. Retain exact arithmetic across deliveries. Keep the 12-place truncated estimate as a display contract. Calculate invoices from the underlying quantities and rates. Aggregate ingress by cycle and applicable rate before rounding each invoice line to the nearest currency minor unit, half up. Sum rounded lines. For corrections subtract the previously billed minor units from the recomputed rounded line so full reversal nets to zero. [Stripe](https://docs.stripe.com/products-prices/manage-prices#rounding) and [Chargebee](https://www.chargebee.com/docs/billing/2.0/kb/billing/what-is-the-rounding-logic-for-line-item-amounts) describe line-level rounding.

At $1/GiB above allowance, 100 separate 6 MiB deliveries cost $0.5859375 together, invoiced as $0.59. Per-delivery rounding would bill $1.00. Pin identical totals across batch sizes, rate changes, half-cent ties and reversals in simulation.

## Approved · voluntary cancellation and reactivation

Keep the paid plan through its paid-through boundary. Undo before expiry preserves the existing cycle, usage and grants. At expiry settle prior usage separately, apply downgrade restrictions and start one Free cycle with 5 GiB in the fixture. Anchor the next Free reset to that transition, with no additional first-of-month grant. Deduplicate by workspace and effective transition across retries, restores and concurrent actions. After expiry, a confirmed new paid purchase starts a new paid anniversary and full paid allowance. Preserve history. Delinquency and deletion remain separate workflows. [Stripe cancellation](https://docs.stripe.com/billing/subscriptions/cancel) distinguishes pending from completed cancellations. [GitHub Copilot](https://docs.github.com/en/copilot/reference/copilot-billing/license-changes) separates grant resets from account actions.

## Approved · hosted sales tax

Wyrd computes pre-tax service amounts. Use Stripe Tax in the hosted integration. The hosted billing adapter supplies provider-calculated tax and totals for quotes, invoices and corrections. Show a labeled pre-tax estimate until tax is known. Never treat an unavailable calculation as a confirmed zero. Use tax-exclusive display where permitted and tax-inclusive display where required. Keep addresses, registrations and tax identifiers with the provider. No commercial tax flow on ordinary OSS installs. Exercise taxable, exempt, unavailable and credited examples in the normal simulator and dev:full. Verify hosted registration, calculation, filing and remittance arrangements before live sales. [Stripe Tax](https://docs.stripe.com/tax/how-tax-works) and [filing](https://docs.stripe.com/tax/filing).

## Approved · hybrid billing management

Subscription C owns plan selection, lifecycle and usage. The hosted customer portal handles payment recovery, payment methods, billing address, tax IDs, invoice history, downloads and receipts. Disable plan changes and cancellation in the portal. Keep Stripe-specific code and sensitive payment details outside the shared console. [Billing study](../billing/review.md).

## Delivery and verification

- Verify boundary attribution for delayed and replayed usage. Split by acceptance time even inside an hourly aggregate. Withhold unverified amounts.
- Preserve data and independent restrictions.
- Before delivery refresh subscription and quota labels, server estimates, simulator fixtures, normal integration and dev:full examples. Cover month-end, two upgrades, already accrued excess, failed payment, delayed confirmation and rollback. Keep OSS commercial discovery disabled by default.
