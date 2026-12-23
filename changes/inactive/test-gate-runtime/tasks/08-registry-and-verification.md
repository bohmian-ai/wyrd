---
id: TASK-008
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: [TASK-006]
---

# Consolidate registry and verification journeys around real state transitions

Use the retained publication proof from TASK-006. The [11 registry groups](../../../initiatives/test-gate-runtime/research/registry-journeys.md) and [six verification groups](../../../initiatives/test-gate-runtime/research/verification-journeys.md) live under `crates/wyrd/wyrd-testing/tests/{server_registry,server_verification}/`. Give each compatible group one owning nextest case with labeled steps and explicit cleanup. Preserve genuine concurrency, distinct subjects and operation keys except where replay is the point.

## Acceptance

1. **Author declares and replays a graph (REQ-06).** In `pg_card_declaration_route.rs`, submit the checked-in three-Card graph. Observe leaf-first results, exact edges and one audit decision before permuting the request under the same key. Assert the same root and all three idempotent results. Apply the other declaration groups with independent names and negative controls. Wrong lineage, a duplicate write, a hidden conflict or a race replaced by sequential calls fails.
2. **Reader observes analytics or Experiment state (REQ-06).** Use `pg_analytics.rs`, `pg_experiment_tracking.rs` and `pg_observe.rs` to seed once per compatible group. Preserve visibility transitions, fault triggers, trace identities and full capture windows, including statement counts, index proofs and prohibited operations. Reject grouping if an earlier read or reset can satisfy or mask a later assertion.
3. **Verifier handles uploaded evidence and rejects invalid work (REQ-04, REQ-06).** Exercise the route, hosted File and Artifact groups with separate readers, budgets, exact bytes, typed responses and release checks. Tamper with a fresh object before its first read, last in the journey. Check both enqueue and direct refusals with original grants before widening access. Use the real end sentinel only if it orders every attempt. Subtract just the sentinel from the tenant total. A forbidden enqueue from any actor must register. Keep isolated cases when the barrier cannot prove absence. Demonstrate a broken observable fails its named step for each accepted group. Report retained labels and observed starts against 32 → 11 and 14 → 6 estimates.

Run `mise run dev:journey -- server_registry 'all()'` and `mise run dev:journey -- server_verification 'all()'`, plus `mise run test:bifrost:integration:server` for its explicit consumers. Run `mise run fmt:check`, `mise run lints` and `mise run check:tenant-isolation`. Keep timing, crash, restart and fresh-capacity checks independent.
