# Usage accuracy review

**Do not use standalone storage-time estimates to settle customer invoices yet.** Static review of the workspace report and its inputs. No customer records, invoices, production queries or payments were inspected. These findings show exposure, not an observed customer charge. No code or tests were run against the service.

## High priority · A later snapshot can charge an earlier hour

[UsageStoragePeriod](../../../../../../crates/wyrd-spec/src/usage.rs#L262) says an object contributes only the part of its lifetime inside the range. The [hourly worker](../../../../../../crates/wyrd/wyrd-server/src/components/storage/reconciler.rs#L89) chooses the most recently completed UTC hour. It [lists current objects](../../../../../../crates/wyrd/wyrd-storage/src/handle.rs#L532) without an as-of boundary or creation times and [multiplies current size by a full hour](../../../../../../crates/wyrd/wyrd-server/src/components/storage/reconciler.rs#L251). The [hourly schema](../../../../../../crates/vala/vala-bifrost-redux/src/tables/audit/storage_hourly.rs#L21) describes end-of-hour sampling. Even that instant differs from the later listing time.

The [storage query](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L419) takes the latest replacement per origin and hour. Rerunning can rewrite a completed hour using later inventory. The [existing test](../../../../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs#L1956) expects the post-mutation size for the entire hour. A complete set of samples can therefore pass the finality checks despite incorrect lifetimes.

| Example for the hour from 10:00 up to 11:00 UTC, sampled at 11:10 | Actual GiB-hours | Reported GiB-hours |
| --- | ---: | ---: |
| 60 GiB created at 10:59 and still present | 1 | 60 |
| 60 GiB created at 11:05 | 0 | 60 |
| 60 GiB present since 10:00 and deleted at 11:05 | 60 | 0 |
| 10 GiB for 45 minutes, then 50 GiB through sampling | 20 | 50 |

For the first example, if the allowance is already consumed, excess exposure is 59 divided by the number of hours in the UTC month, multiplied by the rate per GiB-month. The second example can cross a pricing revision at midnight on the first of a month.

**Recommendation.** Keep the current inventory snapshot for operational capacity. Attribute billable byte-time to confirmed intervals clipped to the hour. [Google Cloud’s prorated example](https://cloud.google.com/storage/pricing-examples) illustrates the convention. Evaluate the existing [interval arithmetic](../../../../../../crates/wyrd/wyrd-server/src/components/storage/inventory.rs#L79) as a reference in the background reconciler. Preserve the [bounded read contract](../../../../../../changes/inactive/wyrd-ui-refresh/spec.md#L318). Never add an object-history scan to report or budget reads. A snapshot alone cannot reconstruct a lost create or deletion timestamp. Leave uncertain priced usage and total unknown until supported by evidence. If prior estimates were consumed, reconcile affected hours before collecting the disputed portion.

## Query and pricing checks

- [Ingress metering](../../../../../../crates/vala/vala-bifrost-redux/src/usage.rs#L222) excludes usage outputs, the standalone object inventory and managed columns. [Publication](../../../../../../crates/vala/vala-bifrost-redux/src/scribe/claim_publication.rs#L524) gives a replayed claim a stable identity. [Ingress SQL](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L539) applies half-open bounds and collapses identical deliveries. DISTINCT includes the amounts. Conflicting payloads for one delivery/hour/source would both contribute if they reached the table. Verify the upstream fence rejects such a conflict. Never deduplicate separate legitimate deliveries just because amounts match.
- [Source classification](../../../../../../crates/vala/vala-bifrost-redux/src/usage.rs#L222) assigns the whole Gateway namespace to Gateway. Other managed data includes tenant system rows outside the exclusions. Confirm which generated audit and diagnostic rows the customer agreement covers before billing those categories. The review did not establish that they are contractually billable or that any particular customer paid for them.
- [Storage folding](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L591) excludes internal Bifrost files from the storage amount. It uses the maximum reconciled-hour count across origins, assuming complete replacement batches. Verify that invariant under retries and missing origins. A missing whole hour should suppress the priced total. The worker revisits the most recent completed hour only, so an outage can leave gaps.
- [Pricing selection](../../../../../../crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs#L182) uses the revision effective at month start. [Pricing arithmetic](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L640) subtracts allowances down to zero, applies the rate denominator and actual UTC month length, and propagates unknown priced components into the total. No rounding-up or second physical Bifrost storage charge was apparent here.
- [Report status](../../../../../../crates/wyrd/wyrd-server/src/components/usage/service.rs#L208) converts pending watermark presence to zero or one and uses storage reconciliation time or now for last projection. Avoid exact pending counts and claims that this timestamp proves ingress completeness. A provisional estimate is informational. Real-time budget counters are separate from reconciled billing.

## Verification needed before settlement

Use known object timelines for the examples above, including a change across UTC month-end. Repeat reconciliation after subsequent creates, deletes and restarts. A closed, correctly measured interval must stay unchanged. Compare the hourly aggregates and estimate with the independently calculated lifetime totals. Include simultaneous tenants, replay, conflicting delivery, no pricing, exact allowance and one byte above it, missing hours, midmonth accounting start, different month lengths and changes of pricing revision. Trace any actual invoicing consumer separately. The report returns estimates.
