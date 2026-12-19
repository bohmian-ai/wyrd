# Workspace usage, capacity and hosted subscriptions

Approved design for the platform-console rebuild. The [accounting design](accounting-design.md) details storage coverage and evidence. Keep [Usage C](c.png), [Overview](overview.png) and [Data expiration C](../expiration/c.png). The owner approved two independent allowances, lifetime accounting, withholding unverifiable charges, OSS shared logic and default simulator coverage.

> [Approved hosted billing](anniversary-billing.md) governs timing, grants, renewals, taxes, corrections and precision.

## 1. What the customer sees

Settings → Usage opens on the selected UTC calendar month. Show accepted logical bytes by source and the current stored footprint separately. Use GiB (1,073,741,824 bytes) for plan comparisons. Keep exact integer bytes in detail and CSV. Changing month never changes the meaning of “Storage now”. An authenticated workspace administrator on a hosted deployment sees the current tier, included GiB, overage price, storage limit, restrictions, next scheduled price and its effective date. Show the source of a limiting budget. Separate model-provider costs from workspace estimates. Show “No pricing configured”, “Still counting” and “Incomplete” as different states. Explain missing measurements with their coverage period. Never present an estimate as a collected payment.

| Meter | Included | What happens at the limit |
| --- | --- | --- |
| Monthly ingress | Accepted logical table bytes including customer datasets, telemetry and verification evidence. Bifrost storage for these rows is included. | Free rejects further covered work once the existing budget sees the limit. No Free overage charge even on overshoot. Paid usage above the allowance accrues at the published byte rate unless a budget blocks it. |
| Standalone capacity | Current confirmed physical bytes for workspace-owned standalone objects, including artifacts, files, Card objects, source maps and retained capture objects | No automatic storage overage. Reject additional covered storage growth under existing enforcement. Continue to allow inspection, cleanup and upgrades. Offer **Manage storage**, **Request capacity** through existing support channels where configured, and **Upgrade** when available. |

