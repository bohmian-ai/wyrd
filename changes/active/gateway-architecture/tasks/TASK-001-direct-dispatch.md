---
id: TASK-001
kind: implementation
status: review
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
   - Evidence at 0d8d8e8ad8: `Gateway::from_config` builds `HttpProviderDispatch`,
     `GatewayEngine` owns it by value and `attempt` awaits its inherent
     `dispatch` once. Fallback scopes match inline without allocation. The
     trait, its export, impls and both `async-trait` dependencies are gone.
     `mise run check:deps` passes and rejects `test-support` in the shipped
     server's features, so the script field and branch compile out.
   - Future sizes, base → candidate, dev profile, probe not committed: engine
     walk 3,064 → 9,480 bytes; call task 13,944, boxed OpenAI invocation
     10,760 and Chat handler 2,352 all unchanged. No typed box is needed.
2. **REQ-005/008 · Local consumers.** Enable typed actions and observations
   only for tests across crates. Keep database and server setup local.
   Exercise engine recording, pg_gateway_support holds, releases, credentials
   and failures, LaneProbe CPU admission and platform and verification
   pg_gateway_tests. Compile route and adapter tests to catch stale callers.
   - Evidence at 0d8d8e8ad8: one `Scripted` type in wyrd-gateway, behind
     `test-support`, replaces the five test dispatchers. Its counted entries
     and releases keep concurrent holds distinct. Full `--lib` for wyrd-gateway
     and wyrd-server-gateway: 199 passed, 0 skipped. `pg_gateway_tests` in
     platform and verification: 5 passed.
3. **REQ-001 · Local test_gateway_openai_client.py.** Via WyrdTestServer and
   Postgres call anthropic/claude-sonnet-5 with limit 16 buffered then streamed.
   Each sends one /v1/messages with deployment x-api-key only for auth.
   Require hi, stop, 5 input/3 output tokens including terminal SDK usage
   and each attributed success separately in bifrost.gateway.calls by stream flag.
   Tools on that stream without eligible fallback must retain the refusal
   with zero sends. Before merge cover test_gateway_native_clients.py,
   gateway_onboards_compatible_provider_at_runtime, Jev adapter cases and
   responses_audio_and_batches_dispatch_through_the_public_server locally or in candidate CI.
   - Evidence at 5f92fc9afa; later commits touch no production code. pytest over
     test_gateway_openai_client.py and test_gateway_native_clients.py: 20 passed.
     Added sole-credential, terminal finish and usage, and per-row usage
     assertions, plus test_translated_tool_stream_is_refused_without_dispatch.
   - The onboarding case and Jev adapter cases pass in the 199 above. The
     Responses, audio and batches journey passes in the run under item 4.
4. **REQ-002/003 · Local routing, engine, public_ingress_fallback_override
   and resilience.** Check first-defined override → model → operation → global,
   deduplication and cooldown last. Observe ordered paths, caller context and
   auth at all targets through retry drain. A retryable throttle reaches the
   eligible fallback. Excluded, unrepresentable or pinned-out targets see nothing.
   No unsafe replay or retry of terminal refusal. Preserve its status and body.
   - Evidence at 0d8d8e8ad8: `test:gateway:native:inner` under the Postgres
     wrapper: 26 passed; its filter leaves out the 2 Vault cases. The failover
     journey's first refusal changed from 503 to 429 to exercise a throttle. It
     now pins both upstream paths in order and rejects the caller's token at
     either target. Routing, engine and public_ingress_fallback_override
     cases pass in the 199.
5. **REQ-003 · Local invocation, ledger and usage.rs.** With recording healthy
   count one audit per permission check including fallback. Requested-model
   denial reserves and sends nothing. Count billed failure then success once
   each in usage and budget independently of capture. In
   gateway_ledger_settles_unknown_cost_at_reservation confirm dispatch before
   timeout, unknown usage and cost, and 0.005 prior spend plus one 0.002 hold.
   - Evidence at 0d8d8e8ad8: invocation and ledger cases pass in the 199,
     including gateway_ledger_settles_unknown_cost_at_reservation (0.007 day
     spend). The three usage.rs journeys pass in the 26.
6. **REQ-002/003/006 · Local resilience and compatible HTTP.** Cancel pending
   work and separately disconnect after one frame. Require upstream termination,
   no replay or late delivery anywhere through drain, one settlement and terminal
   outcome each with recording healthy, then capacity for the next call.
   Saturate capture and count losses while answer and settlement survive.
   Compare waits, HTTP, SQL, Bifrost and read waves per endpoint against base.
   No increases. TASK-003 owns warm StatementCapture proof.
   - Evidence at 0d8d8e8ad8: under a one-call concurrency limit, the cancelled
     journey settles once, is never replayed and admits the next call. The
     onboarding case does the same after one delivered frame and observes the
     upstream close. Saturated capture passes in the 26.
   - Waits and reads compared by inspection: the diff adds no await, lock, HTTP
     request, SQL or Bifrost statement. Existing statement-capture cases pass.

Baseline disposition: the only base run was the future-size probe. Every
required check passed on the candidate, so no failure needed a comparison.
Affected-target Clippy with `-D warnings`, `fmt:check`, governance,
workspace-hack and the Python format, lint and type checks pass.
