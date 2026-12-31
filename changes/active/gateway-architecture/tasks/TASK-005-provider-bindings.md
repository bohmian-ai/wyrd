---
id: TASK-005
kind: implementation
status: in_progress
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
