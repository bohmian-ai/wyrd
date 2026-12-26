# Platform console review

## Integration with main for PR #261

**PASS.** Independent medium review of `eb108ed75057d24ebf1c3376b5197ef131af5c2a`
against `f2d9f3341b44c5702456d25788f8d1570271bbab` found no blocking
integration issues. The review covered the seven files changed on both
branches and reused the slice and repair reviews through [#304](https://github.com/bohmian-ai/wyrd/pull/304).
The merge preserves the Bifrost test helpers and keeps console quickstarts
in the hosted Rust journeys job. CLI development dependencies still exercise
quickstarts without scheduling server images.

All seven suites in `mise run check:ci-selection` passed, including 111
detector scenarios. Focused plans covered CLI development and shipped
changes, a published quickstart and the platform browser journey.
`git diff --check` passed. The full gate and hosted jobs were outside
this local verdict. The four new quickstart binaries still build empty
test harnesses for the later CI cleanup to assess.

## Revision 7 · TASK-012–032 readiness

**READY.** The independent reviewer rechecked the revised [plan](tasks/README.md)
against approved revision 7. All findings from the initial `REVISE_TASKS`
review are closed. The 21 assignments, dependencies and integration
boundary are unchanged.

The review covered the working tree, including untracked tasks, based on
`065469a5625721a2b8980e80d6a1212183676cd4`. It reused the earlier review
of unchanged owners, fixtures, delivery constraints and browser transfers.
No implementation or test run was assessed.

### Closed findings

1. [012](tasks/TASK-012-bindings.md) checks frozen retry receipts and
   refusal after revocation at the cutover. [017](tasks/TASK-017-delivery-history.md)
   reuses this proof for public edits, replica handoff and history.
2. [031](tasks/TASK-031-recovery.md) checks the dated notices on days 14,
   30 and 83 and settlement without resetting usage or lifting other limits.
3. [032](tasks/TASK-032-deletion.md) checks both pending and completed
   deletion decisions before restored traffic resumes, unaffected tenant
   access and preserved billing and metering identities.

[029](tasks/TASK-029-confirmation.md) now compares one simulated activation
and its persisted terms to the pinned quote. [030](tasks/TASK-030-plans.md)
covers both sides of the reconciliation window. The [integrated resource
journey](tasks/README.md#integrated-acceptance) checks the operator-approved
handoff after day 90 without a second recovery window.

Independent 004 PASS and integration through 004 remain separate start
conditions. This verdict grants no delivery authority.

## TASK-020 · Security

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `2e9ce0f869ebda29aaea752a0e2819bd31ef96be` (code
`da71a6255a33dc3a65ca2c96ad23445a2586e633`, base `576cc7bd400311849399010beb42a27482bddd1a`)
after closing all five Round-1 findings (`F-01`–`F-05`). Verified with
`fmt:check`, `ui:check`, `codegen:check`, `check:deps`, `check:tenant-isolation`,
`docs:check`, clippy, `test:board:ui` (47 cases), `test:identity:ui` (22 cases +
usage), `test:identity:journey`, `platform_admin_e2e` (37 cases), and
`pg_openapi_contract` (30 cases). Evidence is recorded in
[TASK-020-security.md](tasks/TASK-020-security.md).

## TASK-021 · Platform

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `5fd5e6060dc6d73b63e6c5854838381b10e3ae2a` (code
`f412fa7e6a12c7cb82e4d2783a1baf479c09f6da`, base `576cc7bd400311849399010beb42a27482bddd1a`)
after closing all six Round-1 findings (`F-01`–`F-06`). Verified with
`fmt:check`, `codegen:check`, `ui:check` (105 tests), `check:deps`,
`check:tenant-isolation`, `docs:check`, clippy `-D warnings`, 2,006 SQL/unit
tests (including `StatementCapture` and 20k-row `EXPLAIN`), `platform_admin_e2e`
(122 cases), `server_transport` (74 cases), and `test:identity:ui` (5 journeys,
10/10 platform cases). Merged cleanly with `017a22a37a` (`TASK-020`) and
reverified `codegen:check`, `ui:check`, `docs:check`, and `fmt:check`. Evidence
is recorded in [TASK-021-platform.md](tasks/TASK-021-platform.md).

## TASK-012 · Bindings

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `ebb5c749b7dedff36d672730347f6a9dd110f30d` (code `eb1e1f5ca8`,
base `576cc7bd400311849399010beb42a27482bddd1a`) after closing all seven Round-1
findings (`F-01`–`F-07`) and landing PR `#265` (`16ecbca42d`) authorizing the
`verifier_executions_by_binding` index replacement under `STORE-1`. Verified
with all 11 static checks, 274 server journeys (including shipped-binary
promotion), 295 `wyrd-sql` tests, 1,663 unit tests, Rust/Python/TS/CLI SDK
suites, and Round-3 bounded-read & batch-lookup `EXPLAIN` tests. Merged cleanly
with `16ecbca42d` and reverified `codegen:check`, `ui:check`, `docs:check`,
`fmt:check`, `wyrd-sql` migration/plan tests, and clippy. Evidence is recorded
in [TASK-012-bindings.md](tasks/TASK-012-bindings.md).

## TASK-022 · Diagnostics

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `12c2c5d17d19597b8a66e0f653ebfb1c30c8251b` (code `e63c18a0af`,
base `3124666cad05c2c74c2790c9741f32a884bbf7b9`) after closing all four Round-1
findings (`F-022-01`–`F-022-04`). Verified with `fmt:check`, `codegen:check`,
`ui:check`, `docs:check`, `check:deps`, `check:tenant-isolation`, clippy
`-D warnings`, `platform_telemetry` (4/4), telemetry unit tests (15/15),
`test:identity:ui` (15/15 platform incl. Diagnostics 197 & 251), and
`test:board:ui`. Merged cleanly with `deb0346c38` (`TASK-012`) and reverified
`codegen:check`, `ui:check`, `ui:build:spa`, `docs:check`, `fmt:check`,
`check:deps`, and `check:tenant-isolation`. Evidence is recorded in
[TASK-022-diagnostics.md](tasks/TASK-022-diagnostics.md).

## TASK-026 · Usage

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `d9fce5184cc01dcc906f83cdacabc466a9e7b0d2` (code `5cf4ff9b67`,
test closure `21baad81b9`, base `576cc7bd400311849399010beb42a27482bddd1a`)
after closing all nine Round-1 findings (`FIND-026-01`–`FIND-026-09`). Verified
with `fmt:check`, `codegen:check`, `ui:check`, `check:deps`,
`check:tenant-isolation`, clippy `-D warnings`, 1,064 library tests, 26
normal-lane metering journeys, 14 `wyrd-sql`, 59 server journeys, CLI/MCP/SDK
usage journeys, and 4/4 Chromium usage cases. Merged cleanly with `79bc0a7c46`
and reverified `codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`,
`check:deps`, `check:tenant-isolation`, clippy, and `pg_openapi_contract`.
Evidence is recorded in [TASK-026-usage.md](tasks/TASK-026-usage.md).

## TASK-023 · Gateway

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `a4e72b8916d49f47e39fbbafc58ca792ebd73020` (code
`c089c83b86e6a98e78d6c86c09f9dc077169f11a`, base
`576cc7bd400311849399010beb42a27482bddd1a`) after closing all Round-1–3
findings (`F-01`–`F-07`) and landing PR `#264` (`8ed9fcd660`) authorizing
`kind` in `GET /principals/choices`. Verified with `fmt:check`, `codegen:check`,
`ui:check`, `check:deps`, `check:tenant-isolation`, clippy `-D warnings` on
affected crates, `principal_directory` EXPLAIN/no-sort tests,
`pg_principal_roles::principal_choices_page_and_resolve_referenced_ids`,
Gateway server journeys, and Board UI Gateway cases (`2462`, `2582` GW slice).
Merged cleanly with `5d612893f3` and reverified `codegen:check`, `ui:check`,
`ui:build:spa`, `fmt:check`, clippy on touched crates, and
`pg_openapi_contract`. Evidence is recorded in
[TASK-023-gateway.md](tasks/TASK-023-gateway.md).

## TASK-013 · Registry

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `8de9043314b92e2bdf2c503026b751dee598a1e1` (base
`deb0346c38`, Round-1 `ea4a0324d7`) after closing all three Round-1 findings
(Service Verification list URL/Back restoration, ServiceCharts Open in Query
handoff with broader-scope disclosure, real Chromium download byte/header
checks) and updating `acceptance.md` row 114 to match the current
`CardFilePreview` 200 `content: null` contract. Verified with `ui:check`,
`codegen:check`, `fmt:check`, filtered `test:board:ui` (3/3 Registry cases),
and `git diff --check`. Merged cleanly with `6e290899e5` and reverified
`codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`, and clippy on
touched crates. Evidence is recorded in
[TASK-013-registry.md](tasks/TASK-013-registry.md).

## TASK-019 · Access

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `bf4d45ca82c3be4e814d427f31f05d07c65ca640` (base
`deb0346c38`, Round-1 `bc95c86650`) after closing all three Round-1 findings
(atomic `If-None-Match: *` create-only role creation with 409 race test,
paginated role pickers beyond 50 roles, and audit-read independence matrix).
Verified with `pg_principal_roles` (30), `pg_openapi_contract`, `ui:check`,
`codegen:check`, `fmt:check`, clippy on touched crates, filtered Board UI, and
filtered Identity UI. Merged cleanly with `e08e54fa16` and ran the combined
019+020+023 Board 2582 integration cases per `tasks/README.md` alongside
`codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`, and clippy on
touched crates. Evidence is recorded in
[TASK-019-access.md](tasks/TASK-019-access.md).

## TASK-027 · Quotas

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `08c3da6b482b94566f15d63cc784e50a5f4455d8` (base
`5d612893f3`, Round-1 `d2e0b9ce8f`, Round-2 `1324cda733`) after closing all
Round-1 and Round-2 findings (single-wave concurrent operator read with
lock-held concurrency test, metered Free-overshoot proof, unfiltered browser
request + Oracle submission probe, and seeded 2,000-tenant / 20,000-rule
`EXPLAIN` plan test in `vala-sql`). `STORE-1` migration
`20261207100000_tenant_plan_resources.sql` passed review. Merged cleanly with
`6b6b6212c3` and reverified `codegen:check`, `ui:check`, `ui:build:spa`,
`fmt:check`, `check:tenant-isolation`, clippy on touched crates, and
`migrations_apply_and_are_idempotent`. Evidence is recorded in
[TASK-027-quotas.md](tasks/TASK-027-quotas.md).

## TASK-024 · Capture

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `1bec18b56f5ae565a01107fe476e140077e84d12` (base
`6e290899e5`, Round-1 `db41d60a5f`, Round-2 `1cafc55e29`, Round-3
`08edcc2ee1`) after closing all findings (non-waiting record admission before
async binary object persistence without holding staging capacity, same-lane
request-ID affinity with audit decisions, real Bifrost saturation and recovery
journey, shutdown byte-counter fix, `docs:check`, and TS SDK checks). Merged
cleanly with `b79771f7f6` and reverified `codegen:check`, `ui:check`,
`ui:build:spa`, `fmt:check`, `docs:check`, and clippy on touched crates.
Evidence is recorded in [TASK-024-capture.md](tasks/TASK-024-capture.md).

## TASK-018 · Reviews

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `747ed8d97b6cd72692433d4ce4093e1e4a0a5337` (base
`e08e54fa16`, Round-1 `3efb0a64b0`, Round-2 `e7eb130954`) after closing all
Round-1 and Round-2 findings (latest refresh cursor/selection reset,
Integrations/Declare directory cache invalidation, member-51 `execution_id`
page lookup, cross-version preview proof across `1.1.0`/`1.2.0`, and two-size
1-vs-50 `StatementCapture` cardinality assertions). Verified with `pg_github_`
(73), `verify_`, `pg_openapi_contract`, `http::spa` (5), `codegen:check`,
`ui:check`, `fmt:check`, `docs:check`, clippy on touched crates, and filtered
Board UI (`Repositories|Reviews`, 7/7). Merged cleanly with `95d82d7e82` and
reverified `codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`,
`docs:check`, and clippy on touched crates. Evidence is recorded in
[TASK-018-reviews.md](tasks/TASK-018-reviews.md).

## TASK-016 · Destinations

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed Round-2 candidate `37e661595936acfa7de3255282c01fbc1a92a629` (base
`deb0346c38`, Round-1 `a3c7183b27`) on all implementation, test, budget, and
doc findings (`F2`–`F4` closed: invoke-only browser testing matrix, bounded
100-row default destination pagination, populated 1-vs-50 HTTP/browser budgets
with 20,300-row EXPLAIN, and `docs:check`). Finding 1 (`wyrd-peer` mTLS
capture RPC allowlist for `bifrost.system.destination_tests`) was resolved by
maintainer-approved PR `#274` (`95d82d7e82`) updating
`architecture/wyrd-security-posture.md`. Merged cleanly with `1a87910faa` and
reverified `codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`,
`docs:check`, clippy on touched crates, and `pg_openapi_contract`. Evidence is
recorded in [TASK-016-destinations.md](tasks/TASK-016-destinations.md).

## TASK-029 · Confirmation

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `069cd57522154a0cf8cdba772d35a26452f2add5` (base
`b79771f7f6`, Round-1 `546caaf3aa`) after closing all five Round-1 findings
(30-minute expiring checkout links with single-charge continuation, real-boundary
hot-path isolation during billing outage, exact decimal `fmtExact` pricing,
unfiltered handler SQL status budget, and fail-closed `dev-server.sh` seeding).
`STORE-1` migration `20261208100000_subscription_operations.sql` passed review.
Merged cleanly with `ee9979aaa6` and reverified `codegen:check`, `ui:check`,
`ui:build:spa`, `fmt:check`, `check:deps`, `check:tenant-isolation`, clippy on
touched crates, and `migrations_apply_and_are_idempotent`. Evidence is recorded
in [TASK-029-confirmation.md](tasks/TASK-029-confirmation.md).

## TASK-028 · Cleanup

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `6ede16f6ecb9072827e36bee423671b444e82fe1` (base
`5d612893f3`, Round-1 `875761cec6`) after closing all five Round-1 findings
(Finding 1 deletion anti-join scope reconciled in maintainer-approved PR `#274`
`95d82d7e82`; Findings 2–5 fixed: reconciled Card files listed without 503,
pending status preserved without `measuredAt`, **Open Card** link on Card
items, and `upload_id` key preserving focus across refresh). Verified with
`fmt:check`, `codegen:check`, `ui:check`, clippy on touched crates,
`pg_hosted_files`, `pg_openapi_contract`, and filtered Usage Chromium cases.
Merged cleanly with `8eaa353205` and reverified `codegen:check`, `ui:check`,
`ui:build:spa`, `fmt:check`, clippy on touched crates, and
`pg_openapi_contract`. Evidence is recorded in
[TASK-028-cleanup.md](tasks/TASK-028-cleanup.md).

## TASK-015 · Guides

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
closed Findings 1, 3, and 4 on candidate `d396576b81` (base `deb0346c38`,
Round-1 `dae8a1b4cc`), and Finding 2 (pre-release `0.4.2` starter verification
against local workspace artifacts under `RT-7`) was reconciled in
maintainer-approved PR `#274` (`95d82d7e82`). Verified single-pass trusted
origin substitution, published starter configuration isolation, keyboard and
visual study checks, and runnable Python/TypeScript/Rust/YAML quickstarts.
Merged cleanly with `64e3e3c08a` and reverified focused post-merge checks;
`test:examples` remains tracked as an integrated acceptance obligation.
Evidence is recorded in [TASK-015-guides.md](tasks/TASK-015-guides.md).

## TASK-014 · Runs

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `108e9e031d` (base `e08e54fa16`, Round-1 `1bc850d03c`) after
closing all four Round-1 findings (mid-read authorization revalidation across
all ten HTTP reads with frozen hosted execution authority preserved, Run
sequence and record ordinal conflict ordering for files and tables, pagination
cancellation in Chromium, and unfiltered product request count assertions),
with `runs/{runId}/hardware` authorized in maintainer-approved PR `#274`
(`95d82d7e82`). Merged cleanly with `676e8127e5` and reverified `codegen:check`,
`ui:check`, `ui:build:spa`, `fmt:check`, clippy on touched crates, and
`pg_openapi_contract`. Evidence is recorded in
[TASK-014-runs.md](tasks/TASK-014-runs.md).

## TASK-025 · Overview

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `f444476deb` (base `1a87910faa`, Round-1 `770aada230`) after
closing all three Round-1 findings (shared exact decimal `isExhausted`
comparison across Overview and Controls, independent source–amount pair
reconciliation for all seven ingress sources, and complete surviving-figure
assertions for all ten independent section refusals), while keeping a cold
Settings Overview load at 11 requests (1 session + 10 overlapping product reads)
with zero added or moved production hot-path waits. Merged cleanly with
`818dedbe5f` and reverified `ui:check`, `ui:build:spa`, `fmt:check`, and clippy
on `wyrd-testing`. Evidence is recorded in
[TASK-025-overview.md](tasks/TASK-025-overview.md).

## TASK-017 · Delivery history

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `5ac7934d86` (base `ee9979aaa6`, Round-1 `a7008cf66c`,
Round-2 `d2ed2d6d62`) after closing all five Round-1 findings, all three proof
gaps, and Round-2 F2 (post-commit exhaustion recording verified against
rollback + competing settlement, `STORE-1` PR `#285` migration
`20261210100000_destination_references_index.sql` + `LATERAL ... LIMIT 1`
eliminating PostgreSQL `Sort` for both unrestricted and scoped reference reads,
off-page current destination resolution beyond row 50, accurate binding message
labels, test-history cache invalidation, and `VIS-1` / `AC-1` Playwright visual
inspection across 44 light/dark screenshots). Merged cleanly with `8fda0220e7`
and reverified `codegen:check`, `ui:check`, `ui:build:spa`, `fmt:check`,
`check:tenant-isolation`, clippy on touched crates,
`migrations_apply_and_are_idempotent`, and `pg_openapi_contract`. Evidence is
recorded in [TASK-017-delivery-history.md](tasks/TASK-017-delivery-history.md).

## TASK-030 · Plans

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `0e3be145e4` (base `902f5b23eb`, Round-1 `1ed5d4e862`,
Round-2 `6db7ddf31e`, Round-3 `1a3259c043`) after closing `STORE-1` via
maintainer-approved PR `#288` (`902f5b23eb`), enforcing HTTP and MCP seat write
restrictions with recovery (`seat_limit.rs`), separating accrued/invoiced/paid
renewal amounts with hourly unpaid-invoice follow-up, binding scheduled-change
Undo to server-minted `schedule_id`, targeting credits to the charging invoice,
carrying provider-supplied tax/total and contributing plan attribution on
equal-rate aggregated excess lines, pinning hosted 1-statement status and
3-statement operator reads, confirming zero added or moved production hot-path
waits, and verifying `VIS-1` / `AC-1` against the approved Usage, Billing,
Lifecycle, and Quota studies across 108 Playwright captures. Evidence is
recorded in [TASK-030-plans.md](tasks/TASK-030-plans.md).

## TASK-031 · Recovery

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `22f7e039aa` (base `3f556ee083`, Round-1 `47847050d8`,
Round-2 `c822ca92f8`) after closing `STORE-1` via maintainer-approved PR `#293`
(`3f556ee083`, migration `20261211100000_subscription_delinquency.sql`),
enforcing day-90 operator review against late checkouts while preserving
pre-deadline late-delivered settlement, triggering immediate administrator
notices directly on first confirmed failure (plus reminders through outages on
days 7, 13, 14, 30, and 83 against exact deadlines from original due time),
surfacing the oldest unpaid final excess invoice on closed subscriptions with
polling termination once settled, proving indexed SQL plans for invoice and
role-binding contact lookups and `PERF-2` warm-cache zero-SQL budgets across
HTTP, gRPC, direct execution, Gateway, ingest, and MCP, and verifying `VIS-1` /
`AC-1` across all 112 recovery and 8 operator referral Playwright captures.
Evidence is recorded in [TASK-031-recovery.md](tasks/TASK-031-recovery.md).

## TASK-032 · Deletion

**PASS.** Independent read-only Codex (`gpt-6.3-astra`, medium) `$wyrd-task-review`
passed candidate `178faad592` (base `a1032afac4`, Round-1 `a3394356e0`,
Round-2 `e182a5887e`, Round-3 `00db9fc37e`) after closing every finding across
journal durability before acknowledgment, pre-deletion checkout cancellation
after undo, concurrent hold-release serialization and lock-ordering alignment,
post-undo hold replay preserving subsequent paid plans, metering delivery
identity preservation across isolated 3-workspace backup-and-restore, honest
notification messaging for unconfigured mail relays, strict canonicalization
checks in `wyrd-storage/src/settings.rs`, positive statement capture and
indexed EXPLAIN plans across 5,050 deletions and 20,200 holds, zero added or
moved production hot-path waits, and `VIS-1` / `AC-1` Playwright visual
comparison across all 64 refreshed captures. Merged cleanly with `5bacc485df`
(including `TASK-031`) and reverified focused post-merge checks. Evidence is
recorded in [TASK-032-deletion.md](tasks/TASK-032-deletion.md).