No query fee, per-developer meter, second charge for compressed Bifrost files or automatic paid storage overage. Privately configured standalone storage-time pricing still uses corrected lifetime math. The hosted fixtures omit it. [ClickHouse](https://clickhouse.com/docs/products/cloud/reference/billing/billing-overview) separates compute and storage. [Weights & Biases](https://wandb.ai/site/pricing/) includes storage in plans. [GitHub](https://docs.github.com/en/billing/concepts/product-billing/github-actions) explains why deletion frees space without reversing accrued usage. Wyrd's exact two allowances are a product choice.

Use the [existing budget cache](../../../../../../architecture/wyrd-design.md#L1556) with its actual measurement timestamps, refresh and staleness behavior. Report delayed enforcement and pending refresh. Do not promise a hard distributed byte fence, a byte-exact remaining write guarantee or immediate visibility of freed space. Unknown capacity never appears as zero. Offer no promise of plan-wide expiration on tables outside Forge's eligible declarations. A stricter workspace budget or operator limit remains in force.

## 2. Prices, plan data and midmonth changes

Use the following catalog in **tests and local demonstrations only**. Source for base, monthly ingress, retention and members is the local mitari-platform checkout at add93bd5, templates/public_site/pricing.html line 140. Individual is the developer example. Capacity amounts are fixtures from the design discussion, not production price commitments. Do not seed production tiers or introduce projects as a Wyrd quota.

| Fixture | USD/month | Ingress GiB | USD per extra GiB | Standalone GiB | Eligible retention | Members |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| Free | 0 | 5 | No paid overage | 1 | 7 days | 1 |
| Individual | 15 | 25 | 1 | 10 | 30 days | 1 |
| Team | 49 | 100 | 1 | 50 | 30 days | No plan limit |
| Growth | 249 | 500 | 0.75 | 250 | 90 days | No plan limit |

**Apply the [approved anniversary rules](anniversary-billing.md).** First paid activation
starts a full paid cycle. A confirmed paid upgrade keeps the renewal date and
prorates the base difference and additional included ingress prospectively.
Show tighter limits, the charge now and the next renewal before confirmation.
Preserve accrued excess. Deduplicate retries and allow one pending change.

In the [midpoint example](../lifecycle/index.html), Individual has used 30 GiB.
The $15 fee and $5 excess stand. Team adds $17 now and 37.5 GiB of new
allowance. After another 2 GiB the pre-tax cycle total is $37. At renewal
Team starts with 100 GiB at $49. Free to Individual starts a fresh paid cycle
at $15 with 25 GiB. Preserve the Free usage in history.

## 3. Correct the meter before relying on estimates

Follow the [writer and coverage design](accounting-design.md) and [source audit](accounting-review.md). The decisions below govern their application.

1. Keep the logical meter and immutable Scribe delivery identity. Attribute to the accepted UTC hour. Meter eligible table values once before compression. Exclude internal accounting outputs, platform-generated control bookkeeping and diagnostics, managed columns, retries, compaction, reads, internal Bifrost files and standalone file bodies. Explicitly check tenant audit and query-profile classifications under Other managed data. Prevent a usage read from increasing customer charges. Independent equal ingestions remain distinct. Reject conflicting payloads for the same logical delivery before aggregation. Keep end-user data categories explicit at the existing source classifier.
2. Keep the live listing for capacity. Correct the [reconciler](../../../../../../crates/wyrd/wyrd-server/src/components/storage/reconciler.rs#L89), never the browser. Integrate confirmed physical size over each UTC hour using integer byte-microseconds. Include the proven opening balance, apply confirmed deltas in order, close at the exclusive end. Resolve changed paths in bounded batches using existing inventory facts. A shared object counts once until physical deletion. Unconfirmed changes, lost writer coverage, incomplete history or ambiguous ordering prevent a verified charge. A later snapshot cannot reconstruct a prior lifetime.
3. Persist producer coverage through the existing recorded-object boundary and Scribe. Register writer incarnations before use, advance background coverage only after all earlier effects resolve and become visible, and require explicit idle coverage. An expired heartbeat alone cannot close an interval. Advance the tenant watermark only through contiguous proven hours. Rebuild from retained confirmed facts after a gap. Otherwise leave the gap unknown and establish a new baseline for later periods. No per-mutation SQL, new request-path acknowledgement or inventory scan on reads.
4. Publish all standalone origins including zeros in one revision per tenant/hour. Serialize generation through the background owner. Replays reuse the revision and delivery ID. A correction supersedes one complete hour. Accept only complete coherent revisions with every required origin. Replace current max-per-origin coverage checking. A late fact invalidates dependent hours until recomputed. Keep analytical facts in Bifrost and only worker coordination or summary metadata in PostgreSQL. Do not treat prior snapshots as proof or silently revise settled invoices.
5. Keep UsageReports and exact decimal pricing. Subtract included amounts down to zero. One full UTC calendar month supplies the GiB-month denominator. No float arithmetic. Truncate computed decimals once to the contract precision, and format separately for display. Zero-priced categories contribute zero. An unverifiable priced component and total remain unknown. No billing export of an open, incomplete, stale or conflicted period. An estimate does not initiate a charge. Only the hosted billing owner settles, once per tenant, period and approved revision, with a separate explicit correction workflow for settled discrepancies.

## 4. Account, cleanup and quota flows

**Manage storage.** Add a bounded, tenant-scoped inventory read in the existing Rust storage owner. Present standalone items with name, type, measured size, owner, last confirmed time and allowed action. Reuse the existing file inventory and ownership checks. Authorize rows before exposing names or counts. A summary-only viewer cannot enumerate files. Show inaccessible bytes only in already-authorized workspace totals. Do not fetch one detail per row or allocate a full manifest in the UI.

- For an unbound completed File require explicit storage:delete and reuse [DELETE by upload ID](../../../../../../crates/wyrd/wyrd-server/src/components/storage/routes.rs#L346). Show the precise target and impact before submission. Reauthorize and recheck ownership on the server. Handle a repeated deletion or a new Card binding by refreshing the row. A Card-owned item opens its authorized owner and follows that owner's deletion rules. Other objects without a supported deletion capability are informative only. No generic physical-key delete or bypass of evidence retention. Bifrost table cleanup links to approved Data expiration C.
- On confirmation show “Deleted · capacity refresh pending” until a subsequent authoritative inventory measure covers the change. Preserve historical usage. Never subtract a guessed amount when content is shared. If deletion failed or is uncertain, show the outcome and allow safe rechecking. Cleanup must remain available above quota.

**Platform → Workspaces → Resources.** Use the [operator policy routes](../../../../../../crates/wyrd/wyrd-server/src/components/tenant_policy/routes.rs#L189) on hosted and self-hosted installs. Show current usage and freshness, current plan capacity, operator and tenant rules and the limiting source. An operator raises the absolute resource limit with an expected revision. Preserve unrelated rules and counters. Re-read on conflict and require fresh confirmation. Show a tighter tenant rule if it still blocks use. No implicit credit or temporary expiry. A manual uplift remains an explicit override until removed. Preserve the distinction between plan defaults, an operator uplift and an explicit operator restriction when switching tiers. Show the resulting limits before approval. Keep the existing stable tenant-policy owner as the sole enforcement path. Platform privilege does not grant file or evidence access.

## 5. One OSS code path

The OSS distribution includes the generic catalog contract, pricing, transition handling, usage and administration UI. Hosted infrastructure supplies the catalog data, billing-account mapping and authenticated provider adapter. The actual Stripe integration, customer payment details and vendor keys remain outside Wyrd. No parallel SaaS UI or per-edition build.

| Configuration | Server and UI behavior |
| --- | --- |
| Ordinary install, no billing authority | Usage, expiration, cleanup and quota management available by permission. No plans, commercial discovery, checkout, provider requests or commercial settings links. Operator-supplied resource pricing alone never enables upgrades. |
| Explicit configuration incomplete or untrusted | Reject invalid configuration at startup. Never infer hosted mode from hostname, login type, pricing rows, a client flag or a return URL. |
| Integration tests and dev:full | Same server configured with a disposable authenticated loopback service owned by wyrd-testing. Use fixture plans, real Wyrd storage and no vendor credentials. |
| Hosted | Rust derives capabilities from configured authority, current tenant and administrator rights. Recheck every request. A provider outage leaves existing data accessible and disables upgrade submission. |

**Contract proposal for the revised spec.** Keep existing usage, policy, pricing and File endpoints. Add typed tenant HTTP reads for storage inventory and optional hosted plan status, plus an upgrade-start POST and an authenticated server-to-server result delivery. Use the existing session capability projection for discovery. List admin plan status, available transitions and effective dates from locally confirmed versioned terms. Return only a short-lived approved redirect and operation identity on start. Require current tenant-admin authorization, same-origin mutation protections, workspace binding and a current quote revision. Disabled installs expose no hosted routes. Do not accept account IDs, amounts, roles, arbitrary redirect locations or a client assertion of payment. No new CLI, MCP or SDK convenience workflow for checkout. Preserve all existing usage surfaces and use the existing platform administration boundary for operators.

The OSS transition owner persists a workspace-scoped operation ID, request identity, pinned source/target revisions, quoted boundary, expected policy revision, provider reference, confirmation version, outcome and effective dates. Keep one pending change per tenant and one application of each provider result. Use tenant-isolated PostgreSQL control metadata with forced RLS. Provider credentials and raw payment data never enter these rows. The hosted adapter verifies vendor events and sends authenticated results. Confirm against canonical provider state after retries, timeouts or disorder. [Stripe webhook delivery](https://docs.stripe.com/webhooks) can repeat or arrive out of order.

Reserve before external IO. Never hold a transaction over a provider request. Retry with the same operation identity. Apply entitlement changes, effective pricing and confirmed transition together through the existing policy and pricing owners. Guard the current unconditional next-month pricing upsert against overwriting an unrelated scheduled revision. Use the PostgreSQL clock for deadlines and the UTC cutover. Keep the bridge end and target rules durable. Resolve the applicable rules on cache fill and expire cached entries at the boundary, including after downtime. Invalidate replicas through existing revision notifications. On a stale revision, reconcile rather than overwrite. Return the current status for duplicate confirmations. Browser Back, refresh, tenant switch and sign-out cannot replay or expose a prior workspace operation. Use the approved identity-scoped query teardown.

## 6. Simulator as normal infrastructure

Use the pattern of [GithubAppMock](../../../../../../crates/wyrd/wyrd-testing/src/github.rs) and its [dev-github host](../../../../../../crates/wyrd/wyrd-testing/src/bin/dev_github.rs). Implement one scripted, authenticated loopback billing service under wyrd-testing with isolated account state, a checkout page, a controllable provider clock, canonical status lookup, event delivery and a request log. Simulate the generic adapter contract, not Stripe. Use the same compiled Wyrd application for every mode. No production simulator endpoints or embedded development provider.

- **Normal integration.** Construct a fresh service per hosted journey on an ephemeral port. Configure WyrdTestServerBuilder with that authority and run through real HTTP, repository PostgreSQL and Bifrost. Also start an unconfigured server. Include non-ignored cases in [the existing scribe suite](../../../../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/main.rs) for metering and the existing server integration suite for subscription behavior. [mise run test:wyrd](../../../../../../mise.toml#L77) must discover them automatically on a clean checkout. No extra switches, live credentials, dev processes, optional environment skips or special billing-only invocation. Update affected-package routing to include these tests on relevant changes.
- **Normal browser coverage.** Extend [usage_ui_journey](../../../../../../crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs#L705) and its [Chromium companion](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/usage.integration.test.ts) in the existing [identity UI suite](../../../../../../mise.toml#L903). Preserve the journey on the Rust-served SPA and assert HTTP outcomes instead of BFF internals. Make that suite required in CI for affected billing, policy or console changes. Browser tooling is not a prerequisite for the normal Rust integration cases.
- **Local development.** Plain [mise run dev:full](../../../../../../mise.toml#L1489) always launches the same billing mock alongside the local GitHub mock. No billing flag. Build its thin development host separately, bind loopback, discard inherited live billing settings, wait for readiness before starting Wyrd, pass ephemeral trust material through the existing private development configuration pattern, and clean up children and secrets on failure or exit. Preserve --real-github independently. Fail visibly if simulation cannot start. Never fall through to live billing.
- Seed isolated Free near 5 GiB, Individual at 30 GiB and Team at 112.5 GiB workspaces with authorized personas, representative deletable and Card-owned files and seeded monthly pricing. Keep the main example workload independent. Show local simulation clearly. Allow scripted success, refusal, cancel, duplicate, delay, outage and renewal without changing the host clock. Use the test harness’s existing month-relative pricing setup, not a production time override. Repeated starts use isolated fixtures and do not multiply usage.
- **Hosted only.** Confirm the connector against [Stripe sandbox simulations](https://docs.stripe.com/billing/testing/test-clocks/simulate-subscriptions) before using real money. OSS CI proves shared behavior without network access to Stripe. Sandbox tests cover actual event verification, scheduled terms, renewal and payment failures separately.

## 7. Delivery order and exit criteria

| Order | Outcome and owner | Required proof |
| --- | --- | --- |
| 1 | Correct storage accounting and ingress classification in the existing recorded store, Scribe, storage reconciler, Bifrost hourly declarations and UsageReports. | Independent arithmetic cases, two tenants, replay, failure, full origin coverage, closed-hour corrections, exact amounts and bounded query evidence. Retain the existing disappeared-origin and provisional tests while replacing final-size-for-full-hour expectations. |
| 2 | Expose both allowances and operator adjustments through wyrd-spec, existing tenant policy routes, cache and platform console. | A platform admin can unblock a workspace on a normal install. A tenant cannot elevate itself. New limits preserve counters, stricter rules and unrelated overrides. |
| 3 | Deliver the storage inventory and cleanup journey through the existing storage owner and Usage C. | Real deletion succeeds only for eligible data. Above-cap cleanup, stale listings, delayed capacity updates, interrupted deletes, ownership changes and historical totals are covered. |
| 4 | Deliver the generic provider contract, durable change handling and shared mock together. Register cases in the existing server suite and wire default dev:full startup in this slice. | Unconfigured, priced-only and simulated deployments pass ordinary integration runs. A restart between external confirmation and local commit resolves exactly once. |
| 5 | Complete plan comparison and upgrades on Usage C, operator views and the existing browser journey. | Real browser evidence agrees with the independent expected amounts, dates and permissions. Validate full and narrow views including partial data, return, refresh, sign-out and tenant switch. |
| 6 | Verify the complete console change and local development lifecycle. | Clean startup runs GitHub and simulated billing together. Failure cannot contact live services. Existing usage journeys across HTTP, Rust, Python, TypeScript and MCP remain consistent. The actual Stripe adapter has an independent hosted release check. |

Steps 2 and 3 can proceed independently after measure semantics are fixed. Step 4 depends on the policy boundaries in 2. Step 5 joins 1–4. Step 6 closes the work. No payment integration is required to complete OSS acceptance.

### Acceptance matrix

Load [pricing-cases.csv](pricing-cases.csv) as independent examples. Amounts are USD contract decimals. These are pre-tax estimates and cycle amounts. Apply the separate [invoice rounding rules](anniversary-billing.md#approved--invoice-precision) for collected amounts. An unknown priced component makes the total unknown. The expected result must not be computed by calling the production estimator. Use small real writes to prove encoding and delivery, then test-only exact hourly deltas through the existing writer to exercise GiB boundaries. No large synthetic load or direct UI response stubs.

| Scenario | Observable result |
| --- | --- |
| Identical delivery replay, compaction, query and deletion | Original accepted bytes appear once. A distinct identical-content submission adds bytes. Internal accounting reads add no billable bytes. |
| 60 GiB created at 10:59 UTC in a 30-day month, deleted at 11:00 | One GiB-hour. At the synthetic USD 7.20 per GiB-month rate the charge is USD 0.01. At hosted rates storage adds zero. A creation at 11:05 contributes zero to the previous hour even on a late pass. |
| 10 GiB for 45 minutes then 50 GiB for 15 minutes | 20 GiB-hours. Confirm 28, 29, 30 and 31-day denominators, a boundary-crossing lifetime, shared bytes and replay after deletion. |
| Missing or conflicting facts, one missing origin, worker crash, missing producer or an incomplete UTC month | Affected totals stay unknown or provisional as appropriate. A present snapshot cannot fill the gap. Retry valid corrections once without mixing revisions. |
| Free reaches 5 GiB across replicas | Zero overage even during sync delay. Confirm refusal after refresh. A platform adjustment to 8 GiB keeps 5 GiB used. A tighter tenant budget can continue to block. |
| Individual has 10 GiB occupied and 30 GiB accepted | Estimated USD 20. Delete an eligible 2 GiB file. The confirmed later snapshot shows 8 GiB occupied and USD 20 remains. No removal of Card-owned files or charge for historical storage in this fixture. |
| Team at 112.5 GiB and Growth at 502 GiB | USD 61.50 and USD 250.50. Hourly, daily, exported byte totals and browser presentation agree. A disabled commercial deployment with the same rate rows has no upgrade capability. |
| Individual → Team, midpoint and renewal | Exercise §2 with test-owned timestamps. Verify grants, accrued excess, original UTC anniversary and renewal without rollover. Never trust a browser date or change a production clock. |
| Cancel, decline, tampered return, wrong tenant, replay, duplicate submits, two admins, revision conflict, process restart and out-of-order provider results | No unauthorized grant, duplicated change, lost override or second charge. Reconcile ambiguous results by operation identity. Prior valid terms survive a provider outage. |
| No provider, priced-only OSS, ordinary member, usage reader, stale session and cross-tenant direct calls | Capability hidden or denied at the server. No outbound billing call. Other authorized usage functions remain available. |
| Simulator packaging | Normal integration suite runs with no opt-in. Local stack works without Stripe credentials, shuts down cleanly and isolates repeated runs. A regular installation cannot start the test service by selecting a fixture name. |

### Read and safety budgets for spec handoff

Budgets below are proposed feature-read ceilings, excluding the existing shared session and authorization work. Preserve that work and measure complete journey totals separately. Capture statements at small and large cardinalities with the owning StatementCapture harness, along with representative large-table EXPLAIN and partition-pruning evidence. No per-row lookup.

- Usage stays one HTTP request, the [four existing report-owned metadata reads](../../../../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs#L480), existing restricted system read resolution, and two parallel bounded Bifrost aggregates after metadata. No charge calculation on the foreground admission path. Chart toggles and CSV use the loaded report.
- Add at most one independent HTTP read for hosted plan status, one joined local metadata statement, no Bifrost query or payment-provider call. In OSS omit this read. Fetch authorized effective resource policy in parallel through the existing tenant policy owner. No second session lookup.
- Storage inventory opens on demand. One HTTP request per cursor page, up to 100 items, one bounded tenant-filtered Bifrost metadata projection and at most one batched ownership/authorization lookup. Apply visibility before pagination. Reuse existing inventory reads or a maintained Bifrost projection if the existing history cannot supply a bounded listing. Do not list the physical bucket or scan all historical effects on a user request. Keep a pending mutation pending until the server verifies its result.
- Platform resources uses a single tenant-scoped operator read over existing versioned policy, schedule and usage summaries, at most three grouped metadata statements in one wave. Use authenticated operator authority, never workspace impersonation. Reuse selected data for the editor. Re-read on write conflict.
- Keep simulator and hosted calls off ingest, verification, queries, admission and storage hot paths. No production checkout secret, raw provider payload, arbitrary URL or browser-supplied price in persisted operation state. Tenant metadata stays under forced RLS. Keep usage history and inventory evidence in Bifrost. No financial data in browser persistence.

## 8. Approval and release boundary

Preserve the 13-month accounting minimum and the bounded usage report.

Do not enable settlement from unproven data. The simulator must remain useful even with no commercial provider selected. These sample prices and storage capacities are test inputs, not production catalog or cost approval.
