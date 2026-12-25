---
id: TASK-029
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-3, BILL-4, STORE-1, PERF-2, AC-6]
depends_on: [TASK-027]
---

# Apply one simulated subscription change exactly once

Extend 027’s policy and revision owner with the approved durable operation, one admin consumer and a shared loopback simulator. Reuse the GitHub mock lifecycle pattern. Existing policy alone cannot reconcile external confirmation after restart. Keep live processing external.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e::tenant_policy` and Identity usage. Verify the real selectors for `test:wyrd` and the required Chromium job for `identity_ui_e2e::usage_ui_journey`, plus the default `dev:full` wiring. Reuse 026’s browser case. The combined clean runs belong to integration. Use the [simulator contract](../design/new_style/usage/delivery-plan.md#6-simulator-as-normal-infrastructure).

## Acceptance

1. **BILL-3, STORE-1** — In the simulator, race two administrators activating Individual for a Free workspace against the same policy revision. Retain the accepted quote for comparison. Reserve one pending transition before remote work, outside any open transaction during provider calls. Reject stale authority, wrong tenant and tampered returns. Only authenticated confirmation applies pinned terms.

2. **BILL-3, BILL-4** — Interrupt after provider confirmation before local commit. After restart, read back the persisted first paid term and compare its effective price and full allowance to the pinned quote. Replay confirmation after commit. Compare the simulator request log and canonical account state across the race, restart and replay. Retries share one operation identity and produce one simulated charge. Reordered messages and browser return leave one grant with unchanged price and cycle anchor. Preserve verified terms on outage. Check ordinary and priced-only OSS make no commercial requests.

3. **AC-6, PERF-2** — Prove isolated simulator startup and cleanup, browser-free test discovery and required Chromium selection for separate billing, policy and console edits. Start both mocks and seeded tiers by default. No live fallback or provider traffic on ingest, query, execution, Gateway or storage admission.

## Execution evidence

An administrator of a hosted workspace opens Usage, chooses Individual, pays on the simulated checkout page and returns to a paid term. However often the request, notice, return or restart repeats, the workspace is charged once and granted once.

### Behavior

- `wyrd.subscription_operations` (migration `20261208100000`, STORE-1 "Policy and subscription") holds one pending change per workspace and its settled history. It leads with `data_tenant_id` and forces RLS. A trigger lets only an operator session settle a row, once, on the terms it reserved.
- Starting a change commits the reservation, with the quote pinned, before the authority is called. No transaction is open during a call.
- A notice is authenticated by signature and then only names an operation. The server reads the authority's own record, compares it with the pinned terms, and in one transaction settles the row and writes the plan allowance through TASK-027's `write_resources`. The browser return does nothing but reread status.
- Each replica rereads pending operations every 15 seconds, which covers lost notices and restarts.
- Commerce exists only when the whole `WYRD_BILLING_*` group is configured. Otherwise its routes are not mounted, the session reports `hosted_billing: false`, and the console shows no plan. A partial group stops startup.
- `BillingSimulator` is shared by the Rust journeys, the Chromium journey and `dev:full`. `dev:full` starts it beside the GitHub mock and seeds the workspaces `free` (4.9 GiB), `individual` (30 GiB) and `team` (112.5 GiB).

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Racing administrators, one reservation, pinned quote | `racing_administrators_reserve_one_change_and_only_the_authority_grants_it`: one 201, one 409, one submission |
| 1. Stale authority, wrong tenant, tampered returns | same journey: stale policy and catalog revisions are refused with no call; forged, altered and foreign notices, a browser return claiming success, and an authority record with a changed price grant nothing. A lapsed administrator is refused in `an_outage_pauses_only_checkout` |
| 1. Only an operator session settles, once | `only_an_operator_session_settles_and_only_once` (SQL) |
| 2. Interrupted between confirmation and commit, then restarted | `a_confirmation_interrupted_before_commit_is_applied_once_after_restart`: holds the canonical read, restarts the server, then compares the persisted price, allowance and term with the quote |
| 2. Replay, reordering, one charge | same journey: concurrent and repeated notices after commit leave the term, policy revision and simulator record unchanged, with one $15 charge. A notice that arrives before payment grants nothing (the racing journey) |
| 2. Outage keeps verified terms | `an_outage_pauses_only_checkout`; the confirmed term is also reread in `live_work_never_asks_the_billing_authority` |
| 2. Short-lived checkout, continued under one identity | `an_expired_checkout_continues_under_the_same_operation`: the link works until its 30 minutes end, then neither shows nor settles a payment. The same request opens a new link to the same operation, the old link stays dead, and there is one charge |
| 2. Ordinary and priced-only deployments ask nothing | `only_a_configured_authority_makes_a_deployment_commercial`; browser case "sells nothing is offered nothing" |
| 3. Isolated startup and cleanup | `each_billing_simulator_is_isolated_and_cleans_up`: separate tokens, catalog removed, port released |
| 3. No traffic from live work | `live_work_never_asks_the_billing_authority`: during an outage a paid workspace completes a real OTLP export, a query, a direct and a queued verification, an upload admitted against the storage budget, and a model call answered through the Gateway. Its operation is settled, so the reconciler has nothing to ask and the request log must stay exactly the same |
| 3. Purchase in Chromium | `identity_ui_e2e::usage_ui_journey`, case "hosted: an administrator buys a plan through the simulated checkout" |
| 3. Selection | `test-detect-changes.sh`: separate billing and policy edits select `test:wyrd` and `test:identity:ui`; a Usage page edit selects `test:identity:ui`. `nextest list` finds the six journeys without a browser, and `usage_ui_journey` only among ignored tests, where `test:identity:ui:suite` names it |

### Budgets

- Status is one request and one tenant statement, no Bifrost query: `the_status_read_costs_one_statement_however_long_the_history`, at two history sizes. It counts every statement the handler runs except its transaction's tenant binding and `COMMIT`.
- `subscription_reads_seek_their_indexes` plans the status and pending reads over a seeded, analyzed table.
- The console polls status every 5 seconds only while a change is pending.
- No hot-path wait is added. `Subscriptions` is held by the platform state only.

### Limits of this proof

- `dev:full` itself was not run, because another session on the host held ports 8080, 8090 and 50051. Its script passes `bash -n`. The simulator, server and tier seeder were run together on private ports: the three logins, exact usage totals, paid terms, the 0600 settings file and simulator cleanup were read back.
- The live-work journey runs with a settled operation. While one is pending, the log could not tell the reconciler's own reads from a prohibited read.
- Only a first paid activation is supported. Renewal, upgrade, downgrade, cancellation and unifying the Usage page's estimated charges with the term belong to later tasks. A catalog that sets retention is refused.
- `scripts/checks/workspace-governance.py` already fails on this base with 21 findings. This change adds none, but grows two files it already lists: `dev_seed.rs` and `identity_ui_e2e.rs`.

### Review findings closed

| Round 1 finding | Fix | Proof |
|---|---|---|
| Checkout links never expired | The simulator opens a new 30 minute checkout for each submission of a pending operation and answers `410` for an expired or replaced one, checked and settled under one lock. The start response documents the short life and how to continue | `an_expired_checkout_continues_under_the_same_operation` |
| Hot-path isolation was not proven at real boundaries | A separate journey drives each boundary to its ordinary success and allows no request at all | `live_work_never_asks_the_billing_authority` |
| Quoted prices could lose digits | Prices and rates use `fmtExact` | `SubscriptionSection.dom.test.tsx`: a rate of `1.0049`, shown before as $1.00, and a fee past 2^53, for a plan on offer, pending and bought |
| The status budget ignored other tables | All handler statements are counted | `the_status_read_costs_one_statement_however_long_the_history` |
| A failed development seed was hidden | `dev-server.sh` seeds before it saves the credential `dev:full` waits for, and exits on failure | Run with a stub server and seed: a failing seed exits 1 and saves no credential; a working one saves it |

### Commands

```sh
WYRD_REQUIRE_SPA=1 cargo clippy --keep-going --locked -p wyrd-spec -p wyrd-sql -p wyrd-auth -p wyrd-server-platform -p wyrd-server -p wyrd-testing --all-targets -- -D warnings
cargo fmt -p <each touched crate> --check
git diff --check
uv run python scripts/check_tenant_isolation.py
mise run codegen:check
mise run check:deps
mise run ui:check
bash .github/scripts/tests/test-detect-changes.sh
cargo nextest run --locked -p wyrd-spec -p wyrd-server --lib -E 'test(billing) | test(subscription)'
scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --lib --test integration -E 'test(subscriptions)'
mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='available:|unavailable:|hosted:' WYRD_UI_CAPTURE_DIR=/tmp/t029-cap mise run test:identity:ui
```

Results: 3 unit tests, 2 SQL tests, 15 server journeys, 142 UI tests, 106 selection cases and all 6 Usage browser cases passed. The plan, waiting and subscribed states were each inspected at 390 and 1280 pixels, one width in light and the other in dark.

Round 1 repair, on the final code: 8 subscription journeys, 145 UI tests and the hosted browser case passed, with clippy, format and `codegen:check`. The 9 other tenant policy journeys passed earlier in the repair, which changes none of the code they cover.

```sh
mise run codegen:regen
mise run codegen:check
mise run ui:check
WYRD_REQUIRE_SPA=1 cargo clippy --keep-going --locked -p wyrd-spec -p wyrd-testing --all-targets -- -D warnings
cargo fmt -p wyrd-spec --check
cargo fmt -p wyrd-testing --check
bash -n scripts/postgres/dev-server.sh
git diff --check
mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'
mise run dev:journey -- server_platform 'test(tenant_policy::subscription)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='hosted:' mise run test:identity:ui
```
