---
id: TASK-003
kind: implementation
status: complete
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

## Evidence

**Prepared once, reused per attempt.** Decoding a tenant snapshot turns each
deployment into a `PreparedDeployment`: the parsed compatible URL and custom key
header name behind one `Arc`. The call plan clones that handle, so an admitted
call keeps its destination after a replacement. `HttpProviderDispatch` holds the
pooled transport and the single-send retry policy from composition. Per attempt
it screens the prepared URL and pairs the transport with that attempt's
credential. `snapshots.rs` did not change, so cache, reload and failed-reload
recovery are as at base.

**No newly retained secret.** `PreparedDeployment` and the shared HTTP
configuration store no resolved credential: only the stored deployment, a URL,
a header name, the transport and the retry policy. `CredentialResolver::resolve`
still runs once per attempt; the engine keeps its result, and the client its own
copy, until the attempt ends. A managed credential's opened key still lives in
its snapshot's existing `ManagedSecretPreparation`, unchanged here.

| Acceptance | Proof | Regression it catches |
|---|---|---|
| 1 | `prepared::a_price_and_destination_change_applies_only_to_calls_admitted_after_it` replaces the price-only case. Vault holds the call after admission; the new base URL and price are confirmed installed before release and the next call. Each call carries its own message, so the held call is tied to the old upstream and 0.0006, and the next call to the new upstream and 0.0012 | swapped routes, or reading the route or price from the current snapshot at dispatch |
| 2 | `prepared::prepared_deployments_share_no_credential_across_tenants_or_rotation`: exact path and the one `x-acme-key` value of every delivery for two tenants, no other credential header, no provider key in any other header value, same snapshot `Arc` across rotation, no delivery after a removed secret or a production policy refusal | a client or key cached per deployment, or shared by name across tenants |
| 2 | The Vault rotation journey now also requires the same snapshot `Arc` before and after rotation, one `authorization` value per delivery, and no provider key, caller token or Vault token in any other header | a rebuild that hides a cached secret |
| 2 | Existing adapter refusal cases and `compatible` journeys | delivery to an invalid or refused endpoint |
| 3 | `gateway_budgets_charge_actual_attempts_by_target_and_action` first proves the capture sees a read in a `gateway.execute` child of `gateway_cache_budgets`, then requires no SQL, unfiltered, for two warm calls including a fallback | any foreground read or write, and a capture blind to settlement |
| 3 | `resilience::gateway_cached_governance_answers_before_background_accounting` answers while the usage tables are locked | waiting on the accounting writer |

### Comparison with base

By source trace against ef13a67573 plus the assertions above. Every public
inference route shares this dispatch path.

| Cost per call | Base | Now |
|---|---|---|
| Provider HTTP requests | 1 per attempt | same |
| Secret read, authenticated by an environment, file or Vault source | 1 per attempt | same |
| Secret read, managed credential | 0; uses the snapshot's prepared key | same |
| Secret read, unauthenticated | 0 | same |
| Foreground SQL, warm | 0 | 0 |
| Foreground SQL, cold snapshot | shared read-through | same |
| Foreground Bifrost waits | 0; records staged | same |
| Sequential waves per attempt | resolve, then send | same |
| Compatible URL parses per attempt | 1, plus 1 for a host-bound credential | 0 |
| Header name parses per attempt, compatible with a custom key header | 1 | 0 |
| Header name parses per attempt, any other authentication | 0 | 0 |
| Retry policy builds per attempt | 1 | 0 |

No wait, lock, serialization or per-frame work was added; stream relay, capture
and release code is unchanged. Each attempt still builds its auth value, copies
the base string into it and clones the transport handle, since the Skald clients
own those fields. A deployment write prepares the submitted deployment once to
check its host binding, in memory. Pricing reads prepare the page's deployments
in memory. Administration statement counts are unchanged.

## Execution record

P1 to P8 ran at bcd093146a62d4f11ca2719827b50f885f7808c9 on Linux x86_64. The commits
holding this record change only this file. `PG "<cmd>"` means
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`.

| Id | Command | Result |
|---|---|---|
| P1 | `PG "cargo nextest run --locked -p wyrd-gateway -p wyrd-server-gateway --lib --no-tests=fail --no-fail-fast"` | 201 passed, 0 skipped |
| P2 | `PG "mise run test:gateway:vault:inner && mise run test:gateway:native:inner"` | vault 2 passed; native lane 26 passed, including compatible 5, native 4, operations 4, resilience 9 |
| P3 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway --lib --tests -- -D warnings` | pass |
| P4 | `mise exec -- cargo clippy --locked -p wyrd-testing --test gateway -- -D warnings` | pass |
| P5 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| P6 | `mise run fmt:check`; `mise run lint:workspace:governance`; `mise run check:deps` | pass; OK (manifests=74, changed_rs=15, ceiling=2500); pass |
| P7 | `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links"` with `mise exec -- cargo doc --locked -p wyrd-gateway -p wyrd-server-gateway --no-deps --document-private-items` | `wyrd-gateway` passes; **`wyrd-server-gateway` fails** on five links |
| P8 | `git diff --check ef13a67573 HEAD` | clean |

**P7 failure.** The links are `ingress.rs:124` and `:126`, `invocation.rs:8` and
`:1135`, and `snapshots.rs:221`. This is an unrelated, pre-existing diagnostic:
this change edits none of those files. Base was not built for comparison, so
verified parity is not claimed. The links are left for their owner.

### Review repair, round 1

R1 to R5 ran at a3f410c77a3225089f3348df5ecd2d3c89a93ba1. From bcd093146a it
changes only test code and rustdoc.

| Id | Command | Result |
|---|---|---|
| R1 | `PG "cargo nextest run --locked -p wyrd-server-gateway --lib --no-tests=fail --no-fail-fast -E 'test(/^pg_invocation_tests::prepared::/)'"` | 2 passed |
| R2 | `PG "mise run test:gateway:vault:inner"` | 2 passed, on the second run |
| R3 | the P3 and P4 commands, on the same content just before it was committed | pass, pass |
| R4 | `mise run fmt:check`; `mise run lint:workspace:governance`; `mise exec -- git diff --check ef13a67573 HEAD` | pass; OK (manifests=74, changed_rs=15, ceiling=2500); clean |
| R5 | the P7 command for `-p wyrd-gateway` only | pass; one private-link warning in unchanged `request.rs` |

The first R2 run failed while compiling, before any test started, because the
disk was full. It passed after this worktree's incremental build cache was
cleared.

Reused from bcd093146a, since no production logic changed: P1 for every case
outside `prepared`, the native lane of P2, P5, and `check:deps` in P6.

**Baseline.** No behavioral check failed, so no base run was needed.

**File limits.** `pg_invocation_tests.rs` 7,584 (base 7,629), `adapter/tests.rs`
4,966 (4,967), `routes.rs` 3,763 (3,764), `pg_administration_tests.rs` 2,583
(2,583).

**Reuse.** TASK-002's Python client evidence (its P6) stands: no wire
conversion, route or Python file changed. CLI, MCP and SDK administration
journeys were not run; their contracts and handlers are unchanged. No manifest
or generated contract changed.
