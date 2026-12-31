---
id: TASK-003
kind: implementation
status: in_progress
spec: SPEC-gateway-architecture
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-008]
depends_on: [TASK-001]
---

# Reuse the admitted deployment without sharing credentials

On the [direct HTTP path](TASK-001-direct-dispatch.md), HttpProviderDispatch::client
still parses compatible URLs and assembles reusable configuration per
attempt. Follow the [snapshot boundary](../design/notes.md#module-boundaries)
in server owner.rs and snapshots.rs through the gateway deployment and
Skald clients. Prepare non-secret configuration at composition or snapshot
preparation. Keep current provider selection usable independently of
TASK-002. No second cache, credential store or new read.

Apply the [file and Clippy limits, fixture rules and baseline checks](TASK-001-direct-dispatch.md#verification-for-all-four-tasks).
Select server gateway pg_* invocation cases, compatible and resilience
journeys and the Vault lane below. Reuse unchanged administration evidence.

## Acceptance

1. **REQ-004/006/008 · Local inspection and Postgres.** Trace parsed
   endpoints and reusable client settings from the complete published
   snapshot to each authorized attempt over the shared screened Skald
   transport. Preserve failed reload recovery. Extend the held price-change
   case to change destination too. Pause after admission before
   destination use, or force a safe fallback whose destination changes
   while the first attempt is held. Confirm installation before resuming
   and admitting the next call. Observe actual HTTP destinations after
   replacement and applied prices for both calls. Require the old destination and price for the
   held call and the new pair for the next. Price alone misses a late route lookup.
2. **REQ-001/002 · Local HTTP.** Reuse compatible onboarding, tenant
   isolation and rotation journeys. Exercise two tenants and rotation at
   the existing credential resolution boundary. Inspect all targets through
   drain including retries. Require the correct path and current authorized
   key only, never Wyrd credentials or the other tenant's secret. Invalid
   endpoint, [policy refusal](../../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense)
   and failed resolution preserve refusals with no delivery to that target.
   Inspect shared state for retained secrets and unchanged BYOK timing.
   Before merge use vault_credentials_rotate_and_fail_closed_when_the_latest_version_goes_away
   through test:gateway:vault:inner on the migrated lifecycle. Rotate
   the external value without changing the admitted configuration and
   verify reuse of the same prepared deployment. Rebuilding on rotation
   would hide a cached secret.
3. **REQ-003/006 · Local warm call.** Reuse gateway_budgets_charge_actual_attempts_by_target_and_action
   and its StatementCapture with current tenant snapshot, authority, catalog and quota
   view and connected listener. Cover foreground admission through
   settlement, including reads. Check that the existing gateway_cache_budgets
   span encloses the measured work and the capture can observe SQL there.
   Extend only for missing coverage. Require zero foreground SQL
   for warm admission and settlement without filtering statements. Pair with resilience.rs blocked
   accounting to show the answer arrives before writer release. Preserve
   [read-through and background work](../../../../architecture/wyrd-design.md#gateway-quota-enforcement).
4. **REQ-001/003/006/008 · Shared comparison.** For each affected endpoint
   compare the original path with the changed path for identical state,
   input and upstream outcomes. Record HTTP, SQL, Bifrost and sequential
   wave counts using source traces, upstream deliveries and existing
   administration read assertions. No increases. Through stream termination
   inspect waits against their architecture authority, including credential
   resolution, asynchronous recording and release. Reject added blocking,
   locks across awaits, repeated setup, extra serialization and per-frame
   dispatch allocations. Record this slice's deltas against its base, reusing unchanged
   evidence under the shared verification rules.
