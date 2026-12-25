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
- STORE-1 as amended on trunk in `902f5b23eb` authorizes every field of that row: "Preserve cycle anchor, grant boundaries, refreshed per-segment byte totals (measured in the background from `bifrost.system.usage_hourly`), non-secret issued invoice line amounts, provider-supplied tax and total, correction identities and amounts, and scheduled changes across restart. No provider secrets, card details or raw events."
- `wyrd-gateway::charges` is the only charge calculation. Quotes, the running total, invoices, the operator's view and the calendar estimate's ingress line all use it.
- Changing plan needs `policy:write`, the current policy and catalog revisions, and a quote priced at most 15 minutes ago by the server's clock. A plan that keeps data for less time also needs an explicit acknowledgment.
- An upgrade is paid first. The authority's confirmation adds a segment to the running period, so earlier excess and unused bytes stay. A downgrade or cancellation is stored and applied at renewal without asking the authority. Undo names the `schedule_id` the server minted for the change it was shown; when another administrator replaced that change, even under the same client request id, it is refused and the newer one stays.
- The reconcile worker renews each period on its original anniversary, measures its accepted bytes from Bifrost by acceptance time, and issues one invoice 24 hours after renewal. Excess it cannot verify by then is left out. A later overcharge becomes a credit for the difference, refunded or taken off an unpaid invoice. Each credit belongs to the invoice that charged the amount: a shortfall that the next invoice added and that is owed no more is credited there, not on the original. A later shortfall is shown on the status and added to the next invoice only.
- Price, paid amount and invoice are separate. A renewal counts as paid only once the authority's receipt says its invoice was collected; the worker asks again hourly until then. Tax and total come only from the authority and stay absent until it supplies them.
- The plan's monthly ingress allowance is now measured over the billing period, not the calendar month. The plan's default retention applies wherever the operator sets no default.
- A workspace over its plan's seats is refused every write with `WYRD_AUTH_409_MEMBER_LIMIT_REACHED`, on HTTP and MCP, unless the route or operation is listed as still available. Those are reads, cleanup, ending accepted work, plan and limit changes, and access, sign-in and secret administration. A new write is refused by default. A member whose access was revoked no longer holds a seat. Storage past the limit refuses new files only, as before.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Quote, administrator and revision rechecked | `racing_administrators_reserve_one_change_and_only_the_authority_grants_it` (stale revisions, missing acknowledgment, viewer refused); `an_upgrade_adds_to_the_running_cycle_and_keeps_earlier_charges` (a quote 16 minutes old and one from the future are refused); `an_outage_pauses_only_checkout` (lapsed administrator) |
| 1. Both OSS views | `only_a_configured_authority_makes_a_deployment_commercial` (all four routes are 404, unpriced and priced); browser case "available: an administrator of a deployment that sells nothing is offered nothing" (one priced and one unpriced workspace: no section, no status call) |
| 1. Local status | `subscription_reads_cost_fixed_statements_however_long_the_history` (1 and 50 periods and retention rules: status one statement, operator read three, no Bifrost read, no authority call); `the_operator_read_is_one_wave` on a selling deployment |
| 1. Refresh, return, sign-out, tenant switch | browser case "hosted: an administrator buys, upgrades and cancels a plan through the simulated checkout" |
| 2. Midpoint $17 and 37.5 GiB, $5 kept, then 35.5 GiB and $37 | `charges::upgrades_add_prospectively_and_keep_what_accrued` (exact); `an_upgrade_adds_to_the_running_cycle_and_keeps_earlier_charges` (through payment, metering, status and the operator view, then a second upgrade) |
| 2. Clamped anniversaries, exact boundaries | `cycles_keep_their_anniversary_and_apply_one_scheduled_change` (SQL) |
| 2. Tighter limits and overrides | the racing journey (operator's 30 replaces the plan's one seat; the workspace's own 40 stays) and the upgrade journey (own limit of 3 survives two upgrades) |
| 2. Seats and storage apart, retention warning, downgrade, cancel | `a_lower_plan_waits_for_renewal_and_can_be_undone`; `SubscriptionSection.dom.test.tsx` |
| 2. Undo with two administrators | same journey: one undoes and schedules a replacement under the same request id, the other's stale undo is a 409 and the replacement stays; `cycles_keep_their_anniversary_and_apply_one_scheduled_change` (a request id undoes nothing) |
| 2. Over seats | same journey: ingest, a connection, a destination and an MCP write are refused; reads, a query, a delete, own limits and a new checkout work; an operator limit and revoking two members each restore writes |
| 3. $0.59 aggregate | `charges::invoice_lines_round_the_aggregate_once_half_up`; `a_closed_cycle_is_billed_once_in_its_own_period` (100 metered deliveries) |
| 3. New allowance at renewal, late bytes in the window | `a_closed_cycle_is_billed_once_in_its_own_period`: the hundredth delivery reports after renewal, is billed to the closed period, and the new allowance stays whole |
| 3. Accrued, invoiced, paid | same journey: paid stays $0 through the window, an outage and an uncollected invoice, then becomes $15 on collection |
| 3. Undercharge | same journey: noticed once, more than 24 hours before the next invoice adds it, absent from the third invoice |
| 3. Overcharge, paid and unpaid | `an_overcharge_is_credited_once_whether_or_not_the_invoice_was_paid`: an upgrade confirmed after invoicing turns $51 into $49; one $2 credit is refunded, or reduces what a later collection takes |
| 3. Reversed undercharge, invoices in different payment states | `a_reversed_shortfall_is_credited_to_the_invoice_that_added_it`: the first invoice ($51) is paid and the next carries its $1 shortfall unpaid; $49 owed then refunds $2 on the first and takes $1 off the second, leaving $51 collected, $2 refunded and $15 outstanding at the simulator |
| 3. Billed quantities | `charges::upgrades_add_prospectively_and_keep_what_accrued` (Individual's 5 GiB and Team's 1 GiB at one rate are one rounded 6 GiB line naming both, Growth's cheaper 2 GiB another); DOM test (`retired and Metered · 1.5 GiB extra` beside a single-plan line); hosted browser case (`Individual · 0.586 GiB extra`) |
| 3. Invoice preserved, corrections once | `cycles::an_invoice_is_issued_once_and_an_overcharge_credited_once`; `cycles::a_shortfall_is_noticed_and_billed_on_the_next_invoice_only` |
| 3. Actual tax and total | the billing journey (8% gives $1.25 and $16.84, exempt gives $0 and $16, not calculated leaves both absent), the credit journey ($0.20 and $2.20), the DOM test and both hosted browser cases |

`crates/wyrd/wyrd-gateway/fixtures/pricing-cases.csv` is an unchanged copy of the packet's independent amounts, so the test outlives the packet.

### Budgets

- Status stays one request and one tenant statement. The operator's policy read stays one wave of three statements.
- No hot-path wait is added. Admission reads the seat state and period use from the existing policy cache.

### Limits of this proof

- The journeys move stored periods into the past, and shorten later ones, with SQL to reach an anniversary. Payments, renewal, metering, invoicing and delivery run through the real code.
- After a member's access is revoked, writes resume when the policy cache next reconciles, within about a minute. The journey allows 90 seconds.
- An undercharge is announced on the Usage page only; no email is sent.

### Visual comparison (VIS-1, AC-1)

Captured from the real pages at 1440, 1280 and 390 pixels in both themes (Usage also at 820), and compared with the approved studies `usage/c`, `subscription`, `lifecycle/{c,active,pending,cancel,narrow}`, `billing/{active,c}` and `quota/{c,saved,blocked,remove,narrow}`.

| Page and states | Finding |
|---|---|
| Usage | Matches: month switch, daily chart, source table and the four figures on the right, stacked below at 1280 and narrower. |
| Subscription: no plan, preview, waiting, paid, scheduled | The first capture did not match: it listed plans in rows and had no meters. Fixed. It now has the approved summary with ingress and storage meters, the plan comparison with the chosen plan tinted, and the preview beside it ending in the amount due and the action. It stacks in that order at 390. |
| Billing: renewed and paid, over seats, shortfall noticed | Matches: latest invoice on the right with lines, tax, total and payment, each line naming its plan and an excess line its billed quantity, as the study's "12.5 GiB extra" does (recaptured after the second review); a preview takes its place while a plan is chosen. |
| Platform Resources: editing, conflict, saved, blocked, removing, subscribed | Matches. The billing period of a subscribed workspace is an added panel under the limits, in the same card style. |

Differences kept on purpose:

- The subscription is a section of Usage, not a page of its own, so it needs no second route or read.
- The comparison shows every plan on offer, not two. Beside an open panel at 1280, and at 390, its last columns scroll inside the table while the feature names stay in place.
- The preview lists its consequences as labelled facts, not a timeline, and does not estimate tax before the authority calculates it.
- Waiting and scheduled changes are a notice under the summary, not a panel beside it. Waiting offers Continue to payment, which returns to the same checkout, where the study offers Check payment status.
- The study's Previous cycle usage panel is not repeated. The invoice's excess lines carry the confirmed quantity, plan and dates; the previous period's accepted total and allowance are not shown.
- Payment recovery and invoice history stay with the billing provider.

Seen but not changed: the Settings sidebar lists Integrations twice, once for notifications and once for GitHub. That predates this task.

The browser cases also check, at every width, that nothing is cut off outside a scrolling box, that the main controls are reached by Tab with a visible outline, and that no page threw an error.

### Commands and outcomes

Run on the committed tree. Clippy used `WYRD_REQUIRE_SPA=1`.

| Command | Outcome |
|---|---|
| `cargo clippy --keep-going --locked -p wyrd-spec -p wyrd-gateway -p wyrd-sql -p vala-sql -p wyrd-server-auth -p wyrd-server-analytics -p wyrd-server-http -p wyrd-server-mcp -p wyrd-server-platform -p wyrd-server-verification -p wyrd-server -p wyrd-testing --all-targets -- -D warnings` | pass, no warnings |
| `cargo nextest run --locked -p wyrd-gateway -p wyrd-spec -p wyrd-server-platform -p wyrd-server-auth -p wyrd-server-http -p wyrd-server-mcp -p wyrd-server --lib -E 'not test(pg_tests) & (test(charges::) \| test(pricing::) \| test(subscription) \| test(tenant_policy) \| test(billing) \| package(wyrd-server-mcp) \| package(wyrd-server-http))'` | pass, 72 of 72 |
| `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-sql -p vala-sql -p wyrd-server-auth -E "test(pg_subscriptions) \| test(pg_table_expiration) \| (package(wyrd-sql) & test(subscription)) \| (package(wyrd-sql) & test(tenant_polic)) \| (package(vala-sql) & test(usage)) \| (package(vala-sql) & test(forge_catalog)) \| (package(wyrd-server-auth) & test(tenant_policy::pg_tests))"'` | pass, 33 of 33 |
| `mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'` | pass, 21 of 21. An earlier run failed `a_closed_cycle_is_billed_once_in_its_own_period` on a key collision in its own period-shifting helper; fixed there, then passed four more repeats |
| `mise run dev:journey -- server_transport 'test(pg_openapi_contract)'` | pass, 30 of 30 |
| `mise run ui:check` | pass, 175 tests |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_CAPTURE_DIR=/tmp/t030/shots WYRD_UI_VISUAL_OUT_DIR=/tmp/t030/shots WYRD_UI_FILTER='^hosted: \|sells nothing\|raises a workspace\|usage-only member' mise run test:identity:ui` | pass, 6 browser cases, 108 captures |
| `mise run codegen:check` | pass |
| `mise run check:deps` | pass |
| `mise run fmt:check` | pass |
| `uv run python scripts/check_tenant_isolation.py` | pass |

An accepted but unpaid invoice stopped being asked about once its correction window closed. It is now followed until paid, and usage old enough to have expired no longer corrects it. After that change only what it affects was rerun: `cargo nextest run --locked -p wyrd-server-platform --lib -E 'test(tenant_policy::cycles)'` 3 of 3 (new: `an_unpaid_invoice_is_followed_after_corrections_end`), `mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy::subscription)'` 12 of 12, and clippy on `wyrd-server-platform`, `fmt:check` and tenant isolation, all pass.

After the second review's three fixes (credit on the charging invoice, `schedule_id`, billed quantities), what they affect was rerun, all pass:

| Command | Outcome |
|---|---|
| `cargo nextest run --locked -p wyrd-server-platform -p wyrd-spec --lib -E 'test(tenant_policy::cycles) \| test(subscription)'` | 4 of 4 |
| `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-sql -E "test(pg_subscriptions) \| test(subscription)"'` | 3 of 3 |
| `mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy::subscription)'` | 13 of 13 |
| `mise run dev:journey -- server_transport 'test(pg_openapi_contract)'` | 30 of 30 |
| `mise run ui:check` | 175 tests |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_CAPTURE_DIR=/tmp/t030/shots WYRD_UI_VISUAL_OUT_DIR=/tmp/t030/shots WYRD_UI_FILTER='^hosted: ' mise run test:identity:ui` | 2 browser cases, 56 captures refreshed |
| `WYRD_REQUIRE_SPA=1 cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-server-platform -p wyrd-server -p wyrd-testing --all-targets -- -D warnings` | no warnings |
| `mise run codegen:check`, `mise run fmt:check`, `scripts/check_tenant_isolation.py` | pass |

After the third review's fix (an invoice line names every plan whose excess it includes; a prior-period line, a difference in the period's total, names none), what it affects was rerun, all pass:

| Command | Outcome |
|---|---|
| `cargo nextest run --locked -p wyrd-gateway -p wyrd-server-platform --lib -E 'test(charges::) \| test(tenant_policy::cycles)'` | 6 of 6 |
| `mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy::subscription::cycles)'` | 5 of 5 |
| `mise run ui:check` | 175 tests |
| the hosted browser command above | 2 browser cases; a first run filtered to one of them failed the driver's own charge check, which needs both |
| `WYRD_REQUIRE_SPA=1 cargo clippy --locked -p wyrd-spec -p wyrd-gateway -p wyrd-server-platform -p wyrd-testing --all-targets -- -D warnings` | no warnings |
| `mise run codegen:check`, `mise run fmt:check` | pass |

`mise run dev:journey -- scribe 'test(ingress_budget_normal_sync_rejects_across_replicas_and_expires_on_sync_outage)'` passed 1 of 1 on `1ed5d4e862` and was not rerun; nothing it covers changed since.
