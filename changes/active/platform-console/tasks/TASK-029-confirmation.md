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
