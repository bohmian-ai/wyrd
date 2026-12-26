---
id: TASK-010
kind: delivery-group
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [BILL-2, BILL-3, BILL-4, BILL-5, ADM-3, STORE-1, STORE-2, VIS-1, AC-6, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-009]
---

# Manage simulated subscriptions and workspace recovery

> Scope only. [Plan this group as ordered slices](../design/delivery-sequence.md#execution-target-after-approval) before implementation.

Use 009’s accepted bytes, coverage and policy revisions plus 008’s platform controls. Preserve exact pricing and the existing policy owner. Use [accounting](../design/new_style/usage/accounting-design.md), [anniversary rules](../design/new_style/usage/anniversary-billing.md), [fixture amounts](../design/new_style/usage/pricing-cases.csv) and [delivery matrix](../design/new_style/usage/delivery-plan.md#acceptance-matrix). Test prices never enable or define a commercial installation.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Extend 009’s `spa/features/usage/` and `tests/usage.integration.test.ts` through the same human administrator journey. Register hosted reads and mutations in the shared Rust generator. Invalidate through 009’s option factories and reconcile history from the session-owned QueryClient.

## Acceptance in delivery order

### 1. Confirm one provider operation across restart (BILL-3, STORE-1)

Reuse `wyrd-testing/src/{github.rs,bin/dev_github.rs}` as the lifecycle pattern for one test-only authenticated loopback simulator. Observe start, isolated state, request log, shutdown and repeat. Assert no contact during ingest, query, execution, Gateway or storage admission. Prove normal `mise run test:wyrd` discovers hosted and metering cases without UI or opt-in.

Deliver the generic provider boundary, durable operation record and simulator together. Wire ordinary integration discovery and default dev:full startup here. Drive the first transition by authenticated server calls through `crates/wyrd/wyrd-server-platform/src/tenant_policy/routes.rs` and the new subscription behavior beside the existing policy owner. Keep typed contracts in `crates/wyrd-spec`, local terms and idempotency in `wyrd-sql` under STORE-1 and remote effects outside transactions. Extend `platform_admin_e2e/tenant_policy.rs`, `spa/features/usage/` and `tests/usage.integration.test.ts` for the real admin path. Reserve exactly one pending operation before external I/O. Persist request identity, expected revision, pinned prices, pending uniqueness and confirmation version. Release transaction, use only approved redirect, then apply authenticated confirmation and local terms atomically. Race two admins, wrong tenant, tampered browser return, stale session, reordered delivery, provider outage and interruption between confirmation and commit. Restart, replay and inspect persisted changes and simulator requests for exactly one application. Browser history only reconciles. Keep hosted portal financial details external.

### 2. Compare, quote and change plans (BILL-3)

Exercise `platform_admin_e2e/tenant_policy.rs` and I with ordinary OSS, prices only and hosted authority. Check actual route absence and zero commercial traffic in OSS. In hosted mode check one joined local status read alongside policy, no provider contact. Recheck admin, identity, quote and expected revision on every transition. Reserve exactly one pending operation before external I/O. Verify these checks on the actual Usage page and operator views, including narrow layouts, incomplete amounts, refresh, return, sign-out and tenant switch. Recheck overrides after upgrade. Confirm the portal owns financial details while Wyrd owns transitions.

### 3. Reconcile a cycle (BILL-4)

Use the [simulator contract](../design/new_style/usage/delivery-plan.md#6-simulator-as-normal-infrastructure) and independent CSV at actual acceptance instants. Verify first full paid term, exact anniversary boundary, short-month clamp, repeated paid upgrades, rate preservation, no rollover, downgrade, retention warning, cancel and undo. Midpoint Individual → Team adds $17 and 37.5 GiB with $5 accrued.

Two further GiB leave 35.5 GiB and $37 pre-tax. Require $0.59 for 100 × 6 MiB at $1/GiB. Check late corrections after the 24-hour window, credit/refund once, eligible notified undercharge, immutable invoice, provider tax and unavailable tax. Check storage and seat restrictions independently.

### 4. Recover access or delete (BILL-5, STORE-1)

Advance controlled fixture time at due, days 7/13/14/30/90 and test allowed and refused operations at each boundary. Preserve access during outages and forbid automatic erasure. Independently request voluntary deletion with recent admin proof, typed name and immutable ID. Exercise notification, write fence, export, continued expiry, undo within 30 days without silent resubscription, cancellation/payment/hold recheck, restart and verified live deletion across owners. Preserve backup expiry tracking. Use PostgreSQL coordination time and test fixtures, never a production clock override.

### 5. Reproduce locally (AC-6)

Exercise affected Chromium CI via I. In plain `mise run dev:full` inspect both mocks and Free, Individual and Team seeds. Real GitHub selection leaves billing simulated. No live credentials, fallback, Stripe adapter or checkout SDK convenience layer.

Prove discovery in CI as well as locally. Update `.github/scripts/select-ci.py` and `.github/scripts/tests/test-detect-changes.sh` for isolated console, billing and policy edits. Follow each selection through `.github/workflows/lints-test.yml` to a required Chromium job running `identity_ui_e2e::usage_ui_journey`. A typecheck or token check alone cannot satisfy AC-6. Preserve the independent browser-free Rust lane.

## Completion

Show the same authoritative state after restart, replay and browser return. Normal OSS and priced-only OSS cannot start commerce. Both mocks run together and shut down cleanly. Supply isolated simulated and unconfigured installations for 011.
