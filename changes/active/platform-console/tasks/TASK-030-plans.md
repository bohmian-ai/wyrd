---
id: TASK-030
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, BILL-3, BILL-4, STORE-1, AC-6]
depends_on: [TASK-029, TASK-028]
---

# Change plans and reconcile a billing cycle

Use 029’s transition, 028’s cleanup and 026–027’s usage and effective policy. Keep one charge calculation for quotes, cycle reconciliation and operator views. Browser return reads server state only.

**[Focused proof](README.md#focused-checks)** — Use focused arithmetic checks against [independent amounts](../design/new_style/usage/pricing-cases.csv), then affected policy and Identity usage cases. Follow the [billing matrix](../design/new_style/usage/delivery-plan.md#acceptance-matrix).

## Acceptance

1. **BILL-3** — Compare deployments and permissions. Use 029’s OSS isolation results. Verify both OSS views omit hosted actions and status calls. Hosted status is local. Recheck quote, admin and revision on change. Exercise refresh, return, sign-out and tenant switch. Portal financial details remain external.

2. **BILL-2, BILL-4** — Use 029’s confirmed first term to reconcile clamped anniversaries, exact boundaries and repeated upgrades. At midpoint preserve $5, add $17 and 37.5 GiB. Another 2 GiB leaves 35.5 GiB and $37 pre-tax. Preserve tighter limits, override provenance, separate seat and storage restrictions, retention warning, downgrade, cancellation and undo.

3. **BILL-4** — Aggregate 100 excess deliveries of 6 MiB at $1/GiB to $0.59. Start new allowances at renewal. During the [24-hour reconciliation window](../design/new_style/usage/anniversary-billing.md#approved--invoice-corrections), attribute late bytes to the original period and rate without consuming new allowance. After the window preserve issued invoices and apply each eligible credit, refund or notified undercharge once. Show actual tax or unavailable status.

## Execution evidence

An administrator of a hosted workspace opens Usage and sees the current billing period: what is included, what is left, what it costs so far and whether tax is known. Choosing another plan first shows what is due now, when it starts, the limits it brings and any data it stops keeping. An upgrade continues to payment. A cheaper plan or a cancellation waits for renewal and can be undone. The platform operator sees the same period and total.

### Behavior

- `wyrd.subscription_cycles` (migration `20261209100000`, STORE-1 "Policy and subscription") holds one row per billing period: its grant segments, measured use, scheduled change, invoice, credits and undercharge. It leads with `data_tenant_id` and forces RLS, and a trigger lets only an operator session write it. No migration outside STORE-1 was needed.
- The row is control metadata, not usage or audit history. STORE-1 names its cycle anchor, grant boundaries, correction identities and scheduled changes, and hosted status may cost only one local metadata statement and no Bifrost query. Usage history stays in `bifrost.system.usage_hourly`; the row keeps one refreshed byte total per segment, as `wyrd.tenant_storage_summary` does for storage. The invoice, credit and undercharge fields are the state that keeps each from being issued twice.
- `wyrd-gateway::charges` is the only charge calculation. Quotes, the running total, invoices, the operator's view and the calendar estimate's ingress line all use it.
- Changing plan needs `policy:write`, the current policy and catalog revisions, and a quote priced at most 15 minutes ago by the server's clock. A plan that keeps data for less time also needs an explicit acknowledgment.
- An upgrade is paid first. The authority's confirmation adds a segment to the running period, so earlier excess and unused bytes stay. A downgrade or cancellation is stored and applied at renewal without asking the authority.
- The reconcile worker renews each period on its original anniversary, measures its accepted bytes from Bifrost by acceptance time, and issues one invoice 24 hours after renewal. Excess it cannot verify by then is left out. A later overcharge becomes a credit for the difference. A later shortfall is shown on the status and added to the next invoice only.
- The plan's monthly ingress allowance is now measured over the billing period, not the calendar month. The plan's default retention applies wherever the operator sets no default.
- Members past the plan's limit refuse new metered work with `WYRD_AUTH_409_MEMBER_LIMIT_REACHED`. Reads, cleanup and member removal continue. Storage past the limit refuses new files only, as before.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Quote, administrator and revision rechecked | `racing_administrators_reserve_one_change_and_only_the_authority_grants_it` (stale revisions, missing acknowledgment, viewer refused); `an_upgrade_adds_to_the_running_cycle_and_keeps_earlier_charges` (a quote 16 minutes old and one from the future are refused); `an_outage_pauses_only_checkout` (lapsed administrator) |
| 1. Both OSS views | `only_a_configured_authority_makes_a_deployment_commercial` (all four routes are 404, unpriced and priced); browser case "available: an administrator of a deployment that sells nothing is offered nothing" (one priced and one unpriced workspace: no section, no status call) |
| 1. Local status | `the_status_read_costs_one_statement_however_long_the_history` (1 and 50 periods, no Bifrost read, no authority call) |
| 1. Refresh, return, sign-out, tenant switch | browser case "hosted: an administrator buys, upgrades and cancels a plan through the simulated checkout" |
| 2. Midpoint $17 and 37.5 GiB, $5 kept, then 35.5 GiB and $37 | `charges::upgrades_add_prospectively_and_keep_what_accrued` (exact); `an_upgrade_adds_to_the_running_cycle_and_keeps_earlier_charges` (through payment, metering, status and the operator view, then a second upgrade) |
| 2. Clamped anniversaries, exact boundaries | `cycles_keep_their_anniversary_and_apply_one_scheduled_change` (SQL) |
| 2. Tighter limits and overrides | the racing journey (operator's 30 replaces the plan's one seat; the workspace's own 40 stays) and the upgrade journey (own limit of 3 survives two upgrades) |
| 2. Seats and storage apart, retention warning, downgrade, cancel, undo | `a_lower_plan_waits_for_renewal_and_can_be_undone`; `SubscriptionSection.dom.test.tsx` |
| 3. $0.59 aggregate | `charges::invoice_lines_round_the_aggregate_once_half_up`; `a_closed_cycle_is_billed_once_in_its_own_period` (100 metered deliveries) |
| 3. New allowance at renewal, late bytes in the window | `a_closed_cycle_is_billed_once_in_its_own_period`: the hundredth delivery reports after renewal, is billed to the closed period, and the new allowance stays whole |
| 3. Invoice preserved, corrections once | same journey (one invoice, one undercharge notice, one credit across repeated passes); `cycles::an_invoice_is_issued_once_and_an_overcharge_credited_once`; `cycles::a_shortfall_is_noticed_and_billed_on_the_next_invoice_only` |
| 3. Actual tax or unavailable | the billing journey (receipt tax 1.25), the upgrade journey (unknown tax is absent, not zero), and the DOM test |

`crates/wyrd/wyrd-gateway/fixtures/pricing-cases.csv` is an unchanged copy of the packet's independent amounts, so the test outlives the packet.

### Budgets

- Status stays one request and one tenant statement. The operator's policy read stays one wave of three statements.
- No hot-path wait is added. Admission reads the seat state and period use from the existing policy cache.

### Limits of this proof

- The journeys move stored periods into the past with SQL to reach an anniversary. Payments, renewal, metering, invoicing and delivery run through the real code.
- The credit journey alters the stored invoice line to create an overcharge, because the meter only ever adds bytes.
- Configuration writes that never ask for admission, such as notification destinations, are not refused over the seat limit.
- An undercharge is announced on the Usage page only; no email is sent.

### Commands

```sh
cargo clippy --keep-going --locked -p wyrd-spec -p wyrd-gateway -p wyrd-sql -p vala-sql -p wyrd-server-auth -p wyrd-server-analytics -p wyrd-server-platform -p wyrd-server-verification -p wyrd-server -p wyrd-testing --all-targets -- -D warnings   # WYRD_REQUIRE_SPA=1
cargo nextest run --locked -p wyrd-gateway -p wyrd-spec -p wyrd-server-platform -p wyrd-server-auth -p wyrd-server --lib -E 'not test(pg_tests) & (test(charges::) | test(pricing::) | test(subscription) | test(tenant_policy) | test(billing))'
scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-sql -p vala-sql -p wyrd-server-auth -E "test(pg_subscriptions) | test(pg_table_expiration) | (package(wyrd-sql) & test(subscription)) | (package(wyrd-sql) & test(tenant_polic)) | (package(vala-sql) & test(usage)) | (package(vala-sql) & test(forge_catalog)) | (package(wyrd-server-auth) & test(tenant_policy::pg_tests))"'
mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'
mise run dev:journey -- scribe 'test(ingress_budget_normal_sync_rejects_across_replicas_and_expires_on_sync_outage)'
mise run codegen:check
mise run ui:check
uv run python scripts/check_tenant_isolation.py
mise run check:deps
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='^hosted: |sells nothing' mise run test:identity:ui
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='raises a workspace' mise run test:identity:ui
```
