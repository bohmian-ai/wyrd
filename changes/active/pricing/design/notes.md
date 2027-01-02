# Wyrd pricing change

Status: finalized

Operators publish versioned plans. A workspace accepts specific terms,
uses resources under its limits and sees charges against those terms.
Publishing new offers preserves prior commitments.

The [roadmap](../../../initiatives/pricing/roadmap.md) lists the five goals.
The [shared design](../../../initiatives/pricing/design.md) records approved decisions.

## Subscription lifecycle

Existing quotes infer subscription status from the base fee. That prevents
a zero-fee start and treats a move to Free as cancellation. Reuse quotes,
proration, scheduling and recovery with the [approved monthly rules](../../../initiatives/pricing/design.md#free-tiers-and-cancellation).
Deletion and late payment confirmation also rely on the former free plan
to stop renewal. Preserve that protection without enrolling anyone in Free.

## Usage rating

[Goal 4](../../../initiatives/pricing/design.md#usage-rating) includes both
ingress and standalone storage on subscription invoices. The current
subscription meter reads accepted ingress only. The calendar estimate
aggregates whole storage hours. A renewal or upgrade can fall within an
hour, so the hourly total alone cannot assign storage to each side of
that boundary. Preserve exact byte-time when reusing storage measurement.

## Administration and presentation

The [catalog](../../../initiatives/pricing/design.md#administration-and-presentation)
defines offers across workspaces. Resources edits one workspace’s overrides.
Changing an override leaves prices unchanged. Publishing a catalog leaves
accepted terms unchanged.

## Change-level acceptance

Verify the [cutover](../../../initiatives/pricing/design.md#catalog-ownership)
with the existing billing simulator, WyrdTestServer and repository PostgreSQL.
Inject the simulator through the shared billing interface. Start without a
catalog, publish through the platform API and check that a
second running replica offers the plans. Replace the catalog and verify
that reserved and accepted terms survive the change and restart.

Extend existing journeys for the platform editor and import, decimal GB
round trips, Free enrollment and cancellation, and storage overage invoicing
and corrections. Preserve startup without hosted billing.
