---
id: TASK-001
kind: implementation
status: complete
spec: SPEC-gateway-architecture
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-006, REQ-008]
depends_on: []
---

# Serve stock Chat through direct dispatch

Take the [stock Chat call](../design/notes.md#one-request-through-the-gateway)
through the sole production HTTP dispatcher. Change the contract and
[all consumers](../../../initiatives/gateway-access/gateway-audit.md#dispatch-cost-per-attempt)
together so every merge builds. Keep conversion and client setup unchanged.

## Delivery across the packet

Land TASK-001 first. TASK-002 and TASK-003 independently consume its HTTP
path but overlap in adapter/mod.rs, http.rs and adapter tests. Coordinate
those writes. TASK-004 isolates mechanical moves for discovery comparison.
Prefer it last given shared route, adapter and invocation tests.
Keep [existing owners](../../../initiatives/gateway-access/design.md#ownership-and-interfaces)
and [scope](../spec.md#approval-boundary). Each slice deploys and rolls back by binary alone.

## Verification for all four tasks

Apply the 2,500-line Rust ratchet. Oversized files cannot grow. TASK-004
brings all split files under the ceiling. [Clippy](../../../../clippy.toml)
thresholds are 7 arguments and complexity 25 where enabled. The [workspace](../../../../Cargo.toml)
allows too_many_lines despite its 100-line threshold.
Justify fixture edits and preserve trigger, resource pressure, expected
result and assertion strength. Extend only uncovered observations.
Baselines are open. Apply [base parity](../../../../AGENTS.md#changes) per slice.
Require identical failing cases and diagnostics under equivalent conditions.

Use exact dev:test library selections through mise. For pg_* and Rust
journeys use the repository Postgres wrapper and db:migrate:all:inner.
Match test:gateway:native:inner for provider key, journey profile and
`--run-ignored=all` on wyrd-testing's gateway target. dev:journey skips these.
Use py:setup and migrated integration pytest for stock clients.
Missing prerequisites, skipped or empty selections fail proof.
Apply [handoff gates](../../../../TESTING.md#which-lane-do-i-run) including affected-target
Clippy and record [evidence](../../../implementation-execution.md#execution-record) in each list once.

At final change review only, reconcile cost traces across slices and recheck
counts and discovery after overlapping edits. Cover test:gateway:journey once
on the combined revision, crediting equivalent CI including usage and resilience.
Retain separate library and release evidence. No benchmark or performance claim.

## Acceptance

1. **REQ-005/008 · Local production build.** Trace owner.rs → GatewayEngine
   → inherent HttpProviderDispatch::dispatch, awaited once per dispatched
   ProviderAttempt returning AttemptResult. Inspect release features and
   direct CallPlan scope matching. Require concrete ownership, one loop,
   no ProviderDispatch trait, exports, impls, erased future, dynamic predicate,
   shim or scripted branch. Preserve the OpenAI handler size bound. A larger
   concrete future needs size evidence before adding a typed box.
   - Evidence (C1, C2, C7): `Gateway::from_config` builds `HttpProviderDispatch`,
     `GatewayEngine` owns it by value and `attempt` awaits its inherent
     `dispatch` once. Fallback scopes match inline without allocation. The
     trait, its export, impls and both `async-trait` dependencies are gone.
     C7 rejects `test-support` in the shipped server's features, so the
     script field and branch compile out.
   - Future sizes, base → candidate at 0d8d8e8ad8, dev profile, probe not
     committed: engine walk 3,064 → 9,480 bytes; call task 13,944, boxed OpenAI
     invocation 10,760 and Chat handler 2,352 unchanged. No typed box is needed.
     Later production edits are documentation only, so the sizes still apply.
2. **REQ-005/008 · Local consumers.** Enable typed actions and observations
   only for tests across crates. Keep database and server setup local.
   Exercise engine recording, pg_gateway_support holds, releases, credentials
   and failures, LaneProbe CPU admission and platform and verification
   pg_gateway_tests. Compile route and adapter tests to catch stale callers.
   - Evidence (C1, C3, C4): one `Scripted` type in wyrd-gateway, behind
     `test-support`, replaces the five test dispatchers. One lock covers
     recording an attempt and taking its action; `entered` counts only parked
     attempts. C3: 199 passed, 0 skipped. C4: 5 passed.
3. **REQ-001 · Local test_gateway_openai_client.py.** Via WyrdTestServer and
   Postgres call anthropic/claude-sonnet-5 with limit 16 buffered then streamed.
   Each sends one /v1/messages with deployment x-api-key only for auth.
   Require hi, stop, 5 input/3 output tokens including terminal SDK usage
   and each attributed success separately in bifrost.gateway.calls by stream flag.
   Tools on that stream without eligible fallback must retain the refusal
   with zero sends. Before merge cover test_gateway_native_clients.py,
   gateway_onboards_compatible_provider_at_runtime, Jev adapter cases and
   responses_audio_and_batches_dispatch_through_the_public_server locally or in candidate CI.
   - Evidence (C3, C5, C6): C6, 20 passed, covers both stock-client files:
     sole credential, terminal finish and usage, one row per stream flag, each
     naming the caller's subject, and
     test_translated_tool_stream_is_refused_without_dispatch. C3 includes the
     onboarding case and five Jev adapter cases. C5 includes the Responses,
     audio and batches journey.
4. **REQ-002/003 · Local routing, engine, public_ingress_fallback_override
   and resilience.** Check first-defined override → model → operation → global,
   deduplication and cooldown last. Observe ordered paths, caller context and
   auth at all targets through retry drain. A retryable throttle reaches the
   eligible fallback. Excluded, unrepresentable or pinned-out targets see nothing.
   No unsafe replay or retry of terminal refusal. Preserve its status and body.
   - Evidence (C3, C5): the failover journey's first refusal is now 429, not
     503, to exercise a throttle. After drain it requires the exact ordered
     paths, none of the three credential headers at its `auth: none` targets and
     no caller token at either. C3 includes public_ingress_fallback_override and
     the routing and engine cases.
5. **REQ-003 · Local invocation, ledger and usage.rs.** With recording healthy
   count one audit per permission check including fallback. Requested-model
   denial reserves and sends nothing. Count billed failure then success once
   each in usage and budget independently of capture. In
   gateway_ledger_settles_unknown_cost_at_reservation confirm dispatch before
   timeout, unknown usage and cost, and 0.005 prior spend plus one 0.002 hold.
   - Evidence (C3, C5): requested-model denial, under an active request limit and
     budget, leaves zero requests, zero spend and zero sends. The fallback path
     then stages exactly two allowed permission checks.
     gateway_ledger_settles_unknown_cost_at_reservation requires the dispatch to
     be seen before the timeout and 0.007 day spend. C5 includes the three
     usage.rs journeys.
6. **REQ-002/003/006 · Local resilience and compatible HTTP.** Cancel pending
   work and separately disconnect after one frame. Require upstream termination,
   no replay or late delivery anywhere through drain, one settlement and terminal
   outcome each with recording healthy, then capacity for the next call.
   Saturate capture and count losses while answer and settlement survive.
   Compare waits, HTTP, SQL, Bifrost and read waves per endpoint against base.
   No increases. TASK-003 owns warm StatementCapture proof.
   - Evidence (C3, C5): under a one-call concurrency limit the cancelled journey
     sees the upstream socket close, exactly one `cancelled` row with one attempt
     and no usage, no replay connection, and the next call admitted. The
     disconnect after one frame in C3 requires outcome `cancelled` and a listener
     that stays bound and sees no replay through drain. C5 includes saturated
     capture.
   - Waits and reads compared by inspection: the diff adds no await, lock, HTTP
     request, SQL or Bifrost statement to production. Statement-capture cases
     in C3 pass.

## Execution record

All commands ran at b901fbad33dbe73b70997083f38b88cdee828c03 on Linux x86_64.
The commit holding this record changes only this file. `PG "<cmd>"` means
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`.

| Id | Command | Result |
|---|---|---|
| C1 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway -p wyrd-server-platform -p wyrd-server-verification --lib --tests -- -D warnings`; the same packages plus `-p wyrd-testing` with `--lib --test gateway` | pass, pass |
| C2 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| C3 | `PG "cargo nextest run --locked -p wyrd-gateway -p wyrd-server-gateway --lib --no-tests=fail"` | 199 passed, 0 skipped |
| C4 | `PG "cargo nextest run --locked -p wyrd-server-platform -p wyrd-server-verification --lib --no-tests=fail -E 'test(/^pg_gateway_tests::/)'"` | 5 passed, 279 filtered out |
| C5 | `PG "mise run test:gateway:native:inner"` | 26 passed, 2 Vault cases filtered out |
| C6 | `PG "cd sdks/wyrd-sdk-python && uv run python -m pytest -v -m integration tests/integration/gateway/test_gateway_openai_client.py tests/integration/gateway/test_gateway_native_clients.py"` | 20 passed |
| C7 | `mise run check:deps`; `mise run check:workspace-hack` | pass, pass |
| C8 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=13, ceiling=2500) |
| C9 | `mise run py:format:check`; `mise run py:lints`; `mise run py:typecheck` | 219 files formatted, pass, pass |
| C10 | `git diff --check 2063ce15ca HEAD` | clean |

C3, C4 and C5 ran in one PG lifecycle, in that order. C6 used the extension
built by `mise run py:setup` before the first commit; production Rust has
changed only in documentation since.

One failure before commit, on the same source: C5 run beside C6 gave 25 passed
and 1 failed. In gateway_cache_remote_preparation, GET /auth/tenant returned
503 `route_unavailable` after a 5,003 ms connection-pool timeout while the
journey held its price-catalog lock. That pool path and test body are unchanged
from base. C5 alone then passed twice. Load from the parallel run is the likely
trigger, not proven; the base was not run under the same load.

Baseline disposition: the only base run was the future-size probe. The final
candidate has no failing required check.
