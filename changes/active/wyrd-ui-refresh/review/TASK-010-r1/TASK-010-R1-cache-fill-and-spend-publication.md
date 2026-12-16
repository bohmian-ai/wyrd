# TASK-010-R1 — Complete cache fills and commit-owned spend publication

Status: ready for implementation under approved behavior; not implemented by review.

Spec: SPEC-wyrd-ui-refresh revision 5, especially REQ-018 and the assigned
Gateway behavior. Original task:
`changes/active/wyrd-ui-refresh/tasks/TASK-010-gateway-cache-remediation.md` as on
`change/wyrd-ui-refresh`, plus candidate closure/wait audit. Reviewed base:
`212871fffa739e37c2d70fe909179bd67b7dd455`; candidate:
`6acec0c9ed76049adc415657a27489d3699e95a1`.

Finding IDs: FIND-TASK-010-1 through FIND-TASK-010-4. Diagnosis and exact source
evidence are recorded in findings-validation.md; verdict.md contains the
acceptance matrix and execution limits.

## Outcome and correction boundary

A caller whose cold cache read overlaps a committed change obtains current
preparation within its original deadline, concurrent producers share the fill,
and successful normal shutdown persists accepted aggregate spend. A warmed real
ingress request has executable proof of zero SQL across its complete request
path. These are existing TASK-010 promises, not additional product behavior.

1. FIND-TASK-010-1: correct successor handling in AuthorityCache root resolution
   and GatewaySnapshots tenant/metadata slots. A failed generation fence must
   not return the rejected cold result to issuance, attribution, routing or
   selected-secret preparation. Reuse current generation tracking and Flights;
   obtain/join the successor under the original request deadline.
2. FIND-TASK-010-2: complete the shared protocol in API-key exchanges, root/slot
   reads and tenant snapshot reloads. Recheck memory after joining, make the
   reusable fill visible before retiring its flight, and share background and
   foreground configuration loading. Preserve the distinction between a reload
   requiring changed configuration and an ordinary memory hit. Remove the
   competing direct load path by routing it through the existing owner; add no
   framework or duplicated lifecycle machinery.
3. FIND-TASK-010-3: correct GatewayUsage publication acknowledgement. Cancellation
   after taking a batch must leave captured uncommitted spend eligible for
   persistence. Commit may acknowledge only the captured generation, preserving
   newer settlements. Normal drain must not report success while a changed
   aggregate remains uncommitted. Keep absolute idempotent per-server totals and
   current tenant serialization.
4. FIND-TASK-010-4: add the absent bounded assertions using the existing capture
   and API-key test owners. No production change is required solely to fill an
   evidence gap. Update closure rows and wait audit to the behavior actually
   asserted and executed.

Preserve existing genuine storage/KMS failure behavior, fixed token expiry,
authority and audit checks per caller, bounded caches, tenant isolation,
nonblocking Bifrost recording, live batch responses, projected SQL metadata,
catalog pins and successful cutover behavior. Preserve already admitted
executions' immutable held snapshots and documented cached stale-while-reload
semantics. Do not turn notification-driven approximate usage into strict
foreground cluster coordination. F6 pricing immutability remains TASK-005.

## Observable closure

| Scenario | Findings and existing requirement | Smallest credible proof |
|---|---|---|
| Hold a cold negative root/Card read; commit insert and deliver invalidation before releasing it. Original caller resolves the current resource without external retry; a genuine current absence still refuses correctly. | -1; F2/shared cache lifecycle | Existing root/metadata owner seam with repository Postgres where commit notification matters; do not duplicate generic Flights cancellation tests. |
| Hold a cold tenant configuration/credential preparation; commit replacement/revocation, deliver notification, release old read. Preparation uses current configuration within the same deadline and obsolete selected secret/configuration does not dispatch. | -1; N4/shared lifecycle | Extend existing controlled snapshot/provider seam; use actual notification and provider observation where required. Preserve held admitted snapshots. |
| Delay a caller after its outer miss but before joining; complete another fill, then resume it. Exactly one logical exchange/read occurs and both callers receive the current result. Also cover publication-before-flight-retirement. | -2; N1a/F2/shared lifecycle | Deterministic owner tests for the distinct cache protocol; test shared lifecycle once at Flights, not once per consumer. |
| Queue a reconnect/background tenant reload while the same tenant has a cold foreground caller. One current configuration load serves both; changed configuration is not bypassed by an old memory entry. | -2; N4/F5/shared lifecycle | Existing GatewaySnapshots owner PostgreSQL seam with statement counting. |
| Completed budget-only spend has no windows/reservations/active calls. Hold synchronization after batch capture and before commit, cancel it, then drain with time remaining. Persisted total is complete exactly once; newer settlement remains pending until committed. | -3; F4 | Focused GatewayUsage PostgreSQL test at the actual cancellation/publication seam; retain ordinary SDK drain/restart proof. |
| Fully warm key/root/authority/snapshot/shared usage/attribution/pinned revision, then execute a real inference request and assert the complete request's StatementCapture.take() is empty. | -4; statement-count expectations/N3/F2 | One focused existing real SDK → WyrdTestServer/Postgres → SDK ingress journey. Capture before gateway.call, retain transaction statements, leave production workers running. Do not infer hit rate from this assertion. |
| Block an exchange, deliver eviction while it is pending, then release. Obsolete token/result is not served or reused; concurrent current callers share a successful successor and later hit memory. | -4; N2 | API-key inline owner test with controlled exchange and eviction; no SQL journey needed for the eviction epoch itself. |

These cases should extend existing tests/fixtures where practical. Do not add
redundant row/file/page instances solely to re-prove shared Flights behavior;
cover the demonstrated owner protocol and distinct invalidation boundaries.
Retain migration/RLS/projection proof unchanged unless the correction touches it.

## Focused execution and handoff

Use the existing mise tasks and repository Postgres lifecycle. Record exact
selectors and results for tests added/changed; list selected tests so an empty
selection is not passed as proof. The auth inline selector can remain empty
because generic lifecycle evidence belongs to Flights.

```bash
mise exec -- cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/^flights::tests::/)'
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/::tests::gateway_cache_/)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --lib -E "test(/::pg_tests::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-auth --lib -E "test(/::pg_tests::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(/^gateway_inference::status::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E "test(/^resilience::gateway_cache_/) | test(/^operations::gateway_cache_/)"'
mise run fmt
mise run lints
mise run check:tenant-isolation
mise run check:deps
mise exec -- git diff --check
```

Narrow these selectors to the exact changed cases during iteration; run the
affected final focused set once after integration. No broad gateway suite,
whole-change gate or benchmark is added to this remediation. If SQL production
or migration behavior changes, also run the existing focused SQL cache tests;
do not churn the already passing migration to satisfy this review.

The six broad failures classified in verdict.md keep their stated owners.
TASK-005 capture-proof maintenance must separate answered and refused rows,
reconcile the native answered count with N2, and repair the peer timing fixture;
Vault evidence uses its managed lifecycle. Do not delete refusal recording or
weaken assertions to obtain a green run. Carry the classification forward and
rerun the exact affected journeys when those owner corrections are integrated.

Return revised closure/evidence and the new immutable candidate to the caller.
Do not initiate review or perform Git publication from this task.
