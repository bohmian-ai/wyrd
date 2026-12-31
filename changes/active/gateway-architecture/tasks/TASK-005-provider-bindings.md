---
id: TASK-005
kind: implementation
status: complete
spec: SPEC-gateway-architecture
spec_revision: 3
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-008]
depends_on: [TASK-001, TASK-002, TASK-003]
---

# Bind each admitted deployment to its provider

Start with [Chat through the engine](../design/notes.md#one-request-through-the-gateway).
In wyrd-gateway move supplier decisions from adapter/http.rs client,
Wire::of, check and catalog identity selection into the approved
[providers/ owner](../design/notes.md#move-responsibilities-to-their-owners).
Use these bindings in planning, preparation, pricing and real HTTP dispatch
in one merge. Keep the existing converters usable throughout.

## Revision 3 delivery and verification

TASK-001 through TASK-003 merged at or before f8cbd72295. Reuse their
[reviewed evidence](../review.md) where inputs and behavior remain equivalent.
[TASK-006](TASK-006-protocol-owners.md) consumes these bindings and rewrites
the same adapter and tests. Land this path first. [TASK-007](TASK-007-server-workflows.md)
can proceed independently in wyrd-server-gateway. Coordinate any shared
pg_invocation_tests edits, selector changes and repository Postgres runs.
All three preserve [scope and binary rollback](../spec.md#integration-and-activation).
No new capabilities, crates, caches, registries, shims or test binaries.

For each task run lint:workspace:governance, keep oversized files from growing
and cap new or split files at 2,500 physical lines including comments and tests.
Inherit workspace lints. Clippy thresholds are 7 arguments and complexity 25
where enabled. The workspace allows too_many_lines despite its 100-line threshold.
Apply [handoff checks](../../../../TESTING.md#which-lane-do-i-run) including format,
one affected-target Clippy run and applicable boundary and generated checks.
Justify fixture changes and preserve trigger, pressure, result and assertion
strength. Extend only missing proof. Baselines are open. Parity requires
identical failing cases and diagnostics under equivalent conditions.
Record [execution](../../../implementation-execution.md#execution-record) once per list.

Use mise dev:test for exact library cases. Use repository Postgres and
db:migrate:all:inner for pg_* and journeys. Match test:gateway:native:inner
for provider key, journey profile and --run-ignored=all on wyrd-testing's
gateway target. dev:journey skips these. Use py:setup and integration pytest
for stock clients. Missing prerequisites, empty or skipped cases fail proof.

At integrated change review cover test:gateway:journey once across all
surfaces, crediting equivalent CI. Reconcile REQ-006 endpoint counts from
f0c068ed87 through the recorded base deltas, repeat the five-question
[trace](../design/notes.md#maintainer-checklist) per binding and verify release
features, all four splits and discovery together before expansion or managed
inference. Library and release checks remain separate. No benchmarks.

## Acceptance

1. **REQ-004/005/008 · Local source and build.** Trace all six bindings from
   PreparedDeployment to exhaustive operation selection and the concrete
   Skald client. Keep endpoint, accepted auth, price identity and variations
   local. Shared HTTP code only wires choices. Preserve static production
   and scripted dispatch, direct fallback matching and one loop. Inspect the
   release build for erased futures, dynamic calls or test branches.
2. **REQ-001/002/004 · Local routing and HTTP.** Reuse serves, CallPlan and
   preparation_matches_the_typed_capability_source. Restrict a deployment
   and check exclusion. Compare Gemini and Vertex Chat paths and headers
   on identical input. Run the Decisions journey with the authorized Vertex
   negative. Require one Gemini send and zero Vertex sends. For compatible
   Chat check configured path and key and no OpenAI catalog rate for the
   same priced model without a tenant override. Use pricing tests for cost.
3. **REQ-002 · Local routing, engine and resilience cases.** Exercise pins,
   competing request, model, operation and global rules, deduplication and
   cooldown. Check exact targets and order through retry drain after a
   retryable throttle. A pin excludes peers and a terminal failure ends
   attempts. Observe excluded upstreams too, including after disconnect.
4. **REQ-002/003/006/008 · Local prepared and credential cases.** Run
   TASK-003's held replacement and tenant cases on the new bindings.
   Correlate old and new destination and price by request.
   Rotation changes only the authorized key. Inspect all
   delivered headers for foreign keys and Wyrd tokens. Policy or credential failure must
   send nothing to the refused target. Recheck affected Vault behavior via test:gateway:vault:inner
   before merge. Preserve per-attempt screening and resolution, shared
   transport and secret-free prepared state. Compare [warm costs](../spec.md#req-006--cost-of-a-warm-call)
   against the pinned base including waits, serialization and delivery counts.

## Evidence

**Layout.** `providers/mod.rs` holds the closed `Provider` choice, `BuiltinEndpoints`
and the exhaustive wiring. `openai.rs`, `anthropic.rs`, `gemini.rs`, `vertex.rs`,
`jev.rs` and `compatible.rs` each hold one supplier's accepted authentication,
catalog identity, protocol per operation, Prompt compatibility and Skald client.
`PreparedDeployment` selects the binding once, when the tenant snapshot decodes.

| Moved from | Now |
|---|---|
| Endpoint and authentication choice in `HttpProviderDispatch::client` | `Provider::destination` and each binding's `client`. Dispatch screens the endpoint and wires six typed arms |
| `Wire::of` | `Provider::protocol` |
| Supplier arms in `check` | Matches the bound protocol and ingress dialect. Gemini's refusal of a native Vertex body is `Gemini::refuses` |
| Catalog provider in `PriceCatalog::price_for` | `Provider::catalog_id`. `price` and `price_for` take the prepared deployment; no crate outside `wyrd-gateway` calls them |
| Prompt compatibility matrix in `routing.rs` | `Provider::answers_prompt` |
| `adapter_name` and the engine's `provider_name`, which were duplicates | `PreparedDeployment::provider_name` |

`ProviderAdapter::serves` stays the only capability contract. `check` consults it
before asking a binding for a protocol. Converters stay in `adapter/`.

| Provider | Supported trace | Refusal |
|---|---|---|
| OpenAI | Chat to `OpenAiClient`; Responses has its own wire | Decisions, by the capability contract |
| Anthropic | Chat translates to Messages, `AnthropicClient` | bearer authentication sends nothing |
| Gemini | Chat to `GenerateContent`, Decisions to its own wire, `GoogleClient` | native Vertex body |
| Vertex | Chat to the same Google conversion, `VertexClient` with project and location | Decisions, zero sends |
| Jev | `systemone` and typed Chat pass-through, `JevClient` | ordinary Chat |
| Compatible | Chat to the OpenAI conversion at the configured URL | metadata address sends nothing |

| Acceptance | Proof | Regression it catches |
|---|---|---|
| 1 | Source trace above. `providers_accept_only_their_own_authentication` covers every provider against four authentication styles. The normal dependency graph of `wyrd-server` enables no `wyrd-gateway` or `wyrd-server-gateway` feature, and gateway production source has no `dyn`, boxed future or `async_trait`. The [release binary](#release-build-inspection) confirms it | a binding that sends a credential in another supplier's style |
| 2 | `preparation_matches_the_typed_capability_source`; `named_target_and_allowlist_resolution`; `gemini_and_vertex_share_one_conversion_with_their_own_routes`; the Decisions journey with one Gemini send and none for refused calls | capability drift, crossed Google routes or keys |
| 2 | `gemini_alone_refuses_a_native_vertex_body` (new). `catalog_prices_supported_entries_and_tenant_prices_win` now also requires no OpenAI price for `gpt-4o` on a compatible deployment and the Google price on Vertex. `compatible_passthrough_rewrites_model_and_uses_provider_credential` | a restriction lost in shared Google handling, an inherited price |
| 3 | `fallback_precedence_is_first_defined_without_merging`; deduplication in `fallback_keeps_only_capable_and_representable_candidates`, where the requested Jev address is also a global fallback and is planned once; `pin_keeps_only_the_requested_address_on_its_deployment`, `cooling_deployments_move_last_and_are_never_skipped`, `terminal_refusals_are_returned_to_the_caller`; `resilience` retryable refusal and cancellation journeys | changed target order, peers after a pin, replay |
| 4 | Both `pg_invocation_tests::prepared` cases, the Vault lane, `gateway_budgets_charge_actual_attempts_by_target_and_action` | late route or price lookup, cached or foreign keys, foreground SQL |

### Comparison with base

By source trace against 2ece94341d plus the assertions above.

| Cost per call | Base | Now |
|---|---|---|
| Provider HTTP requests | 1 per attempt | same |
| Credential resolutions and endpoint screenings | 1 each per attempt | same |
| Foreground SQL, warm | 0 | 0 |
| Foreground Bifrost waits | 0; records staged | same |
| Sequential waves per attempt | resolve, then send | same |
| Network clients built per attempt | 0; pooled transport handle cloned | same |
| Payload serializations per attempt | 1 | same |
| Protocol selection allocations per stream frame | 0 | 0 |
| URL and key header name parses per attempt | 0 | 0 |

No wait, lock or blocking call was added. A Vertex binding copies its project and
location once per snapshot. Bindings hold no secret. `stream.rs` is unchanged.

## Execution record

P1 to P10 ran at 28a51339608a4ec6cb78ac7044b1a51950e187f5 on Linux x86_64. Commits
holding this record change only this file. `PG "<cmd>"` means
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`.

| Id | Command | Result |
|---|---|---|
| P1 | `PG "cargo nextest run --locked -p wyrd-gateway -p wyrd-server-gateway --lib --no-tests=fail --no-fail-fast"` | 203 passed, 0 skipped |
| P2 | `PG "mise run test:gateway:vault:inner"` | 2 passed |
| P3 | `PG "mise run test:gateway:native:inner"` | 26 passed: compatible 5, native 4, operations 4, resilience 9, usage 3, peer 1. The 2 deselected are P2's Vault cases |
| P4 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway --lib --tests -- -D warnings` | pass |
| P5 | `mise exec -- cargo clippy --locked -p wyrd-testing --test gateway -- -D warnings` | pass |
| P6 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| P7 | `mise run fmt:check`; `mise run lint:workspace:governance`; `mise run check:deps` | pass; OK (manifests=74, changed_rs=16, ceiling=2500); pass |
| P8 | `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" mise exec -- cargo doc --locked -p wyrd-gateway --no-deps --document-private-items` | pass; one private-link warning in unchanged `request.rs` |
| P9 | `mise exec -- git diff --check 2ece94341d HEAD` | clean |
| P10 | `mise exec -- cargo tree --locked -p wyrd-server -e no-dev -f '{p} [{f}]'` | no feature enabled on either gateway crate |

**Baseline.** No check failed, so no base run was needed.

### Review repair, round 1

R1 to R5 ran at 2b41e49f42e7e038c90733323ecd169d9d71e8f1. From 28a5133960 it changes
only rustdoc: runtime and cancellation on `Client::send`, runtime on
`GatewayEngine::walk`, and the real token failure on `Vertex::client`.

| Id | Command | Result |
|---|---|---|
| R1 | `mise exec -- cargo build --locked --release -p wyrd-server --bin wyrd-server` | pass; inspected below |
| R2 | the P4 command for `-p wyrd-gateway` only | pass |
| R3 | the P8 command | pass; the same unchanged `request.rs` warning |
| R4 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=16, ceiling=2500) |
| R5 | `mise exec -- git diff --check 2ece94341d HEAD` | clean |

P1, P2, P3, P5, P6, `check:deps` in P7 and P10 are reused from 28a5133960, since no
executable code changed.

### Release build inspection

R1 produced `target/release/wyrd-server`, SHA-256
`66471874e025bfbd8668567086c414ac45ed68099053439329bedcf6d205eb29`, with symbols kept.
It uses the `release` profile, not the published `dist` profile. Below, `B` is that
file and `poll` is `HttpProviderDispatch::dispatch::{closure#0}`, the dispatch
future's poll function, which has two compiled copies.

| Check | Command | Observed |
|---|---|---|
| Removed trait | `nm -C $B \| grep -cP '(?<!Http)ProviderDispatch'` | 0; `HttpProviderDispatch` has 31 |
| Test fixture | `nm -C $B \| grep -c Scripted`, also for `wyrd_gateway::scripted` | 0 and 0 |
| Fixture source path | `grep -ac wyrd-gateway/src/scripted.rs $B` | 0; `engine.rs` is present |
| `async_trait` | `nm -C $B \| grep -c async_trait` | 0 |
| Erased future | `readelf -rW $B`, relative relocations whose target is `poll` or its drop glue | 0 for both copies of `poll` and all three of its drop glue |
| Control for that check | the same relocations against every code symbol | 165,685 matches, including Axum's boxed handler futures |
| Attempt to dispatch | `objdump -d` over `Instrumented<GatewayEngine::attempt>::poll`, calls to `poll` | each of its two copies calls one copy of `poll` directly, once |
| Dispatch to client | `objdump -d` over `poll`, calls to `HttpProviderDispatch::client` | one per copy, through the linker's fixed GOT slot, not a vtable |
| Provider choice | `objdump -d` over `HttpProviderDispatch::client` | calls `Vertex::client` directly; the other bindings are inlined |

A boxed or `dyn` dispatch future needs a vtable holding its poll and drop addresses,
so no pointer to either in the binary's data rules one out.

**File limits.** `adapter/tests.rs` 4,963 (base 4,966), `pg_invocation_tests.rs` 7,584
(7,584), `routes.rs` 3,763 (3,763), `pg_administration_tests.rs` 2,583 (2,583).
The largest new file is `providers/mod.rs` at 314.

**Reuse.** The Python client evidence of TASK-002 stands: no wire conversion, route
or Python file changed. CLI, MCP and SDK administration journeys were not run; their
contracts and handlers are unchanged. No manifest or generated contract changed.
