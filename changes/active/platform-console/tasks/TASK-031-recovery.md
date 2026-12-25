---
id: TASK-031
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-5, BILL-3, STORE-1, AC-6]
depends_on: [TASK-030]
---

# Recover from a failed renewal without erasure

Use 030’s cycle and 029’s confirmed provider state. Apply the existing policy and authorization owners to delinquency. Voluntary deletion never follows from this clock.

**[Focused proof](README.md#focused-checks)** — Use the affected server policy cases and Identity recovery view. Use controlled fixture time, actual allowed and refused operations and administrator message receipts under the [notice schedule](../design/new_style/usage/anniversary-billing.md#approved--prolonged-nonpayment-on-hosted-workspaces). Keep PostgreSQL coordination time.

## Acceptance

1. **BILL-5** — On confirmed renewal failure verify the immediate admin notice and reminders on days 7 and 13. Even when confirmation is late, measure deadlines from the original due time. Preserve normal service until day 14, then stop renewals and refuse new ingest, uploads, execution starts and Gateway calls while allowing authorized reads, export, cleanup and recovery.

2. **BILL-5** — Keep the workspace unpaid. At day 30 verify subscription closure and restrict access to admin recovery, export, cleanup and payment. Check the dated closure and export notices delivered to admins on days 14, 30 and 83 against the original deadlines. Require a new subscription after closure and operator review at day 90. Duplicate events and outages cannot reset the clock or trigger erasure.

3. **BILL-5, BILL-3** — In the restricted period before closure, confirm settlement and repeat a previously blocked operation. Verify eligible access resumes with unchanged usage counters and that a separate workspace restriction still blocks its operation. A provider outage alone must never trigger delinquency.

## Execution evidence

**Verdict: `IMPLEMENTED`**, with the findings of two reviews fixed, pending re-review. STORE-1 did not name the unpaid clock when this was built. The maintainer approved that revision, merged as `3f556ee083`, before the work was committed.

When a renewal payment fails, administrators are mailed the deadline and a link at once. Usage shows what is owed, by when, and a button to pay it. Work continues for 14 days. Then new work stops until the billing provider confirms payment, which restores it with the same period and counters. After 30 days the subscription closes and only administrators get in, to export, clean up, pay or subscribe again. After 90 days the platform operator sees the workspace as awaiting review. Nothing is erased at any stage.

### Behavior

- Migration `20261211100000_subscription_delinquency.sql` (STORE-1 "Policy and subscription", as revised in `3f556ee083`) adds one `delinquency` column to `wyrd.subscription_cycles` and a unique partial index that allows one running clock per workspace. The row already forces RLS and leads with `data_tenant_id`. The column holds the due time, stage, notice deliveries by user id, and how it ended.
- Only the authority's receipt saying that collecting a renewal failed starts the clock. An unpaid invoice, a late answer or an outage does not. Every date counts from the original due time, 24 hours after the period ended, as in the billing study.
- Restriction and closure each need an answer, asked for at or after the deadline, that the invoice is still unpaid. An outage therefore only delays them. Review follows closure by time alone.
- Each notice is claimed under the row lock and records which administrator the relay accepted it for, so repeats, retries and other replicas do not send it twice. If confirmation is late, the first notice and the latest due one go out and overtaken reminders are skipped. Recipients are active users with a verified address who hold `policy:write` for the whole workspace, directly or through a Group.
- Each stage change advances the policy revision in the same transaction, which is how replicas learn of it. Admission reads the stage from the existing policy cache and refuses with the new `WYRD_AUTH_402_SUBSCRIPTION_UNPAID`.
- `POST /tenant/subscription/portal` opens the provider's portal. Returning from it proves nothing. Access returns when the provider confirms payment.
- Payment before closure ends the clock. After closure it settles the invoice only, and a new subscription reopens the workspace if it was paid for before day 90, however late Wyrd learns of it. From day 90 the checkout takes no payment. If a provider took one anyway, Wyrd records it as paid and the operator review stays in force.
- A confirmed failure mails administrators from the same signed notice that confirmed it. Later notices go out on schedule without a fresh answer from the provider, so an outage hides no deadline.
- While a renewal is unpaid, the status shows the oldest invoice still owed in the workspace's whole history, or else the latest. Any other workspace sees its latest invoice, as before. A closed workspace therefore sees its last period's excess once its failed renewal is paid.
- This clock shares no state with voluntary workspace deletion.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Immediate notice, days 7 and 13 | `an_unpaid_renewal_restricts_after_two_weeks_and_payment_restores_it`: messages read back from Mailpit for two administrators, none for a member; the text carries the due date, the deadline, the link and that metered charges continue. The first message arrives from the signed notice alone, with the provider out before the mailbox is read, and the day-7 one during that outage |
| 1. Late confirmation keeps the original deadlines | `a_closed_workspace_is_left_to_administrators_and_then_to_the_operator` (confirmed on day 8); `cycles::a_failed_renewal_moves_only_on_a_fresh_answer` |
| 1. Normal service, then refusal | first journey: ingest, direct and queued execution, upload and a Gateway call all succeed on day 13 and all return 402 after day 14, while a query, access administration and a role deletion work |
| 1. Renewals stop | closed journey: held at Restricted by an outage while the period's anniversary passes, the billing pass opens no new period; `cycles::a_closed_subscription_bills_its_last_excess_and_no_renewal` |
| 2. Closure on day 30, administrators only | closed journey: a member is refused a query over HTTP and gRPC and an MCP read; an administrator reads the same rows, and deletes a role; new ingest is refused even to the administrator |
| 2. Notices on days 14, 30 and 83 | both journeys: exact ordered subjects, and each body's dates (14, 30 and 90) computed in the test from the renewed period's start, not from the stored clock |
| 2. New subscription required | closed journey: paying the old invoice reopens nothing; only paid plans are offered, as new subscriptions; one paid at the provider's checkout a minute before day 90, with the notice lost and the provider out until the review began, reopens the workspace with all data |
| 2. Payment from day 90 on | closed journey: a checkout opened 15 minutes before the deadline, so with 15 minutes of its own life left, answers 410 at the exact deadline and charges nothing; `only_a_payment_before_operator_review_ends_it` for a provider that takes it anyway, at the exact boundary |
| 2. Payment access after closure | closed journey: after the renewal is paid, the last period's excess is invoiced, shown, and paid through the portal; `cycles::an_unpaid_workspace_is_shown_what_it_owes_before_its_latest_invoice`; `an_invoice_is_found_in_one_statement_however_long_the_history` for a debt older than many paid invoices; `SubscriptionSection.dom.test.tsx` for the button and for polling, which stops once nothing is owed |
| 2. Operator review on day 90 | closed journey: administrators keep only the subscription status, and the operator's policy view returns the referral; browser case `recovery referral`; `ResourcesPage.dom.test.tsx` |
| 2. Duplicates and outages | first journey: every notice is delivered twice and no date or mail repeats; outages on days 14 and 30 move nothing |
| 2. No erasure or demotion | closed journey: same span count before failure and after recovery, same plan limits at day 90 |
| 3. Settlement restores access, counters unchanged | first journey: paid through the portal, the same requests succeed, with the same period dates and 3 GiB accepted |
| 3. A separate restriction still blocks | same journey: the workspace's own storage limit still refuses the upload and the Gateway call with `WYRD_USAGE_429_BUDGET_EXCEEDED` |
| 3. Outage alone | first journey: an outage before any confirmed failure leaves no delinquency |
| Recovery view | four browser cases named `recovery due`, `restricted`, `closed` and `review`; `SubscriptionSection.dom.test.tsx` |

### Budgets

- The subscription status stays one statement and the operator's policy read three, at 1 and 50 periods (`subscription_reads_cost_fixed_statements_however_long_the_history`). The unpaid lookup uses its partial index and the invoice lookup the workspace's cycles (`subscription_reads_seek_their_indexes`).
- Finding an invoice's cycle is one statement at 1 and 50 cycles (`an_invoice_is_found_in_one_statement_however_long_the_history`). Finding the billing administrators is one at 1 and 50 members (`billing_contacts_are_administrators_found_in_one_statement`), and with 10,000 members in each of two workspaces it uses indexes only, with no scan or sort (`billing_contacts_seek_their_indexes`). That query now starts from the role bindings; before, it checked every member.
- With caches warm on a server that sells plans, a query over HTTP, a gRPC query read to its successful end, a direct execution, a Gateway call and an ingest issue no PostgreSQL statement from admission through execution. The MCP read issues exactly its own `wyrd.operator_connections` read and `COMMIT`; anything else fails the test. Ingest's batch commit runs in a loop shared between callers, outside the request, and is not counted. Each boundary's cold read is seen first, so the probe is known to work (`a_known_workspace_is_admitted_from_memory_at_every_boundary`).
- No request waits on the provider except opening the portal. The admission check reads the policy cache that writes already used. On a deployment that sells plans, reads now consult it too; a cold tenant costs the existing shared read-through. Elsewhere reads skip it.

### Corrected during the work

- The public gRPC query service did not pass the closed-workspace check, so a member could still query. The check now sits in the gRPC authentication every public call uses, and the journey covers it.
- The page of a closed workspace still named the old plan as current and repeated its limits. Both are gone.

### Corrected after review

The first review (`47847050d`) returned four findings:

- A payment confirmed after day 90 skipped operator review. It no longer does.
- The first notice waited for a second answer from the provider, so an outage could suppress it. It no longer waits.
- A closed workspace could lose sight of its last invoice, and its page kept polling after payment. Both are fixed.
- Mail dates, renewal suppression, read budgets and warm-path cost lacked proof. It is listed above.

The second review (`c822ca92f`) confirmed the production fixes and asked for three stricter assertions in `nonpayment.rs`. No production code changed:

- The day-90 refusal used a checkout that had already expired by itself. It now has life left, so only the deadline can refuse it. The earlier payment is made on the provider's clock before the workspace reaches day 90, and its record is moved into the past with the workspace.
- Immediate mail was checked after two notices. Both administrators' mail is now checked after one, with the provider down. A repeated notice is checked separately.
- The gRPC query was only opened. It is now read to its end and its count checked, its execution is captured, and each boundary's warm statements are compared with an exact list.

### Limits of this proof

- The journeys move stored periods and the clock's due time into the past with SQL. Failure, stages, mail, admission and recovery run through the real code, on PostgreSQL's clock.
- The browser fixture moves periods but not usage rows, so its captures show credits that a real workspace would not have.
- The operator sees the referral but has no action to reopen or remove a workspace in review. Only a purchase paid for before day 90 can still reopen one.
- A restricted workspace is refused every write not on the existing still-available list, not only the four named kinds. This matches how a workspace over its seats behaves.
- A workspace with no verified administrator address, or a deployment without a mail relay, gets no notices. The clock still runs and the server logs a warning.

### Visual comparison (VIS-1, AC-1)

Captured at 1440, 1280, 820 and 390 pixels in both themes and compared with `lifecycle` (due, restricted, recovered, closed, review) and `billing` (checking, offline).

| State | Finding |
|---|---|
| Due, restricted, recovered | Matches in content: the notice leads the section with the deadline or what is paused, above the summary, the billing period and the latest invoice. |
| Verifying, portal unavailable | Matches: a separate notice with Check status, or one that leaves the status as it was with the pay button disabled. |
| Closed | Matches in text and action. |
| Review | Matches: one message and nothing to press. |
| Operator referral | No study shows it. On the workspace's Resources page a panel reads "Unpaid renewal · Awaiting your review" with the four dates, in the page's existing panel style. Nothing is cut off at any width in either theme. |

Differences kept on purpose:

- The pay button sits in the notice, not under the invoice, so it stays in view while a plan is previewed. Update payment method is not a separate link; the portal offers it.
- A failed portal request also offers Try again, where the study only disables the button.
- Closed also shows the plans on offer, because a new subscription is the way back, and the usage report, because administrators may still export it.
- Closed and review keep the console's navigation; their studies show a page without it.
- Verifying payment uses the neutral notice colour with its button under the text, and the restriction stays shown above it.
- Dates are written as `2026-12-30 14:00 UTC`, the console's format for an exact instant.

### Commands and outcomes

Run on the working tree over `a1032afac`, before it was committed on `3f556ee083`. That merge changed only `spec.md`, and no code changed after these runs, so they were not repeated.

| Command | Outcome |
|---|---|
| `mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'` | pass, 24 of 24. An earlier run failed the closed journey on an invalid role name in the test itself. After the last server edit, a lint fix, the 15 subscription cases were rerun and pass |
| `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --no-fail-fast --locked -p wyrd-spec -p wyrd-auth -p wyrd-tonic -p wyrd-server-platform -p wyrd-server-auth -p wyrd-server-http -p wyrd-server-mcp -p wyrd-server-gateway -p wyrd-server-registry -p wyrd-server-verification -p wyrd-server --lib -E "not test(pg_)"'` | pass, 1450 of 1450. A first run without Postgres failed because some of these tests need it |
| `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-sql -p wyrd-server-auth -E "test(pg_subscriptions) \| (package(wyrd-sql) & (test(subscription) \| test(tenant_polic) \| test(contacts))) \| (package(wyrd-server-auth) & test(tenant_policy::pg_tests))"'` | pass, 24 of 24 |
| `mise run dev:journey -- server_transport 'test(pg_openapi_contract)'` and `'test(pg_grpc_smoke)'` | pass, 30 of 30 and 9 of 9 |
| `mise run ui:check` | pass, 182 tests |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_CAPTURE_DIR=/tmp/t031/shots WYRD_UI_VISUAL_OUT_DIR=/tmp/t031/shots WYRD_UI_FILTER='^(hosted\|recovery)' mise run test:identity:ui` | pass, 6 browser cases. An earlier run failed `recovery closed` on the old plan still named as current; fixed |
| `WYRD_REQUIRE_SPA=1 cargo clippy --keep-going --locked` on the 13 touched crates, `--all-targets -- -D warnings` | pass |
| `mise run codegen:check`, `fmt:check`, `check:tenant-isolation`, `check:deps` | pass |

After the review fixes, on `47847050d` plus the fix:

| Command | Outcome |
|---|---|
| `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --no-fail-fast --locked -p wyrd-sql -E "<the seven tests of subscriptions and billing contacts>"'` | pass, 7 of 7. An earlier run failed the billing contacts plan because the fixture had no Group members |
| `cargo nextest run --locked -p wyrd-server-platform --lib -E 'test(tenant_policy::cycles)'` | pass |
| `mise run dev:journey -- server_platform 'test(tenant_policy::subscription)'` | pass, 16 of 16. An earlier run failed the closed journey on an assertion in the test itself, which compared times from before and after it moved the clock. Another failed `a_closed_cycle_is_billed_once_in_its_own_period`: showing the oldest debt first had hidden the newest invoice of a workspace in good standing. That order now applies only while a renewal is unpaid |
| `mise run ui:check` | pass, 183 tests |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_CAPTURE_DIR=/tmp/t031/shots WYRD_UI_VISUAL_OUT_DIR=/tmp/t031/shots WYRD_UI_FILTER='^(hosted\|recovery)' mise run test:identity:ui` | pass, 7 browser cases; captures refreshed |
| `WYRD_REQUIRE_SPA=1 cargo clippy --keep-going --locked -p wyrd-spec -p wyrd-sql -p wyrd-server-platform -p wyrd-testing --all-targets -- -D warnings` | pass, after removing an unused test import |
| `mise run codegen:check`, `fmt:check`, `check:tenant-isolation` | pass |

After the second review, on `c822ca92f` plus the test change:

| Command | Outcome |
|---|---|
| `mise run dev:journey -- server_platform 'test(tenant_policy::subscription::nonpayment)'` | pass, 3 of 3. An earlier run failed the warm-path test because its new query named a column that does not exist |
| `WYRD_REQUIRE_SPA=1 cargo clippy --locked -p wyrd-testing --all-targets -- -D warnings` | pass |
| `mise run fmt:check` | pass |

The other results above still hold: only this test file changed.

No benchmark was run; none was requested.
